//! Herdr is the terminal for an interactive Claude session.
//! The daemon talks to the Herdr server socket. It does not need to be inside
//! a pane. The keel workspace is never focused.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::db::{Error, Result};

const WORKSPACE: &str = "keel";
/// How long a session may keep writing the previous turn before the next
/// prompt gives up and starts a new pane.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(30);
/// After the prompt is sent, the session must leave idle. A prompt typed
/// while Claude is still drawing its last message is accepted by Herdr and
/// then lost.
const ACCEPT_TIMEOUT: Duration = Duration::from_secs(2);
const ACCEPT_POLL: Duration = Duration::from_millis(100);
/// How long a freshly split pane may take to become a shell `agent start` accepts.
const PANE_READY_TIMEOUT: Duration = Duration::from_secs(15);
const PANE_READY_POLL: Duration = Duration::from_millis(250);
const TURN_END_POLL: Duration = Duration::from_millis(500);

pub(crate) fn ensure_herdr_on_path() -> Result<PathBuf> {
    ensure_herdr(&std::env::var("PATH").unwrap_or_default())
}

pub(crate) fn ensure_herdr(path: &str) -> Result<PathBuf> {
    for dir in path.split(':') {
        if dir.is_empty() {
            continue;
        }
        let candidate = Path::new(dir).join("herdr");
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    Err(Error::Invalid("herdr is not on PATH".into()))
}

/// One Herdr agent per card and session suffix. Prompting cannot change the
/// mode a session was started with, so a role that must not resume it uses
/// another suffix.
pub(crate) fn agent_name(item_id: &str, mode: &str) -> String {
    let mut name = String::new();
    for ch in item_id.chars().filter(|ch| ch.is_ascii_alphanumeric()) {
        if name.len() == 24 {
            break;
        }
        name.push(ch.to_ascii_lowercase());
    }
    if !name.starts_with(|ch: char| ch.is_ascii_lowercase()) {
        name.insert(0, 'k');
    }
    if name.is_empty() {
        name.push_str("kcard");
    }
    name.push('-');
    for ch in mode.chars().filter(|ch| ch.is_ascii_alphanumeric()) {
        if name.len() == 32 {
            break;
        }
        name.push(ch.to_ascii_lowercase());
    }
    name
}

/// Start Claude in the keel workspace, or prompt the card's existing session.
/// `cwd` is the worktree. The user's current workspace is not focused.
pub(crate) fn prompt_claude(
    bin: &Path,
    agent: &str,
    cwd: &Path,
    mode: &str,
    prompt: &str,
    tools: &[String],
    settings: Option<&Path>,
) -> Result<()> {
    check_name(agent)?;
    if mode.is_empty() || mode.chars().any(|ch| !(ch.is_ascii_alphanumeric())) {
        return Err(Error::Invalid("permission mode is not a word".into()));
    }
    let cwd_text = cwd
        .to_str()
        .filter(|text| !text.is_empty())
        .ok_or_else(|| Error::Invalid("worktree path is not utf-8".into()))?;
    // A session that is still finishing the previous turn will not take a
    // prompt. Wait until it is idle. If it never is, or the prompt does not
    // start a turn, close it and start another pane.
    if agent_listed(bin, agent)? {
        match turn(bin, agent)? {
            Turn::Unknown => {
                prompt_agent(bin, cwd, agent, prompt)?;
                return Ok(());
            }
            Turn::Absent => {}
            Turn::Running => {
                let ready = matches!(wait_settled(bin, agent)?, Settled::Ready);
                if ready && deliver(bin, cwd, agent, prompt)? {
                    return Ok(());
                }
                close_agent(bin, agent)?;
            }
            Turn::Settled => {
                if deliver(bin, cwd, agent, prompt)? {
                    return Ok(());
                }
                close_agent(bin, agent)?;
            }
        }
    }
    let workspace = ensure_workspace(bin, cwd_text)?;
    let pane = free_pane(bin, &workspace, cwd)?;
    let mut args = vec![
        "agent".into(),
        "start".into(),
        agent.into(),
        "--kind".into(),
        "claude".into(),
        "--pane".into(),
        pane,
        "--".into(),
        "--permission-mode".into(),
        mode.into(),
    ];
    for tool in tools {
        args.push("--allowedTools".into());
        args.push(tool.clone());
    }
    if let Some(settings) = settings {
        let path = settings
            .to_str()
            .filter(|text| !text.is_empty())
            .ok_or_else(|| Error::Invalid("settings path is not utf-8".into()))?;
        args.push("--settings".into());
        args.push(path.into());
    }
    // A pane that was split a moment ago may not have its shell yet.
    let deadline = Instant::now() + PANE_READY_TIMEOUT;
    loop {
        match herdr(bin, cwd, &args) {
            Ok(_) => break,
            Err(err)
                if err.to_string().contains("agent_pane_busy") && Instant::now() < deadline =>
            {
                thread::sleep(PANE_READY_POLL);
            }
            Err(err) => return Err(err),
        }
    }
    args.clear();
    prompt_agent(bin, cwd, agent, prompt)?;
    Ok(())
}

/// Prompt a session that is already running. A busy pane is an error.
/// This does not close the agent or start another one.
pub(crate) fn prompt_settled(bin: &Path, cwd: &Path, agent: &str, prompt: &str) -> Result<()> {
    check_name(agent)?;
    if !agent_listed(bin, agent)? {
        return Err(Error::Invalid("session is not running".into()));
    }
    match turn(bin, agent)? {
        Turn::Absent => Err(Error::Invalid("session is not running".into())),
        Turn::Unknown => prompt_agent(bin, cwd, agent, prompt),
        Turn::Settled => {
            if deliver(bin, cwd, agent, prompt)? {
                Ok(())
            } else {
                Err(Error::Invalid("prompt was not accepted".into()))
            }
        }
        Turn::Running => match wait_settled(bin, agent)? {
            Settled::Ready => {
                if deliver(bin, cwd, agent, prompt)? {
                    Ok(())
                } else {
                    Err(Error::Invalid("prompt was not accepted".into()))
                }
            }
            Settled::GiveUp => Err(Error::Invalid("session is still busy".into())),
        },
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AgentSnap {
    pub absent: bool,
    pub blocked: bool,
    pub pane_id: Option<String>,
}

pub(crate) fn agent_snap(bin: &Path, agent: &str) -> Result<AgentSnap> {
    check_name(agent)?;
    match herdr_value(
        bin,
        Path::new("."),
        &["agent".into(), "get".into(), agent.into()],
    ) {
        Err(err) if err.to_string().contains("agent_not_found") => Ok(AgentSnap {
            absent: true,
            blocked: false,
            pane_id: None,
        }),
        Err(err) => Err(err),
        Ok(value) => {
            let agent = value.get("result").and_then(|result| result.get("agent"));
            let status = agent
                .and_then(|agent| agent.get("agent_status"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let pane_id = agent
                .and_then(|agent| agent.get("pane_id"))
                .and_then(Value::as_str)
                .map(str::to_string);
            Ok(AgentSnap {
                absent: false,
                blocked: status == "blocked",
                pane_id,
            })
        }
    }
}

/// `herdr pane read` is plain text. Do not parse it as JSON.
pub(crate) fn pane_text(bin: &Path, pane_id: &str, lines: u32) -> Result<String> {
    if pane_id.is_empty()
        || pane_id.len() > 80
        || !pane_id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == ':' || ch == '_' || ch == '-')
    {
        return Err(Error::Invalid("pane id is not a token".into()));
    }
    let count = lines.to_string();
    herdr_text(
        bin,
        Path::new("."),
        &[
            "pane".into(),
            "read".into(),
            "--lines".into(),
            count,
            "--format".into(),
            "text".into(),
            pane_id.into(),
        ],
    )
}

pub(crate) fn agent_alive(bin: &Path, agent: &str) -> Result<bool> {
    Ok(!matches!(
        agent_presence(bin, agent)?,
        AgentPresence::Absent
    ))
}

/// Wait until the session's turn has ended, at most `timeout`. A worker
/// may write its result file before the commit it describes, for example
/// while a subagent is still committing. An unknown status does not wait.
pub(crate) fn wait_turn_end(bin: &Path, agent: &str, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        match turn(bin, agent)? {
            Turn::Absent | Turn::Settled | Turn::Unknown => return Ok(()),
            Turn::Running if Instant::now() >= deadline => return Ok(()),
            Turn::Running => thread::sleep(TURN_END_POLL),
        }
    }
}

/// `done` and `idle` are a finished turn. `working` and `blocked` are not.
/// An unknown status stays `Busy` so a session is not closed by mistake.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Turn {
    Absent,
    /// `idle` or `done`. The composer can take a prompt.
    Settled,
    /// `working` or `blocked`. A prompt sent now is lost.
    Running,
    /// No status field. The caller cannot tell, so it prompts as before.
    Unknown,
}

enum Settled {
    Ready,
    GiveUp,
}

fn turn(bin: &Path, agent: &str) -> Result<Turn> {
    check_name(agent)?;
    let value = herdr_value(
        bin,
        Path::new("."),
        &["agent".into(), "get".into(), agent.into()],
    );
    match value {
        Err(err) if err.to_string().contains("agent_not_found") => Ok(Turn::Absent),
        Err(err) => Err(err),
        Ok(value) => {
            let status = value
                .get("result")
                .and_then(|result| result.get("agent"))
                .and_then(|agent| agent.get("agent_status"))
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(match status {
                "idle" | "done" => Turn::Settled,
                "working" | "blocked" => Turn::Running,
                _ => Turn::Unknown,
            })
        }
    }
}

fn wait_settled(bin: &Path, agent: &str) -> Result<Settled> {
    let timeout = SETTLE_TIMEOUT.as_millis().to_string();
    match herdr(
        bin,
        Path::new("."),
        &[
            "agent".into(),
            "wait".into(),
            agent.into(),
            "--until".into(),
            "idle".into(),
            "--until".into(),
            "done".into(),
            "--timeout".into(),
            timeout,
        ],
    ) {
        Ok(_) => Ok(Settled::Ready),
        Err(err) if err.to_string().contains("agent_not_found") => Ok(Settled::GiveUp),
        Err(err)
            if err
                .to_string()
                .contains("timed out waiting for agent status") =>
        {
            Ok(Settled::GiveUp)
        }
        Err(err) => Err(err),
    }
}

/// Send the prompt, then require the session to leave idle. `false` means
/// the text did not start a turn.
fn deliver(bin: &Path, cwd: &Path, agent: &str, prompt: &str) -> Result<bool> {
    match prompt_agent(bin, cwd, agent, prompt) {
        Ok(()) => {}
        Err(err) if err.to_string().contains("agent_not_found") => return Ok(false),
        Err(err) => return Err(err),
    }
    let deadline = Instant::now() + ACCEPT_TIMEOUT;
    loop {
        match turn(bin, agent)? {
            Turn::Running | Turn::Unknown => return Ok(true),
            Turn::Absent => return Ok(false),
            Turn::Settled => {
                if Instant::now() >= deadline {
                    return Ok(false);
                }
                thread::sleep(ACCEPT_POLL);
            }
        }
    }
}

/// `done` and `idle` are a finished turn. `working` and `blocked` are not.
/// An unknown status stays `Busy` so a session is not closed by mistake.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AgentPresence {
    Absent,
    Busy,
    Finished,
}

pub(crate) fn agent_presence(bin: &Path, agent: &str) -> Result<AgentPresence> {
    check_name(agent)?;
    let value = herdr_value(
        bin,
        Path::new("."),
        &["agent".into(), "get".into(), agent.into()],
    );
    match value {
        // The formatted error always contains the subcommand. Only a missing
        // agent means the session is gone. A dead server is a real failure.
        Err(err) if err.to_string().contains("agent_not_found") => Ok(AgentPresence::Absent),
        Err(err) => Err(err),
        Ok(value) => {
            let status = value
                .get("result")
                .and_then(|result| result.get("agent"))
                .and_then(|agent| agent.get("agent_status"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if status == "done" || status == "idle" {
                Ok(AgentPresence::Finished)
            } else {
                Ok(AgentPresence::Busy)
            }
        }
    }
}

/// Close the pane that holds this agent. Intake calls this after the result
/// is read, and again when a previous run left a finished session behind.
/// A card session is not closed: the next role prompts that same session.
/// A missing agent is already closed. The last pane of the `keel` workspace
/// may refuse `pane close`; that workspace is then closed and created again
/// on the next run.
pub(crate) fn close_agent(bin: &Path, agent: &str) -> Result<()> {
    check_name(agent)?;
    let value = herdr_value(
        bin,
        Path::new("."),
        &["agent".into(), "get".into(), agent.into()],
    );
    let value = match value {
        Err(err) if err.to_string().contains("agent_not_found") => return Ok(()),
        other => other?,
    };
    let row = value
        .get("result")
        .and_then(|result| result.get("agent"))
        .ok_or_else(|| Error::Invalid("herdr agent get returned no agent".into()))?;
    let pane = row
        .get("pane_id")
        .and_then(Value::as_str)
        .filter(|pane| !pane.is_empty())
        .ok_or_else(|| Error::Invalid("herdr agent get returned no pane".into()))?;
    let workspace = row.get("workspace_id").and_then(Value::as_str);
    match herdr(
        bin,
        Path::new("."),
        &["pane".into(), "close".into(), pane.to_string()],
    ) {
        Ok(_) => Ok(()),
        Err(err) if err.to_string().contains("confirmation_required") => {
            let Some(workspace) = workspace else {
                return Err(err);
            };
            if keel_workspace(bin)?.as_deref() != Some(workspace) {
                return Err(err);
            }
            herdr(
                bin,
                Path::new("."),
                &["workspace".into(), "close".into(), workspace.to_string()],
            )?;
            Ok(())
        }
        Err(err) => Err(err),
    }
}

fn keel_workspace(bin: &Path) -> Result<Option<String>> {
    let listed = herdr(bin, Path::new("."), &["workspace".into(), "list".into()])?;
    Ok(workspace_id(&listed))
}

fn check_name(agent: &str) -> Result<()> {
    let mut chars = agent.chars();
    let Some(first) = chars.next() else {
        return Err(Error::Invalid("agent name is empty".into()));
    };
    if !first.is_ascii_lowercase()
        || agent.len() > 32
        || chars
            .any(|ch| !(ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-'))
    {
        return Err(Error::Invalid("agent name is not a herdr name".into()));
    }
    Ok(())
}

fn ensure_workspace(bin: &Path, cwd: &str) -> Result<String> {
    let listed = herdr(bin, Path::new(cwd), &["workspace".into(), "list".into()])?;
    if let Some(id) = workspace_id(&listed) {
        return Ok(id);
    }
    let created = herdr(
        bin,
        Path::new(cwd),
        &[
            "workspace".into(),
            "create".into(),
            "--label".into(),
            WORKSPACE.into(),
            "--cwd".into(),
            cwd.into(),
            "--no-focus".into(),
        ],
    )?;
    created
        .get("result")
        .and_then(|result| result.get("workspace"))
        .and_then(|workspace| workspace.get("workspace_id"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| Error::Invalid("herdr workspace create returned no id".into()))
}

fn workspace_id(value: &Value) -> Option<String> {
    value
        .get("result")?
        .get("workspaces")?
        .as_array()?
        .iter()
        .find(|row| row.get("label").and_then(Value::as_str) == Some(WORKSPACE))
        .and_then(|row| row.get("workspace_id"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn free_pane(bin: &Path, workspace: &str, cwd: &Path) -> Result<String> {
    let cwd_text = cwd
        .to_str()
        .filter(|text| !text.is_empty())
        .ok_or_else(|| Error::Invalid("worktree path is not utf-8".into()))?;
    let listed = herdr(
        bin,
        cwd,
        &[
            "pane".into(),
            "list".into(),
            "--workspace".into(),
            workspace.into(),
        ],
    )?;
    let panes = listed
        .get("result")
        .and_then(|result| result.get("panes"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let agents = herdr(bin, cwd, &["agent".into(), "list".into()])?;
    let busy: Vec<String> = agents
        .get("result")
        .and_then(|result| result.get("agents"))
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    row.get("pane_id")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .collect()
        })
        .unwrap_or_default();
    // A free shell is reused only when it is already in this worktree.
    // Otherwise Claude would edit whatever directory that pane was left in.
    if let Some(pane) = panes.iter().find(|row| {
        let Some(id) = row.get("pane_id").and_then(Value::as_str) else {
            return false;
        };
        if busy.iter().any(|held| held == id) {
            return false;
        }
        pane_cwd_matches(row, cwd)
    }) {
        if let Some(id) = pane.get("pane_id").and_then(Value::as_str) {
            // A plan worktree is deleted and made again for each claim. The
            // shell then sits in the deleted directory under the same path,
            // and Claude refuses to start there. Enter the new one first.
            let quoted = format!("cd '{}'", cwd_text.replace('\'', "'\\''"));
            // `pane run` prints nothing on success.
            herdr_text(bin, cwd, &["pane".into(), "run".into(), id.into(), quoted])?;
            return Ok(id.to_string());
        }
    }
    let split_from = panes
        .first()
        .and_then(|row| row.get("pane_id"))
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Invalid("keel workspace has no pane".into()))?;
    let split = herdr(
        bin,
        cwd,
        &[
            "pane".into(),
            "split".into(),
            split_from.into(),
            "--direction".into(),
            "down".into(),
            "--cwd".into(),
            cwd_text.into(),
            "--no-focus".into(),
        ],
    )?;
    split
        .get("result")
        .and_then(|result| result.get("pane"))
        .and_then(|pane| pane.get("pane_id"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| Error::Invalid("herdr pane split returned no id".into()))
}

fn pane_cwd_matches(row: &Value, cwd: &Path) -> bool {
    let Some(reported) = row
        .get("foreground_cwd")
        .and_then(Value::as_str)
        .or_else(|| row.get("cwd").and_then(Value::as_str))
    else {
        return false;
    };
    same_path(Path::new(reported), cwd)
}

fn same_path(left: &Path, right: &Path) -> bool {
    match (std::fs::canonicalize(left), std::fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => left == right,
    }
}

fn agent_listed(bin: &Path, agent: &str) -> Result<bool> {
    let listed = herdr(bin, Path::new("."), &["agent".into(), "list".into()])?;
    let found = listed
        .get("result")
        .and_then(|result| result.get("agents"))
        .and_then(Value::as_array)
        .is_some_and(|rows| {
            rows.iter().any(|row| {
                // `name` is the name passed to `agent start`. `agent` is the
                // kind (`claude`), and matching that would treat every Claude
                // pane as this card.
                row.get("name").and_then(Value::as_str) == Some(agent)
            })
        });
    Ok(found)
}

fn prompt_agent(bin: &Path, cwd: &Path, agent: &str, prompt: &str) -> Result<()> {
    herdr(
        bin,
        cwd,
        &["agent".into(), "prompt".into(), agent.into(), prompt.into()],
    )?;
    Ok(())
}

fn herdr(bin: &Path, cwd: &Path, args: &[String]) -> Result<Value> {
    herdr_value(bin, cwd, args)
}

fn herdr_text(bin: &Path, cwd: &Path, args: &[String]) -> Result<String> {
    let output = herdr_output(bin, cwd, args)?;
    String::from_utf8(output.stdout).map_err(|_| Error::Invalid("herdr output is not utf-8".into()))
}

fn herdr_value(bin: &Path, cwd: &Path, args: &[String]) -> Result<Value> {
    if args.iter().any(|arg| arg == "--focus") {
        return Err(Error::Invalid("refusing to focus a herdr workspace".into()));
    }
    if args
        .iter()
        .any(|arg| arg == "-p" || arg == "--message" || arg == "bypassPermissions")
    {
        return Err(Error::Invalid("refusing a headless claude flag".into()));
    }
    let output = herdr_output(bin, cwd, args)?;
    let text = String::from_utf8(output.stdout)
        .map_err(|_| Error::Invalid("herdr output is not utf-8".into()))?;
    serde_json::from_str(&text)
        .map_err(|err| Error::Invalid(format!("herdr {} is not JSON: {err}", label(args))))
}

fn herdr_output(bin: &Path, cwd: &Path, args: &[String]) -> Result<std::process::Output> {
    if args.iter().any(|arg| arg == "--focus") {
        return Err(Error::Invalid("refusing to focus a herdr workspace".into()));
    }
    if args
        .iter()
        .any(|arg| arg == "-p" || arg == "--message" || arg == "bypassPermissions")
    {
        return Err(Error::Invalid("refusing a headless claude flag".into()));
    }
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = cmd
        .output()
        .map_err(|err| Error::Invalid(format!("herdr {}: {err}", args.join(" "))))?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        return Err(Error::Invalid(format!(
            "herdr {}: {}",
            label(args),
            err.trim()
        )));
    }
    Ok(output)
}

fn label(args: &[String]) -> String {
    match (args.first(), args.get(1)) {
        (Some(group), Some(sub)) => format!("{group} {sub}"),
        (Some(group), None) => group.clone(),
        _ => "herdr".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        agent_name, agent_presence, agent_snap, close_agent, pane_text, prompt_claude,
        prompt_settled, wait_turn_end, AgentPresence,
    };

    fn scratch() -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "keel-herdr-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn the_keel_workspace_is_created_unfocused_and_then_reused() {
        let dir = scratch();
        let work = dir.join("work");
        std::fs::create_dir_all(&work).unwrap();
        let bin = dir.join("herdr");
        let state = dir.join("state");
        std::fs::write(
            &bin,
            format!(
                r#"#!/bin/sh
set -eu
state={state}
mkdir -p "$state"
printf '%s\n' "$*" >> "$state/log"
case "$1 $2" in
  'workspace list')
    if [ -f "$state/id" ]; then
      printf '%s\n' '{{"result":{{"workspaces":[{{"workspace_id":"wKeel","label":"keel"}}]}}}}'
    else
      printf '%s\n' '{{"result":{{"workspaces":[]}}}}'
    fi
    ;;
  'workspace create')
    case " $* " in
      *' --no-focus '*) ;;
      *) echo 'missing --no-focus' >&2; exit 2 ;;
    esac
    case " $* " in
      *' --focus '*) echo 'focused' >&2; exit 2 ;;
    esac
    printf '%s\n' wKeel > "$state/id"
    printf '%s\n' "$6" > "$state/cwd"
    printf '%s\n' '{{"result":{{"workspace":{{"workspace_id":"wKeel"}},"root_pane":{{"pane_id":"wKeel:p1"}}}}}}'
    ;;
  'pane list')
    cwd=$(cat "$state/cwd" 2>/dev/null || true)
    printf '%s\n' '{{"result":{{"panes":[{{"pane_id":"wKeel:p1","cwd":"'"$cwd"'"}}]}}}}'
    ;;
  'pane split')
    case " $* " in
      *' --no-focus '*) ;;
      *) echo 'missing --no-focus' >&2; exit 2 ;;
    esac
    printf '%s\n' '{{"result":{{"pane":{{"pane_id":"wKeel:p2"}}}}}}'
    ;;
  'agent list')
    if [ -f "$state/agent" ]; then
      name=$(cat "$state/agent")
      printf '%s\n' '{{"result":{{"agents":[{{"name":"'"$name"'","agent":"claude","pane_id":"wKeel:p1"}}]}}}}'
    else
      printf '%s\n' '{{"result":{{"agents":[]}}}}'
    fi
    ;;
  'pane run')
    :
    ;;
  'agent start')
    if [ ! -f "$state/busy_once" ]; then
      : > "$state/busy_once"
      echo '{{"error":{{"code":"agent_pane_busy"}}}}' >&2
      exit 1
    fi
    printf '%s\n' "$3" > "$state/agent"
    printf '%s\n' '{{"result":{{"type":"agent_started"}}}}'
    ;;
  'agent prompt')
    printf '%s\n' '{{"result":{{"type":"agent_prompted"}}}}'
    ;;
  'agent get')
    if [ -f "$state/agent" ]; then
      printf '%s\n' '{{"result":{{"agent":{{"agent_status":"unknown","pane_id":"wKeel:p1","workspace_id":"wKeel"}}}}}}'
    else
      echo 'agent_not_found' >&2
      exit 1
    fi
    ;;
  *)
    echo "unexpected $*" >&2
    exit 2
    ;;
esac
"#,
                state = state.display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&bin).unwrap().permissions();
        use std::os::unix::fs::PermissionsExt;
        perms.set_mode(0o755);
        std::fs::set_permissions(&bin, perms).unwrap();
        prompt_claude(&bin, "kabc", &work, "auto", "first", &[], None).unwrap();
        prompt_claude(&bin, "kabc", &work, "plan", "second", &[], None).unwrap();
        let other = dir.join("other");
        std::fs::create_dir_all(&other).unwrap();
        prompt_claude(&bin, "kdef", &other, "auto", "third", &[], None).unwrap();
        let log = std::fs::read_to_string(state.join("log")).unwrap();
        assert!(log.contains("workspace create --label keel"), "{log}");
        assert!(log.contains("--no-focus"), "{log}");
        assert!(!log.contains(" --focus"), "{log}");
        // One start met a pane that was not a shell yet and was tried again.
        assert_eq!(log.matches("agent start").count(), 3, "{log}");
        assert_eq!(log.matches("agent prompt").count(), 3, "{log}");
        // The reused shell is moved into the worktree before Claude starts.
        assert!(
            log.contains(&format!("pane run wKeel:p1 cd '{}'", work.display())),
            "{log}"
        );
        assert!(log.contains("pane split"), "{log}");
        assert_eq!(agent_name("k_ABC", "plan"), "kabc-plan");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn status_herdr(dir: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
        let work = dir.join("work");
        std::fs::create_dir_all(&work).unwrap();
        let bin = dir.join("herdr");
        let state = dir.join("state");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(
            &bin,
            format!(
                r#"#!/bin/sh
set -eu
state={state}
mkdir -p "$state"
printf '%s\n' "$*" >> "$state/log"
case "$1 $2" in
  'workspace list')
    if [ -f "$state/id" ]; then
      printf '%s\n' '{{"result":{{"workspaces":[{{"workspace_id":"wKeel","label":"keel"}}]}}}}'
    else
      printf '%s\n' '{{"result":{{"workspaces":[]}}}}'
    fi
    ;;
  'workspace create')
    printf '%s\n' wKeel > "$state/id"
    printf '%s\n' "$6" > "$state/cwd"
    printf '%s\n' '{{"result":{{"workspace":{{"workspace_id":"wKeel"}},"root_pane":{{"pane_id":"wKeel:p1"}}}}}}'
    ;;
  'pane list')
    cwd=$(cat "$state/cwd")
    printf '%s\n' '{{"result":{{"panes":[{{"pane_id":"wKeel:p1","cwd":"'"$cwd"'"}}]}}}}'
    ;;
  'pane split')
    printf '%s\n' '{{"result":{{"pane":{{"pane_id":"wKeel:p2"}}}}}}'
    ;;
  'pane close')
    rm -f "$state/agent"
    printf '%s\n' '{{"result":{{"type":"pane_closed"}}}}'
    ;;
  'agent list')
    if [ -f "$state/agent" ]; then
      name=$(cat "$state/agent")
      printf '%s\n' '{{"result":{{"agents":[{{"name":"'"$name"'","pane_id":"wKeel:p1"}}]}}}}'
    else
      printf '%s\n' '{{"result":{{"agents":[]}}}}'
    fi
    ;;
  'pane run')
    :
    ;;
  'agent start')
    printf '%s\n' "$3" > "$state/agent"
    if [ ! -f "$state/status" ]; then
      printf '%s\n' working > "$state/status"
    fi
    printf '%s\n' '{{"result":{{"type":"agent_started"}}}}'
    ;;
  'agent get')
    if [ ! -f "$state/agent" ]; then
      echo 'agent_not_found' >&2
      exit 1
    fi
    status=$(cat "$state/status")
    printf '%s\n' '{{"result":{{"agent":{{"agent_status":"'"$status"'","pane_id":"wKeel:p1","workspace_id":"wKeel"}}}}}}'
    ;;
  'agent wait')
    if [ -f "$state/wait-timeout" ]; then
      echo 'timed out waiting for agent status' >&2
      exit 1
    fi
    printf '%s\n' idle > "$state/status"
    printf '%s\n' '{{"result":{{"agent":{{"agent_status":"idle"}}}}}}'
    ;;
  'agent prompt')
    if [ ! -f "$state/ignore-prompt" ]; then
      printf '%s\n' working > "$state/status"
    fi
    printf '%s\n' '{{"result":{{"type":"agent_prompted"}}}}'
    ;;
  *)
    echo "unexpected $*" >&2
    exit 2
    ;;
esac
"#,
                state = state.display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&bin).unwrap().permissions();
        use std::os::unix::fs::PermissionsExt;
        perms.set_mode(0o755);
        std::fs::set_permissions(&bin, perms).unwrap();
        (bin, work)
    }

    #[test]
    fn a_result_waits_for_the_turn_to_end() {
        let dir = scratch();
        let (bin, work) = status_herdr(&dir);
        prompt_claude(&bin, "kabc", &work, "auto", "first", &[], None).unwrap();
        let status = dir.join("state").join("status");
        std::fs::write(&status, "working\n").unwrap();
        let later = status.clone();
        let flip = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(1200));
            std::fs::write(later, "idle\n").unwrap();
        });
        let started = std::time::Instant::now();
        wait_turn_end(&bin, "kabc", std::time::Duration::from_secs(30)).unwrap();
        let waited = started.elapsed();
        flip.join().unwrap();
        assert!(
            waited >= std::time::Duration::from_millis(1000),
            "{waited:?}"
        );
        assert!(waited < std::time::Duration::from_secs(20), "{waited:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_busy_session_is_prompted_only_after_it_is_idle() {
        let dir = scratch();
        let (bin, work) = status_herdr(&dir);
        prompt_claude(&bin, "kabc", &work, "auto", "first", &[], None).unwrap();
        prompt_claude(&bin, "kabc", &work, "auto", "second", &[], None).unwrap();
        let log = std::fs::read_to_string(dir.join("state").join("log")).unwrap();
        let wait_at = log.find("agent wait").expect(&log);
        let second_prompt = log.rfind("agent prompt").expect(&log);
        assert!(wait_at < second_prompt, "{log}");
        assert_eq!(log.matches("agent start").count(), 1, "{log}");
        assert!(!log.contains("pane close"), "{log}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_prompt_that_does_not_start_the_turn_is_replaced() {
        let dir = scratch();
        let (bin, work) = status_herdr(&dir);
        std::fs::write(dir.join("state").join("status"), "idle\n").unwrap();
        std::fs::write(dir.join("state").join("ignore-prompt"), "1\n").unwrap();
        prompt_claude(&bin, "kabc", &work, "auto", "first", &[], None).unwrap();
        prompt_claude(&bin, "kabc", &work, "auto", "second", &[], None).unwrap();
        let log = std::fs::read_to_string(dir.join("state").join("log")).unwrap();
        assert_eq!(log.matches("pane close").count(), 1, "{log}");
        assert_eq!(log.matches("agent start").count(), 2, "{log}");
        assert_eq!(log.matches("agent prompt").count(), 3, "{log}");
        // The reused shell is moved into the worktree before Claude starts.
        assert!(
            log.contains(&format!("pane run wKeel:p1 cd '{}'", work.display())),
            "{log}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_session_that_stays_busy_is_replaced() {
        let dir = scratch();
        let (bin, work) = status_herdr(&dir);
        prompt_claude(&bin, "kabc", &work, "auto", "first", &[], None).unwrap();
        std::fs::write(dir.join("state").join("wait-timeout"), "1\n").unwrap();
        std::fs::write(dir.join("state").join("status"), "working\n").unwrap();
        prompt_claude(&bin, "kabc", &work, "auto", "second", &[], None).unwrap();
        let log = std::fs::read_to_string(dir.join("state").join("log")).unwrap();
        assert!(log.contains("agent wait"), "{log}");
        assert_eq!(log.matches("pane close").count(), 1, "{log}");
        assert_eq!(log.matches("agent start").count(), 2, "{log}");
        assert_eq!(log.matches("agent prompt").count(), 2, "{log}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_finished_intake_agent_is_closed_and_a_busy_one_is_not() {
        let dir = scratch();
        let bin = dir.join("herdr");
        let state = dir.join("state");
        std::fs::write(
            &bin,
            format!(
                r#"#!/bin/sh
set -eu
state={state}
mkdir -p "$state"
printf '%s\n' "$*" >> "$state/log"
case "$1 $2" in
  'agent get')
    if [ ! -f "$state/status" ]; then
      echo 'agent_not_found' >&2
      exit 1
    fi
    status=$(cat "$state/status")
    printf '%s\n' '{{"result":{{"agent":{{"agent_status":"'"$status"'","pane_id":"wR:p9","workspace_id":"wR"}}}}}}'
    ;;
  'pane close')
    if [ -f "$state/confirm" ]; then
      echo 'confirmation_required' >&2
      exit 1
    fi
    printf '%s\n' '{{"result":{{"type":"pane_closed"}}}}'
    ;;
  'workspace list')
    printf '%s\n' '{{"result":{{"workspaces":[{{"workspace_id":"wR","label":"keel"}}]}}}}'
    ;;
  'workspace close')
    printf '%s\n' '{{"result":{{"type":"workspace_closed"}}}}'
    ;;
  *)
    echo "unexpected $*" >&2
    exit 2
    ;;
esac
"#,
                state = state.display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&bin).unwrap().permissions();
        use std::os::unix::fs::PermissionsExt;
        perms.set_mode(0o755);
        std::fs::set_permissions(&bin, perms).unwrap();

        assert_eq!(
            agent_presence(&bin, "intaketeams-auto").unwrap(),
            AgentPresence::Absent
        );
        close_agent(&bin, "intaketeams-auto").unwrap();
        let log = std::fs::read_to_string(state.join("log")).unwrap();
        assert!(!log.contains("pane close"), "{log}");

        std::fs::write(state.join("status"), "working").unwrap();
        assert_eq!(
            agent_presence(&bin, "intaketeams-auto").unwrap(),
            AgentPresence::Busy
        );
        std::fs::write(state.join("status"), "blocked").unwrap();
        assert_eq!(
            agent_presence(&bin, "intaketeams-auto").unwrap(),
            AgentPresence::Busy
        );
        std::fs::write(state.join("status"), "done").unwrap();
        assert_eq!(
            agent_presence(&bin, "intaketeams-auto").unwrap(),
            AgentPresence::Finished
        );
        close_agent(&bin, "intaketeams-auto").unwrap();
        std::fs::write(state.join("status"), "idle").unwrap();
        assert_eq!(
            agent_presence(&bin, "intaketeams-auto").unwrap(),
            AgentPresence::Finished
        );
        std::fs::write(state.join("confirm"), "1").unwrap();
        close_agent(&bin, "intaketeams-auto").unwrap();
        let log = std::fs::read_to_string(state.join("log")).unwrap();
        assert!(log.contains("pane close wR:p9"), "{log}");
        assert!(log.contains("workspace close wR"), "{log}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_answer_prompt_waits_and_does_not_close_the_pane() {
        let dir = scratch();
        let (bin, work) = status_herdr(&dir);
        let settings = dir.join("hook.json");
        std::fs::write(&settings, "{}\n").unwrap();
        prompt_claude(
            &bin,
            "kabc",
            &work,
            "auto",
            "first",
            &[],
            Some(settings.as_path()),
        )
        .unwrap();
        prompt_settled(&bin, &work, "kabc", "Keel board answer").unwrap();
        std::fs::write(dir.join("state").join("wait-timeout"), "1\n").unwrap();
        std::fs::write(dir.join("state").join("status"), "blocked\n").unwrap();
        let err = prompt_settled(&bin, &work, "kabc", "again").unwrap_err();
        assert!(err.to_string().contains("still busy"), "{err}");
        let log = std::fs::read_to_string(dir.join("state").join("log")).unwrap();
        assert!(log.contains("--settings"), "{log}");
        assert!(log.contains("agent wait"), "{log}");
        assert!(!log.contains("pane close"), "{log}");
        assert_eq!(log.matches("agent start").count(), 1, "{log}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pane_read_stays_text_and_a_blocked_agent_is_blocked() {
        let dir = scratch();
        let bin = dir.join("herdr");
        std::fs::write(
            &bin,
            r#"#!/bin/sh
set -eu
case "$1 $2" in
  'agent get')
    printf '%s\n' '{"result":{"agent":{"agent_status":"blocked","pane_id":"wKeel:p1"}}}'
    ;;
  'pane read')
    printf '%s\n' 'Ask the human'
    ;;
  *)
    echo "unexpected $*" >&2
    exit 2
    ;;
esac
"#,
        )
        .unwrap();
        let mut perms = std::fs::metadata(&bin).unwrap().permissions();
        use std::os::unix::fs::PermissionsExt;
        perms.set_mode(0o755);
        std::fs::set_permissions(&bin, perms).unwrap();
        let snap = agent_snap(&bin, "kabc").unwrap();
        assert!(snap.blocked);
        assert_eq!(snap.pane_id.as_deref(), Some("wKeel:p1"));
        assert_eq!(pane_text(&bin, "wKeel:p1", 40).unwrap(), "Ask the human\n");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
