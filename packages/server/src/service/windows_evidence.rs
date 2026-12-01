//! Windows 实测先创建临时根目录，再用 `SandboxEvidence::new(root, &codex_home)` 创建守卫，最后启动 harness。
//! 守卫在临时目录删除前保存报告。默认位置是 `%TEMP%\qo-windows-evidence`，可用 `QO_TEST_EVIDENCE_DIR` 指定仓库外目录。
//! 保留报告到提交 PR。当日日常沙箱日志按实测窗口新增行的时间、程序名和消息类别核对写入者。
//! 其余文件比较路径集合及 SHA-256，并核对两个沙箱账户的密码最后设置时间。
//! `other` 保留可识别的行头，`omitted` 统计无可用行头的行。日志标签和时间相同仍不足以确定写入进程。
use chrono::{NaiveDate, NaiveDateTime, SecondsFormat, Utc};
use serde_json::{Value, json};
use std::{
    env, fs,
    io::{self, BufRead, BufReader},
    path::{Path, PathBuf},
};

pub(crate) struct SandboxEvidence {
    sandbox: PathBuf,
    output: PathBuf,
    started: String,
}

impl SandboxEvidence {
    pub(crate) fn new(root: &Path, home: &Path) -> io::Result<Self> {
        let output = env::var_os("QO_TEST_EVIDENCE_DIR").map_or_else(
            || env::temp_dir().join("qo-windows-evidence"),
            PathBuf::from,
        );
        Self::in_dir(root, home, &output)
    }

    fn in_dir(root: &Path, home: &Path, output: &Path) -> io::Result<Self> {
        let repo = fs::canonicalize(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))?;
        let test_root = fs::canonicalize(root)?;
        fs::create_dir_all(output)?;
        let output = fs::canonicalize(output)?;
        if output.starts_with(repo) || output.starts_with(test_root) {
            return Err(io::Error::other(
                "choose an evidence directory outside the checkout and fixture",
            ));
        }
        let name = format!("sandbox-{}.json", uuid::Uuid::new_v4());
        let output = output.join(&name);
        let started = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        let file = fs::File::create_new(&output)?;
        serde_json::to_writer(
            file,
            &json!({"startedUtc":started,"status":"capture_pending"}),
        )?;
        eprintln!("Windows sandbox evidence: {name}");
        Ok(Self {
            sandbox: home.join(".sandbox"),
            output,
            started,
        })
    }
}

impl Drop for SandboxEvidence {
    fn drop(&mut self) {
        let mut report = match collect(&self.sandbox) {
            Ok(logs) => {
                json!({"status":if logs.is_empty() {"no_log"} else {"captured"}, "logs":logs})
            }
            Err(e) => json!({"status":"capture_error", "errorKind":format!("{:?}",e.kind())}),
        };
        report["startedUtc"] = json!(self.started);
        report["finishedUtc"] = json!(Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true));
        report["testPanicked"] = json!(std::thread::panicking());
        let saved = (|| -> io::Result<()> {
            let mut next = tempfile::NamedTempFile::new_in(self.output.parent().unwrap())?;
            serde_json::to_writer_pretty(&mut next, &report)?;
            next.persist(&self.output)?;
            Ok(())
        })();
        if saved.is_err() || report["status"] == "capture_error" {
            // Preserve the original assertion failure when the test is already unwinding.
            if !std::thread::panicking() {
                panic!("could not capture Windows sandbox evidence");
            }
            eprintln!("could not capture Windows sandbox evidence");
        }
    }
}

fn collect(dir: &Path) -> io::Result<Vec<Value>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut logs = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(date) = name
            .to_str()
            .and_then(|s| s.strip_prefix("sandbox.")?.strip_suffix(".log"))
            .and_then(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok())
        else {
            continue;
        };
        if !entry.file_type()?.is_file() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut records = Vec::new();
        let mut omitted = 0_u64;
        for line in BufReader::new(fs::File::open(entry.path())?).split(b'\n') {
            match record(&String::from_utf8_lossy(&line?)) {
                Some(event) => records.push(event),
                None => omitted += 1,
            }
        }
        logs.push((
            date,
            json!({"logDateUtc":date.to_string(),"records":records,"omitted":omitted}),
        ));
    }
    logs.sort_by_key(|(date, _)| *date);
    Ok(logs.into_iter().map(|(_, log)| log).collect())
}

fn record(line: &str) -> Option<Value> {
    let (header, message) = line
        .trim_end_matches('\r')
        .strip_prefix('[')?
        .split_once(']')?;
    let message = message.strip_prefix(' ').unwrap_or("");
    let (time, exe) = header.rsplit_once(' ')?;
    let time = NaiveDateTime::parse_from_str(time, "%Y-%m-%d %H:%M:%S%.3f").ok()?;
    if !matches!(
        exe,
        "codex.exe" | "codex-command-runner.exe" | "codex-windows-sandbox-setup.exe"
    ) {
        return None;
    }
    // Emit only fixed categories. Never copy command previews, error details or executable paths.
    let category = match message {
        "MXC availability: false" => "mxc_unavailable",
        "MXC availability: true" => "mxc_available",
        "Windows sandbox selection: elevated" => "selected_elevated",
        "Windows sandbox selection: unelevated" => "selected_unelevated",
        "setup binary completed" | "setup provisioning binary completed" => "setup_completed",
        _ => [
            ("START: ", "command_start"),
            ("SUCCESS: ", "command_success"),
            ("FAILURE: ", "command_failure"),
            ("setup refresh: spawning ", "setup_refresh_spawn"),
            ("setup refresh: exited with status ", "setup_refresh_exit"),
            ("setup error: ", "setup_error"),
        ]
        .into_iter()
        .find_map(|(prefix, kind)| message.starts_with(prefix).then_some(kind))
        .unwrap_or("other"),
    };
    Some(
        json!({"timeLocal":time.format("%Y-%m-%d %H:%M:%S%.3f").to_string(),"exe":exe,"category":category}),
    )
}

#[test]
fn sanitized_evidence_survives_failure_and_distinguishes_missing_logs() {
    let base = tempfile::tempdir().unwrap();
    let home = base.path().join("run/codex");
    let output = base.path().join("evidence");
    fs::create_dir_all(&home).unwrap();
    let guard = SandboxEvidence::in_dir(&base.path().join("run"), &home, &output).unwrap();
    let missing = guard.output.clone();
    drop(guard);
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(missing).unwrap()).unwrap()["status"],
        "no_log"
    );
    fs::create_dir(home.join(".sandbox")).unwrap();
    fs::write(home.join(".sandbox/sandbox.2026-11-30.log"), concat!(
        "[2026-11-30 23:51:07.341 codex.exe] MXC availability: false\r\n",
        "[2026-11-30 23:51:07.342 codex-command-runner.exe] START: secret-command C:\\Users\\private Bearer private\r\n",
        "[2026-11-30 23:51:07.343 private.exe] START: private\r\n",
        "[2026-11-30 23:51:07.344 codex.exe] private detail\r\n",
        "private continuation without a header\r\n",
    )).unwrap();
    let guard = SandboxEvidence::in_dir(&base.path().join("run"), &home, &output).unwrap();
    let file = guard.output.clone();
    assert!(
        std::panic::catch_unwind(move || {
            let _guard = guard;
            panic!("synthetic failure");
        })
        .is_err()
    );
    let raw = fs::read_to_string(file).unwrap();
    let report: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(report["status"], "captured");
    assert_eq!(report["testPanicked"], true);
    let records = report["logs"][0]["records"].as_array().unwrap();
    assert_eq!(records.len(), 3);
    assert_eq!(
        records[2],
        json!({"timeLocal":"2026-11-30 23:51:07.344","exe":"codex.exe","category":"other"})
    );
    assert_eq!(report["logs"][0]["omitted"], 2);
    assert!(raw.contains("command_start") && raw.contains("mxc_unavailable"));
    for excluded in ["private", "secret-command", "Bearer", "Users"] {
        assert!(!raw.contains(excluded));
    }
}
