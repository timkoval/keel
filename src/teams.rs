//! A Teams reply is a JSON file in a directory OneDrive syncs.
//! The flow posts that file and deletes it. Keel does not call Teams.

use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::db::{Error, Result};

pub(crate) const REPLY_MAX: usize = 4000;

/// Where a later reply goes. Stored on the item. Nothing is sent from this.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReplyTarget {
    pub kind: String,
    pub chat_id: Option<String>,
    pub team_id: Option<String>,
    pub channel_id: Option<String>,
    pub message_id: Option<String>,
    pub sender_id: String,
    pub sender_name: String,
    pub sender_kind: String,
}

pub(crate) fn parse_reply_to(value: &Value) -> Result<ReplyTarget> {
    let obj = value
        .as_object()
        .ok_or_else(|| Error::Invalid("reply_to must be an object".into()))?;
    let kind = required(obj, "kind")?;
    if kind != "chat" && kind != "channel" {
        return Err(Error::Invalid("reply kind must be chat or channel".into()));
    }
    let chat_id = optional(obj, "chatId")?;
    let team_id = optional(obj, "teamId")?;
    let channel_id = optional(obj, "channelId")?;
    let message_id = optional(obj, "messageId")?;
    if kind == "chat" {
        let Some(chat_id) = chat_id else {
            return Err(Error::Invalid("chat reply needs chatId".into()));
        };
        reject_id(&chat_id, "chatId")?;
        if team_id.is_some() || channel_id.is_some() || message_id.is_some() {
            return Err(Error::Invalid("chat reply does not take a channel".into()));
        }
        return Ok(finish(
            obj,
            ReplyTarget {
                kind,
                chat_id: Some(chat_id),
                team_id: None,
                channel_id: None,
                message_id: None,
                sender_id: String::new(),
                sender_name: String::new(),
                sender_kind: String::new(),
            },
        )?);
    }
    let team_id = team_id.ok_or_else(|| Error::Invalid("channel reply needs teamId".into()))?;
    let channel_id =
        channel_id.ok_or_else(|| Error::Invalid("channel reply needs channelId".into()))?;
    let message_id =
        message_id.ok_or_else(|| Error::Invalid("channel reply needs messageId".into()))?;
    reject_id(&team_id, "teamId")?;
    reject_id(&channel_id, "channelId")?;
    reject_id(&message_id, "messageId")?;
    if chat_id.is_some() {
        return Err(Error::Invalid("channel reply does not take chatId".into()));
    }
    finish(
        obj,
        ReplyTarget {
            kind,
            chat_id: None,
            team_id: Some(team_id),
            channel_id: Some(channel_id),
            message_id: Some(message_id),
            sender_id: String::new(),
            sender_name: String::new(),
            sender_kind: String::new(),
        },
    )
}

fn finish(obj: &serde_json::Map<String, Value>, mut target: ReplyTarget) -> Result<ReplyTarget> {
    target.sender_id = required(obj, "senderId")?;
    target.sender_name = required(obj, "senderName")?;
    target.sender_kind = required(obj, "senderKind")?;
    reject_id(&target.sender_id, "senderId")?;
    if target.sender_name.chars().count() > 200
        || target.sender_name.chars().any(|ch| ch.is_control())
    {
        return Err(Error::Invalid("senderName is invalid".into()));
    }
    if target.sender_kind != "person" && target.sender_kind != "bot" {
        return Err(Error::Invalid("senderKind must be person or bot".into()));
    }
    Ok(target)
}

pub(crate) fn target_json(target: &ReplyTarget) -> String {
    let mut value = json!({
        "kind": target.kind,
        "senderId": target.sender_id,
        "senderName": target.sender_name,
        "senderKind": target.sender_kind,
    });
    let obj = value.as_object_mut().expect("object");
    if let Some(id) = &target.chat_id {
        obj.insert("chatId".into(), json!(id));
    }
    if let Some(id) = &target.team_id {
        obj.insert("teamId".into(), json!(id));
    }
    if let Some(id) = &target.channel_id {
        obj.insert("channelId".into(), json!(id));
    }
    if let Some(id) = &target.message_id {
        obj.insert("messageId".into(), json!(id));
    }
    value.to_string()
}

pub(crate) fn parse_stored(text: &str) -> Result<ReplyTarget> {
    let value: Value = serde_json::from_str(text)
        .map_err(|_| Error::Invalid("reply target is not JSON".into()))?;
    parse_reply_to(&value)
}

/// Plain text that will be posted. The robot is the outbox mark, added once.
pub(crate) fn sent_text(raw: &str) -> Result<String> {
    let text = raw.trim();
    if text.is_empty() {
        return Err(Error::Invalid("reply is empty".into()));
    }
    if text
        .chars()
        .any(|ch| ch.is_control() && ch != '\n' && ch != '\t')
    {
        return Err(Error::Invalid("reply has a control character".into()));
    }
    let text = if text.starts_with('🤖') {
        text.to_string()
    } else {
        format!("🤖 {text}")
    };
    if text.chars().count() > REPLY_MAX {
        return Err(Error::Invalid("reply exceeds 4000 characters".into()));
    }
    Ok(text)
}

pub(crate) fn message_html(text: &str) -> String {
    let mut out = String::from("<p>");
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\n' => out.push_str("<br>"),
            other => out.push(other),
        }
    }
    out.push_str("</p>");
    out
}

/// The file the flow reads. `mention` is only for a person.
pub(crate) fn outbox_document(target: &ReplyTarget, text: &str) -> Value {
    let mut value = json!({
        "kind": target.kind,
        "html": message_html(text),
    });
    let obj = value.as_object_mut().expect("object");
    if let Some(id) = &target.chat_id {
        obj.insert("chatId".into(), json!(id));
    }
    if let Some(id) = &target.team_id {
        obj.insert("teamId".into(), json!(id));
    }
    if let Some(id) = &target.channel_id {
        obj.insert("channelId".into(), json!(id));
    }
    if let Some(id) = &target.message_id {
        obj.insert("messageId".into(), json!(id));
    }
    if target.sender_kind == "person" {
        obj.insert(
            "mention".into(),
            json!({ "id": target.sender_id, "name": target.sender_name }),
        );
    }
    value
}

/// Write the JSON outside the outbox, then move it in. A rename on the same
/// drive replaces a half-written name the flow would otherwise open.
pub(crate) fn write_outbox(dir: &Path, item_id: &str, document: &Value) -> Result<()> {
    if !item_id
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
        || item_id.is_empty()
        || item_id.len() > 80
    {
        return Err(Error::Invalid("reply item id is invalid".into()));
    }
    if !dir.is_dir() {
        return Err(Error::Invalid(format!(
            "teams outbox is not a directory: {}",
            dir.display()
        )));
    }
    let name = format!("keel-{item_id}.json");
    let bytes = serde_json::to_vec(document)
        .map_err(|_| Error::Invalid("reply file is not JSON".into()))?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|dur| dur.as_nanos())
        .unwrap_or(0);
    let tmp = std::env::temp_dir().join(format!(".keel-{item_id}-{stamp}.json"));
    write_synced(&tmp, &bytes)?;
    let dest = dir.join(&name);
    match fs::rename(&tmp, &dest) {
        Ok(()) => Ok(()),
        Err(err) if err.raw_os_error() == Some(18) => {
            let _ = fs::remove_file(&tmp);
            let partial = dir.join(format!(".{name}.partial"));
            write_synced(&partial, &bytes)?;
            fs::rename(&partial, &dest)?;
            Ok(())
        }
        Err(err) => {
            let _ = fs::remove_file(&tmp);
            Err(err.into())
        }
    }
}

fn write_synced(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = File::create(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

fn required(obj: &serde_json::Map<String, Value>, key: &str) -> Result<String> {
    match obj.get(key) {
        Some(Value::String(value)) => {
            let value = value.trim();
            if value.is_empty() {
                Err(Error::Invalid(format!("reply {key} is empty")))
            } else {
                Ok(value.to_string())
            }
        }
        Some(_) => Err(Error::Invalid(format!("reply {key} must be a string"))),
        None => Err(Error::Invalid(format!("reply {key} is missing"))),
    }
}

fn optional(obj: &serde_json::Map<String, Value>, key: &str) -> Result<Option<String>> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => {
            let value = value.trim();
            if value.is_empty() {
                Ok(None)
            } else {
                Ok(Some(value.to_string()))
            }
        }
        Some(_) => Err(Error::Invalid(format!("reply {key} must be a string"))),
    }
}

fn reject_id(value: &str, key: &str) -> Result<()> {
    if value.len() > 512
        || value
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err(Error::Invalid(format!("reply {key} is invalid")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn person_chat() -> ReplyTarget {
        parse_reply_to(&json!({
            "kind": "chat",
            "chatId": "19:abc@unq.gbl.spaces",
            "senderId": "aad-1",
            "senderName": "Yuki",
            "senderKind": "person"
        }))
        .unwrap()
    }

    #[test]
    fn a_person_is_mentioned_and_a_bot_is_not() {
        let person = person_chat();
        let doc = outbox_document(&person, &sent_text("done <x>").unwrap());
        assert_eq!(doc["kind"], "chat");
        assert_eq!(doc["chatId"], "19:abc@unq.gbl.spaces");
        assert_eq!(doc["html"], "<p>🤖 done &lt;x&gt;</p>");
        assert_eq!(doc["mention"]["id"], "aad-1");
        assert_eq!(doc["mention"]["name"], "Yuki");
        assert!(doc.get("teamId").is_none());

        let mut bot = person.clone();
        bot.sender_kind = "bot".into();
        let doc = outbox_document(&bot, "🤖 already");
        assert!(doc.get("mention").is_none());
        assert_eq!(doc["html"], "<p>🤖 already</p>");
    }

    #[test]
    fn a_channel_reply_keeps_the_message_and_rejects_a_mixed_target() {
        let channel = parse_reply_to(&json!({
            "kind": "channel",
            "teamId": "team",
            "channelId": "chan",
            "messageId": "msg",
            "senderId": "aad-1",
            "senderName": "Yuki",
            "senderKind": "person"
        }))
        .unwrap();
        let doc = outbox_document(&channel, &sent_text("landed").unwrap());
        assert_eq!(doc["teamId"], "team");
        assert_eq!(doc["channelId"], "chan");
        assert_eq!(doc["messageId"], "msg");
        assert!(doc.get("chatId").is_none());
        assert!(parse_reply_to(&json!({
            "kind": "chat",
            "chatId": "19:x",
            "teamId": "team",
            "senderId": "a",
            "senderName": "n",
            "senderKind": "person"
        }))
        .is_err());
        assert!(parse_reply_to(&json!({
            "kind": "channel",
            "teamId": "team",
            "channelId": "chan",
            "senderId": "a",
            "senderName": "n",
            "senderKind": "bot"
        }))
        .is_err());
    }

    #[test]
    fn the_file_is_moved_into_the_outbox_whole() {
        let dir = std::env::temp_dir().join(format!(
            "keel-outbox-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let target = person_chat();
        let doc = outbox_document(&target, &sent_text("hi\nthere").unwrap());
        write_outbox(&dir, "k_abc", &doc).unwrap();
        let path = dir.join("keel-k_abc.json");
        let text = fs::read_to_string(&path).unwrap();
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["html"], "<p>🤖 hi<br>there</p>");
        assert!(value.get("mention").is_some());
        let partials: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains("partial") || name.starts_with('.'))
            .collect();
        assert!(partials.is_empty(), "{partials:?}");
        let _ = fs::remove_dir_all(&dir);
    }
}
