use std::{
    fs::{self, File},
    io,
    net::{IpAddr, SocketAddr},
    os::fd::AsRawFd,
    path::{Path, PathBuf},
};

fn unidentified() -> io::Error {
    io::Error::other("cannot identify a unique TCP peer")
}

// proc prints one native-endian u32 for IPv4, four for IPv6.
fn endpoint(addr: SocketAddr, ipv6: bool) -> Option<String> {
    let ip = addr.ip().to_canonical();
    let mut key = match (ip, ipv6) {
        (IpAddr::V4(v4), false) => format!("{:08X}", u32::from_ne_bytes(v4.octets())),
        (IpAddr::V6(_), false) => return None,
        (ip, true) => {
            let octets = match ip {
                IpAddr::V4(v4) => v4.to_ipv6_mapped().octets(),
                IpAddr::V6(v6) => v6.octets(),
            };
            octets
                .as_chunks::<4>()
                .0
                .iter()
                .map(|word| format!("{:08X}", u32::from_ne_bytes(*word)))
                .collect()
        }
    };
    key.push_str(&format!(":{:04X}", addr.port()));
    Some(key)
}

fn peer_inode(local: SocketAddr, remote: SocketAddr) -> io::Result<u64> {
    let mut inode = None;
    for (table, ipv6) in [("/proc/net/tcp", false), ("/proc/net/tcp6", true)] {
        let (Some(src), Some(dst)) = (endpoint(remote, ipv6), endpoint(local, ipv6)) else {
            continue;
        };
        for row in fs::read_to_string(table)?.lines().skip(1) {
            let mut fields = row.split_ascii_whitespace().skip(1);
            if fields.next() == Some(src.as_str())
                && fields.next() == Some(dst.as_str())
                && fields.next() == Some("01")
            {
                let id = fields.nth(5).and_then(|n| n.parse::<u64>().ok());
                if inode.is_some() || id.is_none_or(|n| n == 0) {
                    return Err(unidentified());
                }
                inode = id;
            }
        }
    }
    inode.ok_or_else(unidentified)
}

// hidepid=invisible/ptraceable can omit a process from the directory listing
// altogether. Scanning the FDs of the listed PIDs cannot exclude such a peer.
fn lists_all_pids(mounts: &str) -> bool {
    let mut proc_mounts = mounts.lines().filter_map(|line| {
        let mut fields = line.split_ascii_whitespace();
        (fields.nth(1)? == "/proc").then_some((fields.next()?, fields.next()?))
    });
    let Some(("proc", options)) = proc_mounts.next() else {
        return false;
    };
    proc_mounts.next().is_none()
        && options.split(',').all(|option| {
            !option.starts_with("hidepid=")
                || matches!(
                    option,
                    "hidepid=0" | "hidepid=off" | "hidepid=1" | "hidepid=noaccess"
                )
        })
}

type Owner = (u32, File, PathBuf);

fn scan_fds(
    target: &Path,
    process: &Path,
    fd_dir: &Path,
    pid: u32,
    managed: bool,
    found: &mut Option<Owner>,
) -> io::Result<()> {
    let directory = process.join(fd_dir);
    let fds = match fs::read_dir(&directory) {
        Ok(fds) => fds,
        Err(e) if !managed && e.kind() == io::ErrorKind::PermissionDenied => return Ok(()),
        // The process (or the particular thread) already exited and closed its FD table.
        Err(e)
            if e.kind() == io::ErrorKind::NotFound
                && !directory.parent().unwrap().try_exists()? =>
        {
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    for fd in fds {
        let fd = fd?;
        match fs::read_link(fd.path()) {
            Ok(link) if link == target => {
                if managed || found.is_some() {
                    return Err(unidentified());
                }
                // Pin this PID directory until the post-classification recheck.
                let proc_dir = File::open(process)?;
                let link = PathBuf::from(format!("/proc/self/fd/{}", proc_dir.as_raw_fd()))
                    .join(fd_dir)
                    .join(fd.file_name());
                if fs::read_link(&link)? != target {
                    return Err(unidentified());
                }
                *found = Some((pid, proc_dir, link));
                break;
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) if !managed && e.kind() == io::ErrorKind::PermissionDenied => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn owner(target: &Path, might_be_managed: impl Fn(u32) -> io::Result<bool>) -> io::Result<Owner> {
    if !lists_all_pids(&fs::read_to_string("/proc/self/mounts")?)
        || fs::read_link("/proc/self")? != Path::new(&std::process::id().to_string())
    {
        return Err(unidentified());
    }
    let mut found = None;
    for entry in fs::read_dir("/proc")? {
        let entry = entry?;
        let Some(pid) = entry.file_name().to_str().and_then(|v| v.parse().ok()) else {
            continue;
        };
        let process = entry.path();
        let managed = match might_be_managed(pid) {
            Ok(value) => value,
            Err(e) if e.kind() == io::ErrorKind::NotFound && !process.try_exists()? => continue,
            Err(e) => return Err(e),
        };
        if managed {
            // A thread can have its own descriptor table. A managed task with
            // inaccessible FDs could share even a positively identified outside socket.
            let threads = match fs::read_dir(process.join("task")) {
                Ok(threads) => threads,
                Err(e) if e.kind() == io::ErrorKind::NotFound && !process.try_exists()? => continue,
                Err(e) => return Err(e),
            };
            for thread in threads {
                let dir = PathBuf::from("task").join(thread?.file_name()).join("fd");
                scan_fds(target, &process, &dir, pid, true, &mut found)?;
            }
        } else {
            scan_fds(target, &process, Path::new("fd"), pid, false, &mut found)?;
        }
    }
    found.ok_or_else(unidentified)
}

pub(crate) fn allowed(local: SocketAddr, remote: SocketAddr) -> io::Result<bool> {
    let inode = peer_inode(local, remote)?;
    let target = PathBuf::from(format!("socket:[{inode}]"));
    let (pid, _proc_dir, fd) = owner(
        &target,
        qo_adapter_codex::linux_hidden_peer_might_be_managed,
    )?;
    let managed = qo_adapter_codex::linux_peer_is_managed(pid)?;
    if fs::read_link(fd)? != target || peer_inode(local, remote)? != inode {
        return Err(unidentified());
    }
    Ok(!managed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};
    use std::os::fd::OwnedFd;
    use std::process::{Command, Stdio};

    #[test]
    fn live_peer_matches_both_socket_endpoints() {
        for bind in ["127.0.0.1:0", "[::1]:0"] {
            let listener = TcpListener::bind(bind).unwrap();
            let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let (server, remote) = listener.accept().unwrap();
            let local = server.local_addr().unwrap();
            let inode = peer_inode(local, remote).unwrap();
            let link = fs::read_link(format!("/proc/self/fd/{}", client.as_raw_fd())).unwrap();
            assert_eq!(link, PathBuf::from(format!("socket:[{inode}]")));
            assert_eq!(owner(&link, |_| Ok(false)).unwrap().0, std::process::id());
            assert!(allowed(local, remote).unwrap());
            assert!(peer_inode(local, SocketAddr::new(remote.ip(), 0)).is_err());
        }
    }

    #[test]
    fn rejects_a_client_socket_held_by_two_processes() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, remote) = listener.accept().unwrap();
        let mut holder = Command::new("cat")
            .stdin(OwnedFd::from(client.try_clone().unwrap()))
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let result = allowed(server.local_addr().unwrap(), remote);
        drop(server);
        assert!(holder.wait().unwrap().success());
        assert!(result.is_err());
    }

    #[test]
    fn requires_procfs_to_list_all_process_ids() {
        assert!(lists_all_pids("proc /proc proc rw 0 0"));
        assert!(lists_all_pids("proc /proc proc rw,hidepid=noaccess 0 0"));
        assert!(!lists_all_pids("proc /proc proc rw,hidepid=invisible 0 0"));
        assert!(!lists_all_pids("proc /proc proc rw,hidepid=4 0 0"));
        assert!(!lists_all_pids("proc /elsewhere proc rw 0 0"));
    }

    #[test]
    fn an_unclassifiable_process_prevents_accepting_a_visible_owner() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (_server, _) = listener.accept().unwrap();
        let link = fs::read_link(format!("/proc/self/fd/{}", client.as_raw_fd())).unwrap();
        let result = owner(&link, |pid| {
            if pid == 1 {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            Ok(false)
        });
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn hidden_managed_fds_prevent_accepting_a_visible_owner() {
        use std::io::{BufRead, BufReader};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (_server, _) = listener.accept().unwrap();
        let link = fs::read_link(format!("/proc/self/fd/{}", client.as_raw_fd())).unwrap();
        // The helper just waits. Its descriptor table is intentionally inaccessible
        // to an unprivileged peer checker, so that checker cannot rule out co-ownership.
        let mut child = Command::new("python3")
            .arg("-c")
            .arg(concat!(
                "import ctypes, sys\n",
                "PR_SET_DUMPABLE = 4\n",
                "assert ctypes.CDLL(None).prctl(PR_SET_DUMPABLE, 0, 0, 0, 0) == 0\n",
                "print('ready', flush=True)\n",
                "sys.stdin.read()\n"
            ))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        assert_eq!(ready.trim(), "ready");
        let pid = child.id();
        let inspecting = fs::read_link(format!("/proc/{pid}/fd/0"));
        let checked = owner(&link, |candidate| Ok(candidate == pid));
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());
        match inspecting {
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                assert_eq!(checked.unwrap_err().kind(), io::ErrorKind::PermissionDenied)
            }
            Ok(_) => assert_eq!(checked.unwrap().0, std::process::id()), // privileged runner
            Err(e) => panic!("unexpected procfs error: {e}"),
        }
    }
}
