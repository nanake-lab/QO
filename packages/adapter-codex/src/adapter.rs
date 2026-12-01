use crate::{
    callbacks::Callbacks,
    wire::{Wire, invalid},
};
use qo_harness::{
    EventSink, Harness, HarnessEvent, HarnessFactory, Reply, Started, StreamText, Tree,
};
use qo_protocol::{ApprovalKind, Choice, SessionOpenParams, Task};
use serde_json::{Map, Value, json};
use std::{
    env, fs,
    io::{self, BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{ChildStdin, Command, ExitStatus, Stdio},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

// Bound a stalled version query or missing local RPC reply, independently of model turn duration.
const RPC_TIMEOUT: Duration = Duration::from_secs(30);
#[cfg(windows)]
const APP_SERVER_ARGS: &[&str] = &[
    "app-server",
    "-c",
    r#"windows.sandbox="unelevated""#,
    "-c",
    "features.prefer_mxc=false",
];
#[cfg(not(windows))]
const APP_SERVER_ARGS: &[&str] = &["app-server"];
const SYSTEM_ENV: &[&str] = &[
    "PATH",
    "PATHEXT",
    "HOME",
    "USERPROFILE",
    "SystemRoot",
    "WINDIR",
    "COMSPEC",
    "TEMP",
    "TMP",
    "TMPDIR",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "APPDATA",
    "LOCALAPPDATA",
];
const CREDENTIALS: &[&str] = &["OPENAI_API_KEY"];
pub struct CodexFactory {
    credentials: Vec<(&'static str, String)>,
    executable: PathBuf,
    home: PathBuf,
    finish: Duration,
}
impl CodexFactory {
    pub fn new(executable: PathBuf, state: &Path, finish: Duration) -> Self {
        Self {
            credentials: CREDENTIALS
                .iter()
                .filter_map(|&key| env::var(key).ok().map(|value| (key, value)))
                .collect(),
            executable,
            home: state.join("codex"),
            finish,
        }
    }
    fn executable(&self) -> io::Result<PathBuf> {
        if self.executable.components().count() != 1 {
            return fs::canonicalize(&self.executable);
        }
        let mut name = self.executable.clone();
        if cfg!(windows) && name.extension().is_none() {
            name.set_extension("exe");
        }
        let path = env::var_os("PATH").unwrap_or_default();
        for dir in env::split_paths(&path) {
            let candidate = dir.join(&name);
            if candidate.is_file() {
                return fs::canonicalize(candidate);
            }
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "Codex executable missing from PATH",
        ))
    }
    fn command(&self, executable: &Path, cwd: &Path) -> Command {
        let mut command = Command::new(executable);
        command
            .env_clear()
            .env("CODEX_HOME", &self.home)
            .current_dir(cwd);
        for name in SYSTEM_ENV {
            if let Some(value) = env::var_os(name) {
                command.env(name, value);
            }
        }
        for (name, value) in &self.credentials {
            command.env(name, value);
        }
        command
    }

    /// Codex owns all three terminal streams throughout interactive login.
    pub fn login(&self) -> io::Result<ExitStatus> {
        let (executable, _) = self.checked_executable(&self.home, None)?;
        let mut command = self.command(&executable, &self.home);
        #[cfg(target_os = "linux")]
        for name in [
            "DISPLAY",
            "WAYLAND_DISPLAY",
            "BROWSER",
            "XDG_RUNTIME_DIR",
            "DBUS_SESSION_BUS_ADDRESS",
            "XAUTHORITY",
        ] {
            if let Some(value) = env::var_os(name) {
                command.env(name, value);
            }
        }
        command.arg("login").status()
    }

    fn spawn(
        &self,
        executable: &Path,
        cwd: &Path,
        events: &EventSink,
    ) -> io::Result<Arc<Mutex<Tree>>> {
        let mut command = self.command(executable, cwd);
        command
            .args(APP_SERVER_ARGS)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut tree = Tree::spawn(command)?;
        let stderr = tree.take_stderr().unwrap();
        let secrets = events.secrets.clone();
        thread::Builder::new()
            .name("codex-stderr".into())
            .spawn(move || {
                let mut pending = StreamText::default();
                let mut reader = BufReader::new(stderr);
                let mut line = Vec::new();
                while let Ok(n) = reader.read_until(b'\n', &mut line) {
                    if n == 0 {
                        break;
                    }
                    let text = pending.push(&secrets, &String::from_utf8_lossy(&line));
                    let _ = io::stderr().lock().write_all(text.as_bytes());
                    line.clear();
                }
                let _ = io::stderr()
                    .lock()
                    .write_all(pending.finish(&secrets).as_bytes());
            })?;
        supervise(tree, Some(events))
    }
    fn checked_executable(
        &self,
        cwd: &Path,
        sink: Option<&EventSink>,
    ) -> io::Result<(PathBuf, String)> {
        fs::create_dir_all(&self.home)?;
        let executable = self.executable()?;
        let lock: Value = serde_json::from_str(include_str!("../../../config/harness.lock.json"))?;
        let expected = lock["codex"]["version"].as_str().unwrap();
        let mut command = self.command(&executable, cwd);
        command
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let tree = supervise(Tree::spawn(command)?, sink)?;
        let stdout = tree.lock().unwrap().take_stdout().unwrap();
        let (tx, rx) = mpsc::sync_channel(1);
        thread::spawn(move || {
            let mut s = String::new();
            let res = stdout.take(512).read_to_string(&mut s).map(|_| s);
            let _ = tx.send(res);
        });
        let report = rx
            .recv_timeout(RPC_TIMEOUT)
            .map_err(|_| io::Error::other("Codex version query timed out"))??;
        let deadline = Instant::now() + RPC_TIMEOUT;
        let status = loop {
            if let Some(status) = tree.lock().unwrap().try_wait()? {
                break status;
            }
            if Instant::now() >= deadline {
                return Err(io::Error::other("Codex version query timed out"));
            }
            thread::sleep(Duration::from_millis(10));
        };
        let actual = report
            .trim()
            .strip_prefix("codex-cli ")
            .unwrap_or(report.trim());
        if !status.success() || report.trim() != format!("codex-cli {expected}") {
            return Err(io::Error::other(format!(
                "Codex version mismatch: expected {expected}, actual {actual}"
            )));
        }
        Ok((executable, expected.into()))
    }
}

fn supervise(tree: Tree, sink: Option<&EventSink>) -> io::Result<Arc<Mutex<Tree>>> {
    let tree = Arc::new(Mutex::new(tree));
    if let Some(sink) = sink {
        let weak = Arc::downgrade(&tree);
        sink.on_cancel(move || {
            if let Some(tree) = weak.upgrade() {
                tree.lock().unwrap().kill();
            }
        })?;
    }
    Ok(tree)
}

type Input = Arc<Mutex<Option<ChildStdin>>>;
fn send(stdin: &Input, frame: &Value) -> io::Result<()> {
    let mut guard = stdin.lock().unwrap();
    let out = guard
        .as_mut()
        .ok_or_else(|| io::Error::other("Codex stdin closed"))?;
    serde_json::to_writer(&mut *out, frame)?;
    out.write_all(b"\n")?;
    out.flush()
}
struct Request {
    id: u64,
    start: Option<String>,
    done: mpsc::SyncSender<io::Result<Value>>,
}
struct State {
    pending: Option<Request>,
    wire: Wire,
    callbacks: Callbacks,
}
struct Process {
    tree: Arc<Mutex<Tree>>,
    stdin: Input,
    state: Arc<Mutex<State>>,
    next: u64,
    finish: Duration,
}
impl Process {
    fn connect(
        tree: Arc<Mutex<Tree>>,
        sink: EventSink,
        session: String,
        thread_id: String,
        finish: Duration,
        next: u64,
    ) -> io::Result<Self> {
        let (stdin, stdout) = {
            let mut tree = tree.lock().unwrap();
            (
                Arc::new(Mutex::new(tree.take_stdin())),
                tree.take_stdout().unwrap(),
            )
        };
        let state = Arc::new(Mutex::new(State {
            callbacks: Callbacks::default(),
            pending: None,
            wire: Wire::new(session, thread_id),
        }));
        let proc = Process {
            tree,
            stdin: stdin.clone(),
            state: state.clone(),
            next,
            finish,
        };
        thread::Builder::new()
            .name("codex-jsonl".into())
            .spawn(move || {
                let run = || -> io::Result<()> {
                    for line in BufReader::new(stdout).lines() {
                        frame(&state, &stdin, &sink, serde_json::from_str(&line?)?)?;
                    }
                    Ok(())
                };
                let event = match run() {
                    Ok(()) => HarnessEvent::Exited,
                    Err(e) => {
                        HarnessEvent::Failed(if e.to_string() == "unsupported Codex callback" {
                            e.to_string()
                        } else {
                            "invalid Codex frame".into()
                        })
                    }
                };
                let mut state = state.lock().unwrap();
                state.callbacks = Callbacks::default();
                if let Some(r) = state.pending.take() {
                    let _ = r.done.send(Err(io::Error::other("Codex reader stopped")));
                }
                let _ = sink.send(event);
            })?;
        Ok(proc)
    }
    fn request(&mut self, method: &str, params: Value, start: Option<String>) -> io::Result<Value> {
        self.next += 1;
        let (done, rx) = mpsc::sync_channel(1);
        self.state.lock().unwrap().pending = Some(Request {
            id: self.next,
            start,
            done,
        });
        send(
            &self.stdin,
            &json!({"method":method,"params":params,"id":self.next}),
        )?;
        rx.recv_timeout(RPC_TIMEOUT)
            .map_err(|_| io::Error::other("missing Codex RPC reply"))?
    }
    fn remote(&self, local: &str) -> io::Result<(String, String)> {
        let s = self.state.lock().unwrap();
        let (_, remote) = s
            .wire
            .turn
            .as_ref()
            .filter(|(t, _)| t == local)
            .ok_or_else(invalid)?;
        Ok((s.wire.thread.clone(), remote.clone()))
    }
}
fn frame(state: &Mutex<State>, stdin: &Input, sink: &EventSink, v: Value) -> io::Result<()> {
    if let Some(method) = v["method"].as_str() {
        let mut s = state.lock().unwrap();
        if let Some(id) = v.get("id") {
            let State {
                wire, callbacks, ..
            } = &mut *s;
            return match callbacks.request(wire, sink, id, method, &v["params"], None) {
                Ok(replies) => {
                    for reply in replies {
                        send(stdin, &reply)?;
                    }
                    Ok(())
                }
                Err(e) => {
                    let unsupported = e.to_string() == "unsupported Codex callback";
                    let (code, message) = if unsupported {
                        (-32601, "unsupported callback")
                    } else {
                        (-32602, "invalid callback")
                    };
                    send(
                        stdin,
                        &json!({"id":id,"error":{"code":code,"message":message}}),
                    )?;
                    Err(e)
                }
            };
        }
        if !s.wire.thread.is_empty() {
            if method == "turn/started"
                && let Some(local) = s.pending.as_mut().and_then(|r| r.start.take())
            {
                let remote = v["params"]["turn"]["id"].as_str().ok_or_else(invalid)?;
                s.wire.begin(local, remote.into());
            }
            let State {
                wire, callbacks, ..
            } = &mut *s;
            let p = &v["params"];
            if matches!(method, "turn/completed" | "item/completed") {
                callbacks.observe(wire, sink, method, p)?;
                wire.notify(method, p, sink)?;
                if method == "turn/completed"
                    && wire
                        .turn
                        .as_ref()
                        .is_some_and(|(_, remote)| p["turn"]["id"] == *remote)
                {
                    wire.turn = None;
                    wire.operations.clear();
                }
            } else {
                wire.notify(method, p, sink)?;
                for reply in callbacks.observe(wire, sink, method, p)? {
                    send(stdin, &reply)?
                }
            }
        }
    } else {
        let mut s = state.lock().unwrap();
        let req = s.pending.take().ok_or_else(invalid)?;
        if v["id"].as_u64() != Some(req.id) {
            return Err(invalid());
        }
        if v.get("error").is_some() {
            let _ = req.done.send(Err(io::Error::other("Codex rejected RPC")));
        } else {
            let r = v.get("result").ok_or_else(invalid)?;
            if let Some(local) = req.start {
                let remote = r["turn"]["id"].as_str().ok_or_else(invalid)?;
                if s.wire.turn.as_ref() != Some(&(local.clone(), remote.to_owned())) {
                    s.wire.begin(local, remote.into());
                }
            }
            let _ = req.done.send(Ok(r.clone()));
        }
    }
    Ok(())
}

impl HarnessFactory for CodexFactory {
    fn register_secrets(&self, secrets: &qo_harness::Secrets) {
        for (_, value) in &self.credentials {
            secrets.remember(value);
        }
    }
    fn name(&self) -> &str {
        "codex"
    }
    fn start(
        &self,
        task: &Task,
        params: &SessionOpenParams,
        sink: EventSink,
    ) -> io::Result<Started> {
        self.register_secrets(&sink.secrets);
        let cwd = Path::new(&task.cwd);
        let (executable, version) = self.checked_executable(cwd, Some(&sink))?;
        let tree = self.spawn(&executable, cwd, &sink)?;
        let mut proc = Process::connect(
            tree,
            sink,
            params.session_id.clone(),
            String::new(),
            self.finish,
            0,
        )?;
        proc.request(
            "initialize",
            json!({"clientInfo":{"name":"qo","version":env!("CARGO_PKG_VERSION")},"capabilities":{"experimentalApi":true}}),
            None,
        )?;
        send(&proc.stdin, &json!({"method":"initialized"}))?;
        let auth = proc.request(
            "getAuthStatus",
            json!({"includeToken":false,"refreshToken":false}),
            None,
        )?;
        if auth["requiresOpenaiAuth"] == true && auth["authMethod"].is_null() {
            return Err(io::Error::other(
                "Codex is not logged in. Run `qo login codex` and open a new session.",
            ));
        }
        let mut options = json!({
            "cwd":task.cwd, "ephemeral":true, "approvalPolicy":"untrusted",
            "approvalsReviewer":"user", "sandbox":"read-only",
            "config":{"features.default_mode_request_user_input":true}
        });
        if let Some(v) = &params.model {
            options["model"] = json!(v);
        }
        if let Some(v) = &params.reasoning_effort {
            options["config"]["model_reasoning_effort"] = json!(v);
        }
        if let Some(v) = &params.service_tier {
            options["serviceTier"] = json!(v);
        }
        let r = proc.request("thread/start", options, None)?;
        verify(&r, Path::new(&task.cwd))?;
        proc.state.lock().unwrap().wire.thread =
            r["thread"]["id"].as_str().ok_or_else(invalid)?.into();
        let setting = |key: &str| r[key].as_str().map(str::to_owned);
        Ok(Started {
            process: Box::new(proc),
            version,
            model: setting("model"),
            reasoning_effort: setting("reasoningEffort"),
            service_tier: setting("serviceTier"),
        })
    }
}
fn verify(r: &Value, cwd: &Path) -> io::Result<()> {
    if r["thread"]["ephemeral"] != true {
        return Err(io::Error::other(
            "Codex did not start a private ephemeral thread",
        ));
    }
    if r["approvalPolicy"] != "untrusted"
        || r["approvalsReviewer"] != "user"
        || r["sandbox"]["type"] != "readOnly"
        || !matches!(
            r["sandbox"].get("networkAccess"),
            None | Some(Value::Bool(false))
        )
        || fs::canonicalize(r["cwd"].as_str().ok_or_else(invalid)?)? != fs::canonicalize(cwd)?
    {
        return Err(io::Error::other(
            "Codex effective approval, sandbox or cwd mismatch",
        ));
    }
    Ok(())
}
impl Harness for Process {
    fn start_turn(&mut self, turn: &str, input: &str) -> io::Result<()> {
        let thread = self.state.lock().unwrap().wire.thread.clone();
        self.request(
            "turn/start",
            json!({"threadId":thread,"input":[{"type":"text","text":input}]}),
            Some(turn.into()),
        )?;
        Ok(())
    }
    fn append(&mut self, turn: &str, input: &str) -> io::Result<()> {
        let (thread, id) = self.remote(turn)?;
        self.request(
            "turn/steer",
            json!({"threadId":thread,"expectedTurnId":id,"input":[{"type":"text","text":input}]}),
            None,
        )?;
        Ok(())
    }
    fn interrupt(&mut self, turn: &str) -> io::Result<()> {
        let (thread, id) = self.remote(turn)?;
        self.request(
            "turn/interrupt",
            json!({"threadId":thread,"turnId":id}),
            None,
        )?;
        Ok(())
    }
    fn valid_decision(
        &self,
        callback: &str,
        kind: ApprovalKind,
        choice: Choice,
        answer: Option<&Map<String, Value>>,
    ) -> bool {
        self.state
            .lock()
            .unwrap()
            .callbacks
            .valid(callback, kind, choice, answer)
    }
    fn callback_live(&self, token: &str) -> bool {
        self.state.lock().unwrap().callbacks.live(token)
    }
    fn awaits_resolution(&self) -> bool {
        true
    }
    fn reply(&mut self, token: &str, reply: Reply) -> io::Result<()> {
        self.state
            .lock()
            .unwrap()
            .callbacks
            .reply(token, reply, |v| send(&self.stdin, v))
    }
    fn finish(&mut self) -> io::Result<()> {
        self.stdin.lock().unwrap().take();
        let start = Instant::now();
        while start.elapsed() < self.finish {
            if let Some(status) = self.tree.lock().unwrap().try_wait()? {
                return if status.success() {
                    Ok(())
                } else {
                    Err(io::Error::other("Codex exited unsuccessfully"))
                };
            }
            thread::sleep(Duration::from_millis(20)); // Bound wait granularity without a busy loop.
        }
        self.terminate();
        Ok(())
    }
    fn terminate(&mut self) {
        self.tree.lock().unwrap().kill();
    }
}

#[cfg(test)]
#[path = "adapter_tests.rs"]
mod tests;
