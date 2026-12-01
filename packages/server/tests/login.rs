use qo_conformance::isolated;
use std::fs;

#[test]
fn login_checks_the_configured_version_before_starting_authentication() {
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join(if cfg!(windows) {
        "QO/config"
    } else {
        "config/qo"
    });
    fs::create_dir_all(&config).unwrap();
    fs::write(config.join("settings.json"), r#"{"codexPath":"node"}"#).unwrap();
    let out = isolated(root.path(), env!("CARGO_BIN_EXE_qo"))
        .args(["login", "codex"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("Codex version mismatch"));
}

#[cfg(target_os = "linux")]
#[test]
fn login_forwards_terminal_streams_and_exit_status_in_the_dedicated_home() {
    use std::{io::Write, os::unix::fs::PermissionsExt, process::Stdio};
    let root = tempfile::tempdir().unwrap();
    let exe = root.path().join("codex");
    fs::write(
        &exe,
        r#"#!/bin/sh
set -eu
case "$1" in
  --version) printf 'codex-cli 0.162.1\n';;
  login)
    test "$CODEX_HOME" = "$HOME/state/qo/codex"
    test -d "$CODEX_HOME"
    test -z "${QO_TEST_PRIVATE+x}"
    test "$BROWSER" = "browser-fixture"
    read -r line
    echo "stdout $line"
    echo "stderr $line" >&2
    exit 42;;
  *) exit 99;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
    let mut child = isolated(root.path(), env!("CARGO_BIN_EXE_qo"))
        .args(["login", "codex"])
        .env("PATH", root.path())
        .env("BROWSER", "browser-fixture")
        .env("QO_TEST_PRIVATE", "parent-only")
        .env("CODEX_HOME", root.path().join("daily"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"hello\n").unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(42));
    assert_eq!(out.stdout, b"stdout hello\n");
    assert_eq!(out.stderr, b"stderr hello\n");
    assert!(!root.path().join("daily").exists());
}
