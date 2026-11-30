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

// Walk only visible descriptor tables. A missing or non-unique socket owner cannot be authenticated.
fn owner(target: &Path) -> io::Result<(File, PathBuf)> {
    let mut found = None;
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
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::PermissionDenied | io::ErrorKind::NotFound
                ) =>
            {
                continue;
            }
            Err(e) => return Err(e),
        };
        for fd in fds {
            let fd = fd?;
            match fs::read_link(fd.path()) {
                Ok(link) if link == target => {
                    if found.is_some() {
                        return Err(unidentified());
                    }
                    // Anchor both the stat read and the descriptor recheck to this PID's lifetime.
                    let proc_dir = File::open(&process)?;
                    let pinned_fd =
                        PathBuf::from(format!("/proc/self/fd/{}/fd", proc_dir.as_raw_fd()))
                            .join(fd.file_name());
                    if fs::read_link(&pinned_fd)? != target {
                        return Err(unidentified());
                    }
                    found = Some((proc_dir, pinned_fd));
                    // Multiple descriptors in this PID still represent a single process.
                    break;
                }
                Ok(_) => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::PermissionDenied | io::ErrorKind::NotFound
                    ) => {}
                Err(e) => return Err(e),
            }
        }
    }
    found.ok_or_else(unidentified)
}

pub fn peer_allowed(local: SocketAddr, remote: SocketAddr) -> io::Result<bool> {
    if fs::read_link("/proc/self")? != Path::new(&std::process::id().to_string()) {
        return Err(unidentified());
    }
    let inode = peer_inode(local, remote)?;
    let target = PathBuf::from(format!("socket:[{inode}]"));
    let (process, fd) = owner(&target)?;
    let managed = crate::process_group::contains_peer(&process)?;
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
            let (owner, _) = super::owner(&link).unwrap();
            assert_eq!(
                fs::read_link(format!("/proc/self/fd/{}", owner.as_raw_fd())).unwrap(),
                PathBuf::from(format!("/proc/{}", std::process::id()))
            );
            assert!(peer_allowed(local, remote).unwrap());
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
        let result = peer_allowed(server.local_addr().unwrap(), remote);
        drop(server);
        assert!(holder.wait().unwrap().success());
        assert!(result.is_err());
    }
}
