// Multi-step tools retain engine guards through mutation and audit bookkeeping.
#![allow(clippy::significant_drop_tightening)]
// Explicit match branches keep audit and error side effects visible at call sites.
#![allow(
    clippy::option_if_let_else,
    clippy::items_after_statements,
    clippy::or_fun_call
)]

use crate::auth::extract_tenant_id;
use crate::error::{self, AppError};
use crate::server::AppState;
use axum::{Json, extract::State, http::HeaderMap};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::LazyLock;

fn mcp_success(id: Option<&Value>, content: Value) -> Json<Value> {
    Json(json!({ "jsonrpc": "2.0", "result": content, "id": id }))
}

fn mcp_error(id: Option<&Value>, code: i32, message: &str) -> Json<Value> {
    Json(json!({ "jsonrpc": "2.0", "error": { "code": code, "message": message }, "id": id }))
}

fn mcp_search_admission_error(id: Option<&Value>, error: &AppError) -> Json<Value> {
    mcp_error(id, -32603, &sanitize_detail(error))
}

fn mcp_error_result(id: Option<&Value>, text: &str) -> Json<Value> {
    Json(
        json!({ "jsonrpc": "2.0", "result": { "content": [{ "type": "text", "text": text }], "isError": true }, "id": id }),
    )
}

fn sanitize_detail(e: &AppError) -> String {
    if error::is_production_mode() && e.status.as_u16() == 500 {
        "Internal server error".to_string()
    } else {
        e.detail.clone()
    }
}

struct BlockingCompletion;

impl Drop for BlockingCompletion {
    fn drop(&mut self) {
        crate::rest::finish_blocking();
    }
}

const MAX_STRING_LEN: usize = 256;
const MAX_QUERY_LEN: usize = 4096;

fn arg_str(args: &Value, key: &str) -> String {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(|s| {
            let cap = if key == "query" || key == "text" || key == "payload" {
                MAX_QUERY_LEN
            } else {
                MAX_STRING_LEN
            };
            let mut truncated = s.chars().take(cap).collect::<String>();
            truncated.shrink_to_fit();
            truncated
        })
        .unwrap_or_default()
}

fn arg_u64(args: &Value, key: &str) -> Option<u64> {
    args.get(key)
        .and_then(serde_json::Value::as_u64)
        .map(|v| v.min(10_000))
}

fn arg_usize(args: &Value, key: &str) -> Option<usize> {
    args.get(key)
        .and_then(serde_json::Value::as_u64)
        .map(|v| v.min(10_000) as usize)
}

fn arg_f64(args: &Value, key: &str) -> Option<f64> {
    args.get(key).and_then(serde_json::Value::as_f64)
}

fn tool_def(entry: &ToolEntry) -> Value {
    json!({
        "name": entry.name,
        "description": entry.description,
        "inputSchema": {
            "type": "object",
            "properties": entry.properties,
            "required": entry.required,
        },
        "annotations": {
            "readOnlyHint": !entry.is_write,
            "destructiveHint": entry.destructive,
            "idempotentHint": !entry.is_write || (entry.destructive && entry.name != "thing_atomic_write"),
            "openWorldHint": false,
        }
    })
}

fn str_prop(description: &str) -> Value {
    json!({ "type": "string", "description": description })
}

fn int_prop(description: &str) -> Value {
    json!({ "type": "integer", "description": description })
}

fn obj_prop(description: &str) -> Value {
    json!({ "type": "object", "description": description })
}

fn arr_prop(description: &str) -> Value {
    json!({ "type": "array", "description": description })
}

fn num_prop(description: &str) -> Value {
    json!({ "type": "number", "description": description })
}

fn emit_audit_event(
    state: &AppState,
    g: &mut Box<dyn thingd::ThingStore + Send>,
    tool_name: &str,
    args: &Value,
    result: &str,
) {
    if !state.mcp_config.audit {
        return;
    }
    let actor = &state.mcp_config.audit_actor;
    let source = &state.mcp_config.audit_source;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let body = json!({
        "tool": tool_name,
        "actor": actor,
        "source": source,
        "reportedActor": args.get("actor").and_then(|v| v.as_str()),
        "reportedSource": args.get("source").and_then(|v| v.as_str()),
        "timestamp": now,
        "result": result,
    });
    if let Err(e) = g.append_event(thingd::MemoryEvent::new(
        &state.mcp_config.audit_stream,
        "audit",
        body.to_string(),
    )) {
        tracing::warn!("Failed to emit audit event: {e}");
    }
}

fn mcp_replication_collection_allowed(state: &AppState, collection: &str) -> bool {
    !collection.starts_with("__thingd")
        && (state.sync_config.collections.is_empty()
            || state
                .sync_config
                .collections
                .iter()
                .any(|allowed| allowed == collection))
}

fn emit_mcp_replication_change(
    state: &AppState,
    db_path: &str,
    tool_name: &str,
    args: &Value,
) -> Result<(), AppError> {
    let (operation, collection, id, payload) = match tool_name {
        "thing_put" => {
            let collection = arg_str(args, "collection");
            if !mcp_replication_collection_allowed(state, &collection) {
                return Ok(());
            }
            let object = args.get("object").cloned().unwrap_or(json!({}));
            let id = object
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("new")
                .to_string();
            (
                "object.upsert",
                Some(collection),
                Some(id),
                json!({ "body": object }),
            )
        },
        "thing_delete" => {
            let collection = arg_str(args, "collection");
            if !mcp_replication_collection_allowed(state, &collection) {
                return Ok(());
            }
            (
                "object.delete",
                Some(collection),
                Some(arg_str(args, "id")),
                Value::Null,
            )
        },
        "thing_objects_put_batch" => {
            let collection = arg_str(args, "collection");
            if !mcp_replication_collection_allowed(state, &collection) {
                return Ok(());
            }
            let objects = args.get("objects").cloned().unwrap_or(json!([]));
            let e = state.pool.get_writer(db_path);
            let mut g = e.lock();
            if let Some(objects) = objects.as_array() {
                for object in objects {
                    let id = object.get("id").and_then(Value::as_str).unwrap_or("new");
                    append_mcp_replication_event(
                        &mut **g,
                        &state.sync_config.source_id,
                        "object.upsert",
                        Some(&collection),
                        Some(id),
                        json!({ "body": object }),
                    )?;
                }
            }
            return Ok(());
        },
        "thing_objects_delete_batch" => {
            let collection = arg_str(args, "collection");
            if !mcp_replication_collection_allowed(state, &collection) {
                return Ok(());
            }
            let e = state.pool.get_writer(db_path);
            let mut g = e.lock();
            if let Some(ids) = args.get("ids").and_then(Value::as_array) {
                for id in ids.iter().filter_map(Value::as_str) {
                    append_mcp_replication_event(
                        &mut **g,
                        &state.sync_config.source_id,
                        "object.delete",
                        Some(&collection),
                        Some(id),
                        Value::Null,
                    )?;
                }
            }
            return Ok(());
        },
        "thing_events_append" => {
            let stream = arg_str(args, "stream");
            if stream.starts_with("__thingd") {
                return Ok(());
            }
            let event = args.get("event").cloned().unwrap_or(json!({}));
            let event_type = event.get("type").and_then(Value::as_str).unwrap_or("event");
            (
                "event.append",
                None,
                None,
                json!({ "stream": stream, "type": event_type, "body": event }),
            )
        },
        _ => return Ok(()),
    };
    let e = state.pool.get_writer(db_path);
    let mut g = e.lock();
    append_mcp_replication_event(
        &mut **g,
        &state.sync_config.source_id,
        operation,
        collection.as_deref(),
        id.as_deref(),
        payload,
    )
}

fn append_mcp_replication_event(
    engine: &mut dyn thingd::ThingStore,
    source_id: &str,
    operation: &str,
    collection: Option<&str>,
    id: Option<&str>,
    payload: Value,
) -> Result<(), AppError> {
    let body = json!({
        "sourceId": source_id,
        "operation": operation,
        "collection": collection,
        "id": id,
        "payload": payload,
    });
    let mut event =
        thingd::MemoryEvent::new("__thingd:system:replication", operation, body.to_string());
    event.idempotency_key = uuid::Uuid::new_v4().to_string();
    engine.append_event(event)?;
    Ok(())
}

// ─── Object tools ────────────────────────────────────────────────

fn handle_thing_search(
    state: &AppState,
    _tool_name: &str,
    args: &Value,
    db_path: &str,
) -> Result<Value, AppError> {
    let requested_collections = args.get("collections").and_then(|v| v.as_array()).map(|a| {
        a.iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect::<Vec<_>>()
    });
    // Allowlist check for thing_search's collections array
    let collections = if state.mcp_config.collection_allowlist.is_empty() {
        requested_collections
    } else {
        match requested_collections {
            Some(cols) if !cols.is_empty() => {
                for name in &cols {
                    if !state.mcp_config.collection_allowlist.contains(name) {
                        return Err(AppError::bad_request(format!(
                            "Collection '{name}' is not in the allowlist"
                        )));
                    }
                }
                Some(cols)
            },
            _ => Some(state.mcp_config.collection_allowlist.clone()),
        }
    };
    let e = state.pool.get_reader(db_path);
    let g = e.lock();
    let query = arg_str(args, "query");
    let limit = arg_usize(args, "limit").map(|v| v.min(100));
    let opts = thingd::SearchOptions {
        collections,
        limit,
        filter: args.get("filter").cloned(),
    };
    let hits = g.search(&query, opts)?;
    Ok(
        json!({ "content": [{ "type": "text", "text": serde_json::to_string(&hits).unwrap_or_default() }] }),
    )
}

const HANDOFF_COLLECTION: &str = "thingd_handoffs";

fn normalize_handoff_context(input: &Value) -> Result<Value, AppError> {
    let invalid = || AppError::bad_request("Invalid handoff context");
    let object = input.as_object().ok_or_else(invalid)?;
    if object.keys().any(|k| k != "fields" && k != "source")
        || input.to_string().len() > 256 * 1024
        || (!object.contains_key("fields") && !object.contains_key("source"))
    {
        return Err(invalid());
    }
    let fields = input.get("fields").cloned().unwrap_or(json!({}));
    let fields = fields.as_object().ok_or_else(invalid)?;
    let allowed = [
        "title",
        "goal",
        "current_state",
        "done",
        "in_progress",
        "constraints",
        "limitations",
        "next_steps",
        "open_questions",
        "decisions",
        "items",
        "provenance",
    ];
    if fields.keys().any(|k| !allowed.contains(&k.as_str())) {
        return Err(invalid());
    }
    let text_ok = |v: &Value, max: usize| {
        v.as_str()
            .is_some_and(|s| !s.is_empty() && s.chars().count() <= max)
    };
    for (key, value) in fields {
        let valid = match key.as_str() {
            "title" => text_ok(value, 200),
            "goal" | "current_state" => text_ok(value, 12000),
            "done" | "in_progress" | "constraints" | "limitations" | "next_steps"
            | "open_questions" => value
                .as_array()
                .is_some_and(|a| a.len() <= 50 && a.iter().all(|v| text_ok(v, 12000))),
            "decisions" => value.as_array().is_some_and(|a| {
                a.len() <= 50
                    && a.iter().all(|v| {
                        v.as_object().is_some_and(|o| {
                            o.keys()
                                .all(|k| ["text", "reason", "rejected"].contains(&k.as_str()))
                        }) && text_ok(&v["text"], 12000)
                            && v.get("reason").is_none_or(|r| text_ok(r, 12000))
                            && v.get("rejected").is_none_or(|r| {
                                r.as_array().is_some_and(|l| {
                                    l.len() <= 50 && l.iter().all(|s| text_ok(s, 12000))
                                })
                            })
                    })
            }),
            "items" => value.as_array().is_some_and(|a| {
                let mut ids = std::collections::HashSet::new();
                a.len() <= 10
                    && a.iter().all(|v| {
                        v.as_object().is_some_and(|o| {
                            o.keys()
                                .all(|k| ["id", "title", "text"].contains(&k.as_str()))
                        }) && text_ok(&v["id"], 200)
                            && text_ok(&v["title"], 12000)
                            && text_ok(&v["text"], 12000)
                            && ids.insert(v["id"].as_str().unwrap_or_default())
                    })
            }),
            "provenance" => {
                value.as_object().is_some_and(|o| {
                    o.keys()
                        .all(|k| ["source", "reference"].contains(&k.as_str()))
                }) && text_ok(&value["source"], 12000)
                    && value.get("reference").is_none_or(|r| text_ok(r, 12000))
            },
            _ => false,
        };
        if !valid {
            return Err(invalid());
        }
    }
    let mut extracted = serde_json::Map::new();
    if let Some(source) = input.get("source") {
        let source_obj = source.as_object().ok_or_else(invalid)?;
        if source_obj.keys().any(|k| k != "format" && k != "text")
            || !matches!(source["format"].as_str(), Some("markdown" | "text"))
            || !text_ok(&source["text"], 12000)
        {
            return Err(invalid());
        }
        if source["format"] == "markdown" {
            let mut section: Option<&str> = None;
            for line in source["text"].as_str().unwrap_or_default().lines() {
                let level = line.chars().take_while(|c| *c == '#').count();
                if (1..=6).contains(&level)
                    && line.as_bytes().get(level) == Some(&b' ')
                    && !line[level + 1..].trim().is_empty()
                {
                    let name = line[level..].trim();
                    section = match name.to_lowercase().as_str() {
                        "title" => Some("title"),
                        "goal" => Some("goal"),
                        "current state" => Some("current_state"),
                        "next steps" => Some("next_steps"),
                        "constraints" => Some("constraints"),
                        "done" => Some("done"),
                        _ => None,
                    };
                    if level == 1 && section.is_none() {
                        extracted.entry("title").or_insert_with(|| json!(name));
                    }
                } else if let Some(key) = section {
                    let trimmed = line.trim();
                    let content = trimmed
                        .strip_prefix(['-', '*'])
                        .filter(|rest| rest.starts_with(char::is_whitespace))
                        .map_or(trimmed, str::trim_start);
                    if content.is_empty() {
                        continue;
                    }
                    if matches!(key, "next_steps" | "constraints" | "done") {
                        let list = extracted.entry(key).or_insert_with(|| json!([]));
                        if let Some(a) = list.as_array_mut() {
                            a.push(json!(content));
                        }
                    } else {
                        let previous = extracted
                            .get(key)
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        let combined = if previous.is_empty() {
                            content.to_string()
                        } else {
                            format!("{previous}\n{content}")
                        };
                        extracted.insert(key.into(), json!(combined));
                    }
                }
            }
        }
    }
    if extracted
        .get("title")
        .and_then(Value::as_str)
        .is_some_and(|s| s.chars().count() > 200)
    {
        extracted.remove("title");
    }
    for key in ["next_steps", "constraints", "done"] {
        if let Some(list) = extracted.get_mut(key).and_then(Value::as_array_mut) {
            list.truncate(50);
        }
    }
    let mut conflicts = Vec::new();
    for (key, value) in fields {
        if extracted.get(key).is_some_and(|old| old != value) {
            conflicts.push(key.clone());
        }
        extracted.insert(key.clone(), value.clone());
    }
    if fields.is_empty() && input.get("source").is_none() {
        return Err(invalid());
    }
    let mut result = json!({"fields": extracted, "conflicts": conflicts});
    if let Some(source) = input.get("source") {
        result["source"] = source.clone();
    }
    Ok(result)
}

fn handoff_revision_id(id: &str, revision: u64) -> String {
    format!("handoff-revision:{id}:{revision}")
}

fn handoff_context_result(record: &Value, markdown: bool) -> Value {
    if !markdown {
        return json!({"content": [{"type": "text", "text": record.to_string()}], "structuredContent": record});
    }
    let fields = &record["fields"];
    let mut text = format!(
        "# {}\n\nID: {} · Revision: {}\n",
        fields["title"].as_str().unwrap_or("Handoff"),
        record["id"].as_str().unwrap_or_default(),
        record["revision"]
    );
    for (key, label) in [
        ("goal", "Goal"),
        ("current_state", "Current state"),
        ("done", "Done"),
        ("in_progress", "In progress"),
        ("constraints", "Constraints"),
        ("limitations", "Limitations"),
        ("next_steps", "Next steps"),
        ("open_questions", "Open questions"),
    ] {
        if let Some(value) = fields.get(key) {
            let content = if let Some(list) = value.as_array() {
                list.iter()
                    .filter_map(Value::as_str)
                    .map(|s| format!("- {s}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            } else {
                value.as_str().unwrap_or_default().to_string()
            };
            if !content.is_empty() {
                text.push_str("\n## ");
                text.push_str(label);
                text.push_str("\n\n");
                text.push_str(&content);
                text.push('\n');
            }
        }
    }
    if let Some(decisions) = fields["decisions"].as_array().filter(|a| !a.is_empty()) {
        let lines = decisions
            .iter()
            .map(|d| {
                let reason = d["reason"]
                    .as_str()
                    .map(|r| format!(" — {r}"))
                    .unwrap_or_default();
                let rejected = d["rejected"]
                    .as_array()
                    .filter(|a| !a.is_empty())
                    .map(|a| {
                        format!(
                            " (Rejected: {})",
                            a.iter()
                                .filter_map(Value::as_str)
                                .collect::<Vec<_>>()
                                .join(", ")
                        )
                    })
                    .unwrap_or_default();
                format!(
                    "- {}{reason}{rejected}",
                    d["text"].as_str().unwrap_or_default()
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        text.push_str("\n## Decisions\n\n");
        text.push_str(&lines);
        text.push('\n');
    }
    if let Some(items) = fields["items"].as_array().filter(|a| !a.is_empty()) {
        let lines = items
            .iter()
            .map(|i| {
                format!(
                    "- {} ({})",
                    i["title"].as_str().unwrap_or_default(),
                    i["id"].as_str().unwrap_or_default()
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        text.push_str("\n## Supporting context\n\n");
        text.push_str(&lines);
        text.push('\n');
    }
    if let Some(source) = record["source"]["text"].as_str() {
        text.push_str("\n## Original source\n\n");
        text.push_str(source);
        text.push('\n');
    }
    if let Some(source) = fields["provenance"]["source"].as_str() {
        let reference = fields["provenance"]["reference"]
            .as_str()
            .map(|s| format!(" · {s}"))
            .unwrap_or_default();
        text.push_str("\n## Provenance\n\n");
        text.push_str(source);
        text.push_str(&reference);
        text.push('\n');
    }
    if text.chars().count() > 4000 {
        text = text.chars().take(4000).collect();
        text.push_str("\n\n[Brief shortened. Request JSON for the full handoff.]\n");
    }
    json!({"content": [{"type": "text", "text": text}]})
}

fn handle_handoff_context(
    state: &AppState,
    name: &str,
    args: &Value,
    db_path: &str,
) -> Result<Value, AppError> {
    let invalid = || AppError::bad_request("Invalid handoff context");
    let now = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .map_err(|e| AppError::internal(e.to_string()))?;
    let mut writes = Vec::new();
    let record = if name == "thing_handoff_create" {
        let context = normalize_handoff_context(args.get("handoff").ok_or_else(invalid)?)?;
        let id = uuid::Uuid::new_v4().to_string();
        let mut record = context;
        record["id"] = json!(id);
        record["format"] = json!("thingd-handoff/v2");
        record["revision"] = json!(1);
        record["created_at"] = json!(now);
        record["updated_at"] = json!(now);
        let rid = handoff_revision_id(&id, 1);
        let mut snapshot = record.clone();
        snapshot["id"] = json!(rid);
        snapshot["handoff_id"] = json!(id);
        writes.push(json!({"collection": HANDOFF_COLLECTION, "id": id, "body": record, "expectedVersion": 0}));
        writes.push(json!({"collection": HANDOFF_COLLECTION, "id": rid, "body": snapshot, "expectedVersion": 0}));
        record
    } else {
        let id = args["id"]
            .as_str()
            .filter(|s| !s.is_empty() && !s.starts_with("handoff-revision:"))
            .ok_or_else(invalid)?;
        let expected = args["expected_revision"]
            .as_u64()
            .filter(|v| *v > 0)
            .ok_or_else(invalid)?;
        let (head, version, context) = {
            let reader = state.pool.get_reader(db_path);
            let guard = reader.lock();
            let obj = guard
                .get_object(HANDOFF_COLLECTION, id)?
                .ok_or_else(|| AppError::bad_request("Handoff not found"))?;
            let head: Value = serde_json::from_str(&obj.body).map_err(|_| invalid())?;
            if head["revision"].as_u64() != Some(expected) {
                return Err(AppError::conflict(format!(
                    "Handoff revision conflict: current revision {}",
                    head["revision"]
                )));
            }
            let context = match (
                args.get("input"),
                args.get("restore_revision").and_then(Value::as_u64),
            ) {
                (Some(input), None) => normalize_handoff_context(input)?,
                (None, Some(rev)) if rev > 0 => {
                    let rid = handoff_revision_id(id, rev);
                    let old = if let Some(snapshot) = guard.get_object(HANDOFF_COLLECTION, &rid)? {
                        serde_json::from_str::<Value>(&snapshot.body).map_err(|_| invalid())?
                    } else if rev == 1 && head["format"] == "thingd-handoff/v1" {
                        head.clone()
                    } else {
                        return Err(AppError::bad_request("Handoff revision not found"));
                    };
                    if old["format"] == "thingd-handoff/v2" {
                        old
                    } else {
                        let mut fields = serde_json::Map::new();
                        for key in [
                            "title",
                            "goal",
                            "current_state",
                            "done",
                            "in_progress",
                            "constraints",
                            "limitations",
                            "next_steps",
                            "open_questions",
                            "decisions",
                            "items",
                            "provenance",
                        ] {
                            if let Some(v) = old.get(key) {
                                fields.insert(key.into(), v.clone());
                            }
                        }
                        normalize_handoff_context(&json!({"fields": fields}))?
                    }
                },
                _ => return Err(invalid()),
            };
            (head, obj.version, context)
        };
        if head["format"] != "thingd-handoff/v1" && head["format"] != "thingd-handoff/v2" {
            return Err(invalid());
        }
        let revision = expected.checked_add(1).ok_or_else(invalid)?;
        let mut record = json!({"id": id, "format": "thingd-handoff/v2", "revision": revision,
            "created_at": head["created_at"], "updated_at": now, "fields": context["fields"], "conflicts": context["conflicts"]});
        if let Some(source) = context.get("source") {
            record["source"] = source.clone();
        }
        let rid = handoff_revision_id(id, revision);
        let mut snapshot = record.clone();
        snapshot["id"] = json!(rid);
        snapshot["handoff_id"] = json!(id);
        writes.push(json!({"collection": HANDOFF_COLLECTION, "id": id, "body": record, "expectedVersion": version}));
        writes.push(json!({"collection": HANDOFF_COLLECTION, "id": rid, "body": snapshot, "expectedVersion": 0}));
        if head["format"] == "thingd-handoff/v1" {
            let first = handoff_revision_id(id, 1);
            let mut snapshot = head;
            snapshot["id"] = json!(first);
            snapshot["handoff_id"] = json!(id);
            writes.push(json!({"collection": HANDOFF_COLLECTION, "id": first, "body": snapshot, "expectedVersion": 0}));
        }
        record
    };
    handle_thing_atomic_write(state, name, &json!({"writes": writes}), db_path)?;
    Ok(handoff_context_result(&record, false))
}

fn handoff_text(value: &Value, max: usize) -> bool {
    value
        .as_str()
        .is_some_and(|s| !s.is_empty() && s.chars().count() <= max)
}

fn handoff_brief(body: &Value) -> Value {
    fn shorten(value: &Value, limit: usize, truncated: &mut bool) -> Value {
        let text = value.as_str().unwrap_or_default();
        if text.chars().count() > limit {
            *truncated = true;
        }
        json!(text.chars().take(limit).collect::<String>())
    }
    let mut truncated = false;
    let mut brief = json!({
        "id": body["id"], "format": body["format"], "revision": body["revision"],
        "created_at": body["created_at"], "title": body["title"],
        "goal": shorten(&body["goal"], 1000, &mut truncated),
        "current_state": shorten(&body["current_state"], 1000, &mut truncated),
        "items": body["items"].as_array().into_iter().flatten().map(|item|
            json!({"id": item["id"], "title": shorten(&item["title"], 200, &mut truncated)})
        ).collect::<Vec<_>>()
    });
    for field in [
        "done",
        "in_progress",
        "constraints",
        "limitations",
        "next_steps",
        "open_questions",
    ] {
        let values = body[field].as_array().cloned().unwrap_or_default();
        truncated |= values.len() > 5;
        brief[field] = json!(
            values
                .iter()
                .take(5)
                .map(|v| shorten(v, 500, &mut truncated))
                .collect::<Vec<_>>()
        );
    }
    let decisions = body["decisions"].as_array().cloned().unwrap_or_default();
    truncated |= decisions.len() > 5;
    let mut result = Vec::new();
    for d in decisions.iter().take(5) {
        let mut entry = json!({"text": shorten(&d["text"], 500, &mut truncated)});
        if let Some(reason) = d.get("reason") {
            entry["reason"] = shorten(reason, 500, &mut truncated);
        }
        if let Some(rejected) = d["rejected"].as_array() {
            truncated |= rejected.len() > 5;
            entry["rejected"] = json!(
                rejected
                    .iter()
                    .take(5)
                    .map(|v| shorten(v, 500, &mut truncated))
                    .collect::<Vec<_>>()
            );
        }
        result.push(entry);
    }
    brief["decisions"] = json!(result);
    if let Some(p) = body.get("provenance") {
        let mut provenance = json!({"source": shorten(&p["source"], 500, &mut truncated)});
        if let Some(reference) = p.get("reference") {
            provenance["reference"] = shorten(reference, 500, &mut truncated);
        }
        brief["provenance"] = provenance;
    }
    let mut fields = std::collections::BTreeSet::new();
    for field in [
        "goal",
        "current_state",
        "done",
        "in_progress",
        "constraints",
        "limitations",
        "next_steps",
        "open_questions",
        "decisions",
        "provenance",
    ] {
        if body.get(field).is_some() && brief.get(field) != body.get(field) {
            fields.insert(field);
        }
    }
    if body["items"].as_array().is_some_and(|items| {
        items
            .iter()
            .any(|item| item["title"].as_str().unwrap_or_default().chars().count() > 200)
    }) {
        fields.insert("items");
    }
    brief["truncated"] = json!(truncated);
    brief["shortened_fields"] = json!(fields);
    brief
}

fn handle_handoff(
    state: &AppState,
    name: &str,
    args: &Value,
    db_path: &str,
) -> Result<Value, AppError> {
    let collection = &state.mcp_config.collection_allowlist;
    if !collection.is_empty() && !collection.iter().any(|c| c == HANDOFF_COLLECTION) {
        return Err(AppError::bad_request("Handoff collection is not allowed"));
    }
    if name == "thing_handoff_update"
        || (name == "thing_handoff_create"
            && args["handoff"]
                .as_object()
                .is_some_and(|o| o.contains_key("fields") || o.contains_key("source")))
    {
        return handle_handoff_context(state, name, args, db_path);
    }
    if name == "thing_handoff_create" {
        let value = args
            .get("handoff")
            .filter(|v| v.is_object())
            .ok_or_else(|| AppError::bad_request("Invalid handoff"))?;
        let fields = [
            "title",
            "goal",
            "current_state",
            "done",
            "in_progress",
            "constraints",
            "limitations",
            "provenance",
            "next_steps",
            "open_questions",
            "decisions",
            "items",
        ];
        if value
            .as_object()
            .unwrap()
            .keys()
            .any(|k| !fields.contains(&k.as_str()))
            || !handoff_text(&value["title"], 200)
            || !handoff_text(&value["goal"], 12000)
            || !handoff_text(&value["current_state"], 12000)
        {
            return Err(AppError::bad_request("Invalid handoff fields"));
        }
        let mut body = value.clone();
        if let Some(provenance) = body.get("provenance")
            && !provenance.as_object().is_some_and(|o| {
                o.keys()
                    .all(|k| ["source", "reference"].contains(&k.as_str()))
                    && handoff_text(&provenance["source"], 12000)
                    && provenance
                        .get("reference")
                        .is_none_or(|v| handoff_text(v, 12000))
            })
        {
            return Err(AppError::bad_request("Invalid handoff provenance"));
        }
        for field in [
            "done",
            "in_progress",
            "constraints",
            "limitations",
            "next_steps",
            "open_questions",
            "decisions",
            "items",
        ] {
            if body.get(field).is_none() {
                body[field] = json!([]);
            }
            let list = body[field]
                .as_array()
                .ok_or_else(|| AppError::bad_request("Invalid handoff list"))?;
            if list.len() > if field == "items" { 10 } else { 50 } {
                return Err(AppError::bad_request("Handoff list too long"));
            }
            let mut ids = std::collections::HashSet::new();
            for item in list {
                let valid = match field {
                    "decisions" => item.as_object().is_some_and(|o| {
                        o.keys()
                            .all(|k| ["text", "reason", "rejected"].contains(&k.as_str()))
                            && handoff_text(&item["text"], 12000)
                            && item.get("reason").is_none_or(|v| handoff_text(v, 12000))
                            && item.get("rejected").is_none_or(|v| {
                                v.as_array().is_some_and(|a| {
                                    a.len() <= 50 && a.iter().all(|s| handoff_text(s, 12000))
                                })
                            })
                    }),
                    "items" => item.as_object().is_some_and(|o| {
                        o.keys()
                            .all(|k| ["id", "title", "text"].contains(&k.as_str()))
                            && handoff_text(&item["id"], 200)
                            && handoff_text(&item["title"], 12000)
                            && handoff_text(&item["text"], 12000)
                            && ids.insert(item["id"].as_str().unwrap_or_default().to_string())
                    }),
                    _ => handoff_text(item, 12000),
                };
                if !valid {
                    return Err(AppError::bad_request("Invalid handoff list item"));
                }
            }
        }
        if body.to_string().len() > 256 * 1024 {
            return Err(AppError::bad_request("Handoff exceeds 256 KiB"));
        }
        let id = uuid::Uuid::new_v4().to_string();
        let created = time::OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .map_err(|e| AppError::internal(e.to_string()))?;
        body["id"] = json!(id);
        body["format"] = json!("thingd-handoff/v1");
        body["revision"] = json!(1);
        body["created_at"] = json!(created);
        let put_args = json!({
            "collection": HANDOFF_COLLECTION, "object": body, "expectedVersion": 0
        });
        let result = handle_thing_put(state, name, &put_args, db_path)?;
        if let Err(error) = emit_mcp_replication_change(state, db_path, "thing_put", &put_args) {
            tracing::warn!("Failed to append MCP replication change: {error:?}");
        }
        return Ok(result);
    }
    let id = args
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::bad_request("Handoff ID required"))?;
    if id.starts_with("handoff-revision:") {
        return Err(AppError::bad_request("Invalid handoff ID"));
    }
    let reader = state.pool.get_reader(db_path);
    let reader_guard = reader.lock();
    let obj = reader_guard
        .get_object(HANDOFF_COLLECTION, id)?
        .ok_or_else(|| AppError::bad_request("Handoff not found"))?;
    let body: Value =
        serde_json::from_str(&obj.body).map_err(|_| AppError::bad_request("Invalid handoff"))?;
    let mut body = if let Some(revision) = args.get("revision").and_then(Value::as_u64) {
        if revision == 0 {
            return Err(AppError::bad_request("Invalid handoff revision"));
        }
        let rid = handoff_revision_id(id, revision);
        if let Some(snapshot) = reader_guard.get_object(HANDOFF_COLLECTION, &rid)? {
            let mut value: Value = serde_json::from_str(&snapshot.body)
                .map_err(|_| AppError::bad_request("Invalid handoff"))?;
            value["id"] = json!(id);
            if let Some(obj) = value.as_object_mut() {
                obj.remove("handoff_id");
            }
            value
        } else if revision == 1 && body["format"] == "thingd-handoff/v1" {
            body
        } else {
            return Err(AppError::bad_request("Handoff revision not found"));
        }
    } else {
        body
    };
    if body["format"] == "thingd-handoff/v2" {
        if name == "thing_handoff_search" {
            body = json!({"format": "thingd-handoff/v1", "title": "Handoff", "goal": "Search",
                "current_state": "Search", "items": body["fields"].get("items").cloned().unwrap_or(json!([]))});
        } else if let Some(item_id) = args["item_id"].as_str() {
            let item = body["fields"]["items"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|item| item["id"] == item_id)
                .ok_or_else(|| AppError::bad_request("Handoff item not found"))?;
            return Ok(handoff_context_result(item, false));
        } else {
            return Ok(handoff_context_result(
                &body,
                args["full"] != true && args["format"] != "json",
            ));
        }
    }
    if body["format"] != "thingd-handoff/v1" {
        return Err(AppError::bad_request("Handoff not found"));
    }
    if !handoff_text(&body["title"], 200)
        || !handoff_text(&body["goal"], 12000)
        || !handoff_text(&body["current_state"], 12000)
        || !body["items"].as_array().is_some_and(|items| {
            let mut ids = std::collections::HashSet::new();
            items.len() <= 10
                && items.iter().all(|item| {
                    item.as_object().is_some_and(|o| {
                        o.keys()
                            .all(|k| ["id", "title", "text"].contains(&k.as_str()))
                    }) && handoff_text(&item["id"], 200)
                        && handoff_text(&item["title"], 12000)
                        && handoff_text(&item["text"], 12000)
                        && ids.insert(item["id"].as_str().unwrap_or_default().to_string())
                })
        })
    {
        return Err(AppError::bad_request("Invalid stored handoff"));
    }
    for field in [
        "done",
        "in_progress",
        "constraints",
        "limitations",
        "next_steps",
        "open_questions",
    ] {
        if let Some(value) = body.get(field)
            && !value
                .as_array()
                .is_some_and(|list| list.len() <= 50 && list.iter().all(|v| handoff_text(v, 12000)))
        {
            return Err(AppError::bad_request("Invalid stored handoff"));
        }
    }
    if let Some(value) = body.get("decisions")
        && !value.as_array().is_some_and(|list| {
            list.len() <= 50
                && list.iter().all(|d| {
                    d.as_object().is_some_and(|o| {
                        o.keys()
                            .all(|k| ["text", "reason", "rejected"].contains(&k.as_str()))
                    }) && handoff_text(&d["text"], 12000)
                        && d.get("reason").is_none_or(|v| handoff_text(v, 12000))
                        && d.get("rejected").is_none_or(|v| {
                            v.as_array().is_some_and(|a| {
                                a.len() <= 50 && a.iter().all(|s| handoff_text(s, 12000))
                            })
                        })
                })
        })
    {
        return Err(AppError::bad_request("Invalid stored handoff"));
    }
    if let Some(p) = body.get("provenance")
        && !p.as_object().is_some_and(|o| {
            o.keys()
                .all(|k| ["source", "reference"].contains(&k.as_str()))
                && handoff_text(&p["source"], 12000)
                && p.get("reference").is_none_or(|v| handoff_text(v, 12000))
        })
    {
        return Err(AppError::bad_request("Invalid stored handoff"));
    }
    let mut input = json!({});
    for field in [
        "title",
        "goal",
        "current_state",
        "done",
        "in_progress",
        "constraints",
        "limitations",
        "provenance",
        "next_steps",
        "open_questions",
        "decisions",
        "items",
    ] {
        if let Some(value) = body.get(field) {
            input[field] = value.clone();
        } else if !["title", "goal", "current_state", "provenance"].contains(&field) {
            input[field] = json!([]);
        }
    }
    if input.to_string().len() > 256 * 1024 {
        return Err(AppError::bad_request("Invalid stored handoff"));
    }
    let result = if name == "thing_handoff_search" {
        let query = args
            .get("query")
            .and_then(Value::as_str)
            .filter(|q| !q.trim().is_empty() && q.chars().count() <= 1000)
            .ok_or_else(|| AppError::bad_request("Query must contain 1 to 1000 characters"))?;
        let terms: Vec<_> = query
            .to_lowercase()
            .split_whitespace()
            .map(str::to_string)
            .collect();
        let mut hits = Vec::new();
        for item in body["items"].as_array().into_iter().flatten() {
            let text = format!(
                "{} {}",
                item["title"].as_str().unwrap_or_default(),
                item["text"].as_str().unwrap_or_default()
            )
            .to_lowercase();
            let score = terms
                .iter()
                .filter(|term| text.contains(term.as_str()))
                .count();
            if score > 0 {
                let chars: Vec<char> = item["text"].as_str().unwrap_or_default().chars().collect();
                let original = item["text"].as_str().unwrap_or_default();
                let lower = original.to_lowercase();
                let prefix = terms
                    .iter()
                    .find_map(|term| lower.find(term))
                    .map(|index| lower[..index].chars().count())
                    .unwrap_or_default();
                let mut position = 0;
                let mut lower_length = 0;
                while position < chars.len() && lower_length < prefix {
                    lower_length += chars[position].to_lowercase().count();
                    position += 1;
                }
                let start = position
                    .saturating_sub(80)
                    .min(chars.len().saturating_sub(300));
                let excerpt: String = chars.iter().skip(start).take(300).collect();
                let hit = json!({ "id": item["id"], "title": item["title"], "excerpt": excerpt,
                    "truncated": start > 0 || start + 300 < chars.len(), "score": score });
                hits.push((score, hit));
            }
        }
        hits.sort_by_key(|hit| std::cmp::Reverse(hit.0));
        json!(
            hits.into_iter()
                .take(5)
                .map(|(_, hit)| hit)
                .collect::<Vec<_>>()
        )
    } else {
        if args.get("full").and_then(Value::as_bool) == Some(true) && args.get("item_id").is_some()
        {
            return Err(AppError::bad_request("Choose full or item_id"));
        }
        let items = body["items"].as_array().cloned().unwrap_or_default();
        if let Some(item_id) = args.get("item_id").and_then(Value::as_str) {
            items
                .into_iter()
                .find(|item| item["id"] == item_id)
                .ok_or_else(|| AppError::bad_request("Handoff item not found"))?
        } else if args["format"] == "markdown" {
            return Ok(handoff_context_result(
                &json!({"id": id, "revision": body["revision"], "fields": body}),
                true,
            ));
        } else if args.get("full").and_then(Value::as_bool) == Some(true)
            || args["format"] == "json"
        {
            body
        } else {
            handoff_brief(&body)
        }
    };
    Ok(json!({ "content": [{ "type": "text", "text": result.to_string() }] }))
}

fn handle_thing_get(
    state: &AppState,
    _tool_name: &str,
    args: &Value,
    db_path: &str,
) -> Result<Value, AppError> {
    let e = state.pool.get_reader(db_path);
    let g = e.lock();
    let collection = arg_str(args, "collection");
    let id = arg_str(args, "id");
    match g.get_object(&collection, &id)? {
        Some(obj) => {
            let body_val: Value = serde_json::from_str(&obj.body).unwrap_or(Value::Null);
            Ok(
                json!({ "content": [{ "type": "text", "text": serde_json::to_string(&body_val).unwrap_or_default() }] }),
            )
        },
        None => Ok(
            json!({ "content": [{ "type": "text", "text": "Object not found" }], "isError": true }),
        ),
    }
}

fn stored_object_value(obj: &thingd::MemoryObject) -> Value {
    let mut body = serde_json::from_str::<Value>(&obj.body)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    body.insert("id".into(), json!(obj.key.id));
    body.insert("collection".into(), json!(obj.key.collection));
    body.insert("version".into(), json!(obj.version));
    body.insert("createdAt".into(), json!(obj.created_at));
    body.insert("updatedAt".into(), json!(obj.updated_at));
    Value::Object(body)
}

fn assert_object_write_allowed(collection: &str) -> Result<(), AppError> {
    if collection == HANDOFF_COLLECTION {
        return Err(AppError::bad_request(
            "Use the handoff tools to modify the protected handoff collection",
        ));
    }
    Ok(())
}

fn handle_thing_put(
    state: &AppState,
    tool_name: &str,
    args: &Value,
    db_path: &str,
) -> Result<Value, AppError> {
    let e = state.pool.get_writer(db_path);
    let mut g = e.lock();
    let collection = arg_str(args, "collection");
    if tool_name == "thing_put" {
        assert_object_write_allowed(&collection)?;
    }
    let obj = args.get("object").cloned().unwrap_or(json!({}));
    let id = obj.get("id").and_then(|v| v.as_str()).unwrap_or("new");
    let mut memory_obj = thingd::MemoryObject::new(collection, id.to_string(), obj.to_string());
    if let Some(vector) = obj.get("vector").and_then(|v| v.as_array()) {
        let vec: Vec<f32> = vector
            .iter()
            .filter_map(|v| v.as_f64().map(|f| f as f32))
            .collect();
        if !vec.is_empty() {
            memory_obj = memory_obj.with_vector(vec);
        }
    }
    let expected_version = args
        .get("expectedVersion")
        .and_then(serde_json::Value::as_u64);
    let r = if let Some(version) = expected_version {
        let opts = thingd::PutObjectOptions {
            expected_version: Some(version),
            ..Default::default()
        };
        g.put_object_with_options(memory_obj, opts)?
    } else {
        g.put_object(memory_obj)?
    };
    emit_audit_event(state, &mut g, tool_name, args, "success");
    Ok(json!({ "content": [{ "type": "text", "text": stored_object_value(&r).to_string() }] }))
}

fn handle_thing_delete(
    state: &AppState,
    tool_name: &str,
    args: &Value,
    db_path: &str,
) -> Result<Value, AppError> {
    let e = state.pool.get_reader(db_path);
    let mut g = e.lock();
    let collection = arg_str(args, "collection");
    assert_object_write_allowed(&collection)?;
    let id = arg_str(args, "id");
    let deleted = g.delete_object(&collection, &id)?;
    emit_audit_event(state, &mut g, tool_name, args, "success");
    Ok(
        json!({ "content": [{ "type": "text", "text": json!({ "deleted": deleted }).to_string() }] }),
    )
}

fn handle_thing_objects_list(
    state: &AppState,
    _tool_name: &str,
    args: &Value,
    db_path: &str,
) -> Result<Value, AppError> {
    let e = state.pool.get_reader(db_path);
    let g = e.lock();
    let collection = arg_str(args, "collection");
    let opts = thingd::ListObjectsOptions {
        filter: args
            .get("filter")
            .and_then(|v| v.as_object())
            .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default(),
        sort_by: args.get("sortBy").map(|sb| thingd::SortBy {
            field: sb
                .get("field")
                .and_then(|v| v.as_str())
                .unwrap_or("created_at")
                .to_string(),
            direction: match sb.get("direction").and_then(|v| v.as_str()) {
                Some("desc") => thingd::SortDirection::Desc,
                _ => thingd::SortDirection::Asc,
            },
        }),
        limit: arg_u64(args, "limit"),
        offset: arg_u64(args, "offset"),
    };
    let objects = g.list_objects(Some(&[collection]), &opts)?;
    let items: Vec<Value> = objects.iter().map(stored_object_value).collect();
    Ok(
        json!({ "content": [{ "type": "text", "text": serde_json::to_string(&items).unwrap_or_default() }] }),
    )
}

fn handle_thing_atomic_write(
    state: &AppState,
    tool_name: &str,
    args: &Value,
    db_path: &str,
) -> Result<Value, AppError> {
    let request: thingd::AtomicWriteRequest = serde_json::from_value(args.clone())
        .map_err(|_| AppError::bad_request("Invalid atomic write request"))?;
    if tool_name == "thing_atomic_write" {
        for collection in request
            .writes
            .iter()
            .map(|write| &write.collection)
            .chain(request.deletes.iter().map(|delete| &delete.key.collection))
        {
            assert_object_write_allowed(collection)?;
        }
    }
    if !state.mcp_config.collection_allowlist.is_empty()
        && request
            .writes
            .iter()
            .map(|write| &write.collection)
            .chain(request.deletes.iter().map(|delete| &delete.key.collection))
            .any(|collection| !state.mcp_config.collection_allowlist.contains(collection))
    {
        return Err(AppError::bad_request("Collection is not in the allowlist"));
    }
    let config = thingd::ReplicationConfig {
        source_id: state.sync_config.source_id.clone(),
        role: thingd::ReplicationRole::Source,
        collections: state.sync_config.collections.clone(),
    };
    let engine = state.pool.get_reader(db_path);
    let mut guard = engine.lock();
    let result = guard.execute_atomic_write_with_replication(request, Some(&config))?;
    for event in &result.events {
        state.pool.notify_events(db_path, &event.stream);
    }
    emit_audit_event(state, &mut guard, tool_name, args, "success");
    Ok(
        json!({"content": [{"type": "text", "text": serde_json::to_string(&result).unwrap_or_default()}]}),
    )
}

fn handle_thing_objects_put_batch(
    state: &AppState,
    tool_name: &str,
    args: &Value,
    db_path: &str,
) -> Result<Value, AppError> {
    let e = state.pool.get_reader(db_path);
    let mut g = e.lock();
    let collection = arg_str(args, "collection");
    assert_object_write_allowed(&collection)?;
    let objects = args
        .get("objects")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if objects.is_empty() || objects.len() > 1000 {
        return Err(AppError::bad_request(
            "objects must contain between 1 and 1000 items",
        ));
    }
    let memory_objects: Vec<thingd::MemoryObject> = objects
        .iter()
        .map(|obj| {
            let id = obj.get("id").and_then(|v| v.as_str()).unwrap_or("new");
            thingd::MemoryObject::new(collection.clone(), id.to_string(), obj.to_string())
        })
        .collect();
    let results = g.put_objects_batch(memory_objects)?;
    emit_audit_event(state, &mut g, tool_name, args, "success");
    Ok(
        json!({ "content": [{ "type": "text", "text": serde_json::to_string(&results).unwrap_or_default() }] }),
    )
}

fn handle_thing_objects_delete_batch(
    state: &AppState,
    tool_name: &str,
    args: &Value,
    db_path: &str,
) -> Result<Value, AppError> {
    let e = state.pool.get_reader(db_path);
    let mut g = e.lock();
    let collection = arg_str(args, "collection");
    assert_object_write_allowed(&collection)?;
    let ids = args
        .get("ids")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if ids.is_empty() || ids.len() > 1000 {
        return Err(AppError::bad_request(
            "ids must contain between 1 and 1000 items",
        ));
    }
    let keys: Vec<(String, String)> = ids
        .iter()
        .filter_map(|v| v.as_str().map(|s| (collection.clone(), s.to_string())))
        .collect();
    let deleted = g.delete_objects_batch(&keys)?;
    emit_audit_event(state, &mut g, tool_name, args, "success");
    Ok(json!({ "content": [{ "type": "text", "text": format!("{deleted}") }] }))
}

fn handle_thing_objects_get_batch(
    state: &AppState,
    _tool_name: &str,
    args: &Value,
    db_path: &str,
) -> Result<Value, AppError> {
    let e = state.pool.get_reader(db_path);
    let g = e.lock();
    let collection = arg_str(args, "collection");
    let ids = args
        .get("ids")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if ids.is_empty() || ids.len() > 1000 {
        return Err(AppError::bad_request(
            "ids must contain between 1 and 1000 items",
        ));
    }
    let id_strings: Vec<String> = ids
        .iter()
        .filter_map(|v| v.as_str().map(String::from))
        .collect();
    let results = g.get_objects_batch(&collection, &id_strings)?;
    Ok(
        json!({ "content": [{ "type": "text", "text": serde_json::to_string(&results).unwrap_or_default() }] }),
    )
}

// ─── Event tools ─────────────────────────────────────────────────

fn handle_thing_events_append(
    state: &AppState,
    tool_name: &str,
    args: &Value,
    db_path: &str,
) -> Result<Value, AppError> {
    let e = state.pool.get_reader(db_path);
    let mut g = e.lock();
    let stream = arg_str(args, "stream");

    // Prevent direct writes to the protected audit stream
    if g.is_protected_stream(&stream) {
        return Err(AppError::bad_request(format!(
            "Stream '{stream}' is protected and cannot be written to directly"
        )));
    }

    let event = args.get("event").cloned().unwrap_or(json!({}));
    let event_type = event
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("event");
    let idempotency_key = event
        .get("idempotencyKey")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let mut memory_event = thingd::MemoryEvent::new(stream, event_type, event.to_string());
    if !idempotency_key.is_empty() {
        memory_event.idempotency_key = idempotency_key.to_string();
    }
    let r = g.append_event(memory_event)?;
    state.pool.notify_events(db_path, &r.stream);
    emit_audit_event(state, &mut g, tool_name, args, "success");
    Ok(json!({ "content": [{ "type": "text", "text": stored_event_json(&r).to_string() }] }))
}

fn stored_event_json(event: &thingd::MemoryEvent) -> Value {
    let mut stored = serde_json::from_str::<Value>(&event.body)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    stored.insert("id".into(), json!(event.sequence.to_string()));
    stored.insert("stream".into(), json!(event.stream));
    stored.insert("type".into(), json!(event.event_type));
    stored.insert("sequence".into(), json!(event.sequence));
    stored.insert("createdAt".into(), json!(event.created_at));
    if !event.idempotency_key.is_empty() {
        stored.insert("idempotencyKey".into(), json!(event.idempotency_key));
    }
    Value::Object(stored)
}

fn handle_thing_events_list(
    state: &AppState,
    _tool_name: &str,
    args: &Value,
    db_path: &str,
) -> Result<Value, AppError> {
    let e = state.pool.get_reader(db_path);
    let g = e.lock();
    let stream = arg_str(args, "stream");
    let stream_opt = if stream.is_empty() {
        None
    } else {
        Some(stream.as_str())
    };
    let opts = thingd::ListEventsOptions {
        from_sequence: arg_u64(args, "fromSequence"),
        limit: arg_u64(args, "limit"),
        since: args.get("since").and_then(|v| v.as_str()).map(String::from),
    };
    let events = g.list_events(stream_opt, opts)?;
    let events: Vec<Value> = events.iter().map(stored_event_json).collect();
    Ok(
        json!({ "content": [{ "type": "text", "text": serde_json::to_string(&events).unwrap_or_default() }] }),
    )
}

fn handle_thing_events_page(
    state: &AppState,
    _tool_name: &str,
    args: &Value,
    db_path: &str,
) -> Result<Value, AppError> {
    let stream = arg_str(args, "stream");
    if stream.is_empty() {
        return Err(AppError::bad_request(
            "stream is required for event pagination",
        ));
    }
    let engine = state.pool.get_reader(db_path);
    let guard = engine.lock();
    let page = guard.list_events_page(
        &stream,
        thingd::ListEventsPageOptions {
            cursor: args
                .get("cursor")
                .and_then(Value::as_str)
                .map(str::to_string),
            limit: arg_u64(args, "limit"),
            since: args
                .get("since")
                .and_then(Value::as_str)
                .map(str::to_string),
        },
    )?;
    let payload = json!({
        "events": page.events.iter().map(stored_event_json).collect::<Vec<_>>(),
        "nextCursor": page.next_cursor,
        "hasMore": page.has_more,
    });
    Ok(json!({
        "content": [{ "type": "text", "text": payload.to_string() }]
    }))
}

// ─── Queue tools ─────────────────────────────────────────────────

fn handle_thing_queue_push(
    state: &AppState,
    tool_name: &str,
    args: &Value,
    db_path: &str,
) -> Result<Value, AppError> {
    let e = state.pool.get_reader(db_path);
    let mut g = e.lock();
    let queue = arg_str(args, "queue");
    let payload = args.get("payload").cloned().unwrap_or(json!({}));
    let max_attempts = args
        .get("maxAttempts")
        .and_then(serde_json::Value::as_u64)
        .map_or(3, |v| v.min(100)) as u32;
    let job_id = arg_str(args, "idempotencyKey");
    let job_id = if job_id.is_empty() {
        uuid::Uuid::new_v4().to_string()
    } else {
        job_id
    };
    let mut job = thingd::QueueJob::new(&queue, job_id, payload.to_string(), max_attempts);
    if let Some(delay) = args.get("delayMs").and_then(serde_json::Value::as_u64)
        && delay > 0
    {
        job = job.delay_by_ms(delay);
    }
    if let Some(priority) = args.get("priority").and_then(serde_json::Value::as_i64) {
        job = job.with_priority(i32::try_from(priority).unwrap_or(i32::MAX));
    }
    let result = g.push_job(job)?;
    emit_audit_event(state, &mut g, tool_name, args, "success");
    Ok(
        json!({ "content": [{ "type": "text", "text": serde_json::to_string(&result).unwrap_or_default() }] }),
    )
}

fn handle_thing_queue_claim(
    state: &AppState,
    tool_name: &str,
    args: &Value,
    db_path: &str,
) -> Result<Value, AppError> {
    let e = state.pool.get_reader(db_path);
    let mut g = e.lock();
    let queue = arg_str(args, "queue");
    let opts = thingd::QueueClaimOptions {
        lease_ms: args
            .get("leaseMs")
            .and_then(serde_json::Value::as_u64)
            .map_or(30000, |v| v.min(86_400_000)),
    };
    match g.claim_job_with_options(&queue, opts)? {
        Some(job) => {
            emit_audit_event(state, &mut g, tool_name, args, "success");
            Ok(
                json!({ "content": [{ "type": "text", "text": serde_json::to_string(&job).unwrap_or_default() }] }),
            )
        },
        None => Ok(json!({ "content": [{ "type": "text", "text": "null" }] })),
    }
}

fn handle_thing_queue_claim_batch(
    state: &AppState,
    tool_name: &str,
    args: &Value,
    db_path: &str,
) -> Result<Value, AppError> {
    let queue = arg_str(args, "queue");
    let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(100);
    if limit > thingd::MAX_QUEUE_BATCH_ITEMS as u64 {
        return Err(AppError::bad_request(format!(
            "Queue batch limit cannot exceed {}",
            thingd::MAX_QUEUE_BATCH_ITEMS
        )));
    }
    let options = thingd::QueueClaimOptions {
        lease_ms: args
            .get("leaseMs")
            .and_then(Value::as_u64)
            .map_or(30_000, |value| value.min(86_400_000)),
    };
    let engine = state.pool.get_reader(db_path);
    let mut engine = engine.lock();
    let jobs = engine.claim_jobs_with_options(&queue, options, limit as usize)?;
    emit_audit_event(state, &mut engine, tool_name, args, "success");
    Ok(json!({
        "content": [{
            "type": "text",
            "text": serde_json::to_string(&jobs).unwrap_or_default()
        }]
    }))
}

fn handle_thing_queue_ack(
    state: &AppState,
    tool_name: &str,
    args: &Value,
    db_path: &str,
) -> Result<Value, AppError> {
    let e = state.pool.get_reader(db_path);
    let mut g = e.lock();
    let queue = arg_str(args, "queue");
    let id = arg_str(args, "id");
    let result = match args.get("leaseId") {
        None => g.ack_job(&queue, &id),
        Some(Value::String(lease)) if !lease.is_empty() => g.ack_job_with_lease(&queue, &id, lease),
        Some(_) => return Err(AppError::bad_request("Invalid leaseId")),
    };
    match result? {
        Some(job) => {
            emit_audit_event(state, &mut g, tool_name, args, "success");
            Ok(
                json!({ "content": [{ "type": "text", "text": serde_json::to_string(&job).unwrap_or_default() }] }),
            )
        },
        None => {
            Ok(json!({ "content": [{ "type": "text", "text": "Ack failed" }], "isError": true }))
        },
    }
}

fn handle_thing_queue_ack_batch(
    state: &AppState,
    tool_name: &str,
    args: &Value,
    db_path: &str,
) -> Result<Value, AppError> {
    let queue = arg_str(args, "queue");
    let ids = args
        .get("ids")
        .and_then(Value::as_array)
        .ok_or_else(|| AppError::bad_request("Missing or invalid ids"))?
        .iter()
        .map(|value| {
            value
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| AppError::bad_request("ids must contain only strings"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    if ids.len() > thingd::MAX_QUEUE_BATCH_ITEMS {
        return Err(AppError::bad_request(format!(
            "Queue ack batch cannot exceed {} job IDs",
            thingd::MAX_QUEUE_BATCH_ITEMS
        )));
    }
    let engine = state.pool.get_writer(db_path);
    let mut engine = engine.lock();
    let jobs = engine.ack_jobs(&queue, &ids)?;
    emit_audit_event(state, &mut engine, tool_name, args, "success");
    Ok(json!({
        "content": [{
            "type": "text",
            "text": serde_json::to_string(&jobs).unwrap_or_default()
        }]
    }))
}

fn handle_thing_queue_nack(
    state: &AppState,
    tool_name: &str,
    args: &Value,
    db_path: &str,
) -> Result<Value, AppError> {
    let e = state.pool.get_reader(db_path);
    let mut g = e.lock();
    let queue = arg_str(args, "queue");
    let id = arg_str(args, "id");
    let opts = thingd::QueueNackOptions {
        delay_ms: args
            .get("delayMs")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0),
        error: arg_str(args, "error"),
    };
    let result = match args.get("leaseId") {
        None => g.nack_job_with_options(&queue, &id, opts),
        Some(Value::String(lease)) if !lease.is_empty() => {
            g.nack_job_with_lease(&queue, &id, lease, opts)
        },
        Some(_) => return Err(AppError::bad_request("Invalid leaseId")),
    };
    match result? {
        Some(job) => {
            emit_audit_event(state, &mut g, tool_name, args, "success");
            Ok(
                json!({ "content": [{ "type": "text", "text": serde_json::to_string(&job).unwrap_or_default() }] }),
            )
        },
        None => {
            Ok(json!({ "content": [{ "type": "text", "text": "Nack failed" }], "isError": true }))
        },
    }
}

fn handle_thing_queue_list(
    state: &AppState,
    _tool_name: &str,
    args: &Value,
    db_path: &str,
) -> Result<Value, AppError> {
    let e = state.pool.get_reader(db_path);
    let g = e.lock();
    let queue = arg_str(args, "queue");
    let jobs = g.list_jobs(&queue)?;
    Ok(
        json!({ "content": [{ "type": "text", "text": serde_json::to_string(&jobs).unwrap_or_default() }] }),
    )
}

fn handle_thing_queue_dead(
    state: &AppState,
    _tool_name: &str,
    args: &Value,
    db_path: &str,
) -> Result<Value, AppError> {
    let e = state.pool.get_reader(db_path);
    let g = e.lock();
    let queue = arg_str(args, "queue");
    let jobs = g.list_dead_jobs(&queue)?;
    Ok(
        json!({ "content": [{ "type": "text", "text": serde_json::to_string(&jobs).unwrap_or_default() }] }),
    )
}

// ─── Count tools ─────────────────────────────────────────────────

fn handle_thing_count_objects(
    state: &AppState,
    _tool_name: &str,
    _args: &Value,
    db_path: &str,
) -> Result<Value, AppError> {
    let e = state.pool.get_reader(db_path);
    let g = e.lock();
    let count = if state.mcp_config.collection_allowlist.is_empty() {
        g.count_objects()?
    } else {
        let mut count = 0u64;
        for collection in &state.mcp_config.collection_allowlist {
            count = count.saturating_add(g.count_objects_in_collection(collection)?);
        }
        count
    };
    Ok(json!({ "content": [{ "type": "text", "text": count.to_string() }] }))
}

fn handle_thing_count_objects_in_collection(
    state: &AppState,
    _tool_name: &str,
    args: &Value,
    db_path: &str,
) -> Result<Value, AppError> {
    let collection = args["collection"]
        .as_str()
        .ok_or_else(|| AppError::bad_request("collection is required"))?;
    let e = state.pool.get_reader(db_path);
    let g = e.lock();
    let count = g.count_objects_in_collection(collection)?;
    Ok(json!({ "content": [{ "type": "text", "text": count.to_string() }] }))
}

fn handle_thing_count_events(
    state: &AppState,
    _tool_name: &str,
    _args: &Value,
    db_path: &str,
) -> Result<Value, AppError> {
    let e = state.pool.get_reader(db_path);
    let g = e.lock();
    let count = g.count_events()?;
    Ok(json!({ "content": [{ "type": "text", "text": count.to_string() }] }))
}

fn handle_thing_count_active_jobs(
    state: &AppState,
    _tool_name: &str,
    _args: &Value,
    db_path: &str,
) -> Result<Value, AppError> {
    let e = state.pool.get_reader(db_path);
    let g = e.lock();
    let queues = g.list_queues()?;
    let mut count: u64 = 0;
    for q in &queues {
        let jobs = g.list_jobs(q)?;
        count += jobs.len() as u64;
    }
    Ok(json!({ "content": [{ "type": "text", "text": count.to_string() }] }))
}

fn handle_thing_count_dead_jobs(
    state: &AppState,
    _tool_name: &str,
    _args: &Value,
    db_path: &str,
) -> Result<Value, AppError> {
    let e = state.pool.get_reader(db_path);
    let g = e.lock();
    let queues = g.list_queues()?;
    let mut count: u64 = 0;
    for q in &queues {
        let jobs = g.list_dead_jobs(q)?;
        count += jobs.len() as u64;
    }
    Ok(json!({ "content": [{ "type": "text", "text": count.to_string() }] }))
}

// ─── Discovery tools ─────────────────────────────────────────────

fn handle_thing_list_collections(
    state: &AppState,
    _tool_name: &str,
    _args: &Value,
    db_path: &str,
) -> Result<Value, AppError> {
    let e = state.pool.get_reader(db_path);
    let g = e.lock();
    let mut collections = g.list_collections()?;
    if !state.mcp_config.collection_allowlist.is_empty() {
        collections.retain(|collection| state.mcp_config.collection_allowlist.contains(collection));
    }
    Ok(
        json!({ "content": [{ "type": "text", "text": serde_json::to_string(&collections).unwrap_or_default() }] }),
    )
}

fn handle_thing_list_streams(
    state: &AppState,
    _tool_name: &str,
    _args: &Value,
    db_path: &str,
) -> Result<Value, AppError> {
    let e = state.pool.get_reader(db_path);
    let g = e.lock();
    let streams = g.list_streams()?;
    Ok(
        json!({ "content": [{ "type": "text", "text": serde_json::to_string(&streams).unwrap_or_default() }] }),
    )
}

fn handle_thing_list_queues(
    state: &AppState,
    _tool_name: &str,
    _args: &Value,
    db_path: &str,
) -> Result<Value, AppError> {
    let e = state.pool.get_reader(db_path);
    let g = e.lock();
    let queues = g.list_queues()?;
    Ok(
        json!({ "content": [{ "type": "text", "text": serde_json::to_string(&queues).unwrap_or_default() }] }),
    )
}

fn handle_thing_create_index(
    state: &AppState,
    _tool_name: &str,
    args: &Value,
    db_path: &str,
) -> Result<Value, AppError> {
    let collection = args["collection"]
        .as_str()
        .ok_or_else(|| AppError::bad_request("collection is required"))?;
    let field = args["field"]
        .as_str()
        .ok_or_else(|| AppError::bad_request("field is required"))?;
    let unique = args["unique"].as_bool().unwrap_or(false);
    let e = state.pool.get_writer(db_path);
    let mut g = e.lock();
    g.create_index_definition(thingd::IndexDefinition {
        collection: collection.to_string(),
        field: field.to_string(),
        unique,
    })?;
    Ok(json!({ "content": [{ "type": "text", "text": "{\"created\":true}" }] }))
}

fn handle_thing_delete_index(
    state: &AppState,
    _tool_name: &str,
    args: &Value,
    db_path: &str,
) -> Result<Value, AppError> {
    let collection = args["collection"]
        .as_str()
        .ok_or_else(|| AppError::bad_request("collection is required"))?;
    let field = args["field"]
        .as_str()
        .ok_or_else(|| AppError::bad_request("field is required"))?;
    let e = state.pool.get_writer(db_path);
    let mut g = e.lock();
    let deleted = g.delete_index(collection, field)?;
    Ok(
        json!({ "content": [{ "type": "text", "text": serde_json::json!({ "deleted": deleted }).to_string() }] }),
    )
}

fn handle_thing_list_indexes(
    state: &AppState,
    _tool_name: &str,
    _args: &Value,
    db_path: &str,
) -> Result<Value, AppError> {
    let e = state.pool.get_writer(db_path);
    let g = e.lock();
    let mut indexes = g.list_indexes()?;
    if !state.mcp_config.collection_allowlist.is_empty() {
        indexes
            .retain(|(collection, _)| state.mcp_config.collection_allowlist.contains(collection));
    }
    Ok(
        json!({ "content": [{ "type": "text", "text": serde_json::to_string(&indexes).unwrap_or_default() }] }),
    )
}

// ─── Link tools ──────────────────────────────────────────────────

fn handle_thing_link_create(
    state: &AppState,
    tool_name: &str,
    args: &Value,
    db_path: &str,
) -> Result<Value, AppError> {
    let e = state.pool.get_reader(db_path);
    let mut g = e.lock();
    let from_ref = arg_str(args, "fromRef");
    let link_type = arg_str(args, "linkType");
    let to_ref = arg_str(args, "toRef");
    let mut link = thingd::Link::new(&from_ref, &link_type, &to_ref);
    if let Some(w) = arg_f64(args, "weight") {
        link.weight = Some(w);
    }
    link.metadata_json = arg_str(args, "metadataJson");
    let r = g.create_link(link)?;
    emit_audit_event(state, &mut g, tool_name, args, "success");
    Ok(
        json!({ "content": [{ "type": "text", "text": serde_json::to_string(&r).unwrap_or_default() }] }),
    )
}

fn handle_thing_link_get(
    state: &AppState,
    _tool_name: &str,
    args: &Value,
    db_path: &str,
) -> Result<Value, AppError> {
    let e = state.pool.get_reader(db_path);
    let g = e.lock();
    let id = arg_str(args, "id");
    match g.get_link(&id)? {
        Some(l) => Ok(
            json!({ "content": [{ "type": "text", "text": serde_json::to_string(&l).unwrap_or_default() }] }),
        ),
        None => Ok(
            json!({ "content": [{ "type": "text", "text": "Link not found" }], "isError": true }),
        ),
    }
}

fn handle_thing_link_delete(
    state: &AppState,
    tool_name: &str,
    args: &Value,
    db_path: &str,
) -> Result<Value, AppError> {
    let e = state.pool.get_reader(db_path);
    let mut g = e.lock();
    let id = arg_str(args, "id");
    let deleted = g.delete_link(&id)?;
    emit_audit_event(state, &mut g, tool_name, args, "success");
    Ok(json!({ "content": [{ "type": "text", "text": format!("Deleted: {deleted}") }] }))
}

fn handle_thing_link_neighbors(
    state: &AppState,
    _tool_name: &str,
    args: &Value,
    db_path: &str,
) -> Result<Value, AppError> {
    let e = state.pool.get_reader(db_path);
    let g = e.lock();
    let reference = arg_str(args, "reference");
    let dir_str = args
        .get("direction")
        .and_then(|v| v.as_str())
        .unwrap_or("Both");
    let direction = match dir_str {
        "Outgoing" => thingd::LinkDirection::Outgoing,
        "Incoming" => thingd::LinkDirection::Incoming,
        _ => thingd::LinkDirection::Both,
    };
    let opts = thingd::LinkQueryOptions {
        link_type: args
            .get("linkType")
            .and_then(|v| v.as_str())
            .map(String::from),
        limit: arg_usize(args, "limit"),
    };
    let links = g.get_neighbors(&reference, direction, opts)?;
    Ok(
        json!({ "content": [{ "type": "text", "text": serde_json::to_string(&links).unwrap_or_default() }] }),
    )
}

fn handle_thing_link_count(
    state: &AppState,
    _tool_name: &str,
    _args: &Value,
    db_path: &str,
) -> Result<Value, AppError> {
    let e = state.pool.get_reader(db_path);
    let g = e.lock();
    let count = g.count_links()?;
    Ok(json!({ "content": [{ "type": "text", "text": count.to_string() }] }))
}

fn handle_thing_schema(
    state: &AppState,
    _tool_name: &str,
    args: &Value,
    db_path: &str,
) -> Result<Value, AppError> {
    let collection = args.get("collection").and_then(|v| v.as_str());
    if !state.mcp_config.collection_allowlist.is_empty()
        && let Some(name) = collection
        && !state
            .mcp_config
            .collection_allowlist
            .iter()
            .any(|allowed| allowed == name)
    {
        return Err(AppError::bad_request(format!(
            "Collection '{name}' is not in the allowlist"
        )));
    }
    let e = state.pool.get_reader(db_path);
    let g = e.lock();
    let mut schemas = g
        .schema(collection, &thingd::SchemaOptions::default())
        .map_err(|e| AppError::internal(e.to_string()))?;
    if !state.mcp_config.collection_allowlist.is_empty() {
        schemas.retain(|schema| {
            state
                .mcp_config
                .collection_allowlist
                .iter()
                .any(|allowed| allowed == &schema.name)
        });
    }
    Ok(
        json!({ "content": [{ "type": "text", "text": serde_json::to_string(&schemas).unwrap_or_default() }] }),
    )
}

fn handle_thing_schema_validate(
    _state: &AppState,
    _tool_name: &str,
    args: &Value,
    _db_path: &str,
) -> Result<Value, AppError> {
    let source = args.get("source").and_then(Value::as_str).unwrap_or("");
    if source.trim().is_empty() {
        return Err(AppError::bad_request("Missing schema source"));
    }
    let schema =
        thingd_schema::parse(source).map_err(|error| AppError::bad_request(error.to_string()))?;
    let hash = schema
        .hash()
        .map_err(|error| AppError::internal(error.to_string()))?;
    Ok(
        json!({ "content": [{ "type": "text", "text": serde_json::to_string(&json!({ "schema": schema, "hash": hash })).unwrap_or_default() }] }),
    )
}

fn handle_thing_migrations(
    state: &AppState,
    _tool_name: &str,
    _args: &Value,
    db_path: &str,
) -> Result<Value, AppError> {
    let e = state.pool.get_reader(db_path);
    let g = e.lock();
    let migrations = g
        .list_migrations()
        .map_err(|error| AppError::internal(error.to_string()))?;
    Ok(
        json!({ "content": [{ "type": "text", "text": serde_json::to_string(&migrations).unwrap_or_default() }] }),
    )
}

async fn handle_thing_nlq_async(
    state: &AppState,
    args: &Value,
    db_path: &str,
) -> Result<Value, AppError> {
    if !state.nlq_config.enabled {
        return Ok(json!({
            "content": [{ "type": "text", "text": "NLQ is not enabled. Set --nlq-model to enable." }],
            "isError": true
        }));
    }

    let question = args.get("question").and_then(|v| v.as_str()).unwrap_or("");

    if question.is_empty() {
        return Ok(json!({
            "content": [{ "type": "text", "text": "Missing 'question' parameter" }],
            "isError": true
        }));
    }

    let collection = args.get("collection").and_then(|v| v.as_str());

    let result = crate::nlq::execute_nlq(
        &state.pool,
        db_path,
        &state.nlq_config,
        question,
        collection,
        &state.mcp_config.collection_allowlist,
    )
    .await;

    match result {
        Ok(nlq_result) => Ok(json!({
            "content": [{ "type": "text", "text": serde_json::to_string(&nlq_result).unwrap_or_default() }]
        })),
        Err(e) => Ok(json!({
            "content": [{ "type": "text", "text": e }],
            "isError": true
        })),
    }
}

fn handle_thing_nlq(
    _state: &AppState,
    _tool_name: &str,
    _args: &Value,
    _db_path: &str,
) -> Result<Value, AppError> {
    Err(AppError::internal(
        "thing_nlq must be dispatched asynchronously",
    ))
}

fn handle_thing_aggregate(
    state: &AppState,
    _tool_name: &str,
    args: &Value,
    db_path: &str,
) -> Result<Value, AppError> {
    let e = state.pool.get_reader(db_path);
    let g = e.lock();
    let collection = arg_str(args, "collection");
    let function_str = arg_str(args, "function");
    let function = match function_str.as_str() {
        "sum" => thingd::AggregateFunction::Sum,
        "avg" => thingd::AggregateFunction::Avg,
        "min" => thingd::AggregateFunction::Min,
        "max" => thingd::AggregateFunction::Max,
        _ => thingd::AggregateFunction::Count,
    };
    let field = args.get("field").and_then(|v| v.as_str()).map(String::from);
    let group_by = args
        .get("groupBy")
        .and_then(|v| v.as_str())
        .map(String::from);
    let filter = args
        .get("filter")
        .and_then(|v| v.as_object())
        .map(|obj| {
            obj.iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let opts = thingd::AggregateOptions {
        function,
        field,
        filter,
        group_by,
    };

    let result = g.aggregate(&collection, &opts)?;
    Ok(
        json!({ "content": [{ "type": "text", "text": serde_json::to_string(&result).unwrap_or_default() }] }),
    )
}

fn handle_thing_timeseries(
    state: &AppState,
    _tool_name: &str,
    args: &Value,
    db_path: &str,
) -> Result<Value, AppError> {
    let e = state.pool.get_reader(db_path);
    let g = e.lock();
    let collection = arg_str(args, "collection");
    let function_str = arg_str(args, "function");
    let function = match function_str.as_str() {
        "sum" => thingd::AggregateFunction::Sum,
        "avg" => thingd::AggregateFunction::Avg,
        "min" => thingd::AggregateFunction::Min,
        "max" => thingd::AggregateFunction::Max,
        _ => thingd::AggregateFunction::Count,
    };
    let bucket_str = arg_str(args, "bucket");
    let bucket = match bucket_str.as_str() {
        "hour" => thingd::TimeBucket::Hour,
        "week" => thingd::TimeBucket::Week,
        "month" => thingd::TimeBucket::Month,
        _ => thingd::TimeBucket::Day,
    };
    let field = args.get("field").and_then(|v| v.as_str()).map(String::from);
    let filter = args
        .get("filter")
        .and_then(|v| v.as_object())
        .map(|obj| {
            obj.iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let from = args.get("from").and_then(|v| v.as_str()).map(String::from);
    let to = args.get("to").and_then(|v| v.as_str()).map(String::from);

    let opts = thingd::TimeSeriesOptions {
        function,
        bucket,
        field,
        filter,
        from,
        to,
    };

    let result = g.timeseries(&collection, &opts)?;
    Ok(
        json!({ "content": [{ "type": "text", "text": serde_json::to_string(&result).unwrap_or_default() }] }),
    )
}

// ─── Vector Search ─────────────────────────────────────────────

fn handle_thing_vector_search(
    state: &AppState,
    _tool_name: &str,
    args: &Value,
    db_path: &str,
) -> Result<Value, AppError> {
    let e = state.pool.get_reader(db_path);
    let g = e.lock();
    let collection = arg_str(args, "collection");

    let query_vector: Vec<f32> = args
        .get("vector")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .map(|v| {
                    v.as_f64()
                        .map(|f| f as f32)
                        .ok_or_else(|| AppError::bad_request("'vector' must contain only numbers"))
                })
                .collect::<Result<Vec<_>, _>>()
        })
        .ok_or_else(|| {
            AppError::bad_request("Missing or invalid 'vector' (expected array of numbers)")
        })??;

    let top_k = arg_usize(args, "topK");
    let filter = args.get("filter").cloned();

    let opts = thingd::VectorSearchOptions { top_k, filter };
    let hits = g.vector_search(&collection, &query_vector, opts)?;
    Ok(
        json!({ "content": [{ "type": "text", "text": serde_json::to_string(&hits).unwrap_or_default() }] }),
    )
}

type ToolHandler = fn(&AppState, &str, &Value, &str) -> Result<Value, AppError>;

struct ToolEntry {
    name: &'static str,
    description: &'static str,
    properties: Value,
    required: &'static [&'static str],
    handler: ToolHandler,
    is_write: bool,
    destructive: bool,
    needs_collection: bool,
}

fn all_tool_defs() -> Vec<Value> {
    ALL_TOOLS.iter().map(tool_def).collect()
}

static ALL_TOOLS: LazyLock<Vec<ToolEntry>> = LazyLock::new(|| {
    vec![
        ToolEntry {
            name: "thing_handoff_create",
            description: "Save a new local handoff snapshot",
            properties: json!({ "handoff": {
                "type": "object",
                "description": "Local handoff briefing",
                "properties": {
                    "fields": { "type": "object" },
                    "source": { "type": "object", "properties": { "format": { "enum": ["markdown", "text"] }, "text": { "type": "string" } }, "required": ["format", "text"], "additionalProperties": false },
                    "title": { "type": "string", "minLength": 1, "maxLength": 200 },
                    "goal": { "type": "string", "minLength": 1, "maxLength": 12000 },
                    "current_state": { "type": "string", "minLength": 1, "maxLength": 12000 },
                    "done": { "type": "array", "items": { "type": "string" }, "maxItems": 50 },
                    "in_progress": { "type": "array", "items": { "type": "string" }, "maxItems": 50 },
                    "constraints": { "type": "array", "items": { "type": "string" }, "maxItems": 50 },
                    "limitations": { "type": "array", "items": { "type": "string" }, "maxItems": 50 },
                    "provenance": { "type": "object", "properties": { "source": { "type": "string" }, "reference": { "type": "string" } }, "required": ["source"], "additionalProperties": false },
                    "next_steps": { "type": "array", "items": { "type": "string" }, "maxItems": 50 },
                    "open_questions": { "type": "array", "items": { "type": "string" }, "maxItems": 50 },
                    "decisions": { "type": "array", "maxItems": 50, "items": {
                        "type": "object", "properties": { "text": { "type": "string" }, "reason": { "type": "string" }, "rejected": { "type": "array", "items": { "type": "string" }, "maxItems": 50 } },
                        "required": ["text"], "additionalProperties": false
                    }},
                    "items": { "type": "array", "maxItems": 10, "items": {
                        "type": "object", "properties": { "id": { "type": "string" }, "title": { "type": "string" }, "text": { "type": "string" } },
                        "required": ["id", "title", "text"], "additionalProperties": false
                    }}
                },
                "additionalProperties": false
            }}),
            required: &["handoff"],
            handler: handle_handoff,
            is_write: true,
            destructive: false,
            needs_collection: false,
        },
        ToolEntry {
            name: "thing_handoff_get",
            description: "Read a local handoff by ID",
            properties: json!({ "id": str_prop("Handoff ID"), "item_id": str_prop("Optional supporting item ID"), "full": { "type": "boolean", "description": "Return the full record" }, "format": { "enum": ["markdown", "json"] }, "revision": { "type": "integer", "minimum": 1 } }),
            required: &["id"],
            handler: handle_handoff,
            is_write: false,
            destructive: false,
            needs_collection: false,
        },
        ToolEntry {
            name: "thing_handoff_update",
            description: "Replace or restore a handoff using its expected current revision",
            properties: json!({ "id": str_prop("Handoff ID"), "expected_revision": { "type": "integer", "minimum": 1 }, "input": { "type": "object" }, "restore_revision": { "type": "integer", "minimum": 1 } }),
            required: &["id", "expected_revision"],
            handler: handle_handoff,
            is_write: true,
            destructive: true,
            needs_collection: false,
        },
        ToolEntry {
            name: "thing_handoff_search",
            description: "Search supporting items in a handoff",
            properties: json!({ "id": str_prop("Handoff ID"), "query": str_prop("Keyword query") }),
            required: &["id", "query"],
            handler: handle_handoff,
            is_write: false,
            destructive: false,
            needs_collection: false,
        },
        // Object tools (7)
        ToolEntry {
            name: "thing_search",
            description: "Search objects and events using Tantivy BM25",
            properties: json!({ "query": str_prop("Search query"), "collections": arr_prop("Optional collection filter"), "limit": int_prop("Max results (max 100, default 10)"), "filter": obj_prop("Metadata filter") }),
            required: &["query"],
            handler: handle_thing_search,
            is_write: false,
            destructive: false,
            needs_collection: false,
        },
        ToolEntry {
            name: "thing_get",
            description: "Get an object by collection and ID",
            properties: json!({ "collection": str_prop("Collection name"), "id": str_prop("Object ID") }),
            required: &["collection", "id"],
            handler: handle_thing_get,
            is_write: false,
            destructive: false,
            needs_collection: true,
        },
        ToolEntry {
            name: "thing_put",
            description: "Create or update an object",
            properties: json!({ "collection": str_prop("Collection name"), "object": obj_prop("Object data, must include 'id' field"), "expectedVersion": int_prop("Optional expected version for optimistic locking (CAS)"), "actor": str_prop("Who performed the action"), "source": str_prop("Where the action originated") }),
            required: &["collection", "object"],
            handler: handle_thing_put,
            is_write: true,
            destructive: false,
            needs_collection: true,
        },
        ToolEntry {
            name: "thing_delete",
            description: "Delete an object",
            properties: json!({ "collection": str_prop("Collection name"), "id": str_prop("Object ID"), "actor": str_prop("Who performed the action"), "source": str_prop("Where the action originated") }),
            required: &["collection", "id"],
            handler: handle_thing_delete,
            is_write: true,
            destructive: true,
            needs_collection: true,
        },
        ToolEntry {
            name: "thing_objects_list",
            description: "List objects in a collection",
            properties: json!({ "collection": str_prop("Collection name"), "filter": obj_prop("Metadata filter"), "sortBy": obj_prop("Sort options: { field, direction }"), "limit": int_prop("Max results"), "offset": int_prop("Result offset") }),
            required: &["collection"],
            handler: handle_thing_objects_list,
            is_write: false,
            destructive: false,
            needs_collection: true,
        },
        ToolEntry {
            name: "thing_atomic_write",
            description: "Commit conditional object writes, deletions and events atomically",
            properties: json!({"writes": arr_prop("Conditional writes: collection, id, body, expectedVersion"),
                "deletes": arr_prop("Conditional deletes: key and expectedVersion"),
                "events": arr_prop("Events: stream, type, body, optional idempotencyKey")}),
            required: &[],
            handler: handle_thing_atomic_write,
            is_write: true,
            destructive: true,
            needs_collection: false,
        },
        ToolEntry {
            name: "thing_objects_put_batch",
            description: "Batch create or update up to 1000 objects",
            properties: json!({ "collection": str_prop("Collection name"), "objects": arr_prop("Array of objects (1-1000)") }),
            required: &["collection", "objects"],
            handler: handle_thing_objects_put_batch,
            is_write: true,
            destructive: false,
            needs_collection: true,
        },
        ToolEntry {
            name: "thing_objects_delete_batch",
            description: "Batch delete up to 1000 objects by ID",
            properties: json!({ "collection": str_prop("Collection name"), "ids": arr_prop("Array of object IDs (1-1000)") }),
            required: &["collection", "ids"],
            handler: handle_thing_objects_delete_batch,
            is_write: true,
            destructive: true,
            needs_collection: true,
        },
        ToolEntry {
            name: "thing_objects_get_batch",
            description: "Batch read up to 1000 objects by ID",
            properties: json!({ "collection": str_prop("Collection name"), "ids": arr_prop("Array of object IDs (1-1000)") }),
            required: &["collection", "ids"],
            handler: handle_thing_objects_get_batch,
            is_write: false,
            destructive: false,
            needs_collection: true,
        },
        // Event tools (3)
        ToolEntry {
            name: "thing_events_append",
            description: "Append an event to a stream",
            properties: json!({ "stream": str_prop("Stream name"), "event": obj_prop("Event data with 'type' field"), "actor": str_prop("Who performed the action"), "source": str_prop("Where the action originated") }),
            required: &["stream", "event"],
            handler: handle_thing_events_append,
            is_write: true,
            destructive: false,
            needs_collection: false,
        },
        ToolEntry {
            name: "thing_events_list",
            description: "List events in a stream",
            properties: json!({ "stream": str_prop("Optional stream name (lists all if omitted)"), "fromSequence": int_prop("Starting sequence"), "limit": int_prop("Max results"), "since": str_prop("ISO 8601 timestamp to filter from (e.g. 2026-07-17T00:00:00.000Z)") }),
            required: &[],
            handler: handle_thing_events_list,
            is_write: false,
            destructive: false,
            needs_collection: false,
        },
        ToolEntry {
            name: "thing_events_page",
            description: "Read a stable newest-first page from one event stream. Pass the returned cursor to continue the same traversal.",
            properties: json!({ "stream": str_prop("Stream name"), "cursor": str_prop("Opaque cursor from the previous page"), "limit": int_prop("Maximum results (default 100, maximum 1000)"), "since": str_prop("ISO 8601 timestamp filter; keep unchanged while paging") }),
            required: &["stream"],
            handler: handle_thing_events_page,
            is_write: false,
            destructive: false,
            needs_collection: false,
        },
        // Queue tools (8)
        ToolEntry {
            name: "thing_queue_push",
            description: "Push a job to a queue",
            properties: json!({ "queue": str_prop("Queue name"), "payload": obj_prop("Job payload"), "idempotencyKey": str_prop("Idempotency key"), "maxAttempts": int_prop("Max retry attempts (default 3, max 100)"), "delayMs": int_prop("Delay in ms before job is available"), "priority": int_prop("Priority for claim ordering (higher = claimed sooner)"), "actor": str_prop("Who performed the action"), "source": str_prop("Where the action originated") }),
            required: &["queue", "payload"],
            handler: handle_thing_queue_push,
            is_write: true,
            destructive: false,
            needs_collection: false,
        },
        ToolEntry {
            name: "thing_queue_claim",
            description: "Claim a job from a queue",
            properties: json!({ "queue": str_prop("Queue name"), "leaseMs": int_prop("Lease duration in ms (default 30000)"), "actor": str_prop("Who performed the action"), "source": str_prop("Where the action originated") }),
            required: &["queue"],
            handler: handle_thing_queue_claim,
            is_write: true,
            destructive: false,
            needs_collection: false,
        },
        ToolEntry {
            name: "thing_queue_claim_batch",
            description: "Lease up to a bounded number of ready jobs in one atomic batch",
            properties: json!({ "queue": str_prop("Queue name"), "limit": int_prop("Maximum jobs to lease (default 100, maximum 1000)"), "leaseMs": int_prop("Lease duration in ms (default 30000)"), "actor": str_prop("Who performed the action"), "source": str_prop("Where the action originated") }),
            required: &["queue"],
            handler: handle_thing_queue_claim_batch,
            is_write: true,
            destructive: false,
            needs_collection: false,
        },
        ToolEntry {
            name: "thing_queue_ack",
            description: "Acknowledge a job as completed",
            properties: json!({ "queue": str_prop("Queue name"), "id": str_prop("Job ID"), "leaseId": str_prop("Current lease ID"), "actor": str_prop("Who performed the action"), "source": str_prop("Where the action originated") }),
            required: &["queue", "id"],
            handler: handle_thing_queue_ack,
            is_write: true,
            destructive: false,
            needs_collection: false,
        },
        ToolEntry {
            name: "thing_queue_ack_batch",
            description: "Atomically acknowledge a bounded set of leased jobs",
            properties: json!({ "queue": str_prop("Queue name"), "ids": json!({ "type": "array", "items": { "type": "string" }, "description": "Unique IDs of jobs that must all be leased" }), "actor": str_prop("Who performed the action"), "source": str_prop("Where the action originated") }),
            required: &["queue", "ids"],
            handler: handle_thing_queue_ack_batch,
            is_write: true,
            destructive: false,
            needs_collection: false,
        },
        ToolEntry {
            name: "thing_queue_nack",
            description: "Mark a job as failed (retry or dead letter)",
            properties: json!({ "queue": str_prop("Queue name"), "id": str_prop("Job ID"), "leaseId": str_prop("Current lease ID"), "delayMs": int_prop("Retry delay in ms"), "error": str_prop("Error description"), "actor": str_prop("Who performed the action"), "source": str_prop("Where the action originated") }),
            required: &["queue", "id"],
            handler: handle_thing_queue_nack,
            is_write: true,
            destructive: false,
            needs_collection: false,
        },
        ToolEntry {
            name: "thing_queue_list",
            description: "List active jobs in a queue",
            properties: json!({ "queue": str_prop("Queue name") }),
            required: &["queue"],
            handler: handle_thing_queue_list,
            is_write: false,
            destructive: false,
            needs_collection: false,
        },
        ToolEntry {
            name: "thing_queue_dead",
            description: "List dead-letter jobs in a queue",
            properties: json!({ "queue": str_prop("Queue name") }),
            required: &["queue"],
            handler: handle_thing_queue_dead,
            is_write: false,
            destructive: false,
            needs_collection: false,
        },
        // Count tools (5)
        ToolEntry {
            name: "thing_count_objects",
            description: "Count all objects",
            properties: json!({}),
            required: &[],
            handler: handle_thing_count_objects,
            is_write: false,
            destructive: false,
            needs_collection: false,
        },
        ToolEntry {
            name: "thing_count_objects_in_collection",
            description: "Count objects in a specific collection",
            properties: json!({ "collection": str_prop("Collection name") }),
            required: &["collection"],
            handler: handle_thing_count_objects_in_collection,
            is_write: false,
            destructive: false,
            needs_collection: true,
        },
        ToolEntry {
            name: "thing_count_events",
            description: "Count all events",
            properties: json!({}),
            required: &[],
            handler: handle_thing_count_events,
            is_write: false,
            destructive: false,
            needs_collection: false,
        },
        ToolEntry {
            name: "thing_count_active_jobs",
            description: "Count all active (non-dead) queue jobs",
            properties: json!({}),
            required: &[],
            handler: handle_thing_count_active_jobs,
            is_write: false,
            destructive: false,
            needs_collection: false,
        },
        ToolEntry {
            name: "thing_count_dead_jobs",
            description: "Count all dead-letter queue jobs",
            properties: json!({}),
            required: &[],
            handler: handle_thing_count_dead_jobs,
            is_write: false,
            destructive: false,
            needs_collection: false,
        },
        // Discovery tools (3)
        ToolEntry {
            name: "thing_list_collections",
            description: "List all collection names",
            properties: json!({}),
            required: &[],
            handler: handle_thing_list_collections,
            is_write: false,
            destructive: false,
            needs_collection: false,
        },
        ToolEntry {
            name: "thing_list_streams",
            description: "List all stream names",
            properties: json!({}),
            required: &[],
            handler: handle_thing_list_streams,
            is_write: false,
            destructive: false,
            needs_collection: false,
        },
        ToolEntry {
            name: "thing_list_queues",
            description: "List all queue names",
            properties: json!({}),
            required: &[],
            handler: handle_thing_list_queues,
            is_write: false,
            destructive: false,
            needs_collection: false,
        },
        ToolEntry {
            name: "thing_create_index",
            description: "Create a functional index on a JSON body field for a collection",
            properties: json!({ "collection": str_prop("Collection name"), "field": str_prop("JSON body field name to index") }),
            required: &["collection", "field"],
            handler: handle_thing_create_index,
            is_write: true,
            destructive: false,
            needs_collection: true,
        },
        ToolEntry {
            name: "thing_delete_index",
            description: "Delete a custom functional index",
            properties: json!({ "collection": str_prop("Collection name"), "field": str_prop("JSON body field name") }),
            required: &["collection", "field"],
            handler: handle_thing_delete_index,
            is_write: true,
            destructive: true,
            needs_collection: true,
        },
        ToolEntry {
            name: "thing_list_indexes",
            description: "List all custom functional indexes",
            properties: json!({}),
            required: &[],
            handler: handle_thing_list_indexes,
            is_write: false,
            destructive: false,
            needs_collection: false,
        },
        // Link tools (5)
        ToolEntry {
            name: "thing_link_create",
            description: "Create a directed link between two references",
            properties: json!({ "fromRef": str_prop("Source reference"), "linkType": str_prop("Link type label"), "toRef": str_prop("Target reference"), "weight": num_prop("Optional weight 0.0-1.0"), "metadataJson": str_prop("Optional metadata JSON string") }),
            required: &["fromRef", "linkType", "toRef"],
            handler: handle_thing_link_create,
            is_write: true,
            destructive: false,
            needs_collection: false,
        },
        ToolEntry {
            name: "thing_link_get",
            description: "Get a link by ID",
            properties: json!({ "id": str_prop("Link ID") }),
            required: &["id"],
            handler: handle_thing_link_get,
            is_write: false,
            destructive: false,
            needs_collection: false,
        },
        ToolEntry {
            name: "thing_link_delete",
            description: "Delete a link by ID",
            properties: json!({ "id": str_prop("Link ID") }),
            required: &["id"],
            handler: handle_thing_link_delete,
            is_write: true,
            destructive: true,
            needs_collection: false,
        },
        ToolEntry {
            name: "thing_link_neighbors",
            description: "Get neighbor links for a reference",
            properties: json!({ "reference": str_prop("Reference to find neighbors for"), "direction": str_prop("Direction: Outgoing, Incoming, or Both (default)"), "linkType": str_prop("Optional link type filter"), "limit": int_prop("Max results") }),
            required: &["reference"],
            handler: handle_thing_link_neighbors,
            is_write: false,
            destructive: false,
            needs_collection: false,
        },
        ToolEntry {
            name: "thing_link_count",
            description: "Count all links",
            properties: json!({}),
            required: &[],
            handler: handle_thing_link_count,
            is_write: false,
            destructive: false,
            needs_collection: false,
        },
        // Schema tool (1)
        ToolEntry {
            name: "thing_schema",
            description: "Reflect the schema of one or all collections by sampling stored objects. Returns inferred field names, types, and sample values.",
            properties: json!({ "collection": str_prop("Optional collection name (omit for all)") }),
            required: &[],
            handler: handle_thing_schema,
            is_write: false,
            destructive: false,
            needs_collection: false,
        },
        ToolEntry {
            name: "thing_schema_validate",
            description: "Parse and validate schema.thingd source without changing stored data. Returns canonical schema JSON and a stable SHA-256 hash.",
            properties: json!({ "source": str_prop("schema.thingd source") }),
            required: &["source"],
            handler: handle_thing_schema_validate,
            is_write: false,
            destructive: false,
            needs_collection: false,
        },
        ToolEntry {
            name: "thing_migrations",
            description: "List durable schema migration records and their applied hashes.",
            properties: json!({}),
            required: &[],
            handler: handle_thing_migrations,
            is_write: false,
            destructive: false,
            needs_collection: false,
        },
        // NLQ tool (1)
        ToolEntry {
            name: "thing_nlq",
            description: "Ask a natural language question about your data. Infers schema, calls an LLM, and returns structured results.",
            properties: json!({ "question": str_prop("Natural language question about your data"), "collection": str_prop("Optional collection name to scope the query") }),
            required: &["question"],
            handler: handle_thing_nlq,
            is_write: false,
            destructive: false,
            needs_collection: false,
        },
        // Aggregate tools (2)
        ToolEntry {
            name: "thing_aggregate",
            description: "Run aggregate queries on objects in a collection",
            properties: json!({ "collection": str_prop("Collection name"), "function": str_prop("Aggregate function: count, sum, avg, min, or max"), "field": str_prop("Field name for sum/avg/min/max"), "groupBy": str_prop("Optional field to group results by"), "filter": obj_prop("Metadata filter"), "actor": str_prop("Who performed the action"), "source": str_prop("Where the action originated") }),
            required: &["collection", "function"],
            handler: handle_thing_aggregate,
            is_write: false,
            destructive: false,
            needs_collection: true,
        },
        ToolEntry {
            name: "thing_timeseries",
            description: "Run time-series aggregation on objects",
            properties: json!({ "collection": str_prop("Collection name"), "function": str_prop("Aggregate function: count, sum, avg, min, or max"), "bucket": str_prop("Time bucket: hour, day, week, or month"), "field": str_prop("Field name for sum/avg/min/max"), "filter": obj_prop("Metadata filter"), "from": str_prop("Start timestamp (ISO 8601)"), "to": str_prop("End timestamp (ISO 8601)"), "actor": str_prop("Who performed the action"), "source": str_prop("Where the action originated") }),
            required: &["collection", "function", "bucket"],
            handler: handle_thing_timeseries,
            is_write: false,
            destructive: false,
            needs_collection: true,
        },
        // Vector search tool (1)
        ToolEntry {
            name: "thing_vector_search",
            description: "Search objects by vector similarity (cosine similarity)",
            properties: json!({ "collection": str_prop("Collection name"), "vector": arr_prop("Query vector as array of floats (e.g. [0.1, 0.2, 0.3])"), "topK": int_prop("Max results"), "filter": obj_prop("Metadata filter") }),
            required: &["collection", "vector"],
            handler: handle_thing_vector_search,
            is_write: false,
            destructive: false,
            needs_collection: true,
        },
    ]
});

pub(crate) async fn handle_mcp_request(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, AppError> {
    let tenant_id = extract_tenant_id(&headers, &state.tenant_config)?;
    let db_path = state.tenant_config.resolve_db_path(tenant_id.as_deref());
    let method = body.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let id = body.get("id");

    match method {
        "initialize" => Ok(Json(json!({
            "jsonrpc": "2.0",
            "result": {
                "protocolVersion": "2024-11-05",
                "capabilities": { "tools": {}, "resources": {} },
                "serverInfo": { "name": "thingd-server", "version": env!("CARGO_PKG_VERSION") }
            },
            "id": id
        }))),

        "tools/list" => {
            let tools = all_tool_defs();
            Ok(Json(json!({
                "jsonrpc": "2.0",
                "result": { "tools": tools },
                "id": id
            })))
        },

        "tools/call" => {
            let params = body.get("params").cloned().unwrap_or(json!({}));
            let tool_name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let arguments = params.get("arguments").cloned().unwrap_or(json!({}));

            let tool = ALL_TOOLS.iter().find(|t| t.name == tool_name);
            let Some(tool) = tool else {
                return Ok(mcp_error_result(id, &format!("Unknown tool: {tool_name}")));
            };

            // Read-only check for write tools
            if tool.is_write && state.mcp_config.read_only {
                return Ok(mcp_error(id, -32603, "Server is in read-only mode"));
            }
            if tool.is_write && state.sync_config.role == crate::config::SyncRole::Replica {
                return Ok(mcp_error(
                    id,
                    -32603,
                    "This Thingd instance is configured as a replication target",
                ));
            }
            if tool.is_write {
                let status = state.pool.ensure_storage_recovery(&db_path);
                if status.state != "idle" {
                    return Ok(mcp_error(
                        id,
                        -32603,
                        &format!(
                            "storage maintenance is active (state: {}); retry after recovery completes",
                            status.state
                        ),
                    ));
                }
            }

            // Collection allowlist check
            if tool.needs_collection
                && let Some(collection) = arguments.get("collection").and_then(|v| v.as_str())
                && !state.mcp_config.collection_allowlist.is_empty()
                && !state
                    .mcp_config
                    .collection_allowlist
                    .contains(&collection.to_string())
            {
                return Ok(mcp_error(
                    id,
                    -32603,
                    &format!("Collection '{collection}' is not in the allowlist"),
                ));
            }

            let result = if tool_name == "thing_nlq" {
                handle_thing_nlq_async(&state, &arguments, &db_path).await
            } else if tool_name == "thing_search" {
                let permit = match crate::rest::blocking_permit() {
                    Ok(permit) => permit,
                    Err(error) => {
                        return Ok(mcp_search_admission_error(id, &error));
                    },
                };
                let state = Arc::clone(&state);
                let tool_name = tool_name.to_string();
                let arguments = arguments.clone();
                let db_path = db_path.clone();
                let handler = tool.handler;
                match tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    let _completion = BlockingCompletion;
                    handler(&state, &tool_name, &arguments, &db_path)
                })
                .await
                {
                    Ok(result) => result,
                    Err(error) => Err(AppError::internal(format!(
                        "MCP search operation failed: {error}"
                    ))),
                }
            } else {
                (tool.handler)(&state, tool_name, &arguments, &db_path)
            };
            match result {
                Ok(content) => {
                    if tool.is_write
                        && let Err(error) =
                            emit_mcp_replication_change(&state, &db_path, tool_name, &arguments)
                    {
                        tracing::warn!("Failed to append MCP replication change: {error:?}");
                    }
                    Ok(mcp_success(id, content))
                },
                Err(e) => Ok(mcp_error(id, -32603, &sanitize_detail(&e))),
            }
        },

        "ping" => Ok(Json(json!({
            "jsonrpc": "2.0", "result": {}, "id": id
        }))),

        _ => Ok(Json(json!({
            "jsonrpc": "2.0",
            "error": { "code": -32601, "message": "Method not found" },
            "id": id
        }))),
    }
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    use super::*;

    #[test]
    fn test_mcp_search_admission_overload_uses_json_rpc_error_envelope() {
        let id = json!(42);
        let error = AppError::overloaded("blocking worker limit reached; retry shortly");
        let response = mcp_search_admission_error(Some(&id), &error).0;

        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["id"], 42);
        assert_eq!(response["error"]["code"], -32603);
        assert_eq!(
            response["error"]["message"],
            "blocking worker limit reached; retry shortly"
        );
    }
    use crate::config::Config;
    use crate::engine::EnginePool;
    use crate::server::{self, AppState};

    fn test_state() -> Arc<AppState> {
        let config = Config::default();
        Arc::new(AppState {
            pool: Arc::new(EnginePool::new(":memory:".to_string())),
            tenant_config: config.tenant,
            mcp_config: config.mcp,
            auth_token: config.auth.token,
            backup_token: config.auth.backup_token,
            admin_token: config.auth.admin_token,
            backup_root: config.server.backup_root,
            tenant_tokens: config.auth.tenant_tokens,
            auth_verifier: None,
            allow_unauthenticated: true,
            cluster_config: config.cluster,
            nlq_config: config.nlq,
            sync_config: config.sync,
            hardening_config: config.hardening,
        })
    }

    async fn call_mcp_with(state: &Arc<AppState>, body: Value) -> (StatusCode, Value) {
        let app = server::build_router(Arc::clone(state), &Config::default());
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_string(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let collected = response.into_body().collect().await.unwrap_or_default();
        let bytes = collected.to_bytes();
        let value: Value = serde_json::from_slice(&bytes).unwrap_or(json!({}));
        (status, value)
    }

    #[tokio::test]
    async fn test_mcp_initialize() {
        let state = test_state();
        let (_status, result) = call_mcp_with(
            &state,
            json!({ "jsonrpc": "2.0", "method": "initialize", "id": 1 }),
        )
        .await;
        assert_eq!(result["jsonrpc"], "2.0");
        assert!(result["result"]["protocolVersion"].is_string());
        assert_eq!(result["id"], 1);
    }

    #[tokio::test]
    async fn test_sdk_result_contracts() {
        let state = test_state();
        async fn call(state: &Arc<AppState>, name: &str, arguments: Value) -> Value {
            let (status, response) = call_mcp_with(
                state,
                json!({
                    "jsonrpc": "2.0", "method": "tools/call", "id": 1,
                    "params": { "name": name, "arguments": arguments }
                }),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            assert_ne!(response["result"]["isError"], true, "{response}");
            serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap()
        }

        let put = call(
            &state,
            "thing_put",
            json!({"collection":"notes", "object":{"id":"one", "text":"hello"}}),
        )
        .await;
        assert_eq!(put["id"], "one");
        assert_eq!(put["collection"], "notes");
        assert_eq!(put["text"], "hello");
        assert!(put["version"].is_number());
        assert!(put["createdAt"].is_string());
        let list = call(&state, "thing_objects_list", json!({"collection":"notes"})).await;
        assert_eq!(list[0], put);
        let event = call(
            &state,
            "thing_events_append",
            json!({"stream":"activity", "event":{"type":"created", "text":"hello"}}),
        )
        .await;
        assert_eq!(event["stream"], "activity");
        assert_eq!(event["type"], "created");
        assert_eq!(event["text"], "hello");
        assert!(event["sequence"].is_number());
        let event_page = call(
            &state,
            "thing_events_page",
            json!({"stream":"activity", "limit":1}),
        )
        .await;
        assert_eq!(event_page["events"][0]["stream"], "activity");
        assert_eq!(event_page["hasMore"], false);
        assert!(
            call(&state, "thing_queue_claim", json!({"queue":"empty"}))
                .await
                .is_null()
        );
        assert_eq!(
            call(
                &state,
                "thing_delete",
                json!({"collection":"notes", "id":"one"})
            )
            .await,
            json!({"deleted":true})
        );
        assert_eq!(
            call(
                &state,
                "thing_delete",
                json!({"collection":"notes", "id":"one"})
            )
            .await,
            json!({"deleted":false})
        );
    }

    #[tokio::test]
    async fn test_mcp_tools_list() {
        let state = test_state();
        let (_status, result) = call_mcp_with(
            &state,
            json!({ "jsonrpc": "2.0", "method": "tools/list", "id": 1 }),
        )
        .await;
        let tools = result["result"]["tools"].as_array().unwrap();
        assert_eq!(
            tools.len(),
            47,
            "expected 47 MCP tools, got {}",
            tools.len()
        );
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        for expected in &[
            "thing_search",
            "thing_get",
            "thing_put",
            "thing_delete",
            "thing_objects_list",
            "thing_atomic_write",
            "thing_objects_put_batch",
            "thing_objects_delete_batch",
            "thing_objects_get_batch",
            "thing_events_append",
            "thing_events_list",
            "thing_queue_push",
            "thing_queue_claim",
            "thing_queue_claim_batch",
            "thing_queue_ack",
            "thing_queue_ack_batch",
            "thing_queue_nack",
            "thing_queue_list",
            "thing_queue_dead",
            "thing_count_objects",
            "thing_count_objects_in_collection",
            "thing_count_events",
            "thing_count_active_jobs",
            "thing_count_dead_jobs",
            "thing_list_collections",
            "thing_list_streams",
            "thing_list_queues",
            "thing_create_index",
            "thing_delete_index",
            "thing_list_indexes",
            "thing_link_create",
            "thing_link_get",
            "thing_link_delete",
            "thing_link_neighbors",
            "thing_link_count",
            "thing_schema",
            "thing_nlq",
            "thing_aggregate",
            "thing_timeseries",
            "thing_vector_search",
            "thing_handoff_create",
            "thing_handoff_get",
            "thing_handoff_update",
            "thing_handoff_search",
        ] {
            assert!(names.contains(expected), "missing tool: {expected}");
        }
    }

    #[tokio::test]
    async fn test_mcp_tools_call_thing_get_not_found() {
        let state = test_state();
        let (_status, result) = call_mcp_with(
            &state,
            json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_get", "arguments": { "collection": "test", "id": "nonexistent" } }, "id": 1 }),
        ).await;
        assert_eq!(result["result"]["isError"], true);
    }

    #[tokio::test]
    async fn test_mcp_tools_call_thing_put_and_get() {
        let state = test_state();
        let (_status, result) = call_mcp_with(
            &state,
            json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_put", "arguments": { "collection": "test", "object": { "id": "mcp1", "val": 42 } } }, "id": 1 }),
        ).await;
        let stored: Value =
            serde_json::from_str(result["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(stored["id"], "mcp1");

        let (_status, result) = call_mcp_with(
            &state,
            json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_get", "arguments": { "collection": "test", "id": "mcp1" } }, "id": 2 }),
        ).await;
        assert_ne!(result["result"]["isError"], true);
    }

    #[tokio::test]
    async fn test_mcp_write_emits_replication_change() {
        let state = test_state();
        call_mcp_with(
            &state,
            json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_put", "arguments": { "collection": "replicated", "object": { "id": "mcp-repl", "value": 1 } } }, "id": 1 }),
        )
        .await;

        let engine = state.pool.get_reader("");
        let guard = engine.lock();
        let events = guard
            .list_events(
                Some("__thingd:system:replication"),
                thingd::ListEventsOptions::default(),
            )
            .unwrap();
        assert_eq!(events.len(), 1);
        let change: Value = serde_json::from_str(&events[0].body).unwrap();
        assert_eq!(change["operation"], "object.upsert");
        assert_eq!(change["collection"], "replicated");
    }

    #[tokio::test]
    async fn test_mcp_tools_call_thing_search() {
        let state = test_state();
        call_mcp_with(&state, json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_put", "arguments": { "collection": "search_test", "object": { "id": "s1", "text": "hello world" } } }, "id": 1 })).await;
        let (_status, result) = call_mcp_with(&state, json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_search", "arguments": { "query": "hello" } }, "id": 2 })).await;
        assert_ne!(result["result"]["isError"], true);
    }

    #[tokio::test]
    async fn test_mcp_thing_search_applies_metadata_filter_before_limit() {
        let state = test_state();
        for (id, text, tag) in [
            ("excluded", "needle needle needle", "other"),
            ("included", "needle", "wanted"),
        ] {
            call_mcp_with(
                &state,
                json!({
                    "jsonrpc": "2.0",
                    "method": "tools/call",
                    "params": {
                        "name": "thing_put",
                        "arguments": {
                            "collection": "search_test",
                            "object": { "id": id, "text": text, "tag": tag }
                        }
                    },
                    "id": id
                }),
            )
            .await;
        }

        let (_status, result) = call_mcp_with(
            &state,
            json!({
                "jsonrpc": "2.0",
                "method": "tools/call",
                "params": {
                    "name": "thing_search",
                    "arguments": {
                        "query": "needle",
                        "limit": 1,
                        "filter": { "tag": "wanted" }
                    }
                },
                "id": 3
            }),
        )
        .await;
        assert_ne!(result["result"]["isError"], true);
        let text = result["result"]["content"][0]["text"].as_str().unwrap();
        let hits: Vec<Value> = serde_json::from_str(text).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0]["id"], "included");
    }

    #[tokio::test]
    async fn test_handoff_unicode_excerpts_and_shortened_fields() {
        let state = test_state();
        let request = |name: &str, arguments: Value| {
            json!({
                "jsonrpc": "2.0", "method": "tools/call", "id": 1,
                "params": {"name": name, "arguments": arguments}
            })
        };
        let (_, created) = call_mcp_with(&state, request("thing_handoff_create", json!({"handoff": {
            "title":"Long", "goal":"😀".repeat(1001), "current_state":"Ready",
            "done": ["Finished","Finished","Finished","Finished","Finished","Finished"],
            "items":[{"id":"note","title":"Evidence","text": format!("{} needle {}", "a".repeat(500), "b".repeat(400))}]
        }}))).await;
        let record: Value =
            serde_json::from_str(created["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        let (_, brief) = call_mcp_with(
            &state,
            request("thing_handoff_get", json!({"id":record["id"]})),
        )
        .await;
        let brief: Value =
            serde_json::from_str(brief["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(brief["shortened_fields"], json!(["done", "goal"]));
        assert_eq!(brief["goal"], "😀".repeat(1000));
        let (_, hits) = call_mcp_with(
            &state,
            request(
                "thing_handoff_search",
                json!({"id":record["id"],"query":"needle"}),
            ),
        )
        .await;
        let hits: Value =
            serde_json::from_str(hits["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert!(hits[0]["excerpt"].as_str().unwrap().contains("needle"));
        let (_, invalid) = call_mcp_with(
            &state,
            request(
                "thing_handoff_create",
                json!({"handoff": {
                    "title":"Too long","goal":"😀".repeat(12001),"current_state":"Ready"
                }}),
            ),
        )
        .await;
        assert!(invalid.get("error").is_some() || invalid["result"]["isError"] == true);
        for (goal, valid) in [("x".repeat(12000), true), ("x".repeat(12001), false)] {
            let (_, response) = call_mcp_with(
                &state,
                request(
                    "thing_handoff_create",
                    json!({
                        "handoff":{"title":"Boundary","goal":goal,"current_state":"Ready"}
                    }),
                ),
            )
            .await;
            assert_eq!(
                response.get("error").is_none() && response["result"]["isError"] != true,
                valid
            );
        }
        let (_, oversized) = call_mcp_with(&state, request("thing_handoff_create", json!({
            "handoff":{"title":"Large","goal":"Goal","current_state":"Ready","done":vec!["x".repeat(12000); 23]}
        }))).await;
        assert!(oversized.get("error").is_some() || oversized["result"]["isError"] == true);
        let (_, protected) = call_mcp_with(&state, request("thing_put", json!({
            "collection":HANDOFF_COLLECTION,"object":{"id":"corrupt","format":"thingd-handoff/v1","title":"Bad","goal":42,"current_state":"Ready"}
        }))).await;
        assert!(protected.get("error").is_some() || protected["result"]["isError"] == true);
        let (_, corrupt) = call_mcp_with(
            &state,
            request("thing_handoff_get", json!({"id":"corrupt"})),
        )
        .await;
        assert!(corrupt.get("error").is_some() || corrupt["result"]["isError"] == true);
    }

    #[tokio::test]
    #[ignore = "requires built Node CLI and native binding"]
    async fn test_handoff_node_rust_persistent_interoperability() {
        use std::process::Command;
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let dir = std::env::temp_dir().join(format!("thingd-interop-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("database");
        let input = dir.join("handoff.json");
        std::fs::write(&input, r#"{"title":"Node origin","goal":"Transfer","current_state":"Ready","items":[{"id":"note","title":"Evidence","text":"Shared context"}]}"#).unwrap();
        let cli = root.join("packages/thingd-cli/dist/index.js");
        let native = root.join("packages/thingd-native/dist/thingd_native.node");
        let run_node = |args: &[&str]| {
            let out = Command::new("node")
                .arg(&cli)
                .args(args)
                .arg("--path")
                .arg(&db)
                .args(["--driver", "native"])
                .env("THINGD_NATIVE_PATH", &native)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "Node CLI failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            serde_json::from_slice::<Value>(&out.stdout).unwrap()
        };
        let created = run_node(&["handoff", "create", "--file", input.to_str().unwrap()]);
        let mut state = test_state();
        Arc::get_mut(&mut state).unwrap().pool =
            Arc::new(EnginePool::new(db.to_string_lossy().into_owned()));
        let call = |name: &str, arguments: Value| {
            json!({
                "jsonrpc": "2.0", "method": "tools/call", "id": 1,
                "params": {"name": name, "arguments": arguments}
            })
        };
        let (_, read) = call_mcp_with(
            &state,
            call("thing_handoff_get", json!({"id": created["id"]})),
        )
        .await;
        let brief: Value =
            serde_json::from_str(read["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(brief["title"], "Node origin");
        assert!(brief["items"][0].get("text").is_none());
        let (_, item) = call_mcp_with(
            &state,
            call(
                "thing_handoff_get",
                json!({"id": created["id"], "item_id":"note"}),
            ),
        )
        .await;
        let item: Value =
            serde_json::from_str(item["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(item["text"], "Shared context");
        let (_, hits) = call_mcp_with(
            &state,
            call(
                "thing_handoff_search",
                json!({"id": created["id"], "query":"Shared"}),
            ),
        )
        .await;
        let hits: Value =
            serde_json::from_str(hits["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(hits[0]["id"], "note");
        let (_, rust) = call_mcp_with(
            &state,
            call(
                "thing_handoff_create",
                json!({"handoff": {
                    "title": "Rust origin", "goal": "Transfer", "current_state": "Ready",
                    "items": [{"id":"note", "title":"Evidence", "text":"From Rust"}]
                }}),
            ),
        )
        .await;
        let rust_record: Value =
            serde_json::from_str(rust["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        drop(state);
        let node_read = run_node(&[
            "handoff",
            "get",
            rust_record["id"].as_str().unwrap(),
            "--full",
        ]);
        assert_eq!(node_read["items"][0]["text"], "From Rust");
        let node_hits = run_node(&[
            "handoff",
            "search",
            rust_record["id"].as_str().unwrap(),
            "Rust",
        ]);
        assert_eq!(node_hits[0]["id"], "note");
        let markdown = dir.join("handoff.md");
        std::fs::write(
            &markdown,
            "# Checkout\n\n## Goal\nShip\n\n## Next steps\n- Test payment",
        )
        .unwrap();
        let node_context = run_node(&["handoff", "create", "--file", markdown.to_str().unwrap()]);
        let mut state = test_state();
        Arc::get_mut(&mut state).unwrap().pool =
            Arc::new(EnginePool::new(db.to_string_lossy().into_owned()));
        let (_, updated) = call_mcp_with(
            &state,
            call(
                "thing_handoff_update",
                json!({
                    "id": node_context["id"], "expected_revision": 1,
                    "input": {"source": {"format": "text", "text": "Updated by Rust"}}
                }),
            ),
        )
        .await;
        let updated: Value =
            serde_json::from_str(updated["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(updated["revision"], 2);
        drop(state);
        let node_read = run_node(&[
            "handoff",
            "get",
            node_context["id"].as_str().unwrap(),
            "--format",
            "json",
        ]);
        assert_eq!(node_read["source"]["text"], "Updated by Rust");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn test_handoff_restrictions() {
        let mut state = test_state();
        Arc::get_mut(&mut state).unwrap().mcp_config.read_only = true;
        let request = json!({
            "jsonrpc": "2.0", "method": "tools/call", "id": 1,
            "params": {"name": "thing_handoff_create", "arguments": {
                "handoff": {"title": "Test", "goal": "Goal", "current_state": "State"}
            }}
        });
        let (_, response) = call_mcp_with(&state, request.clone()).await;
        assert!(response.get("error").is_some() || response["result"]["isError"] == true);
        let config = &mut Arc::get_mut(&mut state).unwrap().mcp_config;
        config.read_only = false;
        config.collection_allowlist = vec!["other".into()];
        for body in [
            request,
            json!({
                "jsonrpc": "2.0", "method": "tools/call", "id": 2,
                "params": {"name": "thing_handoff_get", "arguments": {"id": "any"}}
            }),
        ] {
            let (_, response) = call_mcp_with(&state, body).await;
            assert!(response.get("error").is_some() || response["result"]["isError"] == true);
        }
    }

    #[tokio::test]
    async fn test_handoff_shared_contract_cases() {
        let state = test_state();
        let cases: Value = serde_json::from_str(include_str!(
            "../../../packages/thingd/test/handoff-cases.json"
        ))
        .unwrap();
        for case in cases.as_array().unwrap() {
            let (_, response) = call_mcp_with(&state, json!({
                "jsonrpc": "2.0", "method": "tools/call", "id": 1,
                "params": {"name": "thing_handoff_create", "arguments": {"handoff": case["handoff"]}}
            })).await;
            let success = response.get("error").is_none() && response["result"]["isError"] != true;
            assert_eq!(success, case["valid"].as_bool().unwrap(), "{case}");
        }
    }

    #[tokio::test]
    async fn test_mcp_handoff_context_revisions() {
        let state = test_state();
        let call = |name: &str, args: Value| {
            json!({"jsonrpc": "2.0", "method": "tools/call", "id": 1,
                "params": {"name": name, "arguments": args}})
        };
        let (_, created) = call_mcp_with(&state, call("thing_handoff_create", json!({
            "handoff": {"fields": {"goal": "Ship"}, "source": {
                "format": "markdown", "text": "# Checkout\n\n## Goal\nPay\n\n## Next steps\n- Test 🧪"
            }}
        }))).await;
        let first: Value =
            serde_json::from_str(created["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(first["fields"]["goal"], "Ship");
        assert_eq!(first["conflicts"], json!(["goal"]));
        let id = &first["id"];
        let (_, updated) = call_mcp_with(&state, call("thing_handoff_update", json!({
            "id": id, "expected_revision": 1, "input": {"source": {"format": "text", "text": "Updated"}}
        }))).await;
        let second: Value =
            serde_json::from_str(updated["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(second["revision"], 2);
        let (_, conflict_response) = call_mcp_with(
            &state,
            call(
                "thing_handoff_update",
                json!({
                    "id": id, "expected_revision": 1, "input": {"fields": {"title": "Stale"}}
                }),
            ),
        )
        .await;
        assert!(
            conflict_response.get("error").is_some()
                || conflict_response["result"]["isError"] == true
        );
        let (_, restored) = call_mcp_with(
            &state,
            call(
                "thing_handoff_update",
                json!({
                    "id": id, "expected_revision": 2, "restore_revision": 1
                }),
            ),
        )
        .await;
        let third: Value =
            serde_json::from_str(restored["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(third["revision"], 3);
        assert_eq!(third["source"], first["source"]);
        let (_, brief) = call_mcp_with(&state, call("thing_handoff_get", json!({"id": id}))).await;
        assert!(
            brief["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("Checkout")
        );
    }

    #[test]
    fn test_handoff_context_rejects_duplicate_items_and_keeps_unknown_source() {
        let input = json!({"fields": {"items": [
            {"id":"same", "title":"A", "text":"A"},
            {"id":"same", "title":"B", "text":"B"}
        ]}});
        assert!(normalize_handoff_context(&input).is_err());
        let source = "# Project\n\n## Goal\nShip\n\n## Critical warning\nDelete nothing";
        let mut context =
            normalize_handoff_context(&json!({"source":{"format":"markdown", "text":source}}))
                .unwrap();
        context["id"] = json!("test");
        context["revision"] = json!(1);
        assert!(
            handoff_context_result(&context, true)["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("Delete nothing")
        );
    }

    #[tokio::test]
    async fn test_mcp_handoff_round_trip() {
        let state = test_state();
        let (_, created) = call_mcp_with(
            &state,
            json!({
                "jsonrpc": "2.0", "method": "tools/call", "id": 1,
                "params": { "name": "thing_handoff_create", "arguments": { "handoff": {
                    "title": "Checkout", "goal": "Guest checkout", "current_state": "Pending",
                    "items": [{ "id": "payment", "title": "Payment", "text": "Retry failures" }]
                }}}
            }),
        )
        .await;
        let snapshot: Value =
            serde_json::from_str(created["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(snapshot["format"], "thingd-handoff/v1");
        let (_, found) = call_mcp_with(&state, json!({
            "jsonrpc": "2.0", "method": "tools/call", "id": 2,
            "params": { "name": "thing_handoff_search", "arguments": { "id": snapshot["id"], "query": "failures" }}
        })).await;
        let hits: Value =
            serde_json::from_str(found["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(hits[0]["id"], "payment");
    }

    #[tokio::test]
    async fn test_mcp_tools_call_thing_delete() {
        let state = test_state();
        call_mcp_with(&state, json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_put", "arguments": { "collection": "test", "object": { "id": "delete_me" } } }, "id": 1 })).await;
        let (_status, result) = call_mcp_with(&state, json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_delete", "arguments": { "collection": "test", "id": "delete_me" } }, "id": 2 })).await;
        let deleted: Value =
            serde_json::from_str(result["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(deleted, json!({"deleted": true}));
    }

    #[tokio::test]
    async fn test_mcp_tools_call_thing_objects_list() {
        let state = test_state();
        for i in 0..3 {
            call_mcp_with(&state, json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_put", "arguments": { "collection": "list_test", "object": { "id": format!("l{i}") } } }, "id": i })).await;
        }
        let (_status, result) = call_mcp_with(&state, json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_objects_list", "arguments": { "collection": "list_test" } }, "id": 10 })).await;
        assert_ne!(result["result"]["isError"], true);
    }

    #[tokio::test]
    async fn test_mcp_tools_call_thing_events_append_and_list() {
        let state = test_state();
        let (_status, result) = call_mcp_with(&state, json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_events_append", "arguments": { "stream": "test_stream", "event": { "type": "test.event", "data": "hello" } } }, "id": 1 })).await;
        assert_ne!(result["result"]["isError"], true);

        let (_status, result) = call_mcp_with(&state, json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_events_list", "arguments": { "stream": "test_stream" } }, "id": 2 })).await;
        assert_ne!(result["result"]["isError"], true);
    }

    #[tokio::test]
    async fn test_mcp_tools_call_thing_queue_push_and_claim() {
        let state = test_state();
        let (_status, result) = call_mcp_with(&state, json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_queue_push", "arguments": { "queue": "test_queue", "payload": { "task": "test" } } }, "id": 1 })).await;
        assert_ne!(result["result"]["isError"], true);

        let (_status, result) = call_mcp_with(&state, json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_queue_claim", "arguments": { "queue": "test_queue" } }, "id": 2 })).await;
        assert_ne!(result["result"]["isError"], true);
    }

    #[tokio::test]
    async fn test_mcp_queue_batch_claim_and_ack() {
        let state = test_state();
        for id in ["first", "second"] {
            let (_status, result) = call_mcp_with(
                &state,
                json!({
                    "jsonrpc": "2.0",
                    "method": "tools/call",
                    "params": {
                        "name": "thing_queue_push",
                        "arguments": { "queue": "batch-q", "payload": { "id": id } }
                    },
                    "id": id
                }),
            )
            .await;
            assert_ne!(result["result"]["isError"], true);
        }

        let (_status, result) = call_mcp_with(
            &state,
            json!({
                "jsonrpc": "2.0",
                "method": "tools/call",
                "params": {
                    "name": "thing_queue_claim_batch",
                    "arguments": { "queue": "batch-q", "limit": 2 }
                },
                "id": 3
            }),
        )
        .await;
        assert_ne!(result["result"]["isError"], true);
        let claimed: Vec<thingd::QueueJob> = serde_json::from_str(
            result["result"]["content"][0]["text"]
                .as_str()
                .expect("batch claim returns jobs as JSON text"),
        )
        .unwrap();
        assert_eq!(claimed.len(), 2);
        let ids = claimed.iter().map(|job| job.id.clone()).collect::<Vec<_>>();

        let (_status, result) = call_mcp_with(
            &state,
            json!({
                "jsonrpc": "2.0",
                "method": "tools/call",
                "params": {
                    "name": "thing_queue_ack_batch",
                    "arguments": { "queue": "batch-q", "ids": ids }
                },
                "id": 4
            }),
        )
        .await;
        assert_ne!(result["result"]["isError"], true);
        let completed: Vec<thingd::QueueJob> = serde_json::from_str(
            result["result"]["content"][0]["text"]
                .as_str()
                .expect("batch ack returns jobs as JSON text"),
        )
        .unwrap();
        assert_eq!(completed.len(), 2);
        assert!(
            completed
                .iter()
                .all(|job| job.status == thingd::QueueJobStatus::Completed)
        );
    }

    #[tokio::test]
    async fn test_mcp_tools_call_thing_count_tools() {
        let state = test_state();
        let (_status, result) = call_mcp_with(&state, json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_count_objects", "arguments": {} }, "id": 1 })).await;
        assert_ne!(result["result"]["isError"], true);

        let (_status, result) = call_mcp_with(&state, json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_list_collections", "arguments": {} }, "id": 2 })).await;
        assert_ne!(result["result"]["isError"], true);
    }

    #[tokio::test]
    async fn test_mcp_tools_call_thing_link_tools() {
        let state = test_state();
        let (_status, result) = call_mcp_with(&state, json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_link_create", "arguments": { "fromRef": "a", "linkType": "refs", "toRef": "b" } }, "id": 1 })).await;
        assert_ne!(result["result"]["isError"], true);

        let (_status, result) = call_mcp_with(&state, json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_link_count", "arguments": {} }, "id": 2 })).await;
        assert_ne!(result["result"]["isError"], true);
    }

    #[tokio::test]
    async fn test_mcp_thing_objects_put_batch() {
        let state = test_state();
        let (_status, result) = call_mcp_with(
            &state,
            json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_objects_put_batch", "arguments": { "collection": "batch_test", "objects": [{"id":"b1","v":1},{"id":"b2","v":2}] } }, "id": 1 }),
        ).await;
        assert_ne!(result["result"]["isError"], true);
        let text = result["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains('2'));
    }

    #[tokio::test]
    async fn test_mcp_thing_objects_delete_batch() {
        let state = test_state();
        call_mcp_with(&state, json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_objects_put_batch", "arguments": { "collection": "del_batch", "objects": [{"id":"d1"},{"id":"d2"}] } }, "id": 1 })).await;
        let (_status, result) = call_mcp_with(
            &state,
            json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_objects_delete_batch", "arguments": { "collection": "del_batch", "ids": ["d1","d2"] } }, "id": 2 }),
        ).await;
        assert_ne!(result["result"]["isError"], true);
    }

    #[tokio::test]
    async fn test_mcp_thing_queue_ack_and_nack() {
        let state = test_state();
        // Push
        let (_status, result) = call_mcp_with(&state, json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_queue_push", "arguments": { "queue": "ackq", "payload": {"t":"j"} } }, "id": 1 })).await;
        assert_ne!(result["result"]["isError"], true);
        // Claim
        let (_status, result) = call_mcp_with(&state, json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_queue_claim", "arguments": { "queue": "ackq" } }, "id": 2 })).await;
        assert_ne!(result["result"]["isError"], true);
        let text = result["result"]["content"][0]["text"].as_str().unwrap();
        let parsed: Value = serde_json::from_str(text).unwrap();
        let job_id = parsed["id"].as_str().unwrap();
        // Ack (MCP uses "id" not "jobId")
        let (_status, result) = call_mcp_with(&state, json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_queue_ack", "arguments": { "queue": "ackq", "id": job_id } }, "id": 3 })).await;
        assert_ne!(result["result"]["isError"], true);
    }

    #[tokio::test]
    async fn test_mcp_thing_queue_nack() {
        let state = test_state();
        call_mcp_with(&state, json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_queue_push", "arguments": { "queue": "nackq", "payload": {"t":"j"} } }, "id": 1 })).await;
        let (_status, result) = call_mcp_with(&state, json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_queue_claim", "arguments": { "queue": "nackq" } }, "id": 2 })).await;
        let text = result["result"]["content"][0]["text"].as_str().unwrap();
        let parsed: Value = serde_json::from_str(text).unwrap();
        let job_id = parsed["id"].as_str().unwrap();
        // Nack (MCP uses "id" not "jobId")
        let (_status, result) = call_mcp_with(&state, json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_queue_nack", "arguments": { "queue": "nackq", "id": job_id, "error": "oops" } }, "id": 3 })).await;
        assert_ne!(result["result"]["isError"], true);
    }

    #[tokio::test]
    async fn test_mcp_thing_queue_list() {
        let state = test_state();
        call_mcp_with(&state, json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_queue_push", "arguments": { "queue": "listq", "payload": {"k":"v"} } }, "id": 1 })).await;
        let (_status, result) = call_mcp_with(&state, json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_queue_list", "arguments": { "queue": "listq" } }, "id": 2 })).await;
        assert_ne!(result["result"]["isError"], true);
    }

    #[tokio::test]
    async fn test_mcp_thing_queue_dead() {
        let state = test_state();
        let (_status, result) = call_mcp_with(&state, json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_queue_dead", "arguments": { "queue": "deadq" } }, "id": 1 })).await;
        assert_ne!(result["result"]["isError"], true);
    }

    #[tokio::test]
    async fn test_mcp_thing_count_events() {
        let state = test_state();
        let (_status, result) = call_mcp_with(&state, json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_count_events", "arguments": {} }, "id": 1 })).await;
        assert_ne!(result["result"]["isError"], true);
    }

    #[tokio::test]
    async fn test_mcp_thing_count_active_jobs() {
        let state = test_state();
        let (_status, result) = call_mcp_with(&state, json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_count_active_jobs", "arguments": { "queue": "q" } }, "id": 1 })).await;
        assert_ne!(result["result"]["isError"], true);
    }

    #[tokio::test]
    async fn test_mcp_thing_count_dead_jobs() {
        let state = test_state();
        let (_status, result) = call_mcp_with(&state, json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_count_dead_jobs", "arguments": { "queue": "q" } }, "id": 1 })).await;
        assert_ne!(result["result"]["isError"], true);
    }

    #[tokio::test]
    async fn test_mcp_thing_list_streams() {
        let state = test_state();
        let (_status, result) = call_mcp_with(&state, json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_list_streams", "arguments": {} }, "id": 1 })).await;
        assert_ne!(result["result"]["isError"], true);
    }

    #[tokio::test]
    async fn test_mcp_thing_list_queues() {
        let state = test_state();
        let (_status, result) = call_mcp_with(&state, json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_list_queues", "arguments": {} }, "id": 1 })).await;
        assert_ne!(result["result"]["isError"], true);
    }

    #[tokio::test]
    async fn test_mcp_thing_link_get_and_delete_and_neighbors() {
        let state = test_state();
        // Create
        let (_status, result) = call_mcp_with(&state, json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_link_create", "arguments": { "fromRef": "u1", "linkType": "knows", "toRef": "u2" } }, "id": 1 })).await;
        assert_ne!(result["result"]["isError"], true);
        let text = result["result"]["content"][0]["text"].as_str().unwrap();
        let parsed: Value = serde_json::from_str(text).unwrap();
        let link_id = parsed["id"].as_str().unwrap();
        // Get
        let (_status, result) = call_mcp_with(&state, json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_link_get", "arguments": { "id": link_id } }, "id": 2 })).await;
        assert_ne!(result["result"]["isError"], true);
        // Neighbors
        let (_status, result) = call_mcp_with(&state, json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_link_neighbors", "arguments": { "reference": "u1", "direction": "Outgoing" } }, "id": 3 })).await;
        assert_ne!(result["result"]["isError"], true);
        // Delete
        let (_status, result) = call_mcp_with(&state, json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_link_delete", "arguments": { "id": link_id } }, "id": 4 })).await;
        assert_ne!(result["result"]["isError"], true);
    }

    #[tokio::test]
    async fn test_mcp_unknown_tool() {
        let state = test_state();
        let (_status, result) = call_mcp_with(&state, json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "nonexistent_tool", "arguments": {} }, "id": 1 })).await;
        assert_eq!(result["result"]["isError"], true);
    }

    #[tokio::test]
    async fn test_mcp_ping() {
        let state = test_state();
        let (_status, result) = call_mcp_with(
            &state,
            json!({ "jsonrpc": "2.0", "method": "ping", "id": 1 }),
        )
        .await;
        assert_eq!(result["result"], json!({}));
    }

    #[tokio::test]
    async fn test_mcp_method_not_found() {
        let state = test_state();
        let (_status, result) = call_mcp_with(
            &state,
            json!({ "jsonrpc": "2.0", "method": "unknown_method", "id": 1 }),
        )
        .await;
        assert_eq!(result["error"]["code"], -32601);
    }

    #[tokio::test]
    async fn test_mcp_thing_aggregate() {
        let state = test_state();
        // Seed objects
        for i in 0..5 {
            let (_status, _result) = call_mcp_with(
                &state,
                json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_put", "arguments": { "collection": "test", "object": { "id": format!("obj{i}"), "value": i } } }, "id": 1 }),
            ).await;
        }
        let (_status, result) = call_mcp_with(
            &state,
            json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_aggregate", "arguments": { "collection": "test", "function": "count" } }, "id": 1 }),
        ).await;
        assert_ne!(result["result"]["isError"], true);
        let text = result["result"]["content"][0]["text"].as_str().unwrap();
        let parsed: Value = serde_json::from_str(text).unwrap();
        assert_eq!(parsed["total"], 5.0);
    }

    #[tokio::test]
    async fn test_mcp_thing_aggregate_sum() {
        let state = test_state();
        for i in 0..5 {
            let (_status, _result) = call_mcp_with(
                &state,
                json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_put", "arguments": { "collection": "t", "object": { "id": format!("obj{i}"), "value": i } } }, "id": 1 }),
            ).await;
        }
        let (_status, result) = call_mcp_with(
            &state,
            json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_aggregate", "arguments": { "collection": "t", "function": "sum", "field": "value" } }, "id": 1 }),
        ).await;
        assert_ne!(result["result"]["isError"], true);
        let text = result["result"]["content"][0]["text"].as_str().unwrap();
        let parsed: Value = serde_json::from_str(text).unwrap();
        assert_eq!(parsed["total"], 10.0);
    }

    #[tokio::test]
    async fn test_mcp_thing_timeseries() {
        let state = test_state();
        let (_status, _result) = call_mcp_with(
            &state,
            json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_put", "arguments": { "collection": "ts", "object": { "id": "obj1", "value": 1 } } }, "id": 1 }),
        ).await;
        let (_status, result) = call_mcp_with(
            &state,
            json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_timeseries", "arguments": { "collection": "ts", "function": "count", "bucket": "day" } }, "id": 1 }),
        ).await;
        assert_ne!(result["result"]["isError"], true);
    }

    #[tokio::test]
    async fn test_mcp_thing_vector_search() {
        let state = test_state();
        // Put an object with a vector
        let (_status, _result) = call_mcp_with(
            &state,
            json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_put", "arguments": { "collection": "v", "object": { "id": "doc1", "text": "alpha", "vector": [1.0, 0.0, 0.0] } } }, "id": 1 }),
        ).await;
        // Put another with a different vector
        let (_status, _result) = call_mcp_with(
            &state,
            json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_put", "arguments": { "collection": "v", "object": { "id": "doc2", "text": "beta", "vector": [0.0, 1.0, 0.0] } } }, "id": 2 }),
        ).await;
        // Search with vector similar to doc1
        let (_status, result) = call_mcp_with(
            &state,
            json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "thing_vector_search", "arguments": { "collection": "v", "vector": [0.9, 0.1, 0.0], "topK": 5 } }, "id": 3 }),
        ).await;
        assert_ne!(result["result"]["isError"], true);
        let text = result["result"]["content"][0]["text"].as_str().unwrap();
        let hits: Vec<Value> = serde_json::from_str(text).unwrap_or_default();
        assert!(!hits.is_empty(), "expected at least one vector search hit");
        assert_eq!(hits[0]["id"], "doc1", "most similar should be doc1");
        assert!(
            hits[0]["score"].as_f64().unwrap() > hits[1]["score"].as_f64().unwrap(),
            "doc1 should score higher than doc2"
        );
    }

    #[tokio::test]
    async fn test_mcp_collection_allowlist_scopes_search_and_schema() {
        let mut config = Config::default();
        config.mcp.collection_allowlist = vec!["public_notes".to_string()];
        let state = Arc::new(AppState {
            pool: Arc::new(EnginePool::new(":memory:".to_string())),
            tenant_config: config.tenant,
            mcp_config: config.mcp,
            auth_token: config.auth.token,
            backup_token: config.auth.backup_token,
            admin_token: config.auth.admin_token,
            backup_root: config.server.backup_root,
            tenant_tokens: config.auth.tenant_tokens,
            auth_verifier: None,
            allow_unauthenticated: true,
            cluster_config: config.cluster,
            nlq_config: config.nlq,
            sync_config: config.sync,
            hardening_config: config.hardening,
        });

        {
            let engine = state.pool.get_writer("");
            let mut guard = engine.lock();
            guard
                .put_object(thingd::MemoryObject::new(
                    "public_notes",
                    "p1",
                    r#"{"text":"shared-secret-token public"}"#,
                ))
                .unwrap();
            guard
                .put_object(thingd::MemoryObject::new(
                    "private_secrets",
                    "s1",
                    r#"{"text":"shared-secret-token private"}"#,
                ))
                .unwrap();
            guard.create_index("public_notes", "text").unwrap();
            guard.create_index("private_secrets", "text").unwrap();
        }

        for (tool, expected) in [
            ("thing_count_objects", "1"),
            ("thing_list_indexes", r#"[["public_notes","text"]]"#),
        ] {
            let (_, response) = call_mcp_with(
                &state,
                json!({
                    "jsonrpc": "2.0", "method": "tools/call", "id": 1,
                    "params": { "name": tool, "arguments": {} }
                }),
            )
            .await;
            assert_eq!(response["result"]["content"][0]["text"], expected);
        }

        let (_status, search_res) = call_mcp_with(
            &state,
            json!({
                "jsonrpc": "2.0",
                "method": "tools/call",
                "params": { "name": "thing_search", "arguments": { "query": "shared-secret-token" } },
                "id": 1
            }),
        )
        .await;
        let hits: Vec<Value> =
            serde_json::from_str(search_res["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0]["collection"], "public_notes");

        let (_status, schema_all) = call_mcp_with(
            &state,
            json!({
                "jsonrpc": "2.0",
                "method": "tools/call",
                "params": { "name": "thing_schema", "arguments": {} },
                "id": 2
            }),
        )
        .await;
        let schemas: Vec<Value> =
            serde_json::from_str(schema_all["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(schemas.len(), 1);
        assert_eq!(schemas[0]["name"], "public_notes");

        let (_, listed) = call_mcp_with(
            &state,
            json!({"jsonrpc":"2.0", "method":"tools/call", "params":{"name":"thing_list_collections", "arguments":{}}, "id":3}),
        ).await;
        let names: Vec<String> =
            serde_json::from_str(listed["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(names, vec!["public_notes"]);

        let (_status, schema_denied) = call_mcp_with(
            &state,
            json!({
                "jsonrpc": "2.0",
                "method": "tools/call",
                "params": { "name": "thing_schema", "arguments": { "collection": "private_secrets" } },
                "id": 3
            }),
        )
        .await;
        assert_eq!(schema_denied["error"]["code"], -32603);
    }
}
