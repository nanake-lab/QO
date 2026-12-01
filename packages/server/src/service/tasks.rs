use super::*;
use sha2::{Digest as _, Sha256};
use std::path::Path;
use subtle::ConstantTimeEq;

// V2 preserved the request hash but not the cwd origin. An explicit cwd can have exactly
// the default spelling. Only recreate a directory when the original request proves it.
fn legacy_default(task: &Task, fingerprint: &[u8; 32], owner_key: Option<&str>) -> bool {
    let mut request = json!({"taskId":task.task_id,"name":task.name});
    if let Some(group) = &task.group {
        request["group"] = json!(group);
    }
    if let Some(key) = owner_key {
        request["ownerKey"] = json!(key);
    }
    if task.forbidden_roots.is_empty() && hash(&request) == *fingerprint {
        return true;
    }
    request["forbiddenRoots"] = json!(task.forbidden_roots);
    hash(&request) == *fingerprint
}

impl ServiceBackend {
    pub(super) fn write_once(
        &self,
        mut l: MutexGuard<'_, Live>,
        peer: Peer,
        m: Method,
        p: Value,
    ) -> Result<Value> {
        let params_hash = hash(&p);
        let (reply, fresh) = self.commit(&l, |c| {
            let (task, id) = match m {
                Method::TaskCreate => {
                    let task = p["taskId"].as_str().unwrap();
                    if (peer.role == Role::External) != p.get("ownerKey").is_some() {
                        return Err(ErrorReason::Forbidden.into());
                    }
                    if c.tx.owner(task)?.is_some() {
                        l.owns(c.tx, peer, task)?;
                    }
                    (task.to_owned(), task)
                }
                Method::TurnStart | Method::TurnAppend => {
                    let s: Session =
                        object(c.tx, Projection::Session, p["sessionId"].as_str().unwrap())?;
                    l.owns(c.tx, peer, &s.task_id)?;
                    (
                        s.task_id,
                        p[if m == Method::TurnStart {
                            "turnId"
                        } else {
                            "appendId"
                        }]
                        .as_str()
                        .unwrap(),
                    )
                }
                _ => unreachable!(),
            };
            let key = storage::RequestKey {
                id,
                method: m.name(),
                task: &task,
                approval: None,
                params_hash: &params_hash,
            };
            if let Some(first) = c.tx.first_reply(&key)? {
                if m == Method::TaskCreate {
                    c.tx.db.execute(
                        "UPDATE owners SET managed_cwd=?2 WHERE task=?1 AND managed_cwd IS NULL",
                        rusqlite::params![task, p.get("cwd").is_none()],
                    )?;
                }
                return Ok((first, false));
            }
            if issued(c.tx, id)? {
                return Err(ErrorReason::Conflict.into());
            }
            let value = match m {
                Method::TaskCreate => {
                    self.create_task(c, &l, peer, decode(p.clone())?, params_hash)?
                }
                Method::TurnStart => self.start_turn(c, decode(p.clone())?)?,
                Method::TurnAppend => {
                    let args: TurnAppendParams = decode(p.clone())?;
                    let s: Session = object(c.tx, Projection::Session, &args.session_id)?;
                    let mut t = active_turn(c.tx, &s.session_id, &args.turn_id)?;
                    t.input.push('\n');
                    t.input.push_str(&self.secrets.text(&args.input));
                    c.turn(&s, &t)?
                }
                _ => unreachable!(),
            };
            c.tx.record_reply(&key, &value)?;
            Ok((value, true))
        })?;
        if fresh {
            match m {
                Method::TaskCreate if peer.role == Role::External => {
                    l.holders
                        .insert(p["taskId"].as_str().unwrap().into(), peer.id);
                }
                Method::TurnStart | Method::TurnAppend => {
                    let sid = p["sessionId"].as_str().unwrap();
                    let turn = p["turnId"].as_str().unwrap();
                    let input = p["input"].as_str().unwrap();
                    return self.call_process(
                        l,
                        sid,
                        |h| {
                            if m == Method::TurnStart {
                                h.start_turn(turn, input)
                            } else {
                                h.append(turn, input)
                            }
                        },
                        |live, delivered| {
                            if delivered.is_err() {
                                self.fail(live, sid, "harness_lost")?;
                            }
                            Ok(reply.clone())
                        },
                        || Ok(reply.clone()),
                    );
                }
                _ => {}
            }
        }
        Ok(reply)
    }
    fn create_task(
        &self,
        c: &mut Change<'_, '_>,
        live: &Live,
        peer: Peer,
        args: TaskCreateParams,
        params_hash: [u8; 32],
    ) -> Result<Value> {
        let id = &args.task_id;
        let managed = args.cwd.is_none();
        let mut forbidden_roots = args.forbidden_roots.unwrap_or_default();
        let cwd = match args.cwd {
            Some(path) => path,
            None => workspace::ordinary(&self.workspaces.root.join(id))?,
        };
        self.checked_paths(c.tx, live, id, &cwd, managed, &forbidden_roots)?;
        let cwd = workspace::ordinary(Path::new(&cwd))?;
        for root in &mut forbidden_roots {
            *root = workspace::ordinary(Path::new(root))?;
        }
        c.tx.insert_owner(
            id,
            &storage::Owner {
                managed_cwd: Some(managed),
                key_hash: args.owner_key.map(|k| Sha256::digest(k).into()),
                creation_hash: params_hash,
            },
        )?;
        c.task(&Task {
            task_id: id.clone(),
            name: self.secrets.text(&args.name),
            group: args.group.as_deref().map(|s| self.secrets.text(s)),
            cwd,
            forbidden_roots,
            created_by: if peer.role == Role::Browser {
                Creator::Ui
            } else {
                Creator::External
            },
            state: TaskState::Open,
            created_at: now(),
            closed_at: None,
        })
    }
    fn checked_paths(
        &self,
        db: &View<'_>,
        live: &Live,
        id: &str,
        cwd: &str,
        managed: bool,
        forbidden: &[String],
    ) -> Result<(String, Vec<String>)> {
        let other = db
            .db
            .prepare("SELECT body ->> '$.cwd' FROM tasks WHERE state='open' AND id<>?")?
            .query_map([id], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        let running = live
            .session_cwds
            .values()
            .filter(|(task, _)| task != id)
            .map(|(_, path)| path);
        self.workspaces.check(
            Path::new(cwd),
            managed,
            forbidden,
            &other,
            running,
            &self.secrets,
        )
    }
    pub(super) fn open_session(&self, peer: Peer, args: Value) -> Result<Value> {
        let fingerprint = hash(&args);
        let args: SessionOpenParams = decode(args)?;
        let key = storage::RequestKey {
            id: &args.session_id,
            method: "session.open",
            task: &args.task_id,
            approval: None,
            params_hash: &fingerprint,
        };
        let mut live = self.live.lock().unwrap();
        let task = self.commit(&live, |c| {
            live.owns(c.tx, peer, &args.task_id)?;
            if c.tx.first_reply(&key)?.is_some() {
                return Ok(None);
            }
            if issued(c.tx, &args.session_id)? {
                return Err(ErrorReason::Conflict.into());
            }
            let mut task: Task = object(c.tx, Projection::Task, &args.task_id)?;
            if task.state != TaskState::Open {
                return Err(ErrorReason::Conflict.into());
            }
            let s = Session {
                session_id: args.session_id.clone(),
                task_id: task.task_id.clone(),
                harness: self
                    .factory
                    .as_ref()
                    .map_or("unconfigured", |f| f.name())
                    .into(),
                harness_version: "unavailable".into(),
                model: None,
                reasoning_effort: None,
                service_tier: None,
                state: SessionState::Starting,
                created_at: now(),
                error: None,
                cancelled_by: None,
                ended_at: None,
            };
            let pending = c.session(&s)?;
            c.tx.record_reply(&key, &pending)?;
            let owner = c.tx.owner(&task.task_id)?.ok_or(ErrorReason::NotFound)?;
            let managed = owner.managed_cwd.unwrap_or_else(|| {
                owner.key_hash.is_none() && legacy_default(&task, &owner.creation_hash, None)
            });
            match self.checked_paths(
                c.tx,
                &live,
                &task.task_id,
                &task.cwd,
                managed,
                &task.forbidden_roots,
            ) {
                Ok((cwd, roots)) => {
                    task.cwd = cwd;
                    task.forbidden_roots = roots;
                }
                Err(storage::Error::Workspace { message, .. }) => {
                    c.end(s, SessionState::Failed, Some(message.into()), None)?;
                    return Ok(None);
                }
                Err(error) => return Err(error),
            }
            Ok(Some(task))
        })?;
        if let Some(task) = task {
            live.session_cwds.insert(
                args.session_id.clone(),
                (task.task_id.clone(), PathBuf::from(&task.cwd)),
            );
            let mut sink = EventSink::new(args.session_id.clone(), self.events.clone());
            sink.secrets = self.secrets.clone();
            live.starting
                .insert(args.session_id.clone(), (sink.clone(), Vec::new()));
            drop(live);
            let started = match &self.factory {
                Some(f) => f.start(&task, &args, sink.clone()),
                None => Err(io::Error::other("harness_unavailable")),
            };
            sink.send(HarnessEvent::Started(started))?;
            live = self.live.lock().unwrap();
        }
        while live.starting.contains_key(&args.session_id) {
            live = self.ready.wait(live).unwrap();
        }
        self.store
            .write(|db| db.first_reply(&key)?.ok_or(storage::Error::InvalidEvent))
    }
    fn start_turn(&self, c: &mut Change<'_, '_>, args: TurnStartParams) -> Result<Value> {
        let mut s: Session = object(c.tx, Projection::Session, &args.session_id)?;
        if s.state != SessionState::Idle {
            return Err(ErrorReason::Conflict.into());
        }
        s.state = SessionState::Running;
        c.session(&s)?;
        c.turn(
            &s,
            &Turn {
                turn_id: args.turn_id,
                session_id: args.session_id,
                input: self.secrets.text(&args.input),
                state: TurnState::Running,
                started_at: now(),
                ended_at: None,
            },
        )
    }
    pub(super) fn attach(&self, l: &mut Live, peer: Peer, p: TaskAttachParams) -> Result<Value> {
        if peer.role != Role::External {
            return Err(ErrorReason::Forbidden.into());
        }
        let t: Task = self.store.write(|db| {
            let owner = db.owner(&p.task_id)?.ok_or(ErrorReason::NotFound)?;
            let digest: [u8; 32] = Sha256::digest(&p.owner_key).into();
            if !owner.key_hash.is_some_and(|k| bool::from(k.ct_eq(&digest))) {
                return Err(ErrorReason::Forbidden.into());
            }
            let task = object(db, Projection::Task, &p.task_id)?;
            if owner.managed_cwd.is_none()
                && legacy_default(&task, &owner.creation_hash, Some(&p.owner_key))
            {
                db.db
                    .execute("UPDATE owners SET managed_cwd=1 WHERE task=?", [&p.task_id])?;
            }
            Ok(task)
        })?;
        l.holders.insert(p.task_id.clone(), peer.id);
        self.send_pending(l, peer, Some(&p.task_id))?;
        Ok(json!(t))
    }
    pub(super) fn close_task(&self, l: &Live, peer: Peer, p: &Value) -> Result<Value> {
        let id = p["taskId"].as_str().unwrap();
        self.commit(l, |c| {
            l.owns(c.tx, peer, id)?;
            let mut t: Task = object(c.tx, Projection::Task, id)?;
            if t.state == TaskState::Closed {
                return Ok(json!(t));
            }
            let active: bool = c.tx.db.query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions WHERE parent=?
                 AND state NOT IN ('completed','cancelled','failed'))",
                [id],
                |r| r.get(0),
            )?;
            if active {
                return Err(ErrorReason::Conflict.into());
            }
            t.state = TaskState::Closed;
            t.closed_at = Some(now());
            c.task(&t)
        })
    }
    pub(super) fn end_session(
        &self,
        mut l: MutexGuard<'_, Live>,
        peer: Peer,
        p: &Value,
        cancel: bool,
    ) -> Result<Value> {
        let task = p["taskId"].as_str().unwrap();
        let sid = p["sessionId"].as_str().unwrap();
        let s = self.store.read(|db| {
            if !(cancel && peer.role == Role::Browser) {
                l.owns(db, peer, task)?;
            }
            let s: Session = object(db, Projection::Session, sid)?;
            if s.task_id != task {
                return Err(ErrorReason::NotFound.into());
            }
            if terminal(s.state) || (!cancel && s.state != SessionState::Idle) {
                return Err(ErrorReason::Conflict.into());
            }
            Ok(s)
        })?;
        if cancel {
            if let Some((sink, _)) = l.starting.remove(sid) {
                sink.cancel_start();
            }
            if l.in_flight.contains_key(sid)
                && let Some(sink) = l.termination.get(sid)
            {
                sink.cancel_start();
            }
            if let Some(process) = l.processes.get_mut(sid) {
                process.terminate();
            }
            self.flush_streams(&mut l, &s, None, None)?;
            let by = if peer.role == Role::Browser {
                CancelledBy::Ui
            } else {
                CancelledBy::Owner
            };
            let value = self.commit(&l, |c| c.end(s, SessionState::Cancelled, None, Some(by)))?;
            l.forget_session(sid);
            self.ready.notify_all();
            return Ok(value);
        }
        self.call_process(
            l,
            sid,
            |h| h.finish(),
            |live, result| {
                let (state, error) = if result.is_ok() {
                    (SessionState::Completed, None)
                } else {
                    live.processes.get_mut(sid).unwrap().terminate();
                    (SessionState::Failed, Some("harness_lost".into()))
                };
                self.flush_streams(live, &s, None, None)?;
                let value = self.commit(live, |c| c.end(s, state, error, None))?;
                live.forget_session(sid);
                Ok(value)
            },
            || Err(ErrorReason::Conflict.into()),
        )
    }
    pub(super) fn interrupt(
        &self,
        l: MutexGuard<'_, Live>,
        peer: Peer,
        p: TurnInterruptParams,
    ) -> Result<Value> {
        let (s, t) = self.store.read(|db| {
            let s: Session = object(db, Projection::Session, &p.session_id)?;
            l.owns(db, peer, &s.task_id)?;
            let t = active_turn(db, &p.session_id, &p.turn_id)?;
            Ok((s, t))
        })?;
        self.call_process(
            l,
            &p.session_id,
            |h| h.interrupt(&p.turn_id),
            |l, result| {
                if result.is_err() {
                    self.fail(l, &p.session_id, "harness_lost")?;
                    return Err(ErrorReason::InternalError.into());
                }
                self.flush_streams(l, &s, Some(&p.turn_id), None)?;
                let result = self.commit(l, |c| {
                    let result = c.end_turn(&s, t, TurnState::Interrupted)?;
                    c.waiting_state(s)?;
                    Ok(result)
                })?;
                l.pending.retain(|_, pnd| pnd.session() != p.session_id);
                Ok(result)
            },
            || Err(ErrorReason::Conflict.into()),
        )
    }
}
