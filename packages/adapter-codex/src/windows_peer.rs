use std::{
    io,
    mem::offset_of,
    net::{SocketAddr, SocketAddrV6},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr,
    sync::Mutex,
};
use windows_sys::Win32::{
    Foundation::{ERROR_INSUFFICIENT_BUFFER, FILETIME, NO_ERROR, STILL_ACTIVE},
    NetworkManagement::IpHelper::*,
    Networking::WinSock::{AF_INET, AF_INET6},
    System::{JobObjects::*, SystemInformation::GetSystemTimePreciseAsFileTime, Threading::*},
};

static JOBS: Mutex<Vec<OwnedHandle>> = Mutex::new(Vec::new());

// Called after assignment and before ResumeThread. Keep checking a retired job until all
// its descendants have exited, even if its root process was already reaped by the adapter.
pub(crate) fn register_job(job: &OwnedHandle) -> io::Result<()> {
    let mut jobs = JOBS.lock().unwrap();
    let mut i = 0;
    while i < jobs.len() {
        let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        if unsafe {
            QueryInformationJobObject(
                jobs[i].as_raw_handle(),
                JobObjectBasicAccountingInformation,
                (&raw mut info).cast(),
                size_of_val(&info) as u32,
                ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        if info.ActiveProcesses == 0 {
            jobs.swap_remove(i);
        } else {
            i += 1;
        }
    }
    jobs.push(job.try_clone()?);
    Ok(())
}

fn tcp_table(family: u16) -> io::Result<Vec<u32>> {
    // Both OWNER_PID tables are DWORD-aligned. Connections can arrive between size and data calls.
    let mut data: Vec<u32> = Vec::new();
    let mut bytes = 0;
    loop {
        let buffer = if data.is_empty() {
            ptr::null_mut()
        } else {
            data.as_mut_ptr().cast()
        };
        match unsafe {
            GetExtendedTcpTable(
                buffer,
                &mut bytes,
                0,
                family.into(),
                TCP_TABLE_OWNER_PID_CONNECTIONS,
                0,
            )
        } {
            NO_ERROR => return Ok(data),
            ERROR_INSUFFICIENT_BUFFER if bytes as usize > size_of_val(data.as_slice()) => {
                data.resize((bytes as usize).div_ceil(size_of::<u32>()), 0);
                bytes = size_of_val(data.as_slice())
                    .try_into()
                    .map_err(io::Error::other)?;
            }
            error => return Err(io::Error::from_raw_os_error(error as i32)),
        }
    }
}

// SAFETY: T is the Windows OWNER_PID row for this table, with DWORD alignment and no invalid
// bit patterns. offset must be the corresponding OS table's row-array offset.
unsafe fn rows<T>(data: &[u32], offset: usize) -> io::Result<&[T]> {
    let count = *data
        .first()
        .ok_or_else(|| io::Error::other("empty TCP table"))? as usize;
    if count > size_of_val(data).saturating_sub(offset) / size_of::<T>() {
        return Err(io::Error::other("incomplete TCP table"));
    }
    Ok(unsafe { std::slice::from_raw_parts(data.as_ptr().byte_add(offset).cast::<T>(), count) })
}

fn ipv4(address: u32, port: u32) -> SocketAddr {
    SocketAddr::from((address.to_ne_bytes(), u16::from_be(port as u16)))
}
fn ipv6(address: [u8; 16], scope: u32, port: u32) -> SocketAddr {
    canonical(SocketAddr::V6(SocketAddrV6::new(
        address.into(),
        u16::from_be(port as u16),
        0,
        u32::from_be(scope),
    )))
}

fn canonical(addr: SocketAddr) -> SocketAddr {
    if let SocketAddr::V6(v6) = addr
        && let Some(v4) = v6.ip().to_ipv4_mapped()
    {
        SocketAddr::from((v4, v6.port()))
    } else {
        addr
    }
}

fn owner(server: SocketAddr, client: SocketAddr) -> io::Result<u32> {
    let server = canonical(server);
    let client = canonical(client);
    let v4 = tcp_table(AF_INET)?;
    let v6 = tcp_table(AF_INET6)?;
    let v4 =
        unsafe { rows::<MIB_TCPROW_OWNER_PID>(&v4, offset_of!(MIB_TCPTABLE_OWNER_PID, table))? };
    let v6 =
        unsafe { rows::<MIB_TCP6ROW_OWNER_PID>(&v6, offset_of!(MIB_TCP6TABLE_OWNER_PID, table))? };
    let v4 = v4.iter().filter_map(|r| {
        (r.dwState == MIB_TCP_STATE_ESTAB as u32
            && ipv4(r.dwLocalAddr, r.dwLocalPort) == client
            && ipv4(r.dwRemoteAddr, r.dwRemotePort) == server)
            .then_some(r.dwOwningPid)
    });
    let v6 = v6.iter().filter_map(|r| {
        (r.dwState == MIB_TCP_STATE_ESTAB as u32
            && ipv6(r.ucLocalAddr, r.dwLocalScopeId, r.dwLocalPort) == client
            && ipv6(r.ucRemoteAddr, r.dwRemoteScopeId, r.dwRemotePort) == server)
            .then_some(r.dwOwningPid)
    });
    let mut matches = v4.chain(v6);
    match (matches.next(), matches.next()) {
        (Some(pid), None) if pid != 0 => Ok(pid),
        _ => Err(io::Error::other("cannot identify a unique TCP peer")),
    }
}

/// Check the client end of an accepted connection against every QO harness job.
pub fn windows_peer_allowed(local: SocketAddr, remote: SocketAddr) -> io::Result<bool> {
    let mut observed = FILETIME::default();
    unsafe { GetSystemTimePreciseAsFileTime(&mut observed) };
    let pid = owner(local, remote)?;
    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    let process = unsafe { OwnedHandle::from_raw_handle(raw) };
    // A PID recycled between the table read and OpenProcess refers to a newer process. Pin
    // the process object throughout the membership check and reject that race.
    let mut created = FILETIME::default();
    let mut exited = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    if unsafe { GetProcessTimes(raw, &mut created, &mut exited, &mut kernel, &mut user) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if (created.dwHighDateTime, created.dwLowDateTime)
        > (observed.dwHighDateTime, observed.dwLowDateTime)
    {
        return Err(io::Error::other("TCP owner changed"));
    }
    for job in JOBS.lock().unwrap().iter() {
        let mut member = 0;
        if unsafe { IsProcessInJob(process.as_raw_handle(), job.as_raw_handle(), &mut member) } == 0
        {
            return Err(io::Error::last_os_error());
        }
        if member != 0 {
            return Ok(false);
        }
    }
    let mut status = 0;
    if unsafe { GetExitCodeProcess(process.as_raw_handle(), &mut status) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(status == STILL_ACTIVE as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::Tree;
    use std::{
        env,
        io::{Read, Write},
        net::{TcpListener, TcpStream},
        os::windows::process::CommandExt,
        process::Command,
    };

    const HELPER: &str = "windows_peer::tests::job_helper";
    const ROLE: &str = "QO_JOB_TEST_ROLE";
    const ADDRESS: &str = "QO_JOB_TEST_ADDR";

    fn helper(role: &str) -> Command {
        let mut cmd = Command::new(env::current_exe().unwrap());
        cmd.args(["--exact", HELPER]).env(ROLE, role);
        cmd
    }

    #[test]
    fn job_helper() {
        let Ok(role) = env::var(ROLE) else { return };
        if role == "root" {
            let failure = Command::new("cmd.exe")
                .args(["/d", "/c", "exit", "0"])
                .creation_flags(CREATE_BREAKAWAY_FROM_JOB | CREATE_NO_WINDOW)
                .spawn()
                .unwrap_err();
            assert_eq!(failure.kind(), io::ErrorKind::PermissionDenied);
            assert!(helper("ordinary").status().unwrap().success());
            let mut nested = Tree::spawn(helper("nested")).unwrap();
            assert!(nested.child().wait().unwrap().success());
        } else {
            let mut stream = TcpStream::connect(env::var(ADDRESS).unwrap()).unwrap();
            // Hold the connection until the parent has checked the OS owner and membership.
            let mut ack = [0];
            stream.read_exact(&mut ack).unwrap();
        }
    }

    #[test]
    fn harness_job_denies_breakaway_and_matches_ordinary_and_nested_children() {
        use std::time::{Duration, Instant};
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let local = listener.local_addr().unwrap();
        let mut cmd = helper("root");
        cmd.env(ADDRESS, local.to_string());
        let mut tree = Tree::spawn(cmd).unwrap();
        // Bound waiting when a helper fails before connecting, including on slow CI machines.
        let deadline = Instant::now() + Duration::from_secs(30);
        for _ in ["ordinary", "nested"] {
            let (mut stream, remote) = loop {
                match listener.accept() {
                    Ok(pair) => break pair,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        assert!(tree.child().try_wait().unwrap().is_none());
                        assert!(Instant::now() < deadline, "job child failed to connect");
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(e) => panic!("{e}"),
                }
            };
            assert!(!windows_peer_allowed(local, remote).unwrap());
            stream.write_all(&[1]).unwrap();
        }
        assert!(tree.child().wait().unwrap().success());
    }

    #[test]
    fn outside_clients_match_their_exact_ipv4_and_ipv6_endpoints() {
        for host in ["127.0.0.1", "::1"] {
            let listener = TcpListener::bind((host, 0)).unwrap();
            let local = listener.local_addr().unwrap();
            let client = TcpStream::connect(local).unwrap();
            let (_stream, remote) = listener.accept().unwrap();
            assert_eq!(client.local_addr().unwrap(), remote);
            assert!(windows_peer_allowed(local, remote).unwrap());
            let mut wrong = remote;
            wrong.set_port(0);
            assert!(windows_peer_allowed(local, wrong).is_err());
        }
    }
}
