//! `POST /mcp`: Command Center's tools as an MCP server (Streamable HTTP,
//! plain JSON replies), so chat apps outside Command Center, such as Open
//! WebUI, can use the same tools Local AI has.
//!
//! - Off unless `CC_MCP_TOKEN` (or `CC_MCP_TOKEN_FILE`) is set. Every request
//!   must then carry `Authorization: Bearer <that token>`. The sign-in header
//!   does not count here: the caller is another app, not a signed-in person.
//! - The tools and their tiers are `cc_core::tools`, unchanged. Look and Do
//!   tools run; Ask tools (deletes, mail, Atera writes) are queued for the
//!   Approve tap in Command Center, exactly as when Local AI asks.
//! - Asking other AIs and giving Cursor work are left out: they report back
//!   into a Command Center agent run, which an outside chat doesn't have.

use axum::{
    extract::State,
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use cc_core::tools;
use serde_json::{json, Value};

use crate::AppState;

/// Tools an outside chat can't use (see the module note).
const LEFT_OUT: &[&str] = &["ask_ai", "cursor_task"];

/// Protocol versions this server speaks, newest first.
const VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

pub fn offered() -> impl Iterator<Item = &'static tools::Tool> {
    tools::TOOLS.iter().filter(|t| !LEFT_OUT.contains(&t.name))
}

fn tool_list() -> Vec<Value> {
    offered()
        .map(|t| {
            let (props, required) = (t.params)();
            let note = match t.tier {
                tools::Tier::Look => "",
                tools::Tier::Do => " Makes a change the user can undo.",
                tools::Tier::Ask => " Waits for the user's Approve tap in Command Center before it happens.",
            };
            json!({
                "name": t.name,
                "description": format!("{}{}", t.description, note),
                "inputSchema": { "type": "object", "properties": props, "required": required },
                "annotations": { "readOnlyHint": t.tier == tools::Tier::Look, "destructiveHint": t.tier == tools::Tier::Ask }
            })
        })
        .collect()
}

fn authorized(token: &str, headers: &HeaderMap) -> bool {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|given| crate::constant_time_eq(given.trim().as_bytes(), token.as_bytes()))
}

fn reply(id: &Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn error(id: &Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

pub async fn post(State(s): State<AppState>, headers: HeaderMap, body: String) -> Response {
    let Some(token) = s.mcp_token.as_deref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !authorized(token, &headers) {
        return (StatusCode::UNAUTHORIZED, "Bearer token required.").into_response();
    }
    let msg: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(_) => return (StatusCode::BAD_REQUEST, Json(error(&Value::Null, -32700, "Parse error"))).into_response(),
    };
    if msg.is_array() {
        return (StatusCode::BAD_REQUEST, Json(error(&Value::Null, -32600, "Batches aren't supported."))).into_response();
    }
    // A notification (no id) or a response from the client: accepted, nothing to say.
    let Some(id) = msg.get("id").cloned() else {
        return StatusCode::ACCEPTED.into_response();
    };
    let method = msg["method"].as_str().unwrap_or_default();
    let params = &msg["params"];
    let out = match method {
        "initialize" => {
            let asked = params["protocolVersion"].as_str().unwrap_or_default();
            let version = VERSIONS.iter().find(|v| **v == asked).copied().unwrap_or(VERSIONS[0]);
            reply(
                &id,
                json!({
                    "protocolVersion": version,
                    "capabilities": { "tools": { "listChanged": false } },
                    "serverInfo": { "name": "command-center", "version": env!("CARGO_PKG_VERSION") },
                    "instructions": tools::system_note(chrono_now()),
                }),
            )
        }
        "ping" => reply(&id, json!({})),
        "tools/list" => reply(&id, json!({ "tools": tool_list() })),
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or_default();
            if !offered().any(|t| t.name == name) {
                error(&id, -32602, &format!("Unknown tool: {name}"))
            } else {
                let args = if params["arguments"].is_object() { params["arguments"].clone() } else { json!({}) };
                let (text, used) = tools::run(&s.core, tools::Ctx::default(), name, &args).await;
                reply(&id, json!({ "content": [{ "type": "text", "text": text }], "isError": !used.ok }))
            }
        }
        _ => error(&id, -32601, &format!("Method not found: {method}")),
    };
    Json(out).into_response()
}

/// No server-to-client stream: GET and DELETE are not offered.
pub async fn other(State(s): State<AppState>) -> Response {
    if s.mcp_token.is_none() {
        return StatusCode::NOT_FOUND.into_response();
    }
    StatusCode::METHOD_NOT_ALLOWED.into_response()
}

fn chrono_now() -> chrono::DateTime<chrono::Local> {
    chrono::Local::now()
}
