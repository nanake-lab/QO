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
fn restart_recreates_only_the_current_default_path() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let settings = Settings {
        workspaces_root: Some(root.join("custom")),
        ..Settings::default()
    };
    let (started, launches) = mpsc::channel();
    let start = |settings: &Settings| {
        test_service(
            root,
            settings,
            Some(Box::new(Factory(started.clone(), mpsc::channel().0))),
        )
        .unwrap()
    };
    let service = start(&settings);
    let default_task = service
        .call(UI, Method::TaskCreate, task(json!({})))
        .unwrap();
    let default_path = root
        .join("custom")
        .join(default_task["taskId"].as_str().unwrap());
    assert!(default_path.is_dir());

    let mut same = task(json!({}));
    // The temp directory may use an 8.3 alias on Windows. This case declares the exact default spelling.
    let same_path = service
        .workspaces
        .root
        .join(same["taskId"].as_str().unwrap());
    fs::create_dir(&same_path).unwrap();
    same["cwd"] = json!(same_path);
    service.call(UI, Method::TaskCreate, same.clone()).unwrap();
    let other_path = root.join("declared");
    fs::create_dir(&other_path).unwrap();
    let other = service
        .call(UI, Method::TaskCreate, task(json!({"cwd":other_path})))
        .unwrap();
    drop(service);
    for path in [&default_path, &same_path, &other_path] {
        fs::remove_dir(path).unwrap();
    }

    let service = start(&settings);
    let failed = open(&service, &other);
    assert_eq!(failed["state"], "failed");
    assert!(
        failed["error"]
            .as_str()
            .unwrap()
            .contains("cwd does not exist")
    );
    assert!(!other_path.exists());
    assert!(launches.try_recv().is_err());
    for (task, path) in [(&default_task, &default_path), (&same, &same_path)] {
        let session = open(&service, task);
        assert_eq!(
            session["state"], "idle",
            "session error: {}",
            session["error"]
        );
        assert!(path.is_dir());
        launches.try_recv().unwrap();
    }
    drop(service);

    fs::remove_dir(&default_path).unwrap();
    let service = start(&Settings::default());
    let failed = open(&service, &default_task);
    assert_eq!(failed["state"], "failed");
    assert!(
        failed["error"]
            .as_str()
            .unwrap()
            .contains("cwd does not exist")
    );
    assert!(!default_path.exists());
    assert!(launches.try_recv().is_err());
    // Existing directories at the old root remain usable.
    let session = open(&service, &same);
    assert_eq!(
        session["state"], "idle",
        "session error: {}",
        session["error"]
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
