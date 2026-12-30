//! Versioned postcard frames for the board session.
//!
//! The header is 16 bytes. The payload is one postcard enum, chosen by the tag.
//! Variant order is the schema. Append a variant. Do not reorder one, and do not
//! insert a field in front of another. Either change bumps `VERSION`.
//! Both ends of a session link this crate. The daemon does not live here.

use std::io::{Read, Write};

use serde::{Deserialize, Serialize};

pub const MAGIC: &[u8; 4] = b"KEEL";
/// `1` was the list session (`Approve` carried a sha, and `Done` was index 2).
/// `2` is the board schema. Variant order matches the board, so the byte moved.
/// `3` adds the calendar.
/// `4` moves the Unix admin/CLI/MCP surface off HTTP onto postcard.
/// `5` adds `RetryNeeds` for durable ops needs steps.
/// `6` types the hot admin read requests and keeps `Route` for the rest.
/// `7` adds TCP auth frames plus Reopen and RetryJob requests.
pub const VERSION: u8 = 8;
pub const HEADER_LEN: usize = 16;
/// Same cap as the HTTP body: a 256 KiB plan, the JSON-escape allowance, and the header slack.
pub const FRAME_MAX: usize = 256 * 1024 + 32 * 1024 * 6 + 16 * 1024;
/// The first frame on a TCP wire connection is small. Auth stops at 4 KiB.
pub const AUTH_FRAME_MAX: usize = 4 * 1024;
/// Firmware transfer chunk cap, leaving frame/header headroom under FRAME_MAX.
pub const FIRMWARE_CHUNK_MAX: u32 = 128 * 1024;

pub const TAG_REQUEST: u8 = 1;
pub const TAG_RESPONSE: u8 = 2;
pub const TAG_ERROR: u8 = 3;
pub const TAG_ADMIN: u8 = 4;
pub const TAG_ADMIN_RESPONSE: u8 = 5;
pub const TAG_AUTH: u8 = 6;
pub const TAG_AUTH_OK: u8 = 7;

/// TCP handshake request. The token is compared by the daemon; never log it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthRequest {
    pub token: String,
    pub client: String,
}

/// Reply to a valid handshake. `wire_version` is server `VERSION`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthOk {
    pub daemon_version: String,
    pub wire_version: u8,
    pub profile: String,
}

/// Unix-socket admin calls. Hot read routes are typed. `Route` carries the
/// remaining JSON body the daemon's existing route functions already parse.
/// `surface` is `cli`, `mcp`, or `internal`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AdminRequest {
    Route {
        surface: String,
        method: String,
        path: String,
        #[serde(default)]
        body: String,
    },
    Status,
    Doctor,
    List {
        #[serde(default)]
        state: Option<String>,
    },
    Item {
        id: String,
    },
    Board,
    Card {
        id: String,
    },
    Review {
        item_id: String,
        job_id: String,
    },
    Queue {
        name: String,
    },
    Resolve {
        id: String,
    },
    AskTarget {
        id: String,
    },
    Worker {
        id: String,
        role: String,
    },
    Calendar {
        from: String,
        to: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminResponse {
    pub status: u16,
    pub body: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TargetKind {
    Item,
    Job,
}

/// Recipient object. Field order matches `teams::ReplyTarget`, minus nothing:
/// kind, chat, team, channel, message, sender id, sender name, sender kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplyTo {
    pub kind: String,
    pub chat_id: Option<String>,
    pub team_id: Option<String>,
    pub channel_id: Option<String>,
    pub message_id: Option<String>,
    pub sender_id: String,
    pub sender_name: String,
    pub sender_kind: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Section {
    pub heading: String,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Point {
    pub id: String,
    pub text: String,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Labeled {
    pub title: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Turn {
    pub who: String,
    pub text: String,
    pub dim: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub id: String,
    pub recipient: String,
    pub text: String,
    pub state: String,
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskOption {
    pub label: String,
    pub description: String,
    pub preview: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskPart {
    pub header: String,
    pub body: String,
    pub multi: bool,
    pub options: Vec<AskOption>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ask {
    pub parts: Vec<AskPart>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanJob {
    pub id: Option<String>,
    pub parent_id: Option<String>,
    pub title: String,
    pub acceptance: String,
    pub kind: String,
    pub container: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobRow {
    pub id: String,
    pub title: String,
    pub state: String,
    pub kind: String,
    pub parent_id: Option<String>,
    pub container: bool,
    pub outcome: Option<String>,
    pub failure: Option<String>,
    pub can_accept: bool,
    pub can_fix: bool,
    pub can_return: bool,
    pub has_review: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardRow {
    pub id: String,
    pub title: String,
    pub state: String,
    pub updated_at: String,
    pub project: Option<String>,
    pub latest: Option<String>,
    pub note: Option<String>,
    pub reason: Option<String>,
    pub pr_url: Option<String>,
    pub link: Option<String>,
    pub fixer_passes: Option<i64>,
    pub fixer_cap: Option<i64>,
    pub ops_ready: bool,
    pub ops_note: Option<String>,
    pub needs: Vec<NeedsStep>,
    pub diff_excerpt: Option<String>,
    pub jobs: Vec<JobRow>,
    pub has_question: bool,
    pub pane_wait: Option<String>,
    pub drop_word: Option<String>,
    pub integrate_worktree: Option<String>,
}

/// A waiting claim. An item mark stamps its row. A job mark is its own row.
/// `item_id` is the parent card for a job, and absent for an item lease.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermitMark {
    pub kind: TargetKind,
    pub id: String,
    pub item_id: Option<String>,
    /// `permission`, `question`, `ask`, or whatever the lease kind is.
    pub permit_kind: String,
    pub text: String,
    /// Digit labels. Empty when the question is not a one-part shortcut.
    pub options: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedbackRow {
    pub job_id: String,
    pub item_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardSnap {
    pub items: Vec<BoardRow>,
    pub permits: Vec<PermitMark>,
    pub plan_review: Vec<String>,
    pub feedback: Vec<FeedbackRow>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardSnap {
    pub id: String,
    pub title: String,
    pub state: String,
    pub project: Option<String>,
    pub source: String,
    pub created_at: String,
    pub updated_at: String,
    pub repo: Option<String>,
    pub target_branch: Option<String>,
    pub kind: String,
    pub link: Option<String>,
    pub drop_reason: Option<String>,
    pub drop_word: Option<String>,
    pub fixer: Option<String>,
    pub pr_url: Option<String>,
    pub failures: Vec<Labeled>,
    pub results: Vec<Labeled>,
    pub file_note: Option<String>,
    pub integrate_worktree: Option<String>,
    pub body: String,
    pub has_plan: bool,
    pub summary: String,
    pub sections: Vec<Section>,
    pub open_points: Vec<Point>,
    pub plan_rev: i64,
    pub plan_jobs: Vec<PlanJob>,
    pub jobs: Vec<JobRow>,
    pub ask: Option<Ask>,
    pub pane_wait: Option<String>,
    pub turns: Vec<Turn>,
    pub messages: Vec<Message>,
    pub teams_on: bool,
    pub can_compose: bool,
    pub diff: Option<String>,
    pub ops_ready: bool,
    pub ops_note: Option<String>,
    pub needs: Vec<NeedsStep>,
    pub repo_open: bool,
    pub comment_open: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NeedsStep {
    pub label: String,
    pub command: String,
    pub check: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanSnap {
    pub id: String,
    pub title: String,
    pub state: String,
    pub summary: String,
    pub rev: i64,
    pub updated_at: String,
    pub sections: Vec<Section>,
    pub jobs: Vec<PlanJob>,
    pub open_points: Vec<Point>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewSnap {
    pub item_id: String,
    pub job_id: String,
    pub verdict: String,
    pub summary: String,
    pub findings: String,
    pub residual: String,
    pub base: String,
    pub head: String,
    pub stat: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarLink {
    pub item_id: String,
    pub title: String,
    pub state: String,
    pub pr_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarEntry {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub body: String,
    pub date: String,
    pub start_min: Option<u16>,
    pub end_min: Option<u16>,
    pub done: bool,
    pub meta: String,
    pub links: Vec<CalendarLink>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarDraft {
    #[serde(default)]
    pub id: Option<String>,
    pub kind: String,
    pub title: String,
    #[serde(default)]
    pub body: String,
    pub date: String,
    #[serde(default)]
    pub start_min: Option<u16>,
    #[serde(default)]
    pub end_min: Option<u16>,
    #[serde(default)]
    pub done: bool,
    #[serde(default)]
    pub meta: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirmwareParam {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirmwareProtectedRange {
    pub start: u64,
    pub end: u64,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirmwareImageInfo {
    pub id: String,
    pub name: String,
    pub offset: u64,
    pub size: u64,
    pub sha256: String,
    pub modified: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirmwareManifestSnap {
    pub available: bool,
    pub error: Option<String>,
    pub target: String,
    pub profile: String,
    pub tool: String,
    pub layout: String,
    pub available_targets: Vec<String>,
    pub available_layouts: Vec<String>,
    pub flash_limit: u64,
    pub protected_ranges: Vec<FirmwareProtectedRange>,
    pub params: Vec<FirmwareParam>,
    pub images: Vec<FirmwareImageInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirmwareChunk {
    pub id: String,
    pub target: String,
    pub offset: u64,
    pub total_size: u64,
    pub sha256: String,
    pub data: Vec<u8>,
    pub eof: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    Ping,
    Board,
    Card { id: String },
    Plan { id: String, rev: Option<u32> },
    Review { item_id: String, job_id: String },
    Inbox { text: String },
    Note { id: String, text: String },
    /// No sha. The daemon pins the branch tip, or `"-"` for an ops plan.
    Approve { id: String },
    Apply { id: String },
    Reject { id: String, text: String },
    Drop { id: String, word: String },
    Repo { id: String, repo: String, branch: String },
    ResolvePr { id: String },
    Merge { id: String },
    Accept { item_id: String, job_id: String },
    Fix { item_id: String, job_id: String },
    Return { item_id: String, job_id: String, text: String },
    Send { item_id: String, message_id: String, text: String },
    Discard { item_id: String, message_id: String },
    Compose { id: String, text: String, to: Option<ReplyTo> },
    Answer {
        kind: TargetKind,
        id: String,
        picks: Vec<Vec<String>>,
        others: Vec<String>,
        notes: String,
    },
    Permit { kind: TargetKind, id: String, choice: String },
    Calendar { from: String, to: String },
    CalendarAdd { draft: CalendarDraft },
    CalendarUpdate { id: String, draft: CalendarDraft },
    CalendarDelete { id: String },
    CalendarDone { id: String, done: bool },
    CalendarLink { entry_id: String, item_id: String },
    CalendarUnlink { entry_id: String, item_id: String },
    RetryNeeds { id: String },
    Reopen { id: String },
    RetryJob { item_id: String, job_id: String },
    StartPlan { id: String },
    Waive { id: String, point_id: String, reason: Option<String> },
    SetProject { id: String, project: Option<String> },
    FirmwareManifest {
        target: Option<String>,
        layout: Option<String>,
    },
    FirmwareImage {
        target: String,
        id: String,
        offset: u64,
        max_len: u32,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Response {
    Pong,
    Board(BoardSnap),
    Card(CardSnap),
    Plan(PlanSnap),
    Review(ReviewSnap),
    Done { id: String, state: String, detail: String },
    Calendar(Vec<CalendarEntry>),
    FirmwareManifest(FirmwareManifestSnap),
    FirmwareChunk(FirmwareChunk),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProtoError {
    Decode(String),
    UnknownVersion(u8),
    UnknownTag(u8),
    TooLarge(u32),
    Failed { status: u16, message: String },
    Unauthorized,
}

impl ProtoError {
    pub fn message(&self) -> String {
        match self {
            ProtoError::Decode(message) => format!("frame did not decode: {message}"),
            ProtoError::UnknownVersion(version) => format!("frame version {version} is not {VERSION}"),
            ProtoError::UnknownTag(tag) => format!("frame tag {tag} is not a request"),
            ProtoError::TooLarge(len) => format!("frame is {len} bytes"),
            ProtoError::Failed { message, .. } => message.clone(),
            ProtoError::Unauthorized => "unauthorized".into(),
        }
    }
}

pub fn decode_request(bytes: &[u8]) -> Result<Request, String> {
    postcard::from_bytes(bytes).map_err(|err| err.to_string())
}

pub fn decode_admin_request(bytes: &[u8]) -> Result<AdminRequest, String> {
    postcard::from_bytes(bytes).map_err(|err| err.to_string())
}

pub fn decode_response(bytes: &[u8]) -> Result<Response, String> {
    postcard::from_bytes(bytes).map_err(|err| err.to_string())
}

pub fn decode_error(bytes: &[u8]) -> Result<ProtoError, String> {
    postcard::from_bytes(bytes).map_err(|err| err.to_string())
}

pub fn decode_auth_request(bytes: &[u8]) -> Result<AuthRequest, String> {
    postcard::from_bytes(bytes).map_err(|err| err.to_string())
}

pub fn decode_auth_ok(bytes: &[u8]) -> Result<AuthOk, String> {
    postcard::from_bytes(bytes).map_err(|err| err.to_string())
}

pub fn request_name(request: &Request) -> &'static str {
    match request {
        Request::Ping => "Ping",
        Request::Board => "Board",
        Request::Card { .. } => "Card",
        Request::Plan { .. } => "Plan",
        Request::Review { .. } => "Review",
        Request::Inbox { .. } => "Inbox",
        Request::Note { .. } => "Note",
        Request::Approve { .. } => "Approve",
        Request::Apply { .. } => "Apply",
        Request::Reject { .. } => "Reject",
        Request::Drop { .. } => "Drop",
        Request::Repo { .. } => "Repo",
        Request::ResolvePr { .. } => "ResolvePr",
        Request::Merge { .. } => "Merge",
        Request::Accept { .. } => "Accept",
        Request::Fix { .. } => "Fix",
        Request::Return { .. } => "Return",
        Request::Send { .. } => "Send",
        Request::Discard { .. } => "Discard",
        Request::Compose { .. } => "Compose",
        Request::Answer { .. } => "Answer",
        Request::Permit { .. } => "Permit",
        Request::Calendar { .. } => "Calendar",
        Request::CalendarAdd { .. } => "CalendarAdd",
        Request::CalendarUpdate { .. } => "CalendarUpdate",
        Request::CalendarDelete { .. } => "CalendarDelete",
        Request::CalendarDone { .. } => "CalendarDone",
        Request::CalendarLink { .. } => "CalendarLink",
        Request::CalendarUnlink { .. } => "CalendarUnlink",
        Request::RetryNeeds { .. } => "RetryNeeds",
        Request::Reopen { .. } => "Reopen",
        Request::RetryJob { .. } => "RetryJob",
        Request::StartPlan { .. } => "StartPlan",
        Request::Waive { .. } => "Waive",
        Request::SetProject { .. } => "SetProject",
        Request::FirmwareManifest { .. } => "FirmwareManifest",
        Request::FirmwareImage { .. } => "FirmwareImage",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub version: u8,
    pub tag: u8,
    pub corr: u32,
    pub len: u32,
}

#[derive(Debug, PartialEq, Eq)]
pub enum HeaderError {
    Short,
    BadMagic,
    UnknownVersion(u8),
    TooLarge(u32),
}

pub fn parse_header(bytes: &[u8; HEADER_LEN]) -> Result<Header, HeaderError> {
    if &bytes[0..4] != MAGIC {
        return Err(HeaderError::BadMagic);
    }
    let version = bytes[4];
    if version != VERSION {
        return Err(HeaderError::UnknownVersion(version));
    }
    let len = u32::from_le_bytes(bytes[12..16].try_into().unwrap());
    if len as usize > FRAME_MAX {
        return Err(HeaderError::TooLarge(len));
    }
    Ok(Header {
        version,
        tag: bytes[5],
        corr: u32::from_le_bytes(bytes[8..12].try_into().unwrap()),
        len,
    })
}

pub fn write_message<W: Write, T: Serialize>(
    writer: &mut W,
    tag: u8,
    corr: u32,
    value: &T,
) -> std::io::Result<()> {
    let payload = postcard::to_allocvec(value).map_err(|err| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, err.to_string())
    })?;
    if payload.len() > FRAME_MAX {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "frame is too large",
        ));
    }
    let mut header = [0u8; HEADER_LEN];
    header[0..4].copy_from_slice(MAGIC);
    header[4] = VERSION;
    header[5] = tag;
    header[8..12].copy_from_slice(&corr.to_le_bytes());
    header[12..16].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    writer.write_all(&header)?;
    writer.write_all(&payload)?;
    writer.flush()?;
    Ok(())
}

/// Read one header and its payload. `prefix` was already taken off the socket.
pub fn read_raw<R: Read>(
    reader: &mut R,
    prefix: Option<Vec<u8>>,
) -> Result<(Header, Vec<u8>), ReadError> {
    read_raw_capped(reader, prefix, FRAME_MAX)
}

/// Like `read_raw`, but a pre-auth frame also stops at `max_len`.
pub fn read_raw_capped<R: Read>(
    reader: &mut R,
    mut prefix: Option<Vec<u8>>,
    max_len: usize,
) -> Result<(Header, Vec<u8>), ReadError> {
    let mut header_bytes = [0u8; HEADER_LEN];
    let mut filled = 0;
    if let Some(bytes) = prefix.take() {
        if bytes.len() > HEADER_LEN {
            return Err(ReadError::BadMagic);
        }
        header_bytes[..bytes.len()].copy_from_slice(&bytes);
        filled = bytes.len();
    }
    if filled < HEADER_LEN {
        reader
            .read_exact(&mut header_bytes[filled..])
            .map_err(ReadError::Io)?;
    }
    let header = parse_header(&header_bytes)?;
    if header.len as usize > max_len {
        return Err(ReadError::TooLarge(header.len));
    }
    let mut payload = vec![0u8; header.len as usize];
    if header.len > 0 {
        reader.read_exact(&mut payload).map_err(ReadError::Io)?;
    }
    Ok((header, payload))
}

/// Read one frame and decode the payload as `T`.
pub fn read_message<R: Read, T: for<'de> Deserialize<'de>>(
    reader: &mut R,
    prefix: Option<Vec<u8>>,
) -> Result<(Header, T), ReadError> {
    let (header, payload) = read_raw(reader, prefix)?;
    let value = postcard::from_bytes(&payload).map_err(|err| ReadError::Decode(err.to_string()))?;
    Ok((header, value))
}

#[derive(Debug)]
pub enum ReadError {
    Io(std::io::Error),
    BadMagic,
    UnknownVersion(u8),
    TooLarge(u32),
    Decode(String),
}

impl From<HeaderError> for ReadError {
    fn from(err: HeaderError) -> Self {
        match err {
            HeaderError::Short => ReadError::Io(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "short header",
            )),
            HeaderError::BadMagic => ReadError::BadMagic,
            HeaderError::UnknownVersion(version) => ReadError::UnknownVersion(version),
            HeaderError::TooLarge(len) => ReadError::TooLarge(len),
        }
    }
}

impl PartialEq for ReadError {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (ReadError::BadMagic, ReadError::BadMagic) => true,
            (ReadError::UnknownVersion(a), ReadError::UnknownVersion(b)) => a == b,
            (ReadError::TooLarge(a), ReadError::TooLarge(b)) => a == b,
            (ReadError::Decode(a), ReadError::Decode(b)) => a == b,
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ping_and_pong_are_the_zero_variant() {
        let ping = postcard::to_allocvec(&Request::Ping).unwrap();
        let pong = postcard::to_allocvec(&Response::Pong).unwrap();
        assert_eq!(ping, [0]);
        assert_eq!(pong, [0]);
    }

    #[test]
    fn done_lays_out_id_state_then_detail() {
        let done = Response::Done {
            id: "i".into(),
            state: "s".into(),
            detail: "d".into(),
        };
        let bytes = postcard::to_allocvec(&done).unwrap();
        // Pong, Board, Card, Plan, Review, then Done.
        assert_eq!(bytes[0], 5);
        let back: Response = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(back, done);
    }

    #[test]
    fn an_empty_board_is_the_variant_then_two_empty_lists() {
        let board = Response::Board(BoardSnap {
            items: Vec::new(),
            permits: Vec::new(),
            plan_review: Vec::new(),
            feedback: Vec::new(),
        });
        assert_eq!(postcard::to_allocvec(&board).unwrap(), [1, 0, 0, 0, 0]);
    }

    #[test]
    fn typed_admin_request_variant_bytes_are_pinned() {
        let status = postcard::to_allocvec(&AdminRequest::Status).unwrap();
        assert_eq!(status, [1]);
        let route = postcard::to_allocvec(&AdminRequest::Route {
            surface: String::new(),
            method: String::new(),
            path: String::new(),
            body: String::new(),
        })
        .unwrap();
        assert_eq!(route[0], 0);
    }

    #[test]
    fn typed_admin_requests_round_trip() {
        let status = AdminRequest::Status;
        let bytes = postcard::to_allocvec(&status).unwrap();
        let back: AdminRequest = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(back, status);
        let list = AdminRequest::List {
            state: Some("inbox".into()),
        };
        let bytes = postcard::to_allocvec(&list).unwrap();
        let back: AdminRequest = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(back, list);
        let route = AdminRequest::Route {
            surface: "cli".into(),
            method: "POST".into(),
            path: "/v1/items".into(),
            body: "{}".into(),
        };
        let bytes = postcard::to_allocvec(&route).unwrap();
        let back: AdminRequest = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(back, route);
    }

    #[test]
    fn a_calendar_response_round_trips() {
        let entry = CalendarEntry {
            id: "c_1".into(),
            kind: "release".into(),
            title: "0.2.0".into(),
            body: String::new(),
            date: "2026-12-18".into(),
            start_min: Some(1080),
            end_min: None,
            done: false,
            meta: "{\"version\":\"0.2.0\"}".into(),
            links: vec![CalendarLink {
                item_id: "k_1".into(),
                title: "Ship it".into(),
                state: "merged".into(),
                pr_url: Some("https://example.test/pr/1".into()),
            }],
        };
        let response = Response::Calendar(vec![entry.clone()]);
        let bytes = postcard::to_allocvec(&response).unwrap();
        let back: Response = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(back, response);
        assert_eq!(
            request_name(&Request::Calendar {
                from: "2026-12-01".into(),
                to: "2026-12-31".into(),
            }),
            "Calendar"
        );
    }

    #[test]
    fn v7_requests_auth_and_errors_have_stable_discriminants() {
        let reopen = postcard::to_allocvec(&Request::Reopen { id: "k_1".into() }).unwrap();
        assert_eq!(reopen[0], 30);
        let retry = postcard::to_allocvec(&Request::RetryJob {
            item_id: "k_1".into(),
            job_id: "j_1".into(),
        })
        .unwrap();
        assert_eq!(retry[0], 31);
        assert_eq!(
            request_name(&Request::Reopen { id: "k".into() }),
            "Reopen"
        );
        assert_eq!(
            request_name(&Request::RetryJob {
                item_id: "k".into(),
                job_id: "j".into()
            }),
            "RetryJob"
        );
        let unauthorized = postcard::to_allocvec(&ProtoError::Unauthorized).unwrap();
        assert_eq!(unauthorized, [5]);
        assert_eq!(ProtoError::Unauthorized.message(), "unauthorized");
        assert_eq!(TAG_AUTH, 6);
        assert_eq!(TAG_AUTH_OK, 7);
        assert_eq!(request_name(&Request::StartPlan { id: "k".into() }), "StartPlan");
        assert_eq!(request_name(&Request::Waive { id: "k".into(), point_id: "p".into(), reason: None }), "Waive");
        assert_eq!(request_name(&Request::SetProject { id: "k".into(), project: None }), "SetProject");
        assert_eq!(request_name(&Request::FirmwareManifest { target: None, layout: None }), "FirmwareManifest");
        assert_eq!(request_name(&Request::FirmwareImage { target: "t".into(), id: "i".into(), offset: 0, max_len: 1 }), "FirmwareImage");
        let chunk = FirmwareChunk {
            id: "app".into(), target: "esp".into(), offset: 3, total_size: 7,
            sha256: "ff".into(), data: vec![9, 8], eof: false,
        };
        let bytes = postcard::to_allocvec(&Response::FirmwareChunk(chunk.clone())).unwrap();
        assert_eq!(decode_response(&bytes).unwrap(), Response::FirmwareChunk(chunk));
    }

    #[test]
    fn auth_frames_round_trip_and_caps_reject_oversize_payloads() {
        let mut buf = Vec::new();
        write_message(
            &mut buf,
            TAG_AUTH,
            9,
            &AuthRequest {
                token: "secret".into(),
                client: "keel-android/0.1.0".into(),
            },
        )
        .unwrap();
        let (header, request): (Header, AuthRequest) =
            read_message(&mut buf.as_slice(), None).unwrap();
        assert_eq!(header.tag, TAG_AUTH);
        assert_eq!(header.corr, 9);
        assert_eq!(request.token, "secret");
        assert_eq!(request.client, "keel-android/0.1.0");
        let mut ok = Vec::new();
        write_message(
            &mut ok,
            TAG_AUTH_OK,
            9,
            &AuthOk {
                daemon_version: "0.1.0".into(),
                wire_version: VERSION,
                profile: "default".into(),
            },
        )
        .unwrap();
        let (_, decoded): (Header, AuthOk) = read_message(&mut ok.as_slice(), None).unwrap();
        assert_eq!(decoded.wire_version, VERSION);
        let mut small = Vec::new();
        write_message(&mut small, TAG_AUTH, 1, &"x".repeat(5000)).unwrap();
        assert_eq!(
            read_raw_capped(&mut small.as_slice(), None, AUTH_FRAME_MAX).unwrap_err(),
            ReadError::TooLarge(small.len() as u32 - HEADER_LEN as u32)
        );
    }

    #[test]
    fn golden_v8_vectors_match_pinned_bytes() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("vectors/v8");
        let cases: &[(&str, u8, u32, Vec<u8>)] = &[
            (
                "auth_request",
                TAG_AUTH,
                1,
                postcard::to_allocvec(&AuthRequest {
                    token: "token".into(),
                    client: "keel-android/0.1.0".into(),
                })
                .unwrap(),
            ),
            (
                "ping",
                TAG_REQUEST,
                2,
                postcard::to_allocvec(&Request::Ping).unwrap(),
            ),
            (
                "reopen",
                TAG_REQUEST,
                3,
                postcard::to_allocvec(&Request::Reopen { id: "k_1".into() }).unwrap(),
            ),
            (
                "retry_job",
                TAG_REQUEST,
                4,
                postcard::to_allocvec(&Request::RetryJob {
                    item_id: "k_1".into(),
                    job_id: "j_1".into(),
                })
                .unwrap(),
            ),
            (
                "calendar_add",
                TAG_REQUEST,
                5,
                postcard::to_allocvec(&Request::CalendarAdd {
                    draft: CalendarDraft {
                        id: None,
                        kind: "task".into(),
                        title: "Dentist".into(),
                        body: String::new(),
                        date: "2026-12-18".into(),
                        start_min: Some(600),
                        end_min: None,
                        done: false,
                        meta: "{}".into(),
                    },
                })
                .unwrap(),
            ),
            (
                "response_pong",
                TAG_RESPONSE,
                6,
                postcard::to_allocvec(&Response::Pong).unwrap(),
            ),
            (
                "error_unauthorized",
                TAG_ERROR,
                7,
                postcard::to_allocvec(&ProtoError::Unauthorized).unwrap(),
            ),
            (
                "error_unknown_version",
                TAG_ERROR,
                8,
                postcard::to_allocvec(&ProtoError::UnknownVersion(6)).unwrap(),
            ),
            (
                "request_start_plan",
                TAG_REQUEST,
                10,
                postcard::to_allocvec(&Request::StartPlan { id: "k_1".into() }).unwrap(),
            ),
            (
                "request_waive",
                TAG_REQUEST,
                11,
                postcard::to_allocvec(&Request::Waive {
                    id: "k_1".into(),
                    point_id: "p_1".into(),
                    reason: Some("covered".into()),
                })
                .unwrap(),
            ),
            (
                "request_set_project",
                TAG_REQUEST,
                12,
                postcard::to_allocvec(&Request::SetProject {
                    id: "k_1".into(),
                    project: Some("pilot".into()),
                })
                .unwrap(),
            ),
            (
                "request_firmware_manifest",
                TAG_REQUEST,
                13,
                postcard::to_allocvec(&Request::FirmwareManifest {
                    target: Some("esp".into()),
                    layout: Some("app".into()),
                })
                .unwrap(),
            ),
            (
                "request_firmware_image",
                TAG_REQUEST,
                14,
                postcard::to_allocvec(&Request::FirmwareImage {
                    target: "esp".into(),
                    id: "app".into(),
                    offset: 128,
                    max_len: FIRMWARE_CHUNK_MAX,
                })
                .unwrap(),
            ),
            (
                "response_firmware_manifest",
                TAG_RESPONSE,
                15,
                postcard::to_allocvec(&Response::FirmwareManifest(FirmwareManifestSnap {
                    available: true,
                    error: None,
                    target: "esp".into(),
                    profile: "esp8266".into(),
                    tool: "esptool".into(),
                    layout: "app".into(),
                    available_targets: vec!["esp".into()],
                    available_layouts: vec!["app".into()],
                    flash_limit: 0x400000,
                    protected_ranges: vec![FirmwareProtectedRange {
                        start: 0x3F8000,
                        end: 0x3FA000,
                        label: "config store".into(),
                    }],
                    params: vec![FirmwareParam { name: "chip".into(), value: "esp8266".into() }],
                    images: vec![FirmwareImageInfo {
                        id: "app".into(),
                        name: "app.bin".into(),
                        offset: 0x1000,
                        size: 4,
                        sha256: "abcd".into(),
                        modified: Some("1".into()),
                    }],
                }))
                .unwrap(),
            ),
            (
                "response_firmware_chunk",
                TAG_RESPONSE,
                16,
                postcard::to_allocvec(&Response::FirmwareChunk(FirmwareChunk {
                    id: "app".into(),
                    target: "esp".into(),
                    offset: 0,
                    total_size: 4,
                    sha256: "abcd".into(),
                    data: vec![1, 2, 3, 4],
                    eof: true,
                }))
                .unwrap(),
            ),
            (
                "response_board",
                TAG_RESPONSE,
                9,
                postcard::to_allocvec(&Response::Board(BoardSnap {
                    items: vec![BoardRow {
                        id: "k_1".into(),
                        title: "Ship Android".into(),
                        state: "awaiting_approval".into(),
                        updated_at: "2026-12-18T12:00:00Z".into(),
                        project: Some("aeos".into()),
                        latest: Some("ready".into()),
                        note: None,
                        reason: None,
                        pr_url: None,
                        link: None,
                        fixer_passes: Some(1),
                        fixer_cap: Some(3),
                        ops_ready: true,
                        ops_note: Some("checks pass".into()),
                        needs: vec![NeedsStep {
                            label: "log in".into(),
                            command: "cms auth".into(),
                            check: String::new(),
                        }],
                        diff_excerpt: None,
                        jobs: vec![JobRow {
                            id: "j_1".into(),
                            title: "Wire".into(),
                            state: "awaiting_accept".into(),
                            kind: "code".into(),
                            parent_id: None,
                            container: false,
                            outcome: Some("ok".into()),
                            failure: None,
                            can_accept: true,
                            can_fix: false,
                            can_return: false,
                            has_review: true,
                        }],
                        has_question: false,
                        pane_wait: None,
                        drop_word: Some("drop".into()),
                        integrate_worktree: None,
                    }],
                    permits: vec![PermitMark {
                        kind: TargetKind::Job,
                        id: "j_1".into(),
                        item_id: Some("k_1".into()),
                        permit_kind: "permission".into(),
                        text: "bash".into(),
                        options: Vec::new(),
                    }],
                    plan_review: vec!["k_2".into()],
                    feedback: vec![FeedbackRow {
                        job_id: "j_1".into(),
                        item_id: "k_1".into(),
                    }],
                }))
                .unwrap(),
            ),
        ];
        if std::env::var_os("UPDATE_VECTORS").is_some() {
            std::fs::create_dir_all(&dir).unwrap();
        }
        for (name, tag, corr, payload) in cases {
            let mut expected = Vec::new();
            expected.extend_from_slice(MAGIC);
            expected.push(VERSION);
            expected.push(*tag);
            expected.extend_from_slice(&[0, 0]);
            expected.extend_from_slice(&corr.to_le_bytes());
            expected.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            expected.extend_from_slice(payload);
            let path = dir.join(format!("{name}.bin"));
            if std::env::var_os("UPDATE_VECTORS").is_some() {
                std::fs::write(&path, &expected).unwrap();
            }
            let stored = std::fs::read(&path).unwrap_or_else(|err| {
                panic!("missing golden vector {}: {err}", path.display())
            });
            assert_eq!(stored, expected, "vector {name}");
        }
    }

    #[test]
    fn the_header_rejects_a_bad_magic_a_new_version_and_a_huge_length() {
        let mut short = [0u8; HEADER_LEN];
        short[0..4].copy_from_slice(b"GET ");
        assert_eq!(parse_header(&short), Err(HeaderError::BadMagic));
        let mut version = [0u8; HEADER_LEN];
        version[0..4].copy_from_slice(MAGIC);
        version[4] = 9;
        assert_eq!(parse_header(&version), Err(HeaderError::UnknownVersion(9)));
        let mut huge = [0u8; HEADER_LEN];
        huge[0..4].copy_from_slice(MAGIC);
        huge[4] = VERSION;
        huge[12..16].copy_from_slice(&((FRAME_MAX as u32).saturating_add(1)).to_le_bytes());
        assert!(matches!(parse_header(&huge), Err(HeaderError::TooLarge(_))));
    }

    #[test]
    fn a_round_trip_keeps_the_correlation_and_does_not_allocate_past_the_cap() {
        let note = Request::Note {
            id: "k_1".into(),
            text: "line".into(),
        };
        let mut buf = Vec::new();
        write_message(&mut buf, TAG_REQUEST, 7, &note).unwrap();
        assert_eq!(&buf[0..4], MAGIC);
        let (header, back): (Header, Request) = read_message(&mut buf.as_slice(), None).unwrap();
        assert_eq!(header.corr, 7);
        assert_eq!(header.tag, TAG_REQUEST);
        assert_eq!(back, note);
        let mut huge = [0u8; HEADER_LEN];
        huge[0..4].copy_from_slice(MAGIC);
        huge[4] = VERSION;
        huge[12..16].copy_from_slice(&((FRAME_MAX as u32).saturating_add(1)).to_le_bytes());
        let err = read_message::<_, Request>(&mut huge.as_slice(), None).unwrap_err();
        assert_eq!(err, ReadError::TooLarge((FRAME_MAX as u32).saturating_add(1)));
    }
}
