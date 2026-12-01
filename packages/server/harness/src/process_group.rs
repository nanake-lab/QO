use std::{
    collections::BTreeSet,
    fs::{self, File},
    io,
    os::{
        fd::AsRawFd,
        unix::process::{CommandExt, ExitStatusExt},
    },
    process::{Child, Command, ExitStatus},
    sync::{Mutex, mpsc},
    thread,
};

static GROUPS: Mutex<BTreeSet<u32>> = Mutex::new(BTreeSet::new());

pub(crate) fn spawn(mut cmd: Command) -> io::Result<(Child, mpsc::Sender<()>)> {
    let parent = std::process::id();
    unsafe {
        cmd.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == -1 {
                return Err(io::Error::last_os_error());
            }
            if libc::getppid() as u32 != parent {
                return Err(io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
    // A peer must see the group even if the child connects immediately after exec.
    let mut groups = GROUPS
        .lock()
        .map_err(|_| io::Error::other("group registry poisoned"))?;
    let (ready, result) = mpsc::sync_channel(1);
    let (parent_thread, lifetime) = mpsc::channel();
    // PDEATHSIG observes the spawning thread. Keep it alive with its Tree.
    thread::Builder::new()
        .name("harness-parent".into())
        .spawn(move || {
            if ready.send(cmd.spawn()).is_ok() {
                let _ = lifetime.recv();
            }
        })?;
    let child = result
        .recv()
        .map_err(|_| io::Error::other("harness launcher stopped"))??;
    groups.insert(child.id());
    Ok((child, parent_thread))
}

pub(crate) fn remove(pid: u32) {
    GROUPS
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .remove(&pid);
}

// Observe exit without releasing the group leader's PID before Tree kills the
// group and unregisters it. Neither a blocking wait nor a signal needs GROUPS.
pub(crate) fn status(pid: u32, options: i32) -> io::Result<Option<ExitStatus>> {
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    loop {
        if unsafe {
            libc::waitid(
                libc::P_PID,
                pid,
                &mut info,
                libc::WEXITED | libc::WNOWAIT | options,
            )
        } == 0
        {
            break;
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
    if unsafe { info.si_pid() } == 0 {
        return Ok(None);
    }
    let code = unsafe { info.si_status() };
    let raw = match info.si_code {
        libc::CLD_EXITED => code << 8,
        libc::CLD_KILLED => code,
        libc::CLD_DUMPED => code | 0x80,
        _ => return Err(io::Error::other("unexpected child exit status")),
    };
    Ok(Some(ExitStatus::from_raw(raw)))
}

#[derive(PartialEq)]
struct Membership {
    pid: u32,
    parent: u32,
    group: u32,
}

fn membership(proc_dir: &File) -> io::Result<Membership> {
    let stat = fs::read(format!("/proc/self/fd/{}/stat", proc_dir.as_raw_fd()))?;
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid proc stat");
    // comm, between the first '(' and last ')', can include spaces, ')' and non-UTF8 bytes.
    let space = stat.iter().position(|&b| b == b' ').ok_or_else(invalid)?;
    let end = stat.iter().rposition(|&b| b == b')').ok_or_else(invalid)?;
    let pid = std::str::from_utf8(&stat[..space])
        .ok()
        .and_then(|p| p.parse().ok())
        .ok_or_else(invalid)?;
    let mut fields = std::str::from_utf8(&stat[end + 1..])
        .map_err(|_| invalid())?
        .split_ascii_whitespace();
    let parent = fields
        .nth(1)
        .and_then(|p| p.parse().ok())
        .ok_or_else(invalid)?;
    let group = fields
        .next()
        .and_then(|p| p.parse().ok())
        .ok_or_else(invalid)?;
    Ok(Membership { pid, parent, group })
}

pub(crate) fn vanished(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH)
}

// None means the pinned holder itself disappeared. Losing only an ancestor is an error.
pub(crate) fn contains_peer(proc_dir: &File) -> io::Result<Option<bool>> {
    match in_managed_group(proc_dir) {
        Err(error) if vanished(&error) && membership(proc_dir).is_err_and(|e| vanished(&e)) => {
            Ok(None)
        }
        result => result.map(Some),
    }
}

fn in_managed_group(proc_dir: &File) -> io::Result<bool> {
    let groups = GROUPS
        .lock()
        .map_err(|_| io::Error::other("group registry poisoned"))?;
    if groups.is_empty() {
        return membership(proc_dir).map(|_| false);
    }
    let mut current = proc_dir.try_clone()?;
    let mut chain: Vec<(File, Membership)> = Vec::new();
    loop {
        let info = membership(&current)?;
        if groups.contains(&info.group) {
            return Ok(true);
        }
        let parent = info.parent;
        let pid = info.pid;
        if chain.iter().any(|(_, seen)| seen.pid == pid) {
            return Err(io::Error::other("inconsistent process ancestry"));
        }
        chain.push((current, info));
        if parent == 0 {
            if pid != 1 {
                return Err(io::Error::other("unknown process ancestry"));
            }
            break;
        }
        current = File::open(format!("/proc/{parent}"))?;
    }
    // An exit, reparenting or group change during the walk is an unknown owner.
    for (dir, observed) in chain {
        if membership(&dir)? != observed {
            return Err(io::Error::other("process ancestry changed"));
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Tree;
    use std::{
        io::{BufRead, BufReader},
        process::Stdio,
    };

    #[test]
    fn spawn_error_and_early_drop_release_the_group() {
        let result = Tree::spawn(Command::new("/nonexistent-qo-test-program"));
        assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::NotFound));
        let mut cmd = Command::new("cat");
        cmd.stdin(Stdio::piped());
        let tree = Tree::spawn(cmd).unwrap();
        let pid = tree.id();
        let leader = File::open(format!("/proc/{pid}")).unwrap();
        assert_eq!(contains_peer(&leader).unwrap(), Some(true));
        drop(tree);
        assert!(!GROUPS.lock().unwrap().contains(&pid));
        assert!(membership(&leader).is_err());
    }

    #[test]
    fn inherited_group_new_child_group_and_outside_peer() {
        let mut cmd = Command::new("/bin/bash");
        // Job control creates a separate group for the second ordinary shell job.
        cmd.args([
            "-c",
            r#"
            sleep 10 & same=$!
            set -m
            sleep 10 & separate=$!
            echo "$same $separate"
            read -r _
            kill "$same" "$separate"
            wait
            exit 23
        "#,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
        let mut tree = Tree::spawn(cmd).unwrap();
        let mut line = String::new();
        BufReader::new(tree.take_stdout().unwrap())
            .read_line(&mut line)
            .unwrap();
        let mut pids = line.split_ascii_whitespace();
        let same = File::open(format!("/proc/{}", pids.next().unwrap())).unwrap();
        let separate = File::open(format!("/proc/{}", pids.next().unwrap())).unwrap();
        let leader = File::open(format!("/proc/{}", tree.id())).unwrap();
        assert_eq!(membership(&same).unwrap().group, tree.id());
        let own_group = membership(&separate).unwrap();
        assert_eq!(own_group.group, own_group.pid);
        assert_ne!(own_group.group, tree.id());
        for proc_dir in [&leader, &same, &separate] {
            assert_eq!(contains_peer(proc_dir).unwrap(), Some(true));
        }
        assert_eq!(
            contains_peer(&File::open("/proc/self").unwrap()).unwrap(),
            Some(false)
        );
        assert!(tree.try_wait().unwrap().is_none());
        assert_eq!(tree.wait().unwrap().code(), Some(23));
        assert_eq!(tree.try_wait().unwrap().unwrap().code(), Some(23));
        assert_eq!(contains_peer(&leader).unwrap(), Some(true));
        let pid = tree.id();
        tree.kill();
        assert!(!GROUPS.lock().unwrap().contains(&pid));
        assert!(membership(&leader).is_err());
        assert_eq!(tree.wait().unwrap().code(), Some(23));
    }
}
