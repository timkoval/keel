//! Claude AskUserQuestion. The hook denies the tool and stores the question.
//! The human answers on the card. The same session is prompted; it is not closed.

use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::db::{Error, Result};
use crate::render;

const DENY_REASON: &str =
    "Sent to the keel board. Stop here; the answer will come as your next message.";
const QUESTION_MAX: usize = 8;
const OPTION_MAX: usize = 12;
const TEXT_MAX: usize = 4_000;
const LABEL_MAX: usize = 200;
const STORED_MAX: usize = 32 * 1024;

pub(crate) fn deny_stdout() -> String {
    let mut line = serde_json::to_string(&deny_value()).unwrap_or_else(|_| "{}".into());
    line.push('\n');
    line
}

fn deny_value() -> Value {
    json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": DENY_REASON
        }
    })
}

/// Settings passed to `claude --settings` on agent start only.
/// The command names the session. The claim id is a sibling file, rewritten
/// every time that session is prompted, including one that is already running.
pub(crate) fn settings_document(command: &str) -> Value {
    json!({
        "hooks": {
            "PreToolUse": [{
                "matcher": "AskUserQuestion",
                "hooks": [{
                    "type": "command",
                    "command": command,
                    "timeout": 10
                }]
            }]
        }
    })
}

pub(crate) fn hook_command(bin: &Path, agent: &str) -> Result<String> {
    if !render::safe_id(agent) {
        return Err(Error::Invalid("session is not a path segment".into()));
    }
    let path = bin
        .to_str()
        .filter(|text| !text.is_empty())
        .ok_or_else(|| Error::Invalid("keel path is not utf-8".into()))?;
    Ok(format!(
        "{} ask-hook --session {agent}",
        shell_single(path)
    ))
}

/// `{data_dir}/hooks/{agent}.json` plus `{agent}.id`. The claim token is not
/// in either file. `{agent}.id` is the row a question from this session belongs
/// on, and it is replaced on every prompt.
pub(crate) fn write_session_hook(data_dir: &Path, agent: &str, claim_id: &str) -> Result<PathBuf> {
    if !render::safe_id(claim_id) {
        return Err(Error::Invalid("id is not a path segment".into()));
    }
    let bin = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("keel"));
    let command = hook_command(&bin, agent)?;
    let dir = data_dir.join("hooks");
    std::fs::create_dir_all(&dir)?;
    let settings = dir.join(format!("{agent}.json"));
    let body = serde_json::to_vec_pretty(&settings_document(&command))
        .map_err(|err| Error::Invalid(format!("settings are not JSON: {err}")))?;
    write_file(&settings, &body)?;
    write_file(&dir.join(format!("{agent}.id")), format!("{claim_id}\n").as_bytes())?;
    Ok(settings)
}

/// The claim id last written for this session. Missing or junk is an error.
pub(crate) fn read_session_claim(data_dir: &Path, agent: &str) -> Result<String> {
    if !render::safe_id(agent) {
        return Err(Error::Invalid("session is not a path segment".into()));
    }
    let path = data_dir.join("hooks").join(format!("{agent}.id"));
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(Error::Invalid("session has no claim".into()));
        }
        Err(err) => return Err(err.into()),
    };
    let id = text.trim();
    if !render::safe_id(id) {
        return Err(Error::Invalid("session claim is not an id".into()));
    }
    Ok(id.to_string())
}

fn write_file(path: &Path, body: &[u8]) -> Result<()> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| Error::Invalid("hook path is not utf-8".into()))?;
    let tmp = path.with_file_name(format!(".{name}.partial"));
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Hook stdin. `None` means there is nothing to store; the caller still denies.
pub(crate) fn normalize_hook(raw: &str) -> Option<Value> {
    let value: Value = serde_json::from_str(raw).ok()?;
    if let Some(name) = value.get("tool_name").and_then(Value::as_str) {
        if name != "AskUserQuestion" {
            return None;
        }
    }
    let source = value
        .get("tool_input")
        .filter(|input| input.is_object())
        .unwrap_or(&value);
    questions_from(source).ok()
}

/// Canonical question object posted by `keel ask-hook`.
pub(crate) fn require_question(value: &Value) -> Result<String> {
    let canonical = questions_from(value)?;
    let text = serde_json::to_string(&canonical)
        .map_err(|err| Error::Invalid(format!("question is not JSON: {err}")))?;
    if text.len() > STORED_MAX {
        return Err(Error::Invalid("question exceeds 32 KiB".into()));
    }
    Ok(text)
}

pub(crate) fn stored_question(text: Option<&str>) -> Option<Value> {
    let text = text.filter(|value| !value.is_empty())?;
    let value: Value = serde_json::from_str(text).ok()?;
    let questions = value.get("questions")?.as_array()?;
    if questions.is_empty() {
        None
    } else {
        Some(value)
    }
}

pub(crate) struct AnswerIn {
    pub picks: Vec<Vec<String>>,
    pub others: Vec<String>,
    pub notes: String,
}

pub(crate) fn answer_from_json(obj: &Map<String, Value>) -> Result<AnswerIn> {
    let picks = match obj.get("picks") {
        Some(Value::Array(rows)) => rows
            .iter()
            .map(|row| match row {
                Value::Array(labels) => labels
                    .iter()
                    .map(|label| {
                        label
                            .as_str()
                            .map(str::trim)
                            .filter(|text| !text.is_empty())
                            .map(str::to_string)
                            .ok_or_else(|| Error::Invalid("pick is empty".into()))
                    })
                    .collect::<Result<Vec<_>>>(),
                _ => Err(Error::Invalid("picks must be arrays of labels".into())),
            })
            .collect::<Result<Vec<_>>>()?,
        None => Vec::new(),
        Some(_) => return Err(Error::Invalid("picks must be an array".into())),
    };
    let others = match obj.get("others") {
        Some(Value::Array(rows)) => rows
            .iter()
            .map(|row| match row {
                Value::String(text) => Ok(text.trim().to_string()),
                Value::Null => Ok(String::new()),
                _ => Err(Error::Invalid("other must be a string".into())),
            })
            .collect::<Result<Vec<_>>>()?,
        None => Vec::new(),
        Some(_) => return Err(Error::Invalid("others must be an array".into())),
    };
    let notes = match obj.get("notes") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.trim().to_string(),
        Some(_) => return Err(Error::Invalid("notes must be a string".into())),
    };
    Ok(AnswerIn {
        picks,
        others,
        notes,
    })
}

/// One question from repeated `--option` values. More than one question stays on the card.
pub(crate) fn answer_from_flags(options: &[String], notes: &str) -> Result<AnswerIn> {
    if options.is_empty() && notes.trim().is_empty() {
        return Err(Error::Invalid(
            "pass --option or --notes; a terminal does not prompt".into(),
        ));
    }
    let picks = if options.is_empty() {
        vec![Vec::new()]
    } else {
        vec![options
            .iter()
            .map(|label| label.trim().to_string())
            .filter(|label| !label.is_empty())
            .collect()]
    };
    let notes = notes.trim().to_string();
    let others = if options.is_empty() {
        vec![notes.clone()]
    } else {
        vec![String::new()]
    };
    let notes = if options.is_empty() {
        String::new()
    } else {
        notes
    };
    Ok(AnswerIn {
        picks,
        others,
        notes,
    })
}

pub(crate) fn format_answer(question: &Value, answer: &AnswerIn) -> Result<String> {
    let questions = question
        .get("questions")
        .and_then(Value::as_array)
        .ok_or_else(|| Error::Invalid("question has no parts".into()))?;
    if questions.is_empty() {
        return Err(Error::Invalid("question has no parts".into()));
    }
    if answer.picks.len() != questions.len() {
        return Err(Error::Invalid(
            "this question has more than one part; answer it on the card".into(),
        ));
    }
    if answer.notes.chars().count() > TEXT_MAX {
        return Err(Error::Invalid("notes are too long".into()));
    }
    let mut lines = vec!["Keel board answer:".to_string()];
    for (index, part) in questions.iter().enumerate() {
        let header = part
            .get("header")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .unwrap_or("Question");
        let multi = part.get("multi").and_then(Value::as_bool).unwrap_or(false);
        let labels = option_labels(part)?;
        let picks = &answer.picks[index];
        if !multi && picks.len() > 1 {
            return Err(Error::Invalid(format!("{header} takes one choice")));
        }
        for pick in picks {
            if !labels.iter().any(|label| label == pick) {
                return Err(Error::Invalid(format!("unknown choice {pick}")));
            }
        }
        let other = answer.others.get(index).map(String::as_str).unwrap_or("");
        if other.chars().count() > TEXT_MAX {
            return Err(Error::Invalid("other is too long".into()));
        }
        if picks.is_empty() && other.is_empty() {
            return Err(Error::Invalid(format!("{header} needs an answer")));
        }
        let mut shown = Vec::new();
        for pick in picks {
            if !shown.iter().any(|have| have == pick) {
                shown.push(pick.clone());
            }
        }
        if !other.is_empty() {
            shown.push(other.to_string());
        }
        lines.push(format!("{}. {header}: {}", index + 1, shown.join(", ")));
    }
    if !answer.notes.is_empty() {
        lines.push(format!("   Notes: {}", answer.notes));
    }
    lines.push("Stop. Use this answer. Do not ask the same question again.".into());
    Ok(lines.join("\n"))
}

pub(crate) struct TuiAsk {
    pub text: String,
    pub options: Vec<String>,
}

/// Digit keys answer one question. More than one part stays on the card.
pub(crate) fn tui_view(question: &Value) -> TuiAsk {
    let Some(parts) = question.get("questions").and_then(Value::as_array) else {
        return TuiAsk {
            text: "answer on the card".into(),
            options: Vec::new(),
        };
    };
    let multi = parts
        .first()
        .and_then(|part| part.get("multi"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if parts.len() != 1 || multi {
        let text = if parts.len() == 1 {
            "Answer on the card.".into()
        } else {
            format!("{} questions. Answer on the card.", parts.len())
        };
        return TuiAsk {
            text,
            options: Vec::new(),
        };
    }
    let part = &parts[0];
    let header = part
        .get("header")
        .and_then(Value::as_str)
        .unwrap_or("Question");
    let body = part.get("question").and_then(Value::as_str).unwrap_or("");
    let labels = option_labels(part).unwrap_or_default();
    let mut text = format!("{header}\n{body}");
    for (index, label) in labels.iter().enumerate() {
        text.push_str(&format!("\n  {}. {label}", index + 1));
    }
    text.push_str("\ndigit");
    TuiAsk {
        text,
        options: labels,
    }
}

pub(crate) fn pane_note(pane_id: &str, text: &str) -> String {
    let body: String = text.chars().take(2000).collect();
    format!("session waiting in pane {pane_id}\n{}", body.trim_end())
}

/// What the sweep writes. `Leave` keeps the previous pane text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PaneWrite {
    Clear,
    Store,
    Leave,
}

pub(crate) fn pane_write(blocked: bool, has_question: bool, read_ok: bool) -> PaneWrite {
    if !blocked || has_question {
        PaneWrite::Clear
    } else if read_ok {
        PaneWrite::Store
    } else {
        PaneWrite::Leave
    }
}

fn option_labels(part: &Value) -> Result<Vec<String>> {
    let Some(options) = part.get("options").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut labels = Vec::new();
    for option in options {
        let label = option
            .get("label")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .ok_or_else(|| Error::Invalid("option has no label".into()))?;
        labels.push(label.to_string());
    }
    Ok(labels)
}

fn questions_from(value: &Value) -> Result<Value> {
    let rows = value
        .get("questions")
        .and_then(Value::as_array)
        .ok_or_else(|| Error::Invalid("question has no parts".into()))?;
    if rows.is_empty() || rows.len() > QUESTION_MAX {
        return Err(Error::Invalid("question has no parts".into()));
    }
    let mut questions = Vec::new();
    for row in rows {
        let text = clipped_text(
            row.get("question").and_then(Value::as_str),
            "question is empty",
        )?;
        let header = row
            .get("header")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .chars()
            .take(80)
            .collect::<String>();
        let multi = row
            .get("multiSelect")
            .or_else(|| row.get("multi_select"))
            .or_else(|| row.get("multi"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let options = normalize_options(row)?;
        let mut part = Map::new();
        part.insert("question".into(), Value::String(text));
        part.insert("header".into(), Value::String(header));
        part.insert("multi".into(), Value::Bool(multi));
        part.insert("options".into(), Value::Array(options));
        questions.push(Value::Object(part));
    }
    Ok(json!({ "questions": questions }))
}

fn normalize_options(row: &Value) -> Result<Vec<Value>> {
    let Some(options) = row.get("options").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    if options.len() > OPTION_MAX {
        return Err(Error::Invalid("too many options".into()));
    }
    let mut out = Vec::new();
    for option in options {
        let label = option
            .get("label")
            .or_else(|| option.get("name"))
            .and_then(Value::as_str);
        let label = clipped_text(label, "option has no label")?;
        if label.chars().count() > LABEL_MAX {
            return Err(Error::Invalid("option label is too long".into()));
        }
        let mut object = Map::new();
        object.insert("label".into(), Value::String(label));
        if let Some(description) = optional_clip(option.get("description"))? {
            object.insert("description".into(), Value::String(description));
        }
        if let Some(preview) = optional_clip(option.get("preview"))? {
            object.insert("preview".into(), Value::String(preview));
        }
        out.push(Value::Object(object));
    }
    Ok(out)
}

fn clipped_text(value: Option<&str>, empty: &str) -> Result<String> {
    let text = value
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| Error::Invalid(empty.into()))?;
    if text.chars().count() > TEXT_MAX {
        return Err(Error::Invalid("question is too long".into()));
    }
    Ok(text.to_string())
}

fn optional_clip(value: Option<&Value>) -> Result<Option<String>> {
    let Some(text) = value.and_then(Value::as_str).map(str::trim) else {
        return Ok(None);
    };
    if text.is_empty() {
        return Ok(None);
    }
    if text.chars().count() > TEXT_MAX {
        return Err(Error::Invalid("question is too long".into()));
    }
    Ok(Some(text.to_string()))
}

fn shell_single(text: &str) -> String {
    let mut out = String::from("'");
    for ch in text.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hook_denies_and_keeps_the_reason() {
        let value: Value = serde_json::from_str(deny_stdout().trim_end()).unwrap();
        let hook = &value["hookSpecificOutput"];
        assert_eq!(hook["hookEventName"], "PreToolUse");
        assert_eq!(hook["permissionDecision"], "deny");
        assert_eq!(
            hook["permissionDecisionReason"],
            "Sent to the keel board. Stop here; the answer will come as your next message."
        );
        assert!(value.get("decision").is_none());
    }

    #[test]
    fn a_hook_payload_becomes_one_question() {
        let raw = r#"{"hook_event_name":"PreToolUse","tool_name":"AskUserQuestion","tool_input":{
            "questions":[{"question":"Which?","header":"Library","multiSelect":false,"options":[
                {"label":"React","description":"ui","preview":"<App>"}
            ]}]}}"#;
        let value = normalize_hook(raw).unwrap();
        assert_eq!(value["questions"][0]["header"], "Library");
        assert_eq!(value["questions"][0]["multi"], false);
        assert_eq!(value["questions"][0]["options"][0]["preview"], "<App>");
        assert!(normalize_hook(r#"{"tool_name":"Bash"}"#).is_none());
        let settings =
            settings_document(&hook_command(Path::new("/usr/bin/keel"), "kabc-auto").unwrap());
        assert_eq!(
            settings["hooks"]["PreToolUse"][0]["matcher"],
            "AskUserQuestion"
        );
        assert_eq!(
            settings["hooks"]["PreToolUse"][0]["hooks"][0]["command"],
            "'/usr/bin/keel' ask-hook --session kabc-auto"
        );
        assert_eq!(
            settings["hooks"]["PreToolUse"][0]["hooks"][0]["timeout"],
            10
        );
    }

    #[test]
    fn a_reused_session_points_at_the_claim_that_is_prompted() {
        let dir = std::env::temp_dir().join(format!(
            "keel-hook-{}-{}",
            std::process::id(),
            "session"
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let settings = write_session_hook(&dir, "kabc-auto", "j_249f").unwrap();
        assert_eq!(read_session_claim(&dir, "kabc-auto").unwrap(), "j_249f");
        let body = std::fs::read_to_string(&settings).unwrap();
        assert!(body.contains("ask-hook --session kabc-auto"), "{body}");
        assert!(!body.contains("j_249f"), "{body}");
        write_session_hook(&dir, "kabc-auto", "j_cd58").unwrap();
        assert_eq!(read_session_claim(&dir, "kabc-auto").unwrap(), "j_cd58");
        let body = std::fs::read_to_string(&settings).unwrap();
        assert!(body.contains("--session kabc-auto"), "{body}");
        assert!(!body.contains("j_cd58"), "{body}");
        std::fs::write(dir.join("hooks").join("kabc-auto.id"), "not an id\n").unwrap();
        let err = read_session_claim(&dir, "kabc-auto").unwrap_err();
        assert!(err.to_string().contains("not an id"), "{err}");
        let err = write_session_hook(&dir, "../x", "j_cd58").unwrap_err();
        assert!(err.to_string().contains("path segment"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_answer_names_the_choice_and_rejects_an_unknown_label() {
        let question = json!({"questions":[{"question":"Which?","header":"Library","multi":false,"options":[{"label":"React"}]}]});
        let text = format_answer(
            &question,
            &AnswerIn {
                picks: vec![vec!["React".into()]],
                others: vec![String::new()],
                notes: "because".into(),
            },
        )
        .unwrap();
        assert_eq!(
            text,
            "Keel board answer:\n1. Library: React\n   Notes: because\nStop. Use this answer. Do not ask the same question again."
        );
        let err = format_answer(
            &question,
            &AnswerIn {
                picks: vec![vec!["Vue".into()]],
                others: vec![String::new()],
                notes: String::new(),
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("unknown choice"), "{err}");
    }

    #[test]
    fn pane_text_is_hidden_once_a_question_exists() {
        assert_eq!(pane_write(true, true, true), PaneWrite::Clear);
        assert_eq!(pane_write(true, false, true), PaneWrite::Store);
        assert_eq!(pane_write(true, false, false), PaneWrite::Leave);
        assert_eq!(pane_write(false, false, true), PaneWrite::Clear);
        let note = pane_note("w:p1", "AskUserQuestion\n");
        assert!(note.starts_with("session waiting in pane w:p1\n"));
        assert!(!note.contains("AskUserQuestion\n\n"));
    }
}
