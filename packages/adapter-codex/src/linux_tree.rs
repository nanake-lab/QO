use std::{
    ffi::{CStr, CString},
    fs,
    io::{self, Read, Write},
    net::Shutdown,
    os::{
        fd::{AsRawFd, RawFd},
        unix::{ffi::OsStrExt, fs::OpenOptionsExt, net::UnixStream, process::CommandExt},
    },
    path::{Path, PathBuf},
    process::{Child, Command},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

struct Entry {
    pid: u32,
    birth: u64,
    marker: Option<PathBuf>,
    scrubbed: AtomicBool,
    control: UnixStream,
}
static SUPERVISORS: Mutex<Vec<Arc<Entry>>> = Mutex::new(Vec::new());
static BOOT_DIR: OnceLock<PathBuf> = OnceLock::new();

/// Bind this server's registry to its private state before accepting connections.
/// A reboot accounts for every process from the preceding boot.
pub fn configure_linux_registry(state: &Path) -> io::Result<()> {
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    let boot = uuid::Uuid::parse_str(boot.trim()).map_err(io::Error::other)?;
    let dir = state.join("harnesses").join(boot.to_string());
    fs::create_dir_all(&dir)?;
    // The supervisor runs in the task's working directory, including during cleanup.
    let dir = fs::canonicalize(dir)?;
    if BOOT_DIR.get_or_init(|| dir.clone()) != &dir {
        return Err(uncertain());
    }
    Ok(())
}

fn uncertain() -> io::Error {
    io::Error::other("cannot establish Linux harness process ownership")
}

impl Entry {
    fn drained(&self) -> io::Result<bool> {
        // The supervisor writes this byte only after waitpid reports ECHILD. An unexpected
        // death without it leaves the service unable to vouch for orphaned descendants.
        let mut byte = [0u8];
        let n = unsafe {
            libc::recv(
                self.control.as_raw_fd(),
                byte.as_mut_ptr().cast(),
                1,
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        match n {
            1 if byte == *b"D" => Ok(true),
            1 if matches!(byte, [b'S' | b'F']) => Ok(false), // pending launch acknowledgement
            -1 if io::Error::last_os_error().kind() == io::ErrorKind::WouldBlock => Ok(false),
            _ => Err(uncertain()),
        }
    }
}

pub(crate) struct Supervisor(Arc<Entry>);

impl Supervisor {
    pub fn stop(&self) {
        let _ = self.0.control.shutdown(Shutdown::Write);
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        // Keep a lost supervisor recorded; other sessions may still start but no peer
        // can be classified as outside while we cannot account for its descendants.
        if self.0.drained().unwrap_or(false)
            && let Ok(mut supervisors) = SUPERVISORS.lock()
        {
            supervisors.retain(|s| !Arc::ptr_eq(s, &self.0));
        }
    }
}

// /proc/PID/stat may contain spaces, newlines, parentheses or non-UTF8 bytes in comm.
fn identity(pid: u32) -> io::Result<(u32, u64, bool)> {
    let stat = fs::read(format!("/proc/{pid}/stat"))?;
    let end = stat
        .iter()
        .rposition(|&b| b == b')')
        .ok_or_else(uncertain)?;
    let mut fields = std::str::from_utf8(&stat[end + 1..])
        .map_err(|_| uncertain())?
        .split_ascii_whitespace();
    let parent = fields
        .nth(1)
        .and_then(|p| p.parse().ok())
        .ok_or_else(uncertain)?;
    let flags = fields
        .nth(4)
        .and_then(|p| p.parse::<u64>().ok())
        .ok_or_else(uncertain)?;
    let birth = fields
        .nth(12)
        .and_then(|p| p.parse().ok())
        .ok_or_else(uncertain)?;
    // PF_KTHREAD from linux/sched.h. kthreadd is a proc-visible root with PPID 0.
    Ok((parent, birth, flags & 0x0020_0000 != 0))
}

pub fn linux_peer_is_managed(pid: u32) -> io::Result<bool> {
    managed(pid, false)
}

/// A scrubbed supervisor only retains its Unix control socket and procfs children file.
pub fn linux_hidden_peer_might_be_managed(pid: u32) -> io::Result<bool> {
    managed(pid, true)
}

fn managed(peer: u32, hidden: bool) -> io::Result<bool> {
    let mut supervisors = SUPERVISORS.lock().map_err(|_| uncertain())?;
    // An earlier service could have died while a supervisor or its orphans were still
    // running. Only its own supervisor may clear this record after proving ECHILD.
    if let Some(dir) = BOOT_DIR.get() {
        for file in fs::read_dir(dir)? {
            let file = file?.path();
            if !supervisors.iter().any(|s| s.marker.as_ref() == Some(&file)) {
                return Err(uncertain());
            }
        }
    }
    let mut i = 0;
    while i < supervisors.len() {
        if supervisors[i].drained()? {
            supervisors.swap_remove(i);
        } else {
            i += 1;
        }
    }
    if supervisors.is_empty() {
        return Ok(false);
    }
    let mut pid = peer;
    let mut chain = Vec::new();
    loop {
        let ident = identity(pid)?;
        for s in supervisors.iter() {
            if s.pid == pid {
                if s.birth != ident.1 {
                    return Err(uncertain());
                }
                if !s.drained()? {
                    return Ok(!(hidden && pid == peer && s.scrubbed.load(Ordering::Acquire)));
                }
            }
        }
        if chain.iter().any(|(seen, _)| *seen == pid) {
            return Err(uncertain());
        }
        chain.push((pid, ident));
        if (pid == 1 || ident.2) && ident.0 == 0 {
            break;
        }
        pid = ident.0;
    }
    // A process may exit, be reparented, or have its PID reused during the walk.
    for (pid, ident) in chain.into_iter().rev() {
        if identity(pid)? != ident {
            return Err(uncertain());
        }
    }
    for s in supervisors.iter() {
        s.drained()?;
    }
    Ok(false)
}

pub(crate) fn spawn(mut cmd: Command) -> io::Result<(Child, Supervisor)> {
    let (mut control, worker) = UnixStream::pair()?;
    let probe = control.try_clone()?;
    let parent = std::process::id();
    let marker = BOOT_DIR
        .get()
        .map(|dir| dir.join(uuid::Uuid::new_v4().to_string()));
    let name = marker
        .as_ref()
        .map(|p| CString::new(p.as_os_str().as_bytes()))
        .transpose()?;
    // SAFETY: the post-fork hook and supervisor use only raw OS operations; no Rust
    // allocator, locks, panics, destructors or stdio before exec/_exit.
    unsafe { cmd.pre_exec(move || prepare(worker.as_raw_fd(), parent, name.as_deref())) };
    std::thread::scope(|scope| {
        let launch = scope.spawn(move || cmd.spawn());
        let mut bytes = [0; 4];
        let registration = control.read_exact(&mut bytes).and_then(|()| {
            let pid = u32::from_ne_bytes(bytes);
            let s = Arc::new(Entry {
                pid,
                birth: identity(pid)?.1,
                marker,
                scrubbed: AtomicBool::new(false),
                control: probe,
            });
            let mut supervisors = SUPERVISORS.lock().map_err(|_| uncertain())?;
            if let Some(path) = &s.marker {
                fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(path)?;
            }
            supervisors.push(s.clone());
            drop(supervisors);
            let guard = Supervisor(s);
            if let Err(e) = control.write_all(b"G") {
                // One-byte gate: if it wasn't delivered no harness can have been cloned.
                if let Some(path) = &guard.0.marker {
                    fs::remove_file(path)?;
                }
                SUPERVISORS
                    .lock()
                    .map_err(|_| uncertain())?
                    .retain(|s| !Arc::ptr_eq(s, &guard.0));
                return Err(e);
            }
            let mut ack = [0; 1];
            control.read_exact(&mut ack)?;
            match ack {
                [b'S'] => guard.0.scrubbed.store(true, Ordering::Release),
                [b'F'] => {} // spawn() reports the original pre-exec error
                _ => return Err(uncertain()),
            }
            Ok(guard)
        });
        if registration.is_err() {
            let _ = control.shutdown(Shutdown::Write);
        }
        let child = launch.join().map_err(|_| uncertain())??;
        Ok((child, registration?))
    })
}

fn prepare(control: RawFd, parent: u32, marker: Option<&CStr>) -> io::Result<()> {
    unsafe {
        // Until the startup handshake finishes, this fork also holds copies of
        // the parent's descriptors. A dead launcher cannot release our gate.
        if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == -1
            || libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) == -1
            || libc::prctl(libc::PR_SET_DUMPABLE, 0) == -1
            || libc::signal(libc::SIGCHLD, libc::SIG_DFL) == libc::SIG_ERR
        {
            return Err(io::Error::last_os_error());
        }
        if libc::getppid() as u32 != parent {
            return Err(io::Error::from_raw_os_error(libc::ESRCH));
        }
        let children = libc::open(
            c"/proc/thread-self/children".as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC,
        );
        if children == -1 {
            return Err(io::Error::last_os_error());
        }
        // Verify close_range availability before forking the harness.
        if libc::syscall(libc::SYS_close_range, u32::MAX, u32::MAX, 0) == -1 {
            return Err(io::Error::last_os_error());
        }
        let pid = libc::getpid().to_ne_bytes();
        let mut go = [0u8];
        if libc::send(control, pid.as_ptr().cast(), pid.len(), libc::MSG_NOSIGNAL) != 4
            || libc::recv(control, go.as_mut_ptr().cast(), 1, libc::MSG_WAITALL) != 1
            || go != *b"G"
        {
            return Err(io::Error::from_raw_os_error(libc::EPIPE));
        }
        // From this point the supervisor must live through service death to reap
        // adopted children. The control socket now manages its entire lifetime.
        if libc::prctl(libc::PR_SET_PDEATHSIG, 0) == -1 {
            let error = io::Error::last_os_error();
            libc::send(control, b"F".as_ptr().cast(), 1, libc::MSG_NOSIGNAL);
            drained(control, marker);
            return Err(error);
        }
        // fork without running atfork handlers from the multithreaded parent. With
        // clone flags limited to SIGCHLD the child has its own address space and FDs.
        #[cfg(not(target_arch = "s390x"))]
        let harness = libc::syscall(libc::SYS_clone, libc::SIGCHLD, 0, 0, 0, 0);
        #[cfg(target_arch = "s390x")]
        let harness = libc::syscall(libc::SYS_clone, 0, libc::SIGCHLD, 0, 0, 0);
        match harness {
            -1 => {
                let error = io::Error::last_os_error();
                libc::send(control, b"F".as_ptr().cast(), 1, libc::MSG_NOSIGNAL);
                drained(control, marker);
                Err(error)
            }
            0 => Ok(()), // std execs the original command, with its original pipes and environment.
            harness => {
                // Keep only control and children; closing the Rust exec-error pipe lets
                // Command::spawn receive the actual harness's exec success or failure.
                if libc::dup2(control, 0) == -1
                    || libc::dup2(children, 1) == -1
                    || libc::syscall(libc::SYS_close_range, 2, u32::MAX, 0) == -1
                {
                    libc::_exit(1);
                }
                libc::send(0, b"S".as_ptr().cast(), 1, libc::MSG_NOSIGNAL);
                supervise(harness as libc::pid_t, marker)
            }
        }
    }
}

// Each victim is our direct, unreaped child, so its PID cannot yet have been reused.
// Killing direct children causes their children (including new sessions) to be adopted.
// A procfs snapshot may omit an exiting child, so repeat until waitpid proves ECHILD.
fn kill_children() {
    unsafe {
        if libc::lseek(1, 0, libc::SEEK_SET) == -1 {
            return;
        }
        let mut buf = [0u8; 1024];
        let mut pid = 0;
        loop {
            let n = libc::read(1, buf.as_mut_ptr().cast(), buf.len());
            if n < 0 {
                return; // An incomplete decimal field must never be used as a PID.
            }
            if n == 0 {
                break;
            }
            for &b in &buf[..n as usize] {
                if b.is_ascii_digit() {
                    pid = pid * 10 + i32::from(b - b'0');
                } else if pid > 0 {
                    libc::kill(pid, libc::SIGKILL);
                    pid = 0;
                }
            }
        }
        if pid > 0 {
            libc::kill(pid, libc::SIGKILL);
        }
    }
}

unsafe fn drained(control: RawFd, marker: Option<&CStr>) {
    unsafe {
        if let Some(path) = marker
            && libc::unlink(path.as_ptr()) != 0
        {
            // Leave even this service uncertain if the persistent proof cannot be finalized.
            return;
        }
        libc::send(control, b"D".as_ptr().cast(), 1, libc::MSG_NOSIGNAL);
    }
}

fn supervise(harness: libc::pid_t, marker: Option<&CStr>) -> ! {
    let mut exiting = false;
    let mut result = 1;
    unsafe {
        loop {
            let mut status = 0;
            let reaped = libc::waitpid(-1, &mut status, libc::WNOHANG | libc::__WALL);
            if reaped > 0 {
                if reaped == harness {
                    result = if libc::WIFEXITED(status) {
                        libc::WEXITSTATUS(status)
                    } else {
                        128 + libc::WTERMSIG(status)
                    };
                    exiting = true;
                }
                continue;
            }
            if reaped == -1 && *libc::__errno_location() == libc::ECHILD {
                drained(0, marker);
                libc::_exit(result);
            }
            if exiting {
                kill_children();
            }
            // Wake immediately on service death/cancel; check normal child exit and
            // newly adopted children at least every 20 ms without busy-waiting.
            let mut fd = libc::pollfd {
                fd: if exiting { -1 } else { 0 },
                events: libc::POLLIN,
                revents: 0,
            };
            if libc::poll(&mut fd, 1, 20) > 0 {
                exiting = true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::Tree;
    use std::{
        io::{BufRead, BufReader},
        process::Stdio,
        time::{Duration, Instant},
    };

    fn start_detached_child() -> (Tree, u32) {
        let mut command = Command::new("python3");
        command
            .args([
                "-c",
                r#"
import os, sys, time
if not os.fork():
    os.setsid()
    if os.fork():
        os._exit(0)
    print(os.getpid(), flush=True)
    time.sleep(60)
else:
    os.wait()
    sys.stdin.read()
"#,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let mut tree = Tree::spawn(command).unwrap();
        let mut line = String::new();
        BufReader::new(tree.child().stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let orphan: u32 = line.trim().parse().unwrap();
        let supervisor = tree.child().id();
        let until = Instant::now() + Duration::from_secs(5);
        while identity(orphan).unwrap().0 != supervisor {
            assert!(
                Instant::now() < until,
                "orphan not adopted by its supervisor"
            );
            std::thread::yield_now();
        }
        (tree, orphan)
    }

    #[test]
    fn tracks_and_reaps_an_orphan_in_a_new_session() {
        let (mut tree, orphan) = start_detached_child();
        assert!(linux_peer_is_managed(orphan).unwrap());
        assert!(linux_hidden_peer_might_be_managed(orphan).unwrap());
        assert!(!linux_hidden_peer_might_be_managed(tree.child().id()).unwrap());
        let mut outside = Command::new("sleep").arg("60").spawn().unwrap();
        let classified = linux_peer_is_managed(outside.id());
        outside.kill().unwrap();
        outside.wait().unwrap();
        assert!(!classified.unwrap());
        tree.kill();
        assert_eq!(
            identity(orphan).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn service_crash_reaps_the_detached_child() {
        const PROBE: &str = "QO_TEST_SUBREAPER_CRASH";
        if std::env::var_os(PROBE).is_some() {
            let (_tree, orphan) = start_detached_child();
            println!("managed-orphan {orphan}");
            std::io::stdout().flush().unwrap();
            std::thread::sleep(Duration::from_secs(60));
            return;
        }
        let mut service = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "linux_tree::tests::service_crash_reaps_the_detached_child",
                "--nocapture",
            ])
            .env(PROBE, "1")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let orphan: u32 = BufReader::new(service.stdout.take().unwrap())
            .lines()
            .map_while(Result::ok)
            .find_map(|line| line.strip_prefix("managed-orphan ")?.parse().ok())
            .unwrap();
        service.kill().unwrap();
        service.wait().unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        while identity(orphan).is_ok() {
            assert!(Instant::now() < until, "child survived service crash");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn unexpected_supervisor_eof_is_not_a_clean_drain() {
        let (control, peer) = UnixStream::pair().unwrap();
        let entry = Entry {
            pid: 1,
            birth: 0,
            marker: None,
            scrubbed: AtomicBool::new(false),
            control,
        };
        assert!(!entry.drained().unwrap());
        drop(peer);
        assert!(entry.drained().is_err());
    }

    #[test]
    fn previous_service_records_remain_uncertain_until_clean_drain() {
        const VAR: &str = "QO_TEST_LINUX_REGISTRY";
        const TEST: &str =
            "linux_tree::tests::previous_service_records_remain_uncertain_until_clean_drain";
        if let Some(state) = std::env::var_os(VAR) {
            configure_linux_registry(Path::new(&state)).unwrap();
            let self_pid = std::process::id();
            match std::env::var("QO_TEST_REGISTRY_EXPECT").unwrap().as_str() {
                "uncertain" => assert!(linux_peer_is_managed(self_pid).is_err()),
                "outside" => assert!(!linux_peer_is_managed(self_pid).unwrap()),
                "create-failure" => {
                    // Make marker creation fail after configuration but before the launch gate.
                    let dir = BOOT_DIR.get().unwrap();
                    fs::remove_dir(dir).unwrap();
                    assert!(Tree::spawn(Command::new("true")).is_err());
                    assert!(SUPERVISORS.lock().unwrap().is_empty());
                }
                "session" => {
                    let (mut tree, _orphan) = start_detached_child();
                    assert_eq!(fs::read_dir(BOOT_DIR.get().unwrap()).unwrap().count(), 1);
                    assert!(check_registry(TEST, &state, "uncertain"));
                    tree.kill();
                    assert!(check_registry(TEST, &state, "outside"));
                }
                "lost-supervisor" => {
                    // cat only waits for stdin and exits when this test drops the pipe.
                    let mut command = Command::new("cat");
                    command.stdin(Stdio::piped()).stdout(Stdio::null());
                    let mut tree = Tree::spawn(command).unwrap();
                    tree.child().kill().unwrap();
                    tree.child().wait().unwrap();
                    drop(tree);
                    assert!(linux_peer_is_managed(self_pid).is_err());
                }
                _ => unreachable!(),
            }
            return;
        }
        let state = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        assert!(check_registry(TEST, state.as_os_str(), "session"));
        assert!(check_registry(TEST, state.as_os_str(), "create-failure"));
        assert!(check_registry(TEST, state.as_os_str(), "lost-supervisor"));
        assert!(check_registry(TEST, state.as_os_str(), "uncertain"));
        fs::remove_dir_all(state).unwrap();
    }

    fn check_registry(test: &str, state: &std::ffi::OsStr, expect: &str) -> bool {
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test])
            .env("QO_TEST_LINUX_REGISTRY", state)
            .env("QO_TEST_REGISTRY_EXPECT", expect)
            .status()
            .unwrap()
            .success()
    }

    #[test]
    fn returns_the_harness_exec_error() {
        assert!(
            matches!(Tree::spawn(Command::new("/nonexistent-qo-test-program")),
            Err(e) if e.kind() == io::ErrorKind::NotFound)
        );
    }
}
