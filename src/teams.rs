//! A Teams reply is a JSON file in a directory OneDrive syncs.
//! The flow posts that file and deletes it. Keel does not call Teams.

use std::fs::{self, File};
use std::io::Write;
use std::path::Path;

use serde_json::{json, Value};

use crate::db::{Error, Result};

pub(crate) const REPLY_MAX: usize = 4000;

/// The outbox mark. One robot, then one space. The flow keys off that prefix.
pub(crate) const ROBOT: &str = "🤖 ";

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
    // A browser posts a textarea with CRLF. Drafts are stored with LF.
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let text = normalized.trim();
    if text.is_empty() {
        return Err(Error::Invalid("reply is empty".into()));
    }
    if text
        .chars()
        .any(|ch| ch.is_control() && ch != '\n' && ch != '\t')
    {
        return Err(Error::Invalid("reply has a control character".into()));
    }
    // "🤖hello" is not the mark. The flow's writer inserts the space.
    let text = if let Some(rest) = text.strip_prefix(ROBOT) {
        format!("{ROBOT}{rest}")
    } else if let Some(rest) = text.strip_prefix('🤖') {
        format!("{ROBOT}{}", rest.trim_start())
    } else {
        format!("{ROBOT}{text}")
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

/// Chat id, or team plus channel. The thread message id is not part of it.
pub(crate) fn conversation_key(target: &ReplyTarget) -> String {
    if target.kind == "chat" {
        format!("chat:{}", target.chat_id.as_deref().unwrap_or(""))
    } else {
        format!(
            "channel:{}:{}",
            target.team_id.as_deref().unwrap_or(""),
            target.channel_id.as_deref().unwrap_or("")
        )
    }
}

/// What the card shows above a draft. A mention name replaces the sender name.
pub(crate) fn recipient_label(target: &ReplyTarget, mention_name: Option<&str>) -> String {
    let who = mention_name
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(target.sender_name.as_str());
    let place = if target.kind == "chat" {
        "chat"
    } else {
        "channel"
    };
    if who.is_empty() {
        place.to_string()
    } else {
        format!("{who} · {place}")
    }
}

pub(crate) fn mention_pair(id: &str, name: &str) -> Result<()> {
    reject_id(id, "mention id")?;
    if name.chars().count() > 200
        || name.chars().any(|ch| ch.is_control())
        || name.trim().is_empty()
    {
        return Err(Error::Invalid("mention name is invalid".into()));
    }
    Ok(())
}

/// An Entra object id, the same check as `--mention ID:NAME`: 36 hex or dash characters.
pub(crate) fn mention_entra(id: &str, name: &str) -> Result<()> {
    mention_pair(id, name)?;
    if id.len() != 36 || !id.chars().all(|ch| ch.is_ascii_hexdigit() || ch == '-') {
        return Err(Error::Invalid("mention id must be an Entra user id".into()));
    }
    Ok(())
}

/// `--mention ID:NAME`. The name may contain colons. The id is the part before the first one.
pub(crate) fn parse_mention_flag(raw: &str) -> Result<(String, String)> {
    let Some((id, name)) = raw.split_once(':') else {
        return Err(Error::Invalid(
            "mention needs ID:NAME with an Entra user id".into(),
        ));
    };
    let name = name.trim();
    mention_entra(id, name)?;
    Ok((id.to_string(), name.to_string()))
}

pub(crate) fn push_mention(
    mentions: &mut Vec<(String, String)>,
    id: String,
    name: String,
) -> Result<()> {
    if mentions.iter().any(|(existing, _)| existing == &id) {
        return Err(Error::Invalid(format!("{id} is mentioned twice")));
    }
    mentions.push((id, name));
    Ok(())
}

pub(crate) fn message_file_name(item_id: &str, message_id: &str) -> Result<String> {
    let name = format!("keel-{item_id}-{message_id}.json");
    if !safe_file_name(&name) {
        return Err(Error::Invalid("message file name is invalid".into()));
    }
    Ok(name)
}

pub(crate) fn safe_file_name(name: &str) -> bool {
    name.starts_with("keel-")
        && name.ends_with(".json")
        && name.len() > "keel-.json".len()
        && name.len() <= 180
        && !name.contains("..")
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' || ch == '.')
}

/// The file the flow reads. `mentions` is everyone to notify. Each `@Name` in the text
/// becomes `{{@id}}` after HTML escaping. A name that is not in the text is placed after the robot.
/// An empty list writes HTML only, with no mention key.
pub(crate) fn outbox_document(
    target: &ReplyTarget,
    text: &str,
    mentions: &[(&str, &str)],
) -> Result<Value> {
    let html = mentioned_html(text, mentions)?;
    let mut value = json!({
        "kind": target.kind,
        "html": html,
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
    if !mentions.is_empty() {
        let listed: Vec<Value> = mentions
            .iter()
            .map(|(id, name)| json!({ "id": id, "name": name }))
            .collect();
        obj.insert("mentions".into(), Value::Array(listed));
    }
    Ok(value)
}

/// Sentinels survive HTML escaping. The posted text, tokens included, stays within [`REPLY_MAX`].
fn mentioned_html(text: &str, mentions: &[(&str, &str)]) -> Result<String> {
    if mentions.is_empty() {
        return Ok(message_html(text));
    }
    let mut marked = text.to_string();
    let mut front = Vec::new();
    for (i, (_, name)) in mentions.iter().enumerate() {
        let tag = format!("@{name}");
        let mark = mention_mark(i);
        if let Some(pos) = marked.find(&tag) {
            marked.replace_range(pos..pos + tag.len(), &mark);
        } else {
            front.push(mark);
        }
    }
    if !front.is_empty() {
        let rest = marked.strip_prefix(ROBOT).unwrap_or(marked.as_str());
        marked = format!("{ROBOT}{} {rest}", front.join(" "));
    }
    let mut plain = marked.clone();
    for (i, (id, _)) in mentions.iter().enumerate() {
        plain = plain.replace(&mention_mark(i), &mention_token(id));
    }
    if plain.chars().count() > REPLY_MAX {
        return Err(Error::Invalid("reply exceeds 4000 characters".into()));
    }
    let mut html = message_html(&marked);
    for (i, (id, _)) in mentions.iter().enumerate() {
        html = html.replace(&mention_mark(i), &mention_token(id));
    }
    Ok(html)
}

fn mention_mark(index: usize) -> String {
    format!("\u{0}{index}\u{0}")
}

fn mention_token(id: &str) -> String {
    format!("{{{{@{id}}}}}")
}

/// Write a dotfile in the outbox, then rename it. The flow must not open a half-written name.
/// A cross-device rename writes the destination directly. The caller does not rewrite a name that was already queued.
pub(crate) fn write_outbox(dir: &Path, file_name: &str, document: &Value) -> Result<()> {
    if !safe_file_name(file_name) {
        return Err(Error::Invalid("message file name is invalid".into()));
    }
    if !dir.is_dir() {
        return Err(Error::Invalid(format!(
            "teams outbox is not a directory: {}",
            dir.display()
        )));
    }
    let bytes = serde_json::to_vec(document)
        .map_err(|_| Error::Invalid("reply file is not JSON".into()))?;
    let dest = dir.join(file_name);
    let partial = dir.join(format!(".{file_name}.partial"));
    write_synced(&partial, &bytes)?;
    match fs::rename(&partial, &dest) {
        Ok(()) => Ok(()),
        Err(err) if err.raw_os_error() == Some(18) => {
            let _ = fs::remove_file(&partial);
            write_synced(&dest, &bytes)?;
            Ok(())
        }
        Err(err) => {
            let _ = fs::remove_file(&partial);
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
    use std::time::{SystemTime, UNIX_EPOCH};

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
        let doc = outbox_document(
            &person,
            &sent_text("done <x>").unwrap(),
            &[(&person.sender_id, &person.sender_name)],
        )
        .unwrap();
        assert_eq!(doc["kind"], "chat");
        assert_eq!(doc["chatId"], "19:abc@unq.gbl.spaces");
        assert_eq!(doc["html"], "<p>🤖 {{@aad-1}} done &lt;x&gt;</p>");
        assert_eq!(doc["mentions"][0]["id"], "aad-1");
        assert_eq!(doc["mentions"][0]["name"], "Yuki");
        assert!(doc.get("mention").is_none());
        assert!(doc.get("teamId").is_none());

        let seen = outbox_document(
            &person,
            &sent_text("see @Yuki").unwrap(),
            &[("aad-1", "Yuki")],
        )
        .unwrap();
        assert_eq!(seen["html"], "<p>🤖 see {{@aad-1}}</p>");

        let mut bot = person.clone();
        bot.sender_kind = "bot".into();
        let doc = outbox_document(&bot, "🤖 already", &[]).unwrap();
        let named = outbox_document(&person, "🤖 hi", &[("other-id", "Other")]).unwrap();
        assert_eq!(named["mentions"][0]["id"], "other-id");
        assert_eq!(named["mentions"][0]["name"], "Other");
        assert_eq!(named["html"], "<p>🤖 {{@other-id}} hi</p>");
        assert!(named.get("mention").is_none());
        assert!(doc.get("mention").is_none());
        assert!(doc.get("mentions").is_none());
        assert_eq!(doc["html"], "<p>🤖 already</p>");

        let ada = "bbbbbbbb-bbbb-cccc-dddd-eeeeeeeeeeee";
        let both = outbox_document(
            &person,
            &sent_text("hi @Yuki").unwrap(),
            &[("aad-1", "Yuki"), (ada, "Ada")],
        )
        .unwrap();
        assert_eq!(
            both["html"],
            format!("<p>🤖 {{{{@{ada}}}}} hi {{{{@aad-1}}}}</p>")
        );
        assert_eq!(both["mentions"][1]["name"], "Ada");
        assert_eq!(sent_text("🤖hello").unwrap(), "🤖 hello");
        assert_eq!(sent_text("🤖  hello").unwrap(), "🤖  hello");
        assert_eq!(sent_text("line1\r\nline2").unwrap(), "🤖 line1\nline2");
        assert_eq!(sent_text("line1\rline2").unwrap(), "🤖 line1\nline2");
        let wide = sent_text(&"a".repeat(3991)).unwrap();
        assert!(outbox_document(&person, &wide, &[("id", "Name")]).is_err());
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
        let doc = outbox_document(&channel, &sent_text("landed").unwrap(), &[]).unwrap();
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
        let doc = outbox_document(
            &target,
            &sent_text("hi\nthere").unwrap(),
            &[(&target.sender_id, &target.sender_name)],
        )
        .unwrap();
        write_outbox(&dir, "keel-k_abc.json", &doc).unwrap();
        let path = dir.join("keel-k_abc.json");
        let text = fs::read_to_string(&path).unwrap();
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["html"], "<p>🤖 {{@aad-1}} hi<br>there</p>");
        assert_eq!(value["mentions"][0]["id"], "aad-1");
        assert!(value.get("mention").is_none());
        let partials: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains("partial") || name.starts_with('.'))
            .collect();
        assert!(partials.is_empty(), "{partials:?}");
        let _ = fs::remove_dir_all(&dir);
    }
}
