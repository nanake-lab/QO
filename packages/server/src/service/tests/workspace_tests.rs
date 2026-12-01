use super::*;
use std::{fs, path::Path};

const UI: Peer = Peer {
    id: 1,
    role: Role::Browser,
};

fn task(params: Value) -> Value {
    let mut request = json!({"taskId":Uuid::new_v4().to_string(), "name":"workspace"});
    request
        .as_object_mut()
        .unwrap()
        .extend(params.as_object().unwrap().clone());
    request
}

fn reject(service: &ServiceBackend, params: Value, reason: ErrorReason, detail: &str) {
    let before = service.call(UI, Method::StateGet, json!({})).unwrap();
    let error = service
        .call(UI, Method::TaskCreate, task(params))
        .unwrap_err()
        .wire();
    assert_eq!(error["data"]["reason"], json!(reason));
    let message = error["message"].as_str().unwrap();
    assert!(message.contains(detail), "{message}");
    if reason == ErrorReason::Conflict {
        assert_eq!(
            message,
            "cwd overlaps another open task's working directory"
        );
    }
    assert_eq!(
        service.call(UI, Method::StateGet, json!({})).unwrap(),
        before
    );
}

fn open(service: &ServiceBackend, task: &Value) -> Value {
    service
        .call(
            UI,
            Method::SessionOpen,
            json!({"taskId":task["taskId"],"sessionId":Uuid::new_v4().to_string()}),
        )
        .unwrap()
}

#[test]
fn invalid_paths_leave_no_task_owner_receipt_or_event() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let service = test_service(root, &Settings::default(), None).unwrap();
    let parent = root.join("project");
    let child = parent.join("child");
    fs::create_dir_all(&child).unwrap();
    let file = root.join("file");
    fs::write(&file, "").unwrap();
    let managed = root.join("workspaces");
    let invalid = ErrorReason::InvalidParams;
    for (params, detail) in [
        (
            json!({"cwd":"relative","forbiddenRoots":[parent, root.join("missing")]}),
            "forbiddenRoot",
        ),
        (json!({"forbiddenRoots":["relative"]}), "forbiddenRoot"),
        (json!({"cwd":"relative"}), "absolute"),
        (json!({"cwd":root.join("missing")}), "resolve"),
        (json!({"cwd":file}), "not a directory"),
        (
            json!({"cwd":child,"forbiddenRoots":[parent]}),
            "forbiddenRoot",
        ),
        (
            json!({"cwd":parent,"forbiddenRoots":[parent]}),
            "forbiddenRoot",
        ),
        (
            json!({"cwd":parent,"forbiddenRoots":[child]}),
            "forbiddenRoot",
        ),
        (json!({"forbiddenRoots":[managed]}), "forbiddenRoot"),
    ] {
        reject(&service, params, invalid, detail);
    }
    for name in ["state", "config", "run"] {
        let private = root.join(name);
        let nested = private.join("nested");
        fs::create_dir(&nested).unwrap();
        for path in [private, nested] {
            reject(&service, json!({"cwd":path}), invalid, "private");
        }
    }
    assert_eq!(fs::read_dir(managed).unwrap().count(), 0);
    service
        .store
        .read(|db| {
            let count: i64 = db.db.query_row(
                "SELECT (SELECT count(*) FROM owners) + (SELECT count(*) FROM receipts)",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(count, 0);
            Ok(())
        })
        .unwrap();
}

#[test]
fn only_open_tasks_reserve_equal_ancestor_and_descendant_paths() {
    let dir = tempfile::tempdir().unwrap();
    let service = test_service(dir.path(), &Settings::default(), None).unwrap();
    let parent = dir.path().join("project");
    let occupied = parent.join("private-task-name");
    let nested = occupied.join("nested");
    let sibling = occupied.with_file_name("private-task-name-suffix");
    fs::create_dir_all(&nested).unwrap();
    fs::create_dir(&sibling).unwrap();
    let first = service
        .call(UI, Method::TaskCreate, task(json!({"cwd":occupied})))
        .unwrap();
    for path in [&parent, &occupied, &nested] {
        reject(
            &service,
            json!({"cwd":path}),
            ErrorReason::Conflict,
            "another open task",
        );
    }
    service
        .call(UI, Method::TaskCreate, task(json!({"cwd":sibling})))
        .unwrap();
    service
        .call(UI, Method::TaskClose, json!({"taskId":first["taskId"]}))
        .unwrap();
    service
        .call(UI, Method::TaskCreate, task(json!({"cwd":occupied})))
        .unwrap();
}

#[cfg(windows)]
#[test]
fn windows_verbatim_inputs_are_published_as_ordinary_paths_and_reserve_all_casings() {
    let dir = tempfile::tempdir().unwrap();
    let service = test_service(dir.path(), &Settings::default(), None).unwrap();
    let work = dir.path().join("MixedCase");
    let forbidden = dir.path().join("Excluded");
    fs::create_dir(&work).unwrap();
    fs::create_dir(&forbidden).unwrap();
    let result = service
        .call(
            UI,
            Method::TaskCreate,
            task(json!({
                "cwd":fs::canonicalize(&work).unwrap(),
                "forbiddenRoots":[fs::canonicalize(&forbidden).unwrap()]
            })),
        )
        .unwrap();
    for (published, expected) in [
        (&result["cwd"], &work),
        (&result["forbiddenRoots"][0], &forbidden),
    ] {
        let path = published.as_str().unwrap();
        assert!(!path.starts_with(r"\\?\"));
        assert_eq!(
            fs::canonicalize(path).unwrap(),
            fs::canonicalize(expected).unwrap()
        );
    }
    reject(
        &service,
        json!({"cwd":dir.path().join("mixedcase")}),
        ErrorReason::Conflict,
        "another open task",
    );
}

#[test]
fn restart_recreates_only_managed_directories_even_if_the_setting_changes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let settings = Settings {
        workspaces_root: Some(root.join("custom")),
        ..Settings::default()
    };
    let service = test_service(root, &settings, None).unwrap();
    let managed = service
        .call(UI, Method::TaskCreate, task(json!({})))
        .unwrap();
    let managed_path = root
        .join("custom")
        .join(managed["taskId"].as_str().unwrap());
    assert!(managed_path.is_dir());
    assert_eq!(
        fs::canonicalize(&managed_path).unwrap(),
        fs::canonicalize(managed["cwd"].as_str().unwrap()).unwrap()
    );
    let mut declared = task(json!({}));
    let declared_path = root
        .join("custom")
        .join(declared["taskId"].as_str().unwrap());
    fs::create_dir(&declared_path).unwrap();
    declared["cwd"] = json!(declared_path);
    service
        .call(UI, Method::TaskCreate, declared.clone())
        .unwrap();
    drop(service);
    fs::remove_dir(&managed_path).unwrap();
    fs::remove_dir(&declared_path).unwrap();
    let (started, launches) = mpsc::channel();
    let service = test_service(
        root,
        &Settings::default(),
        Some(Box::new(Factory(started, mpsc::channel().0))),
    )
    .unwrap();
    let failed = open(&service, &declared);
    assert_eq!(failed["state"], "failed");
    assert!(failed["error"].as_str().unwrap().contains("cwd"));
    assert!(!declared_path.exists());
    assert!(launches.try_recv().is_err());
    assert_eq!(open(&service, &managed)["state"], "idle");
    assert!(managed_path.is_dir());
    assert!(launches.try_recv().is_ok());
}

#[test]
fn v2_upgrade_distinguishes_declared_and_default_cwds_with_identical_layout() {
    use sha2::Digest as _;
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    fs::create_dir(&state).unwrap();
    let db = rusqlite::Connection::open(state.join("qo.sqlite3")).unwrap();
    db.execute_batch(include_str!("../../storage/v1.sql"))
        .unwrap();
    db.execute_batch(include_str!("../../storage/v2.sql"))
        .unwrap();
    let old_root = dir.path().join("old-workspaces");
    let key = "ac".repeat(32);
    let mut tasks = Vec::new();
    for (managed, external) in [(true, false), (false, false), (true, true), (false, true)] {
        let mut args = task(json!({"group":"legacy"}));
        let id = args["taskId"].as_str().unwrap().to_owned();
        let cwd = old_root.join(&id);
        if !managed {
            args["cwd"] = json!(cwd);
        }
        if external {
            args["ownerKey"] = json!(key);
            args["forbiddenRoots"] = json!([]);
        }
        let body = json!({"taskId":id,"group":"legacy","name":"workspace","cwd":cwd,"forbiddenRoots":[],
            "createdBy":if external {"external"} else {"ui"},"state":"open","createdAt":now()});
        let key_hash = external.then(|| sha2::Sha256::digest(&key).to_vec());
        db.execute("INSERT INTO tasks(body) VALUES (?)", [&body])
            .unwrap();
        db.execute(
            "INSERT INTO owners(task,key_hash,creation_hash) VALUES (?,?,?)",
            rusqlite::params![id, key_hash, hash(&args)],
        )
        .unwrap();
        tasks.push((id, cwd, managed, external));
    }
    drop(db);
    let (started, _launches) = mpsc::channel();
    let service = test_service(
        dir.path(),
        &Settings::default(),
        Some(Box::new(Factory(started, mpsc::channel().0))),
    )
    .unwrap();
    for (id, cwd, managed, external) in tasks {
        let peer = if external {
            Peer {
                id: 2,
                role: Role::External,
            }
        } else {
            UI
        };
        if external {
            service
                .call(
                    peer,
                    Method::TaskAttach,
                    json!({"taskId":id, "ownerKey":key}),
                )
                .unwrap();
        }
        let session = service
            .call(
                peer,
                Method::SessionOpen,
                json!({"taskId":id,"sessionId":Uuid::new_v4().to_string()}),
            )
            .unwrap();
        assert_eq!(session["state"], if managed { "idle" } else { "failed" });
        assert_eq!(cwd.is_dir(), managed);
    }
}

#[test]
fn an_exact_create_retry_recovers_a_legacy_directory_with_a_redacted_task_name() {
    let dir = tempfile::tempdir().unwrap();
    let (started, _launches) = mpsc::channel();
    let service = test_service(
        dir.path(),
        &Settings::default(),
        Some(Box::new(Factory(started, mpsc::channel().0))),
    )
    .unwrap();
    service.remember_secret("test-private-name");
    let args = task(json!({"name":"test-private-name"}));
    let created = service.call(UI, Method::TaskCreate, args.clone()).unwrap();
    assert_eq!(created["name"], "[redacted]");
    service
        .store
        .write(|db| {
            db.db.execute(
                "UPDATE owners SET managed_cwd=NULL WHERE task=?",
                [args["taskId"].as_str().unwrap()],
            )?;
            Ok(())
        })
        .unwrap();
    fs::remove_dir(created["cwd"].as_str().unwrap()).unwrap();
    let failed = open(&service, &created);
    assert_eq!(failed["state"], "failed");
    assert_eq!(service.call(UI, Method::TaskCreate, args).unwrap(), created);
    assert_eq!(open(&service, &created)["state"], "idle");
    let replay = json!({"taskId":created["taskId"],"sessionId":failed["sessionId"]});
    assert_eq!(
        service.call(UI, Method::SessionOpen, replay).unwrap(),
        failed
    );
}

#[cfg(unix)]
fn link(target: &Path, at: &Path) {
    std::os::unix::fs::symlink(target, at).unwrap();
}
#[cfg(windows)]
fn link(target: &Path, at: &Path) {
    let result = std::process::Command::new("cmd")
        .args(["/D", "/C", "mklink", "/J"])
        .arg(at)
        .arg(target)
        .output()
        .unwrap();
    assert!(result.status.success());
}

fn unlink(at: &Path) {
    #[cfg(windows)]
    fs::remove_dir(at).unwrap();
    #[cfg(unix)]
    fs::remove_file(at).unwrap();
}

#[test]
fn links_are_resolved_at_creation_and_again_before_the_factory() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (started, launches) = mpsc::channel();
    let service = test_service(
        root,
        &Settings::default(),
        Some(Box::new(Factory(started, mpsc::channel().0))),
    )
    .unwrap();
    let work = root.join("work");
    let forbidden = root.join("forbidden");
    let alias = root.join("alias");
    let boundary = root.join("boundary");
    fs::create_dir(&work).unwrap();
    fs::create_dir(&forbidden).unwrap();
    link(&forbidden, &alias);
    link(&forbidden, &boundary);
    let params = json!({"cwd":alias, "forbiddenRoots":[boundary]});
    reject(
        &service,
        params.clone(),
        ErrorReason::InvalidParams,
        "forbiddenRoot",
    );
    unlink(&alias);
    link(&work, &alias);
    let created = service.call(UI, Method::TaskCreate, task(params)).unwrap();
    unlink(&boundary);
    for next in [None, Some(&work)] {
        if let Some(path) = next {
            link(path, &boundary);
        }
        let failed = open(&service, &created);
        assert_eq!(failed["state"], "failed");
        assert!(failed["error"].as_str().unwrap().contains("forbiddenRoot"));
    }
    unlink(&boundary);
    link(&forbidden, &boundary);
    let other = root.join("other");
    fs::create_dir(&other).unwrap();
    service
        .call(UI, Method::TaskCreate, task(json!({"cwd":other})))
        .unwrap();
    for (target, detail) in [
        (&forbidden, "forbiddenRoot"),
        (&root.join("state"), "private"),
        (&other, "another open task"),
    ] {
        unlink(&alias);
        link(target, &alias);
        let failed = open(&service, &created);
        assert_eq!(failed["state"], "failed");
        assert!(failed["error"].as_str().unwrap().contains(detail));
    }
    assert!(launches.try_recv().is_err());
    unlink(&alias);
    link(&work, &alias);
    let idle = open(&service, &created);
    assert_eq!(idle["state"], "idle");
    assert!(launches.try_recv().is_ok());
    unlink(&alias);
    link(&other, &alias);
    reject(
        &service,
        json!({"cwd":work}),
        ErrorReason::Conflict,
        "another open task",
    );
    service
        .call(
            UI,
            Method::SessionFinish,
            json!({"taskId":created["taskId"],"sessionId":idle["sessionId"]}),
        )
        .unwrap();
    service
        .call(UI, Method::TaskCreate, task(json!({"cwd":work})))
        .unwrap();
}
