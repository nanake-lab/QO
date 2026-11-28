use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;
use toml_edit::{DocumentMut, Item, Table, value};
use uuid::Uuid;

const BASE: &str = "qo-read";

pub(crate) struct Policy {
    pub name: String,
    roots: BTreeSet<String>,
}

fn directory(path: &Path) -> io::Result<String> {
    if !path.is_absolute() {
        return Err(io::Error::other(
            "a protected directory must have an absolute path",
        ));
    }
    let real = fs::canonicalize(path)
        .map_err(|_| io::Error::other("cannot resolve a protected directory"))?;
    if !real.is_dir() {
        return Err(io::Error::other("protected path is not a directory"));
    }
    let text = real
        .to_str()
        .ok_or_else(|| io::Error::other("protected directory path must be UTF-8"))?;
    #[cfg(windows)]
    let normal = if let Some(share) = text.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{share}")
    } else {
        text.strip_prefix(r"\\?\").unwrap_or(text).to_owned()
    };
    #[cfg(not(windows))]
    let normal = text.to_owned();
    // The fixed CLI interprets glob metacharacters in filesystem permission keys.
    if normal.contains(['*', '?', '[', ']']) {
        return Err(io::Error::other(
            "protected directory cannot be represented as a literal permission path",
        ));
    }
    Ok(normal)
}

fn child_table<'a>(parent: &'a mut Table, key: &str) -> io::Result<&'a mut Table> {
    let item = parent
        .entry(key)
        .or_insert_with(|| Item::Table(Table::new()));
    if item.is_inline_table() {
        *item = Item::Table(
            std::mem::take(item)
                .into_table()
                .map_err(|_| io::Error::other("invalid inline table in QO config.toml"))?,
        );
    }
    item.as_table_mut()
        .ok_or_else(|| io::Error::other("invalid permissions configuration in QO CODEX_HOME"))
}

// Only shared private paths belong on disk. Each process gets its own immutable task policy.
pub(crate) fn configure_home(home: &Path, private: &[PathBuf; 3]) -> io::Result<BTreeSet<String>> {
    let roots = private
        .iter()
        .map(PathBuf::as_path)
        .chain([home])
        .map(directory)
        .collect::<io::Result<BTreeSet<_>>>()?;
    let file = home.join("config.toml");
    let previous = match fs::read_to_string(&file) {
        Ok(s) => s,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };
    let mut doc = previous
        .parse::<DocumentMut>()
        .map_err(|_| io::Error::other("invalid config.toml in QO CODEX_HOME"))?;
    if doc.contains_key("sandbox_mode") || doc.contains_key("sandbox_workspace_write") {
        return Err(io::Error::other(
            "legacy sandbox settings conflict with the QO permission profile in config.toml",
        ));
    }
    doc["default_permissions"] = value(BASE);
    let mut paths = Table::new();
    for path in &roots {
        paths.insert(path, value("deny"));
    }
    let mut base = Table::new();
    base.insert("extends", value(":read-only"));
    base.insert("filesystem", Item::Table(paths));
    child_table(doc.as_table_mut(), "permissions")?.insert(BASE, Item::Table(base));
    child_table(doc.as_table_mut(), "windows")?.insert("sandbox", value("unelevated"));
    #[cfg(windows)]
    child_table(doc.as_table_mut(), "features")?.insert("prefer_mxc", value(false));
    let next = doc.to_string();
    if previous != next {
        let mut tmp = NamedTempFile::new_in(home)?;
        tmp.write_all(next.as_bytes())?;
        tmp.as_file().sync_all()?;
        tmp.persist(file)?;
    }
    Ok(roots)
}

impl Policy {
    pub fn new(mut roots: BTreeSet<String>, forbidden: &[String]) -> io::Result<Self> {
        for path in forbidden {
            if path.contains("[redacted]") {
                return Err(io::Error::other("cannot bind a redacted forbidden root"));
            }
            roots.insert(directory(Path::new(path))?);
        }
        Ok(Self {
            name: format!("qo-{}", Uuid::new_v4().simple()),
            roots,
        })
    }
    fn filesystem(&self) -> serde_json::Map<String, Value> {
        self.roots
            .iter()
            .map(|s| (s.clone(), json!("deny")))
            .collect()
    }
    pub fn args(&self) -> Vec<String> {
        let entries = self
            .roots
            .iter()
            .map(|s| format!("{}=\"deny\"", json!(s)))
            .collect::<Vec<_>>()
            .join(",");
        let mut args = vec![
            "app-server".into(),
            "-c".into(),
            format!("default_permissions=\"{}\"", self.name),
            "-c".into(),
            format!(
                "permissions.{}={{extends=\":read-only\",filesystem={{{entries}}}}}",
                self.name
            ),
        ];
        if cfg!(windows) {
            args.extend(
                [
                    "-c",
                    "windows.sandbox=\"unelevated\"",
                    "-c",
                    "features.prefer_mxc=false",
                ]
                .map(String::from),
            );
        }
        args
    }
    pub fn check_config(&self, config: &Value) -> io::Result<()> {
        let mut filesystem = self.filesystem();
        // config/read serializes the unset traversal limit in 0.162.1.
        filesystem.insert("glob_scan_max_depth".into(), Value::Null);
        let profile = &config["permissions"][&self.name];
        if config["default_permissions"] != self.name
            || profile["extends"] != ":read-only"
            || profile["filesystem"] != Value::Object(filesystem)
            || !profile["network"].is_null()
            || !profile["workspace_roots"].is_null()
            || !config["sandbox_mode"].is_null()
            || !config["sandbox_workspace_write"].is_null()
            || (cfg!(windows)
                && (config["windows"]["sandbox"] != "unelevated"
                    || config["features"]["prefer_mxc"] != false))
        {
            return Err(io::Error::other(
                "Codex did not load the requested QO directory permissions",
            ));
        }
        Ok(())
    }
    pub fn probe(
        &self,
        cwd: &str,
        mut exec: impl FnMut(Value) -> io::Result<Value>,
    ) -> io::Result<()> {
        let command = probe_command()?;
        for (path, denied) in
            std::iter::once((cwd, false)).chain(self.roots.iter().map(|s| (s.as_str(), true)))
        {
            // Ten seconds bounds local startup. The 128-byte output cap fits either marker.
            let r = exec(
                json!({"command":command,"cwd":cwd,"permissionProfile":self.name,
                "env":{"QO_PROBE_DIR":path,"LC_ALL":"C"},"outputBytesCap":128,"timeoutMs":10000}),
            )?;
            let (code, marker) = if denied {
                (77, "denied")
            } else {
                (0, "listed")
            };
            if r["exitCode"] != code || r["stdout"] != marker || r["stderr"] != "" {
                let reason = if denied {
                    "Codex did not demonstrate access denied to a protected directory"
                } else {
                    "Codex could not list the ordinary working directory during the permission check"
                };
                return Err(io::Error::other(reason));
            }
        }
        Ok(())
    }
}

#[cfg(unix)]
fn probe_command() -> io::Result<Vec<String>> {
    let script = r#"msg=$(/bin/ls -A -- "$QO_PROBE_DIR" 2>&1 >/dev/null)
if [ "$?" = 0 ]; then printf listed; exit 0; fi
case "$msg" in *': Permission denied') printf denied; exit 77;; *) exit 1;; esac"#;
    Ok(vec!["/bin/sh".into(), "-c".into(), script.into()])
}

#[cfg(windows)]
fn probe_command() -> io::Result<Vec<String>> {
    let system =
        std::env::var_os("SystemRoot").ok_or_else(|| io::Error::other("SystemRoot missing"))?;
    let powershell = PathBuf::from(system).join("System32/WindowsPowerShell/v1.0/powershell.exe");
    let script = r#"$ErrorActionPreference='Stop'
try {
  $it=[IO.Directory]::EnumerateFileSystemEntries($env:QO_PROBE_DIR).GetEnumerator()
  try { $null=$it.MoveNext() } finally { $it.Dispose() }
  [Console]::Write('listed')
} catch {
  if ($_.Exception.GetBaseException() -is [UnauthorizedAccessException]) { [Console]::Write('denied'); exit 77 }
  exit 1
}"#;
    Ok(vec![
        powershell.to_string_lossy().into_owned(),
        "-NoLogo".into(),
        "-NoProfile".into(),
        "-NonInteractive".into(),
        "-Command".into(),
        script.into(),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn shared_config_preserves_login_settings_and_task_denials_are_process_local() {
        let root = tempdir().unwrap();
        let dirs = ["run", "config", "state"].map(|s| root.path().join(s));
        let home = dirs[2].join("codex");
        for dir in [&dirs[0], &dirs[1], &home] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(home.join("config.toml"),"# retained login settings\ncli_auth_credentials_store = 'file'\nwindows = { sandbox = 'unelevated' }\n").unwrap();
        let roots = configure_home(&home, &dirs).unwrap();
        let config = fs::read_to_string(home.join("config.toml")).unwrap();
        assert!(config.contains("# retained login settings"));
        let doc = config.parse::<DocumentMut>().unwrap();
        assert_eq!(doc["cli_auth_credentials_store"].as_str(), Some("file"));
        assert_eq!(doc["default_permissions"].as_str(), Some(BASE));
        assert_eq!(doc["windows"]["sandbox"].as_str(), Some("unelevated"));
        for path in &roots {
            assert_eq!(
                doc["permissions"][BASE]["filesystem"][path].as_str(),
                Some("deny")
            );
        }
        assert_eq!(roots.len(), 4);
        let mut sessions = vec![];
        for dir in ["one.with dots", "two folders"] {
            let extra = root.path().join(dir);
            fs::create_dir(&extra).unwrap();
            let path = directory(&extra).unwrap();
            let policy = Policy::new(roots.clone(), std::slice::from_ref(&path)).unwrap();
            let args = policy.args();
            let mut fs = policy.filesystem();
            fs.insert("glob_scan_max_depth".into(), Value::Null);
            let mut loaded = json!({"default_permissions":policy.name,"permissions":{&policy.name:{"extends":":read-only","filesystem":fs}},"windows":{"sandbox":"unelevated"},"features":{"prefer_mxc":false}});
            policy.check_config(&loaded).unwrap();
            loaded["permissions"][&policy.name]["filesystem"][&path] = json!("read");
            assert!(policy.check_config(&loaded).is_err());
            assert!(args.iter().any(|a| a.contains(dir)));
            sessions.push((policy, path));
        }
        assert_ne!(sessions[0].0.name, sessions[1].0.name);
        assert!(!sessions[0].0.roots.contains(&sessions[1].1));
        assert!(!sessions[1].0.roots.contains(&sessions[0].1));
        configure_home(&home, &dirs).unwrap();
        assert_eq!(
            fs::read_to_string(home.join("config.toml")).unwrap(),
            config
        );
    }

    #[test]
    fn probe_requires_a_readable_control_and_an_observed_denial_for_each_root() {
        let policy = Policy {
            name: "one".into(),
            roots: ["a", "b", "c"].map(String::from).into(),
        };
        let listed = json!({"exitCode":0,"stdout":"listed","stderr":""});
        let denied = json!({"exitCode":77,"stdout":"denied","stderr":""});
        let mut seen = Vec::new();
        policy
            .probe("cwd", |query| {
                assert_eq!(query["permissionProfile"], "one");
                let path = query["env"]["QO_PROBE_DIR"].as_str().unwrap().to_string();
                seen.push(path.clone());
                Ok(if path == "cwd" {
                    listed.clone()
                } else {
                    denied.clone()
                })
            })
            .unwrap();
        assert_eq!(seen, ["cwd", "a", "b", "c"]);
        for inconclusive in [
            listed.clone(),
            json!({"exitCode":1,"stdout":"","stderr":"sandbox setup failed"}),
            json!({"exitCode":77,"stdout":"","stderr":"missing"}),
        ] {
            assert!(
                policy
                    .probe("cwd", |q| Ok(match q["env"]["QO_PROBE_DIR"].as_str() {
                        Some("cwd") => listed.clone(),
                        Some("b") => inconclusive.clone(),
                        _ => denied.clone(),
                    }))
                    .is_err()
            );
        }
        assert!(policy.probe("cwd", |_| Ok(denied.clone())).is_err());
    }
}
