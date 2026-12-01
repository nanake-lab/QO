use crate::process_group::{contains_peer, vanished};
use std::{
    fs::{self, File},
    io,
    net::{IpAddr, SocketAddr},
    os::fd::AsRawFd,
    path::{Path, PathBuf},
};

fn unidentified() -> io::Error {
    io::Error::other("cannot identify TCP peer")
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

fn record_inode(found: &mut Option<u64>, observed: Option<u64>) -> io::Result<()> {
    let id = observed.filter(|&n| n != 0).ok_or_else(unidentified)?;
    // A changing proc table can report the same established socket twice during one read.
    if found.is_some_and(|previous| previous != id) {
        return Err(unidentified());
    }
    *found = Some(id);
    Ok(())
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
                record_inode(&mut inode, id)?;
            }
        }
    }
    inode.ok_or_else(unidentified)
}

fn if_present<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Err(error) if vanished(&error) => Ok(None),
        other => other.map(Some),
    }
}

struct Holder {
    process: File,
    fd: PathBuf,
}

impl Holder {
    fn still_holds(&self, target: &Path) -> io::Result<bool> {
        let matches = |fd: &Path| -> io::Result<bool> {
            Ok(if_present(fs::read_link(fd))?.as_deref() == Some(target))
        };
        if matches(&self.fd)? {
            return Ok(true);
        }
        // The sampled fd closed or was reused. Check for dup()s in the same pinned process.
        if let Some(fds) = if_present(fs::read_dir(self.fd.parent().unwrap()))? {
            for fd in fds {
                if let Some(fd) = if_present(fd)?
                    && matches(&fd.path())?
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

// A client and its newly forked child can both hold the same socket.
fn owners(target: &Path) -> io::Result<Vec<Holder>> {
    let mut found = Vec::new();
    for entry in fs::read_dir("/proc")? {
        let entry = entry?;
        if entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
            .is_none()
        {
            continue;
        }
        let process = entry.path();
        let fds = match fs::read_dir(process.join("fd")) {
            Ok(fds) => fds,
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied || vanished(&e) => {
                continue;
            }
            Err(e) => return Err(e),
        };
        for fd in fds {
            let Some(fd) = if_present(fd)? else { continue };
            match fs::read_link(fd.path()) {
                Ok(link) if link == target => {
                    // Anchor both the stat read and the descriptor recheck to this PID's lifetime.
                    let Some(proc_dir) = if_present(File::open(&process))? else {
                        break;
                    };
                    let pinned_fd =
                        PathBuf::from(format!("/proc/self/fd/{}/fd", proc_dir.as_raw_fd()))
                            .join(fd.file_name());
                    let holder = Holder {
                        process: proc_dir,
                        fd: pinned_fd,
                    };
                    if holder.still_holds(target)? {
                        found.push(holder);
                    }
                    // Multiple descriptors in this PID still represent a single process.
                    break;
                }
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied || vanished(&e) => {}
                Err(e) => return Err(e),
            }
        }
    }
    Ok(found)
}

fn holders_allowed(holders: Vec<Holder>, target: &Path) -> io::Result<bool> {
    let mut classified = Vec::new();
    for holder in holders {
        if let Some(managed) = contains_peer(&holder.process)? {
            classified.push((holder, managed));
        }
    }
    let mut outside = false;
    for (holder, managed) in classified {
        if !holder.still_holds(target)? {
            continue;
        }
        if managed {
            return Ok(false);
        }
        outside = true;
    }
    if !outside {
        return Err(unidentified());
    }
    Ok(true)
}

pub fn peer_allowed(local: SocketAddr, remote: SocketAddr) -> io::Result<bool> {
    if fs::read_link("/proc/self")? != Path::new(&std::process::id().to_string()) {
        return Err(unidentified());
    }
    let inode = peer_inode(local, remote)?;
    let target = PathBuf::from(format!("socket:[{inode}]"));
    if !holders_allowed(owners(&target)?, &target)? {
        return Ok(false);
    }
    if peer_inode(local, remote)? != inode {
        return Err(unidentified());
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};
    use std::os::fd::OwnedFd;
    use std::process::{Command, Stdio};

    #[test]
    fn repeated_rows_must_identify_the_same_nonzero_inode() {
        let mut inode = None;
        record_inode(&mut inode, Some(7)).unwrap();
        record_inode(&mut inode, Some(7)).unwrap();
        for other in [Some(8), Some(0), None] {
            assert!(record_inode(&mut inode, other).is_err());
        }
        assert_eq!(inode, Some(7));
    }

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
            let own = PathBuf::from(format!("/proc/{}", std::process::id()));
            assert!(owners(&link).unwrap().iter().any(|holder| {
                fs::read_link(format!("/proc/self/fd/{}", holder.process.as_raw_fd())).unwrap()
                    == own
            }));
            assert!(peer_allowed(local, remote).unwrap());
            assert!(peer_inode(local, SocketAddr::new(remote.ip(), 0)).is_err());
        }
    }

    fn shared_client() -> (TcpStream, TcpStream, SocketAddr, Command) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, remote) = listener.accept().unwrap();
        let mut holder = Command::new("cat");
        holder
            .stdin(OwnedFd::from(client.try_clone().unwrap()))
            .stdout(Stdio::null());
        (client, server, remote, holder)
    }

    #[test]
    fn allows_two_outside_holders() {
        let (_client, server, remote, mut command) = shared_client();
        let mut holder = command.spawn().unwrap();
        let result = peer_allowed(server.local_addr().unwrap(), remote);
        drop(server);
        assert!(holder.wait().unwrap().success());
        assert!(result.unwrap());
    }

    #[test]
    fn rejects_a_managed_holder_sharing_with_an_outside_process() {
        let (_client, server, remote, command) = shared_client();
        let mut holder = crate::Tree::spawn(command).unwrap();
        let result = peer_allowed(server.local_addr().unwrap(), remote);
        drop(server);
        assert!(holder.wait().unwrap().success());
        assert!(!result.unwrap());
    }

    #[test]
    fn rechecks_the_surviving_holder_after_another_exits() {
        let (_client, server, remote, command) = shared_client();
        let mut child = crate::Tree::spawn(command).unwrap();
        let inode = peer_inode(server.local_addr().unwrap(), remote).unwrap();
        let target = PathBuf::from(format!("socket:[{inode}]"));
        let sampled = owners(&target).unwrap();
        assert!(
            sampled
                .iter()
                .any(|h| contains_peer(&h.process).unwrap() == Some(true))
        );
        child.kill();
        assert!(holders_allowed(sampled, &target).unwrap());
    }

    #[test]
    fn closing_the_sampled_fd_keeps_a_duplicate_in_the_same_process() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let duplicate = client.try_clone().unwrap();
        let fd = PathBuf::from(format!("/proc/self/fd/{}", client.as_raw_fd()));
        let target = fs::read_link(&fd).unwrap();
        let process = File::open("/proc/self").unwrap();
        let pinned = PathBuf::from(format!(
            "/proc/self/fd/{}/fd/{}",
            process.as_raw_fd(),
            client.as_raw_fd()
        ));
        let holder = Holder {
            process,
            fd: pinned,
        };
        drop(client);
        assert!(holder.still_holds(&target).unwrap());
        drop(duplicate);
        assert!(!holder.still_holds(&target).unwrap());
        assert!(holders_allowed(vec![holder], &target).is_err());
    }
}
