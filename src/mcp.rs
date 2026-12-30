//! `keel mcp` speaks newline-delimited JSON-RPC on stdin/stdout.
//! Each tool is one Unix-socket call. This process does not open SQLite and
//! does not send `x-keel-surface: cli`, so the tool list cannot merge.

use std::io::{self, BufRead, Read, Write};

use serde_json::{json, Map, Value};

use crate::cli;
use crate::config::Config;
use crate::db::{Error, Result};
use crate::http::{BODY_MAX, HEADER_MAX};
use crate::render;

const PROTOCOL: &str = "2024-11-05";

const TOOLS: &[&str] = &[
    "keel_add",
    "keel_list",
    "keel_show",
    "keel_queue",
    "keel_claim",
    "keel_heartbeat",
    "keel_submit",
    "keel_release",
    "keel_artifact_put",
    "keel_artifact_list",
    "keel_artifact_show",
];

const ORCHESTRATOR_CALENDAR_TOOLS: &[&str] = &["keel_calendar_list", "keel_calendar_show"];

const ORCHESTRATOR_TOOLS: &[&str] = &[
    "keel_board",
    "keel_card",
    "keel_find",
    "keel_review",
    "keel_artifacts",
    "keel_artifact_show",
    "keel_project",
    "propose_inbox",
    "propose_note",
    "propose_approve",
    "propose_apply",
    "propose_reject",
    "propose_accept",
    "propose_fix",
    "propose_return",
    "propose_drop",
    "propose_repo",
    "propose_resolve_pr",
    "propose_merge",
    "propose_send",
    "propose_discard",
    "propose_compose",
    "propose_answer",
    "propose_permit",
    "propose_calendar_add",
    "propose_calendar_update",
    "propose_calendar_done",
    "propose_calendar_delete",
    "propose_calendar_link",
    "propose_calendar_unlink",
    "propose_plan",
    "propose_waive",
    "propose_project",
    "propose_retry_needs",
];

const PROPOSAL_TOOLS: &[&str] = &[
    "propose_inbox",
    "propose_note",
    "propose_approve",
    "propose_apply",
    "propose_reject",
    "propose_accept",
    "propose_fix",
    "propose_return",
    "propose_drop",
    "propose_repo",
    "propose_resolve_pr",
    "propose_merge",
    "propose_send",
    "propose_discard",
    "propose_compose",
    "propose_answer",
    "propose_permit",
    "propose_calendar_add",
    "propose_calendar_update",
    "propose_calendar_done",
    "propose_calendar_delete",
    "propose_calendar_link",
    "propose_calendar_unlink",
    "propose_plan",
    "propose_waive",
    "propose_project",
    "propose_retry_needs",
];

pub(crate) fn orchestrator_tool_names(config: &Config) -> Vec<&'static str> {
    let mut names: Vec<&'static str> = ORCHESTRATOR_TOOLS.to_vec();
    if config.orchestrator_calendar {
        names.extend(ORCHESTRATOR_CALENDAR_TOOLS);
    }
    names
}

pub fn serve(config: &Config, orchestrator: bool) -> Result<()> {
    // One id for the life of this process. Review compares worker ids, not pids.
    let worker_id = mint_worker_id()?;
    let stdin = io::stdin();
    let mut reader = io::BufReader::new(stdin.lock());
    let mut stdout = io::stdout().lock();
    drive_mode(config, &worker_id, &mut reader, &mut stdout, orchestrator)
}

fn bridge_socket(config: &Config) -> std::path::PathBuf {
    config.chat_bridge.clone().unwrap_or_else(|| {
        crate::config::default_chat_bridge(&config.runtime_dir)
    })
}

fn mint_worker_id() -> Result<String> {
    let mut buf = [0u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut buf)?;
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut hex = String::with_capacity(32);
    for byte in buf {
        hex.push(HEX[(byte >> 4) as usize] as char);
        hex.push(HEX[(byte & 0xf) as usize] as char);
    }
    Ok(format!("mcp:{hex}"))
}

enum Frame {
    Message(Vec<u8>),
    /// Larger than the socket body cap. Do not allocate it.
    TooLarge,
}

fn drive(
    config: &Config,
    worker_id: &str,
    reader: &mut impl BufRead,
    out: &mut impl Write,
) -> Result<()> {
    drive_mode(config, worker_id, reader, out, false)
}

fn drive_mode(
    config: &Config,
    worker_id: &str,
    reader: &mut impl BufRead,
    out: &mut impl Write,
    orchestrator: bool,
) -> Result<()> {
    loop {
        match read_frame(reader)? {
            None => return Ok(()),
            Some(Frame::TooLarge) => {
                // Stop. The remainder of the frame is not a following message.
                write_message(
                    out,
                    &rpc_error(Value::Null, -32600, "message exceeds the socket body cap"),
                )?;
                return Ok(());
            }
            Some(Frame::Message(bytes)) => {
                if bytes.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                let response = match handle_bytes_mode(config, &bytes, worker_id, orchestrator) {
                    Ok(Some(response)) => response,
                    Ok(None) => continue,
                    Err(err) => rpc_error(Value::Null, -32603, &err.to_string()),
                };
                write_message(out, &response)?;
            }
        }
    }
}

fn read_frame(reader: &mut impl BufRead) -> Result<Option<Frame>> {
    let first = loop {
        match read_limited(reader, BODY_MAX)? {
            None => return Ok(None),
            Some(Limited::TooLarge) => return Ok(Some(Frame::TooLarge)),
            Some(Limited::Done(line)) if line.iter().all(u8::is_ascii_whitespace) => continue,
            Some(Limited::Done(line)) => break line,
        }
    };
    if first.first() == Some(&b'{') {
        return Ok(Some(Frame::Message(first)));
    }
    // LSP-style framing. A client that still sends Content-Length is the same protocol.
    let mut headers = String::from_utf8_lossy(&first).into_owned();
    if !headers.to_ascii_lowercase().starts_with("content-length:") {
        return Err(Error::Invalid("mcp message is not json".into()));
    }
    let mut used = headers.len();
    loop {
        if used > HEADER_MAX {
            return Ok(Some(Frame::TooLarge));
        }
        match read_limited(reader, HEADER_MAX.saturating_sub(used))? {
            None => return Err(Error::Invalid("eof".into())),
            Some(Limited::TooLarge) => return Ok(Some(Frame::TooLarge)),
            Some(Limited::Done(line)) if line.is_empty() || line == b"\r" => break,
            Some(Limited::Done(line)) => {
                used = used.saturating_add(line.len()).saturating_add(1);
                headers.push_str(&String::from_utf8_lossy(&line));
                headers.push('\n');
            }
        }
    }
    let length = content_length(&headers)?;
    if length > BODY_MAX {
        return Ok(Some(Frame::TooLarge));
    }
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body)?;
    Ok(Some(Frame::Message(body)))
}

enum Limited {
    Done(Vec<u8>),
    TooLarge,
}

/// One line, without the newline, capped so a stdio client cannot force an allocation.
fn read_limited(reader: &mut impl BufRead, cap: usize) -> Result<Option<Limited>> {
    let mut buf = Vec::new();
    loop {
        let (take, newline, eof) = {
            let data = reader.fill_buf()?;
            if data.is_empty() {
                (0, false, true)
            } else if let Some(index) = data.iter().position(|byte| *byte == b'\n') {
                (index, true, false)
            } else {
                (data.len(), false, false)
            }
        };
        if eof {
            if buf.is_empty() {
                return Ok(None);
            }
            return Ok(Some(Limited::Done(buf)));
        }
        if buf.len().saturating_add(take) > cap {
            reader.consume(take + usize::from(newline));
            return Ok(Some(Limited::TooLarge));
        }
        {
            let data = reader.fill_buf()?;
            buf.extend_from_slice(&data[..take]);
        }
        reader.consume(take + usize::from(newline));
        if newline {
            if buf.last() == Some(&b'\r') {
                buf.pop();
            }
            return Ok(Some(Limited::Done(buf)));
        }
    }
}

fn content_length(headers: &str) -> Result<usize> {
    for line in headers.split(['\n', '\r']) {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.eq_ignore_ascii_case("content-length") {
            return value
                .trim()
                .parse()
                .map_err(|_| Error::Invalid("bad content-length".into()));
        }
    }
    Err(Error::Invalid("missing content-length".into()))
}

fn write_message(out: &mut impl Write, value: &Value) -> Result<()> {
    let mut line =
        serde_json::to_vec(value).map_err(|err| Error::Invalid(format!("json: {err}")))?;
    line.push(b'\n');
    out.write_all(&line)?;
    out.flush()?;
    Ok(())
}

pub(crate) fn handle_bytes(
    config: &Config,
    bytes: &[u8],
    worker_id: &str,
) -> Result<Option<Value>> {
    handle_bytes_mode(config, bytes, worker_id, false)
}

fn handle_bytes_mode(
    config: &Config,
    bytes: &[u8],
    worker_id: &str,
    orchestrator: bool,
) -> Result<Option<Value>> {
    let value: Value = match serde_json::from_slice(bytes) {
        Ok(value) => value,
        Err(_) => return Ok(Some(rpc_error(Value::Null, -32700, "parse error"))),
    };
    handle_value_mode(config, &value, worker_id, orchestrator)
}

pub(crate) fn handle_value(
    config: &Config,
    message: &Value,
    worker_id: &str,
) -> Result<Option<Value>> {
    handle_value_mode(config, message, worker_id, false)
}

fn handle_value_mode(
    config: &Config,
    message: &Value,
    worker_id: &str,
    orchestrator: bool,
) -> Result<Option<Value>> {
    let Some(object) = message.as_object() else {
        return Ok(Some(rpc_error(Value::Null, -32600, "invalid request")));
    };
    let id = object.get("id").cloned().unwrap_or(Value::Null);
    let method = match object.get("method").and_then(Value::as_str) {
        Some(method) => method,
        None => return Ok(Some(rpc_error(id, -32600, "invalid request"))),
    };
    // Notifications have no id. A response would be another request to the client.
    let notification = !object.contains_key("id") || method.starts_with("notifications/");
    let params = object.get("params").cloned().unwrap_or(Value::Null);
    let result = match method {
        "initialize" => Ok(initialize(&params)),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tool_defs_mode(orchestrator, config) })),
        "tools/call" => tools_call_mode(config, worker_id, &params, orchestrator),
        "notifications/initialized" | "notifications/cancelled" => Ok(Value::Null),
        _ => Err(rpc_failure(-32601, "method not found")),
    };
    if notification {
        return Ok(None);
    }
    match result {
        Ok(result) => Ok(Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        }))),
        Err(failure) => Ok(Some(rpc_error(id, failure.code, &failure.message))),
    }
}

struct RpcFailure {
    code: i64,
    message: String,
}

fn rpc_failure(code: i64, message: impl Into<String>) -> RpcFailure {
    RpcFailure {
        code,
        message: message.into(),
    }
}

fn initialize(params: &Value) -> Value {
    let requested = params
        .get("protocolVersion")
        .and_then(Value::as_str)
        .unwrap_or(PROTOCOL);
    let version = if matches!(requested, "2024-11-05" | "2025-03-26" | "2025-06-18") {
        requested
    } else {
        PROTOCOL
    };
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": { "listChanged": false } },
        "serverInfo": { "name": "keel", "version": env!("CARGO_PKG_VERSION") },
    })
}

fn tool_defs_mode(orchestrator: bool, config: &Config) -> Vec<Value> {
    if orchestrator {
        return orchestrator_tool_defs(config);
    }
    tool_defs()
}

fn orchestrator_tool_defs(config: &Config) -> Vec<Value> {
    let mut defs = vec![
        tool(
            "keel_board",
            "Read the board: items with current state, waiting questions and permits, plan-review and feedback queues.",
            json!({ "type": "object", "properties": {} }),
        ),
        tool(
            "keel_card",
            "Read one card snapshot: body, plan summary, jobs, open points, questions, drafts, dry-run diff and recent state.",
            json!({
                "type": "object",
                "properties": { "id": { "type": "string" } },
                "required": ["id"]
            }),
        ),
        tool(
            "keel_find",
            "Find cards with tokenized fuzzy matching across id, title, project, state and recent text. Returns compact ranked rows; pass full=true for full board rows.",
            json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50 },
                    "full": { "type": "boolean" }
                },
                "required": ["query"]
            }),
        ),
        tool(
            "keel_review",
            "Read a job review: verdict, summary, findings, residual risk and diff stat.",
            json!({
                "type": "object",
                "properties": {
                    "item_id": { "type": "string" },
                    "job_id": { "type": "string" }
                },
                "required": ["item_id", "job_id"]
            }),
        ),
        tool(
            "keel_artifacts",
            "List hosted Keel artifacts (slug, title, revision, URL, linked card ids).",
            json!({ "type": "object", "properties": { "item_id": { "type": "string" } } }),
        ),
        tool(
            "keel_artifact_show",
            "Show one hosted artifact by id or slug, including its files and revision.",
            json!({
                "type": "object",
                "properties": { "key": { "type": "string" } },
                "required": ["key"]
            }),
        ),
        tool(
            "keel_project",
            "Read projects. With no name: every project with open, PR-open and shipped counts. With a name: its owners, repos, components (service, observability source, envs), runbooks and cards newest first. `quick` holds ops asks and cards no project claims.",
            json!({ "type": "object", "properties": { "name": { "type": "string" } } }),
        ),
        tool(
            "propose_inbox",
            "Propose filing an inbox card. The operator must confirm in the TUI before anything is created.",
            json!({
                "type": "object",
                "properties": { "text": { "type": "string" } },
                "required": ["text"]
            }),
        ),
        tool(
            "propose_note",
            "Propose adding a note or open point to a card. The operator must confirm in the TUI.",
            json!({
                "type": "object",
                "properties": {
                    "id": { "type": "string" },
                    "text": { "type": "string" }
                },
                "required": ["id", "text"]
            }),
        ),
        tool(
            "propose_approve",
            "Propose approving a plan or applying a ready ops dry run. The operator must confirm in the TUI.",
            json!({
                "type": "object",
                "properties": { "id": { "type": "string" } },
                "required": ["id"]
            }),
        ),
        tool(
            "propose_apply",
            "Propose applying an approved ops change. The operator must confirm in the TUI; ops/PROD applies may need a typed confirmation.",
            json!({
                "type": "object",
                "properties": { "id": { "type": "string" } },
                "required": ["id"]
            }),
        ),
        tool(
            "propose_reject",
            "Propose rejecting a dry run or job review with a note. The operator must confirm in the TUI.",
            json!({
                "type": "object",
                "properties": {
                    "id": { "type": "string" },
                    "text": { "type": "string" }
                },
                "required": ["id", "text"]
            }),
        ),
        tool(
            "propose_accept",
            "Propose accepting a job. The operator must confirm in the TUI.",
            json!({
                "type": "object",
                "properties": {
                    "item_id": { "type": "string" },
                    "job_id": { "type": "string" }
                },
                "required": ["item_id", "job_id"]
            }),
        ),
        tool(
            "propose_fix",
            "Propose fixing a job from its review. The operator must confirm in the TUI.",
            json!({
                "type": "object",
                "properties": {
                    "item_id": { "type": "string" },
                    "job_id": { "type": "string" }
                },
                "required": ["item_id", "job_id"]
            }),
        ),
        tool(
            "propose_return",
            "Propose returning a job with a note. The operator must confirm in the TUI.",
            json!({
                "type": "object",
                "properties": {
                    "item_id": { "type": "string" },
                    "job_id": { "type": "string" },
                    "text": { "type": "string" }
                },
                "required": ["item_id", "job_id", "text"]
            }),
        ),
        tool(
            "propose_drop",
            "Propose dropping a card. The operator must confirm in the TUI and may need to type the drop word.",
            json!({
                "type": "object",
                "properties": {
                    "id": { "type": "string" },
                    "word": { "type": "string" }
                },
                "required": ["id", "word"]
            }),
        ),
        tool(
            "propose_repo",
            "Propose setting a card's repo and target branch. The operator must confirm in the TUI.",
            json!({
                "type": "object",
                "properties": {
                    "id": { "type": "string" },
                    "repo": { "type": "string" },
                    "branch": { "type": "string" }
                },
                "required": ["id", "repo", "branch"]
            }),
        ),
        tool(
            "propose_resolve_pr",
            "Propose resolving a pull-request conflict. The operator must confirm in the TUI; this can push.",
            json!({
                "type": "object",
                "properties": { "id": { "type": "string" } },
                "required": ["id"]
            }),
        ),
        tool(
            "propose_merge",
            "Propose merging a card locally. The operator must confirm in the TUI.",
            json!({
                "type": "object",
                "properties": { "id": { "type": "string" } },
                "required": ["id"]
            }),
        ),
        tool(
            "propose_send",
            "Propose sending a Teams draft. The operator must confirm in the TUI and see the full recipient and text.",
            json!({
                "type": "object",
                "properties": {
                    "item_id": { "type": "string" },
                    "message_id": { "type": "string" },
                    "text": { "type": "string" }
                },
                "required": ["item_id", "message_id", "text"]
            }),
        ),
        tool(
            "propose_discard",
            "Propose discarding a Teams draft. The operator must confirm in the TUI.",
            json!({
                "type": "object",
                "properties": {
                    "item_id": { "type": "string" },
                    "message_id": { "type": "string" }
                },
                "required": ["item_id", "message_id"]
            }),
        ),
        tool(
            "propose_compose",
            "Propose composing a Teams message draft. The operator must confirm and send it separately.",
            json!({
                "type": "object",
                "properties": {
                    "id": { "type": "string" },
                    "text": { "type": "string" }
                },
                "required": ["id", "text"]
            }),
        ),
        tool(
            "propose_answer",
            "Propose answering a card question. The operator must confirm in the TUI.",
            json!({
                "type": "object",
                "properties": {
                    "kind": { "type": "string", "enum": ["item", "job"] },
                    "id": { "type": "string" },
                    "picks": {
                        "type": "array",
                        "items": { "type": "array", "items": { "type": "string" } }
                    },
                    "others": { "type": "array", "items": { "type": "string" } },
                    "notes": { "type": "string" }
                },
                "required": ["kind", "id"]
            }),
        ),
        tool(
            "propose_permit",
            "Propose answering a permit. The operator must confirm in the TUI.",
            json!({
                "type": "object",
                "properties": {
                    "kind": { "type": "string", "enum": ["item", "job"] },
                    "id": { "type": "string" },
                    "choice": { "type": "string" }
                },
                "required": ["kind", "id", "choice"]
            }),
        ),
        tool(
            "propose_calendar_add",
            "Propose adding a personal calendar entry. The operator must confirm in the TUI.",
            json!({
                "type": "object",
                "properties": { "draft": { "type": "object" } },
                "required": ["draft"]
            }),
        ),
        tool(
            "propose_calendar_update",
            "Propose editing a personal calendar entry. The operator must confirm in the TUI.",
            json!({
                "type": "object",
                "properties": {
                    "id": { "type": "string" },
                    "draft": { "type": "object" }
                },
                "required": ["id", "draft"]
            }),
        ),
        tool(
            "propose_calendar_done",
            "Propose changing a calendar entry's done state. The operator must confirm in the TUI.",
            json!({
                "type": "object",
                "properties": {
                    "id": { "type": "string" },
                    "done": { "type": "boolean" }
                },
                "required": ["id", "done"]
            }),
        ),
        tool(
            "propose_calendar_delete",
            "Propose deleting a personal calendar entry. The operator must confirm in the TUI.",
            json!({
                "type": "object",
                "properties": { "id": { "type": "string" } },
                "required": ["id"]
            }),
        ),
        tool(
            "propose_calendar_link",
            "Propose linking a Keel card to a calendar entry. The operator must confirm in the TUI.",
            json!({
                "type": "object",
                "properties": {
                    "entry_id": { "type": "string" },
                    "item_id": { "type": "string" }
                },
                "required": ["entry_id", "item_id"]
            }),
        ),
        tool(
            "propose_calendar_unlink",
            "Propose unlinking a Keel card from a calendar entry. The operator must confirm in the TUI.",
            json!({
                "type": "object",
                "properties": {
                    "entry_id": { "type": "string" },
                    "item_id": { "type": "string" }
                },
                "required": ["entry_id", "item_id"]
            }),
        ),
        tool(
            "propose_plan",
            "Propose starting planning on an inbox card that is not being planned (for example after a stopped plan run). The operator must confirm in the TUI; Keel then starts the card's planning worker.",
            json!({
                "type": "object",
                "properties": { "id": { "type": "string" } },
                "required": ["id"]
            }),
        ),
        tool(
            "propose_waive",
            "Propose closing one open note (point) on a card without a plan answer. Approve waits while a note is open. Read the card's open_points first, name the point id and say why it is safe to close. The operator must confirm in the TUI.",
            json!({
                "type": "object",
                "properties": {
                    "id": { "type": "string" },
                    "point_id": { "type": "string" }
                },
                "required": ["id", "point_id"]
            }),
        ),
        tool(
            "propose_project",
            "Propose moving a card to another project, or clearing its tag with an empty project. Read keel_project first and say why the card belongs there. The operator must confirm in the TUI.",
            json!({
                "type": "object",
                "properties": {
                    "id": { "type": "string" },
                    "project": { "type": "string" }
                },
                "required": ["id", "project"]
            }),
        ),
        tool(
            "propose_retry_needs",
            "Propose retrying a card's waiting needs step after the operator ran it.",
            json!({
                "type": "object",
                "properties": { "id": { "type": "string" } },
                "required": ["id"]
            }),
        ),
    ];
    if config.orchestrator_calendar {
        defs.extend([
            tool(
                "keel_calendar_list",
                "Read calendar entries between two local dates (YYYY-MM-DD), with linked Keel cards.",
                json!({
                    "type": "object",
                    "properties": {
                        "from": { "type": "string" },
                        "to": { "type": "string" }
                    },
                    "required": ["from", "to"]
                }),
            ),
            tool(
                "keel_calendar_show",
                "Read one calendar entry with its linked Keel cards.",
                json!({
                    "type": "object",
                    "properties": { "id": { "type": "string" } },
                    "required": ["id"]
                }),
            ),
        ]);
    }
    defs
}

fn tool_defs() -> Vec<Value> {
    vec![
        tool(
            "keel_add",
            "Capture an inbox item. Returns the id and card URL.",
            json!({
                "type": "object",
                "properties": {
                    "title": { "type": "string" },
                    "body": { "type": "string" },
                    "repo": { "type": "string" },
                    "target_branch": { "type": "string" },
                    "external_id": { "type": "string" },
                    "source": { "type": "string" },
                    "kind": { "type": "string", "enum": ["code", "ops"] },
                    "drop_reason": { "type": "string" },
                    "link": { "type": "string" }
                },
                "required": ["title"]
            }),
        ),
        tool(
            "keel_list",
            "List items. Pass state to filter.",
            json!({
                "type": "object",
                "properties": { "state": { "type": "string" } }
            }),
        ),
        tool(
            "keel_show",
            "Show one item, including its last ten events.",
            json!({
                "type": "object",
                "properties": { "id": { "type": "string" } },
                "required": ["id"]
            }),
        ),
        tool(
            "keel_queue",
            "List the plan-review or feedback queue.",
            json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "enum": ["plan-review", "feedback"] }
                },
                "required": ["name"]
            }),
        ),
        tool(
            "keel_claim",
            "Claim an item or job. pid is the client process, stored as an external lease. A null pid is refused. The daemon does not signal that pid. worker_id must be this process id when set.",
            json!({
                "type": "object",
                "properties": {
                    "id": { "type": "string" },
                    "kind": { "type": "string", "enum": ["item", "job"] },
                    "role": { "type": "string", "enum": ["plan", "revise", "implement", "review", "prepare", "apply"] },
                    "pid": { "type": "integer" },
                    "worker_id": { "type": "string" }
                },
                "required": ["id", "kind", "role", "pid"]
            }),
        ),
        tool(
            "keel_heartbeat",
            "Slide the lease for the holding token.",
            id_kind_token_schema(),
        ),
        tool(
            "keel_submit",
            "Submit the held plan, revision, implementation, or review.",
            json!({
                "type": "object",
                "properties": {
                    "id": { "type": "string" },
                    "kind": { "type": "string", "enum": ["item", "job"] },
                    "claim_token": { "type": "string" },
                    "document": {}
                },
                "required": ["id", "kind", "claim_token", "document"]
            }),
        ),
        tool(
            "keel_release",
            "Release the held claim. A live external pid is refused and is not signaled.",
            id_kind_token_schema(),
        ),
        tool(
            "keel_artifact_put",
            "Publish an artifact bundle to Keel. Provide source_path (absolute local file or directory) or inline filename+content; slug is a lowercase path segment.",
            json!({
                "type": "object",
                "properties": {
                    "slug": { "type": "string" },
                    "title": { "type": "string" },
                    "entry": { "type": "string" },
                    "sandbox": { "type": "string", "enum": ["strict", "interactive"] },
                    "note": { "type": "string" },
                    "item_id": { "type": "string" },
                    "source_path": { "type": "string" },
                    "filename": { "type": "string" },
                    "content": { "type": "string" }
                },
                "required": ["slug"]
            }),
        ),
        tool(
            "keel_artifact_list",
            "List hosted artifacts, optionally filtered by linked item id.",
            json!({
                "type": "object",
                "properties": { "item_id": { "type": "string" } }
            }),
        ),
        tool(
            "keel_artifact_show",
            "Show one hosted artifact by id or slug.",
            json!({
                "type": "object",
                "properties": { "key": { "type": "string" } },
                "required": ["key"]
            }),
        ),
    ]
}

fn id_kind_token_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "id": { "type": "string" },
            "kind": { "type": "string", "enum": ["item", "job"] },
            "claim_token": { "type": "string" }
        },
        "required": ["id", "kind", "claim_token"]
    })
}

fn tool(name: &str, description: &str, schema: Value) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": schema,
    })
}

fn tools_call(
    config: &Config,
    worker_id: &str,
    params: &Value,
) -> std::result::Result<Value, RpcFailure> {
    tools_call_mode(config, worker_id, params, false)
}

fn tools_call_mode(
    config: &Config,
    worker_id: &str,
    params: &Value,
    orchestrator: bool,
) -> std::result::Result<Value, RpcFailure> {
    let object = params
        .as_object()
        .ok_or_else(|| rpc_failure(-32602, "tools/call params must be an object"))?;
    let name = object
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| rpc_failure(-32602, "tool name is required"))?;
    let allowed: Vec<&str> = if orchestrator {
        orchestrator_tool_names(config)
    } else {
        TOOLS.to_vec()
    };
    if !allowed.contains(&name) {
        // Not a JSON-RPC failure: the call happened, and it cannot change a row.
        let message = format!("unknown tool {name}");
        return Ok(tool_result(&message, true));
    }
    let args = match object.get("arguments") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(map)) => map.clone(),
        Some(_) => return Err(rpc_failure(-32602, "arguments must be an object")),
    };
    match dispatch_tool_mode(config, worker_id, name, &args, orchestrator) {
        Ok(value) => {
            let text = serde_json::to_string(&value)
                .map_err(|err| rpc_failure(-32603, format!("json: {err}")))?;
            Ok(tool_result(&text, false))
        }
        Err(err) => Ok(tool_result(&err.to_string(), true)),
    }
}

fn tool_result(text: &str, is_error: bool) -> Value {
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": is_error,
    })
}

fn dispatch_tool(
    config: &Config,
    worker_id: &str,
    name: &str,
    args: &Map<String, Value>,
) -> Result<Value> {
    dispatch_tool_mode(config, worker_id, name, args, false)
}

fn dispatch_tool_mode(
    config: &Config,
    worker_id: &str,
    name: &str,
    args: &Map<String, Value>,
    orchestrator: bool,
) -> Result<Value> {
    if orchestrator {
        if PROPOSAL_TOOLS.contains(&name) {
            let mut args_value = Value::Object(args.clone());
            if let Some(id) = args.get("id").and_then(Value::as_str) {
                if let Ok(card) = socket(config, "GET", &format!("/v1/cards/{id}"), None) {
                    if let Some(object) = args_value.as_object_mut() {
                        object.insert("card".into(), card);
                    }
                }
            }
            return crate::orchestrator_bridge::call(&bridge_socket(config), name, &args_value);
        }
        return match name {
            "keel_board" => tool_board(config),
            "keel_card" => tool_card(config, args),
            "keel_find" => tool_find(config, args),
            "keel_review" => tool_review(config, args),
            "keel_artifacts" => tool_artifact_list(config, args),
            "keel_artifact_show" => tool_artifact_show(config, args),
            "keel_project" => tool_project(config, args),
            "keel_calendar_list" if config.orchestrator_calendar => tool_calendar_list(config, args),
            "keel_calendar_show" if config.orchestrator_calendar => tool_calendar_show(config, args),
            _ => Err(Error::Invalid(format!("unknown tool {name}"))),
        };
    }
    match name {
        "keel_add" => tool_add(config, args),
        "keel_list" => tool_list(config, args),
        "keel_show" => tool_show(config, args),
        "keel_queue" => tool_queue(config, args),
        "keel_claim" => tool_claim(config, worker_id, args),
        "keel_heartbeat" => tool_heartbeat(config, args),
        "keel_submit" => tool_submit(config, args),
        "keel_release" => tool_release(config, args),
        "keel_artifact_put" => tool_artifact_put(config, args),
        "keel_artifact_list" => tool_artifact_list(config, args),
        "keel_artifact_show" => tool_artifact_show(config, args),
        _ => Err(Error::Invalid(format!("unknown tool {name}"))),
    }
}

fn tool_board(config: &Config) -> Result<Value> {
    socket(config, "GET", "/v1/board", None)
}

fn tool_card(config: &Config, args: &Map<String, Value>) -> Result<Value> {
    let id = require_id(args)?;
    socket(config, "GET", &format!("/v1/cards/{id}"), None)
}

fn find_tokens(query: &str) -> Vec<String> {
    const STOP: &[&str] = &[
        "a", "an", "the", "card", "cards", "ticket", "please", "about", "for", "on",
        "of", "to", "my", "with", "this", "that", "and", "or", "in", "is",
    ];
    let tokens: Vec<String> = query
        .to_lowercase()
        .split(|ch: char| !ch.is_alphanumeric() && ch != '_' && ch != '-')
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(str::to_string)
        .collect();
    let filtered: Vec<String> = tokens
        .iter()
        .filter(|token| !STOP.contains(&token.as_str()))
        .cloned()
        .collect();
    if filtered.is_empty() {
        tokens
    } else {
        filtered
    }
}

fn find_field_score(token: &str, text: &str) -> i32 {
    if token.is_empty() || text.is_empty() {
        return 0;
    }
    if text == token {
        return 60;
    }
    if text.starts_with(token) {
        return 40;
    }
    let words: Vec<&str> = text
        .split(|ch: char| !ch.is_alphanumeric() && ch != '_' && ch != '-')
        .filter(|word| !word.is_empty())
        .collect();
    if words.iter().any(|word| word.starts_with(token)) {
        return 28;
    }
    if text.contains(token) {
        return 18;
    }
    if token.chars().count() >= 3
        && words.iter().any(|word| {
            let distance = edit_distance_capped(word, token, 1);
            distance <= 1
        })
    {
        return 12;
    }
    if token.chars().count() >= 3 {
        let mut chars = text.chars();
        if token.chars().all(|want| chars.any(|have| have == want)) {
            return 5;
        }
    }
    0
}

fn edit_distance_capped(left: &str, right: &str, cap: usize) -> usize {
    let a: Vec<char> = left.chars().collect();
    let b: Vec<char> = right.chars().collect();
    if a.len().abs_diff(b.len()) > cap {
        return cap + 1;
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut cur = vec![i + 1];
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            cur.push((prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost));
        }
        prev = cur;
    }
    prev[b.len()]
}

fn score_find_row(row: &Value, tokens: &[String]) -> Option<i32> {
    let fields = [
        ("id", 4),
        ("title", 4),
        ("project", 1),
        ("state", 1),
        ("latest", 2),
        ("note", 2),
        ("reason", 2),
    ];
    let mut total = 0;
    for token in tokens {
        let mut best = 0;
        for (field, weight) in fields {
            if let Some(text) = row.get(field).and_then(Value::as_str) {
                best = best.max(find_field_score(token, &text.to_lowercase()) * weight);
            }
        }
        if best == 0 {
            return None;
        }
        total += best;
    }
    Some(total)
}

fn find_rows(rows: &[Value], query: &str, limit: usize, full: bool) -> Vec<Value> {
    let tokens = find_tokens(query);
    if tokens.is_empty() {
        return Vec::new();
    }
    let mut scored: Vec<(i32, &Value)> = rows
        .iter()
        .filter_map(|row| score_find_row(row, &tokens).map(|score| (score, row)))
        .collect();
    scored.sort_by(|(left_score, left), (right_score, right)| {
        right_score.cmp(left_score).then_with(|| {
            right
                .get("updated_at")
                .and_then(Value::as_str)
                .unwrap_or("")
                .cmp(left.get("updated_at").and_then(Value::as_str).unwrap_or(""))
        })
    });
    scored.truncate(limit);
    scored
        .into_iter()
        .map(|(score, row)| {
            if full {
                let mut full = row.clone();
                if let Some(obj) = full.as_object_mut() {
                    obj.insert("score".into(), json!(score));
                }
                full
            } else {
                json!({
                    "id": row.get("id"),
                    "title": row.get("title"),
                    "state": row.get("state"),
                    "project": row.get("project"),
                    "updated_at": row.get("updated_at"),
                    "score": score,
                })
            }
        })
        .collect()
}

fn tool_find(config: &Config, args: &Map<String, Value>) -> Result<Value> {
    let query = required_str(args, "query")?;
    let limit = match args.get("limit").and_then(Value::as_u64) {
        Some(limit) => limit.clamp(1, 50) as usize,
        None => 10,
    };
    let full = args.get("full").and_then(Value::as_bool).unwrap_or(false);
    let board = socket(config, "GET", "/v1/board", None)?;
    let rows = board
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let found = find_rows(&rows, &query, limit, full);
    Ok(json!({ "items": found, "query": query, "count": found.len() }))
}

fn tool_review(config: &Config, args: &Map<String, Value>) -> Result<Value> {
    let item_id = require_id(args)?;
    let job_id = required_str(args, "job_id")?;
    if !render::safe_id(&job_id) {
        return Err(Error::NotFound(job_id));
    }
    socket(config, "GET", &format!("/v1/reviews/{item_id}/{job_id}"), None)
}

fn tool_calendar_list(config: &Config, args: &Map<String, Value>) -> Result<Value> {
    let from = required_str(args, "from")?;
    let to = required_str(args, "to")?;
    let path = format!(
        "/v1/calendar?from={}&to={}",
        crate::cli::url_encode(&from),
        crate::cli::url_encode(&to)
    );
    socket(config, "GET", &path, None)
}

fn tool_calendar_show(config: &Config, args: &Map<String, Value>) -> Result<Value> {
    let id = require_id(args)?;
    socket(config, "GET", &format!("/v1/calendar/{id}"), None)
}

fn tool_artifact_put(config: &Config, args: &Map<String, Value>) -> Result<Value> {
    let slug = required_str(args, "slug")?;
    let mut body = json!({ "slug": slug });
    for key in ["title", "entry", "sandbox", "note", "source_path", "filename", "content", "item_id"] {
        if let Some(value) = optional_str(args, key)? {
            body[key] = json!(value);
        }
    }
    if optional_str(args, "source_path")?.is_none() && optional_str(args, "content")?.is_none() {
        return Err(Error::Invalid("source_path or content is required".into()));
    }
    socket(config, "POST", "/v1/artifacts", Some(body))
}

fn tool_project(config: &Config, args: &Map<String, Value>) -> Result<Value> {
    match optional_str(args, "name")?.filter(|name| !name.trim().is_empty()) {
        None => socket(config, "GET", "/v1/projects", None),
        Some(name) => {
            let name = crate::state::normalize_project(&name)?
                .ok_or_else(|| Error::Invalid("name is not a project".into()))?;
            socket(config, "GET", &format!("/v1/projects/{name}"), None)
        }
    }
}

fn tool_artifact_list(config: &Config, args: &Map<String, Value>) -> Result<Value> {
    let path = match optional_str(args, "item_id")? {
        Some(item) => format!("/v1/artifacts?item_id={}", crate::cli::url_encode(&item)),
        None => "/v1/artifacts".into(),
    };
    socket(config, "GET", &path, None)
}

fn tool_artifact_show(config: &Config, args: &Map<String, Value>) -> Result<Value> {
    let key = required_str(args, "key")?;
    if key.is_empty() || key.contains('/') || key.len() > 128 {
        return Err(Error::Invalid("key is not an artifact id or slug".into()));
    }
    socket(
        config,
        "GET",
        &format!("/v1/artifacts/{}", crate::cli::url_encode(&key)),
        None,
    )
}

fn tool_add(config: &Config, args: &Map<String, Value>) -> Result<Value> {
    let title = required_str(args, "title")?;
    let mut body = json!({
        "source": "mcp",
        "title": title,
        "body": optional_str(args, "body")?.unwrap_or_default(),
    });
    if let Some(repo) = optional_str(args, "repo")? {
        body["repo"] = json!(repo);
    }
    if let Some(branch) = optional_str(args, "target_branch")? {
        body["target_branch"] = json!(branch);
    }
    if let Some(external_id) = optional_str(args, "external_id")? {
        body["external_id"] = json!(external_id);
    }
    if let Some(source) = optional_str(args, "source")? {
        body["source"] = json!(source);
    }
    if let Some(kind) = optional_str(args, "kind")? {
        body["kind"] = json!(kind);
    }
    if let Some(drop_reason) = optional_str(args, "drop_reason")? {
        body["drop_reason"] = json!(drop_reason);
    }
    if let Some(link) = optional_str(args, "link")? {
        body["link"] = json!(link);
    }
    socket(config, "POST", "/v1/items", Some(body))
}

fn tool_list(config: &Config, args: &Map<String, Value>) -> Result<Value> {
    let path = match optional_str(args, "state")? {
        Some(state) => {
            if state.is_empty() || !state.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                return Err(Error::Invalid("state is not a token".into()));
            }
            format!("/v1/items?state={state}")
        }
        None => "/v1/items".into(),
    };
    socket(config, "GET", &path, None)
}

fn tool_show(config: &Config, args: &Map<String, Value>) -> Result<Value> {
    let id = require_id(args)?;
    socket(config, "GET", &format!("/v1/items/{id}"), None)
}

fn tool_queue(config: &Config, args: &Map<String, Value>) -> Result<Value> {
    let name = required_str(args, "name")?;
    if name != "plan-review" && name != "feedback" {
        return Err(Error::Invalid(
            "queue name must be plan-review or feedback".into(),
        ));
    }
    socket(config, "GET", &format!("/v1/queues/{name}"), None)
}

fn tool_claim(config: &Config, worker_id: &str, args: &Map<String, Value>) -> Result<Value> {
    let id = require_id(args)?;
    let kind = require_kind(args)?;
    let role = required_str(args, "role")?;
    let matches_kind = matches!(
        (kind.as_str(), role.as_str()),
        ("item", "plan" | "revise") | ("job", "implement" | "review")
    );
    if !matches_kind {
        return Err(Error::Invalid(format!("role {role} does not match {kind}")));
    }
    // A missing pid must not become a daemon-spawned claim. Those rows are signaled.
    let pid = require_pid(args)?;
    // A second id would let this process review its own implement claim.
    if let Some(supplied) = optional_str(args, "worker_id")? {
        if supplied != worker_id {
            return Err(Error::Invalid(
                "worker_id does not match this process".into(),
            ));
        }
    }
    let body = json!({
        "role": role,
        "adapter": "mcp",
        "pid": pid,
        "worker_id": worker_id,
    });
    let path = action_path(&kind, &id, "claim")?;
    socket(config, "POST", &path, Some(body))
}

fn tool_heartbeat(config: &Config, args: &Map<String, Value>) -> Result<Value> {
    let (path, token) = token_path(args, "heartbeat")?;
    socket(config, "POST", &path, Some(json!({ "claim_token": token })))
}

fn tool_submit(config: &Config, args: &Map<String, Value>) -> Result<Value> {
    let (path, token) = token_path(args, "submit")?;
    let Some(document) = args.get("document") else {
        return Err(Error::Invalid("document is required".into()));
    };
    if !matches!(document, Value::Object(_) | Value::String(_)) {
        return Err(Error::Invalid(
            "document must be a JSON object or a JSON string".into(),
        ));
    }
    socket(
        config,
        "POST",
        &path,
        Some(json!({ "claim_token": token, "document": document })),
    )
}

fn tool_release(config: &Config, args: &Map<String, Value>) -> Result<Value> {
    let (path, token) = token_path(args, "release")?;
    // Do not forward force, cause, or pid_gone. The daemon sets pid_gone only
    // after it has read /proc, and it does not signal an external pid.
    socket(config, "POST", &path, Some(json!({ "claim_token": token })))
}

fn token_path(args: &Map<String, Value>, action: &str) -> Result<(String, String)> {
    let id = require_id(args)?;
    let kind = require_kind(args)?;
    let token = required_str(args, "claim_token")?;
    if token.is_empty() {
        return Err(Error::Invalid("claim_token is empty".into()));
    }
    Ok((action_path(&kind, &id, action)?, token))
}

fn action_path(kind: &str, id: &str, action: &str) -> Result<String> {
    match kind {
        "item" => Ok(format!("/v1/items/{id}/{action}")),
        "job" => Ok(format!("/v1/jobs/{id}/{action}")),
        _ => Err(Error::Invalid("kind must be item or job".into())),
    }
}

fn require_id(args: &Map<String, Value>) -> Result<String> {
    let id = required_str(args, "id")?;
    if !render::safe_id(&id) {
        return Err(Error::NotFound(id));
    }
    Ok(id)
}

fn require_kind(args: &Map<String, Value>) -> Result<String> {
    let kind = required_str(args, "kind")?;
    if kind != "item" && kind != "job" {
        return Err(Error::Invalid("kind must be item or job".into()));
    }
    Ok(kind)
}

fn require_pid(args: &Map<String, Value>) -> Result<i64> {
    match args.get("pid") {
        None => Err(Error::Invalid("pid is required".into())),
        Some(Value::Null) => Err(Error::Invalid("null pid is refused".into())),
        Some(Value::Number(number)) => {
            let pid = number
                .as_i64()
                .ok_or_else(|| Error::Invalid("pid must be an integer".into()))?;
            if pid <= 0 {
                return Err(Error::Invalid("pid is not alive".into()));
            }
            Ok(pid)
        }
        Some(_) => Err(Error::Invalid("pid must be an integer".into())),
    }
}

fn required_str(args: &Map<String, Value>, key: &str) -> Result<String> {
    match args.get(key) {
        Some(Value::String(value)) => Ok(value.clone()),
        Some(Value::Null) => Err(Error::Invalid(format!("{key} is required"))),
        None => Err(Error::Invalid(format!("{key} is required"))),
        Some(_) => Err(Error::Invalid(format!("{key} must be a string"))),
    }
}

fn optional_str(args: &Map<String, Value>, key: &str) -> Result<Option<String>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) if value.is_empty() => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(Error::Invalid(format!("{key} must be a string"))),
    }
}

fn socket(config: &Config, method: &str, path: &str, body: Option<Value>) -> Result<Value> {
    let bytes = match body {
        Some(body) => {
            Some(serde_json::to_vec(&body).map_err(|err| Error::Invalid(format!("json: {err}")))?)
        }
        None => None,
    };
    let response = cli::daemon_exchange(config, method, path, bytes)?;
    let text = String::from_utf8_lossy(&response.body).into_owned();
    if !(200..300).contains(&response.status) {
        return Err(Error::Invalid(format!("daemon {} {text}", response.status)));
    }
    serde_json::from_str(&text).map_err(|err| Error::Invalid(format!("json: {err}")))
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::{boot_at, scratch_dir, Rm};
    use crate::db::open;
    use rusqlite::params;
    use std::io::Cursor;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    /// One id for every claim in these tests, the same rule as `keel mcp`.
    const WORKER: &str = "mcp:session";

    fn call(cfg: &Config, method: &str, params: Value) -> Value {
        handle_value(
            cfg,
            &json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}),
            WORKER,
        )
        .unwrap()
        .expect("response")
    }

    fn tool(cfg: &Config, name: &str, arguments: Value) -> Value {
        let response = call(
            cfg,
            "tools/call",
            json!({"name": name, "arguments": arguments}),
        );
        assert!(response.get("error").is_none(), "{response}");
        response["result"].clone()
    }

    fn tool_text(result: &Value) -> String {
        result["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .to_string()
    }

    fn item_state(cfg: &Config, id: &str) -> String {
        open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT state FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap()
    }

    #[test]
    fn orchestrator_mode_reads_board_card_and_rejects_writes() {
        let _rm = Rm(scratch_dir());
        let (cfg, _running) = boot_at(&_rm.0).unwrap();
        let listed = handle_value_mode(
            &cfg,
            &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}),
            WORKER,
            true,
        )
        .unwrap()
        .unwrap();
        let names: Vec<&str> = listed["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ORCHESTRATOR_TOOLS);
        for name in [
            "keel_claim",
            "keel_submit",
            "keel_add",
            "keel_approve",
            "keel_merge",
        ] {
            assert!(!names.contains(&name), "{name}");
        }

        let added = call(
            &cfg,
            "tools/call",
            json!({"name": "keel_add", "arguments": {"title": "Chat card", "body": "body"}}),
        );
        let text = added["result"]["content"][0]["text"].as_str().unwrap();
        let created: Value = serde_json::from_str(text).unwrap();
        let id = created["id"].as_str().unwrap().to_string();
        let card = handle_value_mode(
            &cfg,
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {"name": "keel_card", "arguments": {"id": id}}
            }),
            WORKER,
            true,
        )
        .unwrap()
        .unwrap();
        assert_eq!(card["result"]["isError"], false, "{card}");
        let card_text = card["result"]["content"][0]["text"].as_str().unwrap();
        assert!(card_text.contains("Chat card"), "{card_text}");
        let denied = handle_value_mode(
            &cfg,
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {"name": "keel_approve", "arguments": {"id": id}}
            }),
            WORKER,
            true,
        )
        .unwrap()
        .unwrap();
        assert_eq!(denied["result"]["isError"], true, "{denied}");
    }

    #[test]
    fn orchestrator_calendar_tools_are_opt_in() {
        let _rm = Rm(scratch_dir());
        let (cfg, _running) = boot_at(&_rm.0).unwrap();
        let listed = handle_value_mode(
            &cfg,
            &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}),
            WORKER,
            true,
        )
        .unwrap()
        .unwrap();
        let names: Vec<&str> = listed["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert!(!names.contains(&"keel_calendar_list"), "{names:?}");
        assert!(!names.contains(&"keel_calendar_show"), "{names:?}");

        let mut cfg = cfg;
        cfg.orchestrator_calendar = true;
        let listed = handle_value_mode(
            &cfg,
            &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}),
            WORKER,
            true,
        )
        .unwrap()
        .unwrap();
        let names: Vec<&str> = listed["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"keel_calendar_list"), "{names:?}");
        assert!(names.contains(&"keel_calendar_show"), "{names:?}");

        let called = handle_value_mode(
            &cfg,
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "keel_calendar_list",
                    "arguments": {"from": "2026-12-01", "to": "2026-12-31"}
                }
            }),
            WORKER,
            true,
        )
        .unwrap()
        .unwrap();
        assert_eq!(called["result"]["isError"], false, "{called}");
    }

    #[test]
    fn proxy_forwards_tools_and_cannot_merge() {
        let _rm = Rm(scratch_dir());
        let (cfg, running) = boot_at(&_rm.0).unwrap();
        let init = call(&cfg, "initialize", json!({"protocolVersion": "2024-11-05"}));
        assert_eq!(init["result"]["serverInfo"]["name"], "keel");
        assert_eq!(init["result"]["protocolVersion"], "2024-11-05");
        assert!(handle_value(
            &cfg,
            &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            WORKER,
        )
        .unwrap()
        .is_none());

        let listed = call(&cfg, "tools/list", json!({}));
        let names: Vec<&str> = listed["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, TOOLS);
        for name in [
            "keel_approve",
            "keel_accept",
            "keel_reject",
            "keel_merge",
            "keel_drop",
            "keel_waive",
            "keel_permit",
            "keel_retry",
        ] {
            assert!(!names.contains(&name), "{name}");
        }
        let claim_schema = &listed["result"]["tools"][4]["inputSchema"]["required"];
        assert!(claim_schema
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value == "pid"));
        let release_schema = &listed["result"]["tools"][7]["inputSchema"]["required"];
        for key in ["id", "kind", "claim_token"] {
            assert!(release_schema
                .as_array()
                .unwrap()
                .iter()
                .any(|value| value == key));
        }

        let added = tool(
            &cfg,
            "keel_add",
            json!({"title": "Pin the walk", "body": "notes"}),
        );
        assert_eq!(added["isError"], false);
        let created: Value = serde_json::from_str(&tool_text(&added)).unwrap();
        let id = created["id"].as_str().unwrap().to_string();
        let source: String = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT source FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(source, "mcp");

        let rows = tool(&cfg, "keel_list", json!({"state": "inbox"}));
        assert!(tool_text(&rows).contains(&id));
        let shown = tool(&cfg, "keel_show", json!({"id": id}));
        assert!(tool_text(&shown).contains("Pin the walk"));

        let null_pid = tool(
            &cfg,
            "keel_claim",
            json!({"id": id, "kind": "item", "role": "plan", "pid": null}),
        );
        assert_eq!(null_pid["isError"], true);
        assert!(tool_text(&null_pid).contains("null pid"));
        assert_eq!(item_state(&cfg, &id), "inbox");
        let leases: i64 = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM items WHERE claim_token IS NOT NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(leases, 0);

        let foreign = tool(
            &cfg,
            "keel_claim",
            json!({
                "id": id,
                "kind": "item",
                "role": "plan",
                "pid": std::process::id(),
                "worker_id": "mcp:other"
            }),
        );
        assert_eq!(foreign["isError"], true, "{}", tool_text(&foreign));
        assert!(
            tool_text(&foreign).contains("does not match"),
            "{}",
            tool_text(&foreign)
        );
        assert_eq!(item_state(&cfg, &id), "inbox");

        let dead = tool(
            &cfg,
            "keel_claim",
            json!({"id": id, "kind": "item", "role": "plan", "pid": 2147483646}),
        );
        assert_eq!(dead["isError"], true);
        assert!(tool_text(&dead).contains("pid"), "{}", tool_text(&dead));
        assert_eq!(item_state(&cfg, &id), "inbox");

        let mut child = Command::new("sleep").arg("60").spawn().unwrap();
        let pid = i64::from(child.id());
        let claimed = tool(
            &cfg,
            "keel_claim",
            json!({"id": id, "kind": "item", "role": "plan", "pid": pid}),
        );
        assert_eq!(claimed["isError"], false, "{}", tool_text(&claimed));
        let claim: Value = serde_json::from_str(&tool_text(&claimed)).unwrap();
        let token = claim["claim_token"].as_str().unwrap().to_string();
        let (external, claim_pid, pgid): (i64, i64, Option<i64>) = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT claim_external, claim_pid, claim_pgid FROM items WHERE id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(external, 1);
        assert_eq!(claim_pid, pid);
        assert!(pgid.is_none());
        let worker: String = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT claim_worker FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(worker, WORKER);
        assert!(crate::psinfo::pid_visible(pid));

        let beat = tool(
            &cfg,
            "keel_heartbeat",
            json!({"id": id, "kind": "item", "claim_token": token}),
        );
        assert_eq!(beat["isError"], false, "{}", tool_text(&beat));
        assert!(tool_text(&beat).contains("lease_until"));

        let refused = tool(
            &cfg,
            "keel_release",
            json!({
                "id": id,
                "kind": "item",
                "claim_token": token,
                "force": true,
                "pid_gone": true,
                "cause": "expiry",
            }),
        );
        assert_eq!(refused["isError"], true, "{}", tool_text(&refused));
        assert!(
            tool_text(&refused).contains("409"),
            "{}",
            tool_text(&refused)
        );
        assert_eq!(item_state(&cfg, &id), "planning");
        // Live external pid: release did not signal it.
        assert!(crate::psinfo::pid_visible(pid));

        let _ = child.kill();
        let _ = child.wait();
        assert!(!crate::psinfo::pid_visible(pid));
        let released = tool(
            &cfg,
            "keel_release",
            json!({"id": id, "kind": "item", "claim_token": token}),
        );
        assert_eq!(released["isError"], false, "{}", tool_text(&released));
        assert_eq!(item_state(&cfg, &id), "inbox");

        let again = tool(
            &cfg,
            "keel_claim",
            json!({
                "id": id,
                "kind": "item",
                "role": "plan",
                "pid": std::process::id(),
                "worker_id": WORKER
            }),
        );
        assert_eq!(again["isError"], false, "{}", tool_text(&again));
        let again: Value = serde_json::from_str(&tool_text(&again)).unwrap();
        let token = again["claim_token"].as_str().unwrap();
        let submitted = tool(
            &cfg,
            "keel_submit",
            json!({
                "id": id,
                "kind": "item",
                "claim_token": token,
                "document": {"summary": "s", "state": "merged", "jobs": [{"title": "Do"}]}
            }),
        );
        assert_eq!(submitted["isError"], false, "{}", tool_text(&submitted));
        assert_eq!(item_state(&cfg, &id), "awaiting_plan_review");
        assert_ne!(item_state(&cfg, &id), "merged");

        let queue = tool(&cfg, "keel_queue", json!({"name": "plan-review"}));
        assert_eq!(queue["isError"], false, "{}", tool_text(&queue));
        assert!(tool_text(&queue).contains(&id));
        let queued: Value = serde_json::from_str(&tool_text(&queue)).unwrap();
        assert!(queued["rows"][0]["url"].as_str().unwrap().contains("/plan"));

        open(&cfg.db_path)
            .unwrap()
            .execute(
                "INSERT INTO jobs (id, item_id, title, acceptance, state, depth, ord, updated_at)
                 VALUES ('j_fb', ?1, 'Look', '', 'feedback_pending', 1, 0, '2026-11-25T00:00:00Z')",
                params![id],
            )
            .unwrap();
        let feedback = tool(&cfg, "keel_queue", json!({"name": "feedback"}));
        assert_eq!(feedback["isError"], false, "{}", tool_text(&feedback));
        let feedback_body: Value = serde_json::from_str(&tool_text(&feedback)).unwrap();
        assert_eq!(feedback_body["rows"][0]["id"], "j_fb");
        assert_eq!(feedback_body["rows"][0]["item_id"], id);
        assert!(feedback_body["rows"][0].get("url").is_none());
        assert!(!tool_text(&feedback).contains("/review"));

        open(&cfg.db_path)
            .unwrap()
            .execute(
                "UPDATE items SET state = 'awaiting_merge' WHERE id = ?1",
                params![id],
            )
            .unwrap();
        for name in [
            "keel_merge",
            "keel_approve",
            "keel_accept",
            "keel_reject",
            "keel_drop",
            "keel_waive",
            "keel_permit",
            "keel_retry",
        ] {
            let result = tool(&cfg, name, json!({"id": id, "state": "merged"}));
            assert_eq!(result["isError"], true, "{name} {}", tool_text(&result));
            assert_eq!(item_state(&cfg, &id), "awaiting_merge");
        }
        let sneak = tool(
            &cfg,
            "keel_submit",
            json!({
                "id": id,
                "kind": "item",
                "claim_token": "nope",
                "document": {"state": "merged"}
            }),
        );
        assert_eq!(sneak["isError"], true, "{}", tool_text(&sneak));
        assert_eq!(item_state(&cfg, &id), "awaiting_merge");

        let mut stream = std::net::TcpStream::connect(("127.0.0.1", cfg.port)).unwrap();
        let posted = crate::http::exchange(&mut stream, "POST", "/v1/items", Some(b"{}")).unwrap();
        assert_eq!(posted.status, 405);
        drop(running);
    }

    #[test]
    fn job_submit_uses_the_worktree_and_does_not_merge() {
        let _rm = Rm(scratch_dir());
        let (cfg, running) = boot_at(&_rm.0).unwrap();
        let added = tool(&cfg, "keel_add", json!({"title": "Implement"}));
        let created: Value = serde_json::from_str(&tool_text(&added)).unwrap();
        let item_id = created["id"].as_str().unwrap().to_string();
        let repo = _rm.0.join("repo");
        let head = crate::git::init_repo(&repo);
        open(&cfg.db_path)
            .unwrap()
            .execute(
                "UPDATE items SET state = 'awaiting_implementation', repo = ?1, target_branch = 'main', base_sha = ?2
                 WHERE id = ?3",
                params![repo.to_str().unwrap(), head, item_id],
            )
            .unwrap();
        open(&cfg.db_path)
            .unwrap()
            .execute(
                "INSERT INTO jobs (id, item_id, title, acceptance, state, depth, ord, base_sha, updated_at)
                 VALUES ('j_mcp', ?1, 'Leaf', '', 'queued', 1, 0, ?2, '2026-11-25T00:00:00Z')",
                params![item_id, head],
            )
            .unwrap();
        let claimed = tool(
            &cfg,
            "keel_claim",
            json!({
                "id": "j_mcp",
                "kind": "job",
                "role": "implement",
                "pid": std::process::id()
            }),
        );
        assert_eq!(claimed["isError"], false, "{}", tool_text(&claimed));
        let claim: Value = serde_json::from_str(&tool_text(&claimed)).unwrap();
        let token = claim["claim_token"].as_str().unwrap();
        let worktree = claim["worktree"].as_str().unwrap();
        let worker: String = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT claim_worker FROM jobs WHERE id = 'j_mcp'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(worker, WORKER);
        crate::git::commit_file(Path::new(worktree), "leaf.txt", b"leaf\n");
        let submitted = tool(
            &cfg,
            "keel_submit",
            json!({
                "id": "j_mcp",
                "kind": "job",
                "claim_token": token,
                "document": {"state": "merged"}
            }),
        );
        assert_eq!(submitted["isError"], false, "{}", tool_text(&submitted));
        let body: Value = serde_json::from_str(&tool_text(&submitted)).unwrap();
        assert_eq!(body["state"], "ready_for_review");
        assert_eq!(body["item_state"], "implementing");
        assert_ne!(item_state(&cfg, &item_id), "merged");
        drop(running);
    }

    #[test]
    fn plan_submit_refuses_a_dirty_or_moved_tree_then_removes_the_worktree() {
        let _rm = Rm(scratch_dir());
        let (cfg, running) = boot_at(&_rm.0).unwrap();
        let repo = _rm.0.join("repo");
        crate::git::init_repo(&repo);
        let added = tool(
            &cfg,
            "keel_add",
            json!({
                "title": "Plan the walk",
                "repo": repo.to_str().unwrap(),
                "target_branch": "feat"
            }),
        );
        assert_eq!(added["isError"], false, "{}", tool_text(&added));
        let created: Value = serde_json::from_str(&tool_text(&added)).unwrap();
        let id = created["id"].as_str().unwrap().to_string();
        let claimed = tool(
            &cfg,
            "keel_claim",
            json!({
                "id": id,
                "kind": "item",
                "role": "plan",
                "pid": std::process::id()
            }),
        );
        assert_eq!(claimed["isError"], false, "{}", tool_text(&claimed));
        let claim: Value = serde_json::from_str(&tool_text(&claimed)).unwrap();
        let token = claim["claim_token"].as_str().unwrap().to_string();
        let worktree = PathBuf::from(claim["worktree"].as_str().unwrap());
        assert!(worktree.is_dir());
        let stored = snapshot_text(&cfg, &id).expect("claim snapshot");
        let stored: Value = serde_json::from_str(&stored).unwrap();
        let tree_head = stored["worktree_head"].as_str().unwrap().to_string();
        assert!(!tree_head.is_empty());

        let document = json!({"summary": "s", "jobs": [{"title": "Do"}]});
        std::fs::write(worktree.join("dirty.txt"), b"nope\n").unwrap();
        let dirty = submit_plan(&cfg, &id, &token, &document);
        assert_eq!(dirty["isError"], true, "{}", tool_text(&dirty));
        assert!(
            tool_text(&dirty).contains("detached worktree is dirty"),
            "{}",
            tool_text(&dirty)
        );
        assert_eq!(item_state(&cfg, &id), "planning");
        assert!(worktree.is_dir());
        std::fs::remove_file(worktree.join("dirty.txt")).unwrap();

        std::fs::write(repo.join("primary.txt"), b"moved\n").unwrap();
        let primary = submit_plan(&cfg, &id, &token, &document);
        assert_eq!(primary["isError"], true, "{}", tool_text(&primary));
        assert!(
            tool_text(&primary).contains("primary checkout changed"),
            "{}",
            tool_text(&primary)
        );
        assert_eq!(item_state(&cfg, &id), "planning");
        std::fs::remove_file(repo.join("primary.txt")).unwrap();

        crate::git::commit_file(&worktree, "leaf.txt", b"leaf\n");
        let moved = submit_plan(&cfg, &id, &token, &document);
        assert_eq!(moved["isError"], true, "{}", tool_text(&moved));
        assert!(
            tool_text(&moved).contains("detached worktree HEAD moved"),
            "{}",
            tool_text(&moved)
        );
        assert_eq!(item_state(&cfg, &id), "planning");
        let reset = Command::new("git")
            .args([
                "-C",
                worktree.to_str().unwrap(),
                "reset",
                "--hard",
                &tree_head,
            ])
            .status()
            .unwrap();
        assert!(reset.success());

        let submitted = submit_plan(&cfg, &id, &token, &document);
        assert_eq!(submitted["isError"], false, "{}", tool_text(&submitted));
        assert_eq!(item_state(&cfg, &id), "awaiting_plan_review");
        assert!(snapshot_text(&cfg, &id).is_none());
        assert!(!worktree.exists());
        drop(running);
    }

    fn snapshot_text(cfg: &Config, id: &str) -> Option<String> {
        open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT claim_snapshot FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn submit_plan(cfg: &Config, id: &str, token: &str, document: &Value) -> Value {
        tool(
            cfg,
            "keel_submit",
            json!({
                "id": id,
                "kind": "item",
                "claim_token": token,
                "document": document
            }),
        )
    }

    #[test]
    fn oversized_frame_is_a_jsonrpc_error_and_stops() {
        let cfg = Config {
            profile: "default".into(),
            port: 1,
            data_dir: PathBuf::from("/tmp"),
            work_root: PathBuf::from("/tmp"),
            runtime_dir: PathBuf::from("/tmp"),
            socket_path: PathBuf::from("/tmp/keel.sock"),
            lock_path: PathBuf::from("/tmp/keel.lock"),
            db_path: PathBuf::from("/tmp/keel.db"),
            docs_dir: PathBuf::from("/tmp"),
            publish_root: PathBuf::from("/tmp"),
            config_dir: PathBuf::from("/tmp"),
            intakes: Vec::new(),
            source_adapters: std::collections::BTreeMap::new(),
            auto_plan: std::collections::BTreeSet::new(),
            default_adapter: None,
            project: None,
            adapters: std::collections::BTreeMap::new(),
            teams: None,
            pr_skill: None,
            pr_skills: std::collections::BTreeMap::new(),
            chat_bridge: None,
            chat_adapter: "claude".into(),
            chat_model: None,
            orchestrator_calendar: false,
            chat_skills: Vec::new(),
            remote: Default::default(),
            one_click_envs: Default::default(),
            artifacts: Default::default(),
            firmware: Default::default(),
            client: Default::default(),
            tui: Default::default(),
        };
        let mut oversized = format!("Content-Length: {}\r\n\r\n", BODY_MAX + 1);
        oversized.push_str("{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n");
        let text = drive_text(&cfg, oversized.as_bytes());
        assert!(text.contains("jsonrpc"), "{text}");
        assert!(text.contains("exceeds"), "{text}");
        assert!(!text.contains("\"result\""), "{text}");

        let mut line = vec![b'{'];
        line.extend(std::iter::repeat(b'x').take(BODY_MAX));
        line.push(b'\n');
        let text = drive_text(&cfg, &line);
        assert!(text.contains("exceeds"), "{text}");
        assert!(!text.contains("\"result\""), "{text}");

        let text = drive_text(
            &cfg,
            b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"ping\"}\n",
        );
        assert!(text.contains("\"result\""), "{text}");
    }

    fn drive_text(cfg: &Config, input: &[u8]) -> String {
        let mut out = Vec::new();
        drive(cfg, WORKER, &mut Cursor::new(input), &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn find_rows_tokenizes_fuzzy_queries_and_returns_compact_rows_by_default() {
        let rows = vec![
            json!({"id": "k_1", "title": "Fix CMS image upload", "state": "implementing", "project": "aeos", "updated_at": "2026-12-18T02:00:00Z", "body": "secret"}),
            json!({"id": "k_2", "title": "UAT release", "state": "awaiting_plan_review", "project": "aeos", "updated_at": "2026-12-18T01:00:00Z", "body": "uat"}),
            json!({"id": "k_3", "title": "Other card", "state": "inbox", "updated_at": "2026-12-18T03:00:00Z"}),
        ];
        let found = find_rows(&rows, "the CMS upload card", 10, false);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0]["id"], "k_1");
        assert!(found[0].get("body").is_none());
        assert!(found[0]["score"].as_i64().unwrap() > 0);

        let typo = find_rows(&rows, "UAT relase", 10, false);
        assert_eq!(typo[0]["id"], "k_2", "{typo:?}");

        let full = find_rows(&rows, "CMS", 10, true);
        assert_eq!(full[0]["id"], "k_1");
        assert_eq!(full[0]["body"], "secret");
        assert_eq!(find_rows(&rows, "nothing matches this", 10, false).len(), 0);
    }

}
