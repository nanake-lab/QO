use crate::{
    Method, generated as g,
    wire::{Wire, invalid},
};
use qo_harness::{EventSink, HarnessEvent, Material, Reply};
use qo_protocol::{ApprovalKind, Choice, InputQuestion, RawRequest};
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
};
use uuid::Uuid;

enum Response {
    Review {
        kind: ApprovalKind,
        legacy: bool,
        once: bool,
    },
    Permissions,
    Elicitation {
        schema: Option<jsonschema::Validator>,
        fields: BTreeSet<String>,
    },
    Input(Vec<InputQuestion>),
}

impl Response {
    fn kind(&self) -> Option<ApprovalKind> {
        match self {
            Self::Review { kind, .. } => Some(*kind),
            Self::Permissions => Some(ApprovalKind::Permissions),
            Self::Elicitation { .. } => Some(ApprovalKind::Elicitation),
            Self::Input(_) => None,
        }
    }
    fn decision(&self, choice: Choice, answer: Option<&Map<String, Value>>) -> Option<Value> {
        match self {
            Self::Review { legacy, once, .. } if answer.is_none() => {
                let decision = match (legacy, choice) {
                    (false, Choice::AllowOnce) if *once => json!("accept"),
                    (true, Choice::AllowOnce) if *once => json!("approved"),
                    (false, Choice::Deny) => json!("decline"),
                    (true, Choice::Deny) => json!({"denied":{"rejection":"Denied"}}),
                    _ => return None,
                };
                Some(json!({"decision":decision}))
            }
            Self::Permissions if choice == Choice::Deny && answer.is_none() => {
                Some(json!({"permissions":{},"scope":"turn"}))
            }
            Self::Elicitation { .. } if choice == Choice::Deny && answer.is_none() => {
                Some(json!({"action":"cancel","content":null}))
            }
            Self::Elicitation {
                schema: Some(schema),
                fields,
            } if choice == Choice::AllowOnce => {
                let answer = answer?;
                let content = Value::Object(answer.clone());
                (answer.keys().all(|k| fields.contains(k)) && schema.is_valid(&content))
                    .then(|| json!({"action":"accept","content":content}))
            }
            _ => None,
        }
    }
}

// The upstream ID is scoped to a process. A new owner token identifies each revision of its material.
struct Pending {
    token: String,
    id: Value,
    method: Method,
    name: String,
    params: Value,
    operation: Option<Value>,
    response: Response,
}
#[derive(Default)]
pub(crate) struct Callbacks {
    pending: BTreeMap<String, Pending>,
    resolving: BTreeMap<String, String>,
}
fn item_key(p: &Value) -> Option<&str> {
    p["itemId"].as_str().or_else(|| p["callId"].as_str())
}
fn review(kind: ApprovalKind, legacy: bool, once: bool) -> Response {
    Response::Review { kind, legacy, once }
}
fn legacy_changes(p: g::ApplyPatchApprovalParams) -> io::Result<Value> {
    let mut changes = Vec::new();
    for (path, c) in BTreeMap::from_iter(p.file_changes) {
        let (kind, diff) = match c.file_change_type {
            g::FileChangeType::Add => (json!({"type":"add"}), c.content),
            g::FileChangeType::Delete => (json!({"type":"delete"}), c.content),
            g::FileChangeType::Update => (
                json!({"type":"update","movePath":c.move_path}),
                c.unified_diff,
            ),
        };
        changes.push(json!({"path":path,"kind":kind,"diff":diff.ok_or_else(invalid)?}));
    }
    Ok(json!({"changes":changes}))
}
fn file_summary(op: &Value) -> Option<String> {
    let changes = op["changes"].as_array()?;
    if changes.is_empty() {
        return None;
    }
    changes
        .iter()
        .map(|c| {
            Some(format!(
                "{} {}\n{}",
                c["kind"],
                c["path"].as_str()?,
                c["diff"].as_str()?
            ))
        })
        .collect::<Option<Vec<_>>>()
        .map(|v| v.join("\n"))
}
fn form_schema(
    p: &g::McpServerElicitationRequestParams,
) -> (Option<jsonschema::Validator>, BTreeSet<String>) {
    let Some(schema) = p
        .requested_schema
        .as_ref()
        .filter(|s| s["type"] == "object")
    else {
        return Default::default();
    };
    let Some(props) = schema["properties"].as_object() else {
        return Default::default();
    };
    // A URL/trust flow needs a separate user interaction. Never interpret it as ordinary form consent.
    if !matches!(p.mode, g::Mode::Form)
        || p.meta.as_ref().is_some_and(|m| {
            m.as_object().is_none_or(|v| {
                v.keys().any(|k| {
                    k.starts_with("codex_")
                        || matches!(k.as_str(), "persist" | "approvals_reviewer")
                })
            })
        })
    {
        return Default::default();
    }
    // Both network and file reference resolvers are disabled in this dependency.
    (
        jsonschema::validator_for(schema).ok(),
        props.keys().cloned().collect(),
    )
}

impl Callbacks {
    pub fn resolved(&mut self, id: &Value, sink: &EventSink) -> io::Result<()> {
        let key = id.to_string();
        if let Some(p) = self.pending.remove(&key) {
            sink.send(HarnessEvent::Withdrawn { callback: p.token })?;
        }
        if let Some(approval) = self.resolving.remove(&key) {
            sink.send(HarnessEvent::DeliveryConfirmed { approval })?;
        }
        Ok(())
    }
    pub fn request(
        &mut self,
        wire: &mut Wire,
        sink: &EventSink,
        id: &Value,
        name: &str,
        p: &Value,
        updated: Option<&Value>,
    ) -> io::Result<Vec<Value>> {
        let method: Method = serde_json::from_value(json!(name))
            .map_err(|_| io::Error::other("unsupported Codex callback"))?;
        if method.route() == crate::Route::Unsupported {
            return Err(io::Error::other("unsupported Codex callback"));
        }
        if !(id.is_i64() || id.is_string())
            || wire.thread.is_empty()
            || p.get("threadId").or_else(|| p.get("conversationId")) != Some(&json!(wire.thread))
        {
            return Err(invalid());
        }
        let turn = match (&wire.turn, p["turnId"].as_str()) {
            (Some((local, remote)), Some(t)) if t == remote => Some(local.clone()),
            (_, Some(_)) => return Err(invalid()),
            (_, None) if method == Method::McpServerElicitationRequest => None,
            (Some((local, _)), None) => Some(local.clone()),
            _ => return Err(invalid()),
        };
        let key = id.to_string();
        if self.resolving.contains_key(&key) {
            return Err(invalid());
        }
        if let Some(old) = self.pending.remove(&key) {
            sink.send(HarnessEvent::Withdrawn {
                callback: old.token,
            })?
        }
        let mut replies = Vec::new();
        // A replacement ID can supersede the same operation. Named subcommand approvals
        // on a shared parent item are independent and retain their own response IDs.
        if matches!(
            method,
            Method::CommandExecutionRequestApproval
                | Method::ExecCommandApproval
                | Method::FileChangeRequestApproval
                | Method::ApplyPatchApproval
        ) {
            let superseded: Vec<_> = self
                .pending
                .iter()
                .filter(|(_, old)| {
                    old.method == method
                        && item_key(p).is_some()
                        && item_key(p) == item_key(&old.params)
                        && p["approvalId"] == old.params["approvalId"]
                })
                .map(|(key, _)| key.clone())
                .collect();
            for key in superseded {
                let old = self.pending.remove(&key).unwrap();
                sink.send(HarnessEvent::Withdrawn {
                    callback: old.token,
                })?;
                let deny = old
                    .response
                    .decision(Choice::Deny, None)
                    .ok_or_else(invalid)?;
                replies.push(json!({"id":old.id,"result":deny}));
            }
        }
        let cached = item_key(p).and_then(|k| wire.operations.get(k));
        let mut operation = None;
        let (response, mut summary) = match method {
            Method::CommandExecutionRequestApproval | Method::ExecCommandApproval => {
                let legacy = method == Method::ExecCommandApproval;
                let (cmd, cwd, once) = if legacy {
                    let v: g::ExecCommandApprovalParams = serde_json::from_value(p.clone())?;
                    (Some(json!(v.command).to_string()), Some(v.cwd), true)
                } else {
                    let v: g::CommandExecutionRequestApprovalParams =
                        serde_json::from_value(p.clone())?;
                    (
                        v.command,
                        v.cwd,
                        v.network_approval_context.is_none()
                            && !matches!(v.kind, Some(g::CommandExecutionApprovalKind::WriteStdin))
                            && p.get("availableDecisions").is_none_or(|a| {
                                a.is_null()
                                    || a.as_array().is_some_and(|v| v.contains(&json!("accept")))
                            }),
                    )
                };
                let command = cmd.as_deref().or_else(|| cached?["command"].as_str());
                let directory = cwd.as_deref().or_else(|| cached?["cwd"].as_str());
                let op = updated
                    .cloned()
                    .unwrap_or_else(|| json!({"command":command,"cwd":directory}));
                let response = review(
                    ApprovalKind::CommandExecution,
                    legacy,
                    once && updated.is_none_or(|v| {
                        cmd.as_ref().is_none_or(|c| v["command"] == c.as_str())
                            && cwd.as_ref().is_none_or(|c| v["cwd"] == c.as_str())
                    }),
                );
                let (Some(cmd), Some(cwd)) = (op["command"].as_str(), op["cwd"].as_str()) else {
                    replies.push(
                        json!({"id":id,"result":response.decision(Choice::Deny,None).unwrap()}),
                    );
                    return Ok(replies);
                };
                let summary = format!("{cmd}\ncwd: {cwd}");
                operation = Some(op);
                (response, summary)
            }
            Method::FileChangeRequestApproval | Method::ApplyPatchApproval => {
                let legacy = method == Method::ApplyPatchApproval;
                let op = if legacy {
                    let v = serde_json::from_value(p.clone())?;
                    Some(legacy_changes(v)?)
                } else {
                    let _: g::FileChangeRequestApprovalParams = serde_json::from_value(p.clone())?;
                    cached.cloned()
                };
                let response = review(
                    ApprovalKind::FileChange,
                    legacy,
                    p["grantRoot"].is_null()
                        && (!legacy || updated.is_none() || updated == op.as_ref()),
                );
                let op = updated.cloned().or(op);
                let Some(summary) = op.as_ref().and_then(file_summary) else {
                    replies.push(
                        json!({"id":id,"result":response.decision(Choice::Deny,None).unwrap()}),
                    );
                    return Ok(replies);
                };
                operation = op;
                (response, summary)
            }
            Method::PermissionsRequestApproval => {
                let v: g::PermissionsRequestApprovalParams = serde_json::from_value(p.clone())?;
                (
                    Response::Permissions,
                    format!(
                        "{} (cwd: {})\n该版本最短授权范围为整轮，只能拒绝。",
                        p["permissions"], v.cwd
                    ),
                )
            }
            Method::McpServerElicitationRequest => {
                let v: g::McpServerElicitationRequestParams = serde_json::from_value(p.clone())?;
                let (schema, fields) = form_schema(&v);
                let summary = format!(
                    "{}: {}\n{}",
                    v.server_name,
                    v.message,
                    v.url.unwrap_or_else(|| p["requestedSchema"].to_string())
                );
                (Response::Elicitation { schema, fields }, summary)
            }
            Method::ToolRequestUserInput => {
                let v: g::ToolRequestUserInputParams = serde_json::from_value(p.clone())?;
                let mut qs = Vec::new();
                for q in v.questions {
                    qs.push(InputQuestion {
                        id: q.id,
                        header: q.header,
                        question: q.question,
                        options: q.options.map(|opts| {
                            opts.into_iter()
                                .map(|o| qo_protocol::InputOption {
                                    label: o.label,
                                    description: o.description,
                                })
                                .collect()
                        }),
                        secret: q.is_secret.unwrap_or(false),
                        allow_other: q.is_other.unwrap_or(false),
                    });
                }
                (Response::Input(qs), String::new())
            }
            Method::DynamicToolCall
            | Method::ChatgptAuthTokensRefresh
            | Method::AttestationGenerate => {
                return Err(io::Error::other("unsupported Codex callback"));
            }
        };
        let token = Uuid::new_v4().to_string();
        let event = match &response {
            Response::Input(questions) => HarnessEvent::Input {
                callback: token.clone(),
                turn: turn.ok_or_else(invalid)?,
                questions: questions.clone(),
            },
            _ => {
                let reason = p["reason"].as_str().filter(|s| !s.is_empty());
                let kind = response.kind().unwrap();
                // Codex 0.162.1 can retry an approved command or patch outside the sandbox
                // without asking again, including when the first approval has no reason.
                let outside_sandbox = matches!(
                    kind,
                    ApprovalKind::CommandExecution | ApprovalKind::FileChange
                );
                if outside_sandbox {
                    summary.insert_str(0, "批准即允许在沙箱外执行\n");
                }
                if let Some(reason) = reason {
                    summary.push_str("\n原因：");
                    summary.push_str(reason);
                }
                let item = if let Some(op) = &operation {
                    let k = item_key(p).ok_or_else(invalid)?;
                    if wire.operations.get(k) == Some(op)
                        && let Some(id) = wire.operation_item(k, op)
                    {
                        Some(id)
                    } else {
                        Some(wire.publish_operation(
                            sink,
                            turn.as_deref().ok_or_else(invalid)?,
                            k,
                            op,
                        )?)
                    }
                } else {
                    None
                };
                HarnessEvent::Approval {
                    callback: token.clone(),
                    turn,
                    item,
                    material: Material {
                        kind,
                        outside_sandbox,
                        raw: RawRequest {
                            method: name.into(),
                            params: p.as_object().ok_or_else(invalid)?.clone(),
                            context: operation.as_ref().and_then(Value::as_object).cloned(),
                        },
                        summary,
                    },
                }
            }
        };
        self.pending.insert(
            key,
            Pending {
                token,
                id: id.clone(),
                method,
                name: name.into(),
                params: p.clone(),
                operation,
                response,
            },
        );
        sink.send(event)?;
        Ok(replies)
    }
    pub fn observe(
        &mut self,
        wire: &mut Wire,
        sink: &EventSink,
        name: &str,
        p: &Value,
    ) -> io::Result<Vec<Value>> {
        let mut replies = vec![];
        if name == "serverRequest/resolved" {
            self.resolved(p.get("requestId").ok_or_else(invalid)?, sink)?;
            return Ok(replies);
        }
        let Some((_, remote)) = &wire.turn else {
            return Ok(replies);
        };
        let ended = name == "turn/completed" && p["turn"]["id"] == remote.as_str();
        if !ended
            && (p["turnId"] != remote.as_str()
                || !matches!(
                    name,
                    "item/started" | "item/completed" | "item/fileChange/patchUpdated"
                ))
        {
            return Ok(replies);
        }
        let item = p["item"]["id"].as_str().or_else(|| p["itemId"].as_str());
        let keys: Vec<_> = self
            .pending
            .iter()
            .filter(|(_, v)| {
                if ended {
                    v.params["turnId"].is_null() || v.params["turnId"] == remote.as_str()
                } else {
                    item.is_some() && item_key(&v.params) == item
                }
            })
            .map(|(k, _)| k.clone())
            .collect();
        for k in keys {
            let pending = &self.pending[&k];
            if ended || name == "item/completed" {
                let removed = self.pending.remove(&k).unwrap();
                sink.send(HarnessEvent::Withdrawn {
                    callback: removed.token,
                })?;
            } else if let Some(old) = &pending.operation
                && let Some(new) = item.and_then(|i| wire.operations.get(i)).cloned()
                && old != &new
            {
                let (id, method, params) = (
                    pending.id.clone(),
                    pending.name.clone(),
                    pending.params.clone(),
                );
                replies.extend(self.request(wire, sink, &id, &method, &params, Some(&new))?);
            }
        }
        Ok(replies)
    }
    pub fn live(&self, token: &str) -> bool {
        self.pending.values().any(|p| p.token == token)
    }
    pub fn valid(
        &self,
        token: &str,
        kind: ApprovalKind,
        choice: Choice,
        answer: Option<&Map<String, Value>>,
    ) -> bool {
        self.pending
            .values()
            .find(|p| p.token == token)
            .is_some_and(|p| {
                p.response.kind() == Some(kind) && p.response.decision(choice, answer).is_some()
            })
    }
    pub fn reply(
        &mut self,
        token: &str,
        reply: Reply,
        write: impl FnOnce(&Value) -> io::Result<()>,
    ) -> io::Result<()> {
        let (key, p) = self
            .pending
            .iter()
            .find(|(_, p)| p.token == token)
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        let (result, track) = match reply {
            Reply::Decision {
                choice,
                answer,
                approval_id,
            } => (
                p.response
                    .decision(choice, answer.as_ref())
                    .ok_or_else(invalid)?,
                Some(approval_id),
            ),
            Reply::Input(answers) if matches!(&p.response,Response::Input(q) if answers.keys().all(|k|q.iter().any(|a|&a.id==k))) => {
                (json!({"answers":answers}), None)
            }
            _ => return Err(invalid()),
        };
        write(&json!({"id":p.id,"result":result}))?;
        let key = key.clone();
        self.pending.remove(&key);
        if let Some(approval) = track {
            self.resolving.insert(key, approval);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn approvals_describe_what_the_harness_can_do_after_consent() {
        let command = json!({"threadId":"thread","turnId":"remote","itemId":"cmd","command":"echo ok","cwd":"/work","startedAtMs":1});
        let legacy_command = json!({"conversationId":"thread","callId":"cmd","command":["echo","ok"],"cwd":"/work","parsedCmd":[],"reason":"requested by tool"});
        let file_change = json!({"threadId":"thread","turnId":"remote","itemId":"patch","startedAtMs":1,"reason":"create a file"});
        let legacy_patch = json!({"conversationId":"thread","callId":"patch","fileChanges":{"x":{"type":"add","content":"example"}},"reason":""});
        let permissions = json!({"threadId":"thread","turnId":"remote","itemId":"perm","cwd":"/work","startedAtMs":1,"permissions":{},"reason":"read directory"});
        let elicitation = json!({"threadId":"thread","turnId":null,"serverName":"mcp","mode":"url","elicitationId":"e","message":"Login","url":"https://example.test/"});
        for (method, params, outside, expected_summary) in [
            (
                "item/commandExecution/requestApproval",
                command,
                true,
                "批准即允许在沙箱外执行\necho ok\ncwd: /work",
            ),
            (
                "execCommandApproval",
                legacy_command,
                true,
                "批准即允许在沙箱外执行\n[\"echo\",\"ok\"]\ncwd: /work\n原因：requested by tool",
            ),
            (
                "item/fileChange/requestApproval",
                file_change,
                true,
                "批准即允许在沙箱外执行\n{\"type\":\"add\"} x\nexample\n原因：create a file",
            ),
            (
                "applyPatchApproval",
                legacy_patch,
                true,
                "批准即允许在沙箱外执行\n{\"type\":\"add\"} x\nexample",
            ),
            (
                "item/permissions/requestApproval",
                permissions,
                false,
                "{} (cwd: /work)\n该版本最短授权范围为整轮，只能拒绝。\n原因：read directory",
            ),
            (
                "mcpServer/elicitation/request",
                elicitation,
                false,
                "mcp: Login\nhttps://example.test/",
            ),
        ] {
            let mut wire = Wire::new("session".into(), "thread".into());
            wire.begin("local".into(), "remote".into());
            let (tx, rx) = mpsc::channel();
            let sink = EventSink::new("session".into(), tx);
            if method == "item/fileChange/requestApproval" {
                let patch = json!({"threadId":"thread","turnId":"remote","itemId":"patch","changes":[{"path":"x","kind":{"type":"add"},"diff":"example"}]});
                wire.notify("item/fileChange/patchUpdated", &patch, &sink)
                    .unwrap();
            }
            Callbacks::default()
                .request(&mut wire, &sink, &json!(1), method, &params, None)
                .unwrap();
            let material = rx
                .try_iter()
                .find_map(|(_, event)| match event {
                    HarnessEvent::Approval { material, .. } => Some(material),
                    _ => None,
                })
                .unwrap();
            assert_eq!(material.outside_sandbox, outside, "{method}");
            assert_eq!(material.summary, expected_summary, "{method}");
        }
    }

    #[test]
    fn revised_patch_requires_fresh_consent() {
        let mut wire = Wire::new("session".into(), "thread".into());
        wire.begin("local".into(), "remote".into());
        let mut callbacks = Callbacks::default();
        let (tx, rx) = mpsc::channel();
        let sink = EventSink::new("session".into(), tx);
        let p = json!({"threadId":"thread","turnId":"remote","itemId":"patch","startedAtMs":1});
        let update = |text: &str| json!({"threadId":"thread","turnId":"remote","itemId":"patch","changes":[{"path":"one","diff":text,"kind":{"type":"update"}}]});
        let name = "item/fileChange/patchUpdated";
        // There is no patch to bind yet. A reference alone is insufficient.
        let req = "item/fileChange/requestApproval";
        assert_eq!(
            callbacks
                .request(&mut wire, &sink, &json!(4), req, &p, None)
                .unwrap(),
            vec![json!({"id":4,"result":{"decision":"decline"}})]
        );
        wire.notify(name, &update("first"), &sink).unwrap();
        callbacks
            .request(&mut wire, &sink, &json!(5), req, &p, None)
            .unwrap();
        assert!(matches!(rx.recv().unwrap().1, HarnessEvent::Item(_)));
        let HarnessEvent::Approval {
            callback: first,
            material,
            ..
        } = rx.recv().unwrap().1
        else {
            panic!()
        };
        assert!(material.summary.contains("first"));
        let mut unrelated = update("other");
        unrelated["itemId"] = json!("other-patch");
        wire.notify(name, &unrelated, &sink).unwrap();
        callbacks
            .observe(&mut wire, &sink, name, &unrelated)
            .unwrap();
        assert!(matches!(rx.recv().unwrap().1, HarnessEvent::Item(_)));
        assert!(callbacks.live(&first));
        assert!(rx.try_recv().is_err());
        wire.notify(name, &update("second"), &sink).unwrap();
        callbacks
            .observe(&mut wire, &sink, name, &update("second"))
            .unwrap();
        assert!(matches!(rx.recv().unwrap().1, HarnessEvent::Item(_)));
        assert!(
            matches!(rx.recv().unwrap().1,HarnessEvent::Withdrawn{callback} if callback==first)
        );
        let HarnessEvent::Approval {
            callback: second,
            material,
            ..
        } = rx.recv().unwrap().1
        else {
            panic!()
        };
        assert_ne!(first, second);
        assert!(!callbacks.valid(&first, ApprovalKind::FileChange, Choice::AllowOnce, None));
        assert!(callbacks.valid(&second, ApprovalKind::FileChange, Choice::AllowOnce, None));
        assert_eq!(material.raw.params, p.as_object().unwrap().clone());
        assert_eq!(
            material.raw.context.unwrap()["changes"][0]["diff"],
            "second"
        );
        assert!(material.summary.contains("second"));
        callbacks.resolved(&json!("5"), &sink).unwrap();
        assert!(callbacks.live(&second)); // String and integer RPC IDs are distinct.
        let replies = callbacks
            .request(&mut wire, &sink, &json!(6), req, &p, None)
            .unwrap();
        assert_eq!(
            replies,
            vec![json!({"id":5,"result":{"decision":"decline"}})]
        );
        assert!(!callbacks.live(&second));
        assert!(
            matches!(rx.recv().unwrap().1,HarnessEvent::Withdrawn{callback} if callback==second)
        );
        let HarnessEvent::Approval {
            callback: third, ..
        } = rx.recv().unwrap().1
        else {
            panic!()
        };
        callbacks.resolved(&json!(5), &sink).unwrap();
        assert!(callbacks.live(&third));
        callbacks.resolved(&json!(6), &sink).unwrap();
        assert!(!callbacks.live(&third));
    }

    #[test]
    fn decisions_emit_only_one_operation_or_a_denial() {
        let mut wire = Wire::new("session".into(), "thread".into());
        wire.begin("local".into(), "remote".into());
        let (tx, rx) = mpsc::channel();
        let sink = EventSink::new("session".into(), tx);
        let base = json!({"threadId":"thread","turnId":"remote","itemId":"item","command":"echo ok","cwd":"/tmp","startedAtMs":1});
        let legacy = json!({"conversationId":"thread","callId":"item","command":["echo","two words"],"cwd":"/tmp","parsedCmd":[]});
        let patch = json!({"conversationId":"thread","callId":"patch","fileChanges":{"x":{"type":"add","content":"example"}}});
        let url = json!({"threadId":"thread","serverName":"mcp","turnId":null,"mode":"url","elicitationId":"e","message":"Login","url":"https://example.test/"});
        for (name, p, allow, deny) in [
            (
                "execCommandApproval",
                legacy,
                Some(json!({"decision":"approved"})),
                json!({"decision":{"denied":{"rejection":"Denied"}}}),
            ),
            (
                "applyPatchApproval",
                patch,
                Some(json!({"decision":"approved"})),
                json!({"decision":{"denied":{"rejection":"Denied"}}}),
            ),
            (
                "item/commandExecution/requestApproval",
                base.clone(),
                Some(json!({"decision":"accept"})),
                json!({"decision":"decline"}),
            ),
            (
                "item/commandExecution/requestApproval",
                {
                    let mut v = base;
                    v["availableDecisions"] = json!(["acceptForSession", "cancel"]);
                    v
                },
                None,
                json!({"decision":"decline"}),
            ),
            (
                "mcpServer/elicitation/request",
                url,
                None,
                json!({"action":"cancel","content":null}),
            ),
        ] {
            for choice in [Choice::AllowOnce, Choice::Deny] {
                let mut callbacks = Callbacks::default();
                callbacks
                    .request(&mut wire, &sink, &json!(1), name, &p, None)
                    .unwrap();
                let (token, kind) = loop {
                    if let HarnessEvent::Approval {
                        callback, material, ..
                    } = rx.recv().unwrap().1
                    {
                        break (callback, material.kind);
                    }
                };
                let expected = if choice == Choice::AllowOnce {
                    allow.clone()
                } else {
                    Some(deny.clone())
                };
                assert_eq!(
                    callbacks.valid(&token, kind, choice, None),
                    expected.is_some(),
                    "{name}"
                );
                let r = callbacks.reply(
                    &token,
                    Reply::Decision {
                        approval_id: "owner-id".into(),
                        choice,
                        answer: None,
                    },
                    |frame| {
                        assert_eq!(frame, &json!({"id":1,"result":expected.as_ref().unwrap()}));
                        Ok(())
                    },
                );
                assert_eq!(r.is_ok(), expected.is_some());
            }
        }
    }
}
