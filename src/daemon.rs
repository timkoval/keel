//! One process owns the database. Mutations stay on the Unix socket, except
//! the card comment form, the plan approve form, the ops approve and reject
//! forms, the job approve and fix forms, and the inbox form.

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
#[cfg(test)]
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};

use crate::adapters::{claude, grok};
use crate::calendar;
use crate::claim::{self, Target};
use crate::config::Config;
use crate::db::{open, Error, Result};
use crate::http::{self, Request, Response};
use crate::proc;
use crate::render::{
    self, BoardItemView, BoardJobView, BoardView, CardView, DiscussionTurn, PlanJobView,
    PlanSection, PlanView, PointView, QueueLink, QueueView, ReviewView,
};
use crate::state::{self, RawIntake};

const LOCK_EX: i32 = 2;
const LOCK_NB: i32 = 4;
/// Same cap the state machine enforces. Status only reports it.
const LEASE_CAP: i64 = 4;
/// Fixer launches for one conflict. The last commit can still be reviewed.
/// Abort starts the count over. This is what stops a review loop from spending
/// another Grok session every pass.
const RESOLVE_CAP: i64 = 3;

pub(crate) const ITEM_STATES: &[&str] = &[
    "inbox",
    "planning",
    "awaiting_plan_review",
    "revision_requested",
    "revising",
    "awaiting_implementation",
    "implementing",
    "awaiting_merge",
    "merge_conflict",
    "merged",
    "preparing",
    "awaiting_approval",
    "applying",
    "done",
    "dropped",
];

extern "C" {
    fn flock(fd: i32, op: i32) -> i32;
}

struct Shared {
    db: Mutex<Connection>,
    config: Config,
    /// Test daemons leave this off so a note, an approval, or a finished
    /// implement job does not spawn Grok.
    auto_revise: bool,
    /// Feature-branch publish talks to the network. The next tick skips it
    /// while one sweep is still pushing.
    pr_sweep: AtomicBool,
    /// Intake source names whose triage run has not returned.
    intake_busy: Mutex<std::collections::BTreeSet<String>>,
    /// `repo` + NUL + branch, while that pull-request skill run has not returned.
    pr_busy: Mutex<std::collections::BTreeSet<String>>,
}

pub(crate) struct LockGuard {
    file: File,
    pid: u32,
    start: String,
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        // Clear the pid hint before the fd closes. A crash leaves it; the
        // flock, not the text, is what the next start trusts.
        if let Ok(Some((pid, start))) = read_lock_file(&mut self.file) {
            if pid == self.pid && start == self.start {
                let _ = self.file.set_len(0);
                let _ = self.file.sync_all();
            }
        }
    }
}

pub(crate) fn serve(config: &Config, shutdown: &AtomicBool) -> Result<()> {
    serve_with(config, shutdown, true)
}

fn serve_with(config: &Config, shutdown: &AtomicBool, auto_revise: bool) -> Result<()> {
    ensure_private_dir(&config.data_dir)?;
    // Held for the process lifetime. The socket is unlinked only while this
    // flock is ours, so a second runtime dir cannot open the same database.
    let _lock = acquire_lock(&config.lock_path)?;
    ensure_private_dir(&config.runtime_dir)?;
    let _ = fs::remove_file(&config.socket_path);
    let unix = bind_socket(&config.socket_path)?;
    let tcp = match TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], config.port))) {
        Ok(listener) => listener,
        Err(err) => {
            // This process created the listener. A failed bind before that
            // returns above and leaves the path alone.
            drop(unix);
            let _ = fs::remove_file(&config.socket_path);
            return Err(Error::Io(std::io::Error::new(
                err.kind(),
                format!("bind 127.0.0.1:{}: {err}", config.port),
            )));
        }
    };
    unix.set_nonblocking(true)?;
    tcp.set_nonblocking(true)?;
    // Migration runs inside open. A failure must not leave the socket: the
    // process is not listening, and the pre-migration bak stays put.
    let db = match open(&config.db_path) {
        Ok(conn) => conn,
        Err(err) => {
            drop(unix);
            let _ = fs::remove_file(&config.socket_path);
            return Err(err);
        }
    };
    let mut db_perms = fs::metadata(&config.db_path)?.permissions();
    db_perms.set_mode(0o600);
    fs::set_permissions(&config.db_path, db_perms)?;
    // Beside the database, never under the artifact root. A later restore of
    // this file is not a git operation and does not move HEAD. Skipped when
    // open just wrote a pre-migration bak: that mtime is still fresh.
    if let Err(err) = crate::doctor::backup_if_stale(&db, &config.db_path) {
        drop(unix);
        let _ = fs::remove_file(&config.socket_path);
        return Err(err);
    }
    let shared = Arc::new(Shared {
        db: Mutex::new(db),
        config: config.clone(),
        auto_revise,
        pr_sweep: AtomicBool::new(false),
        intake_busy: Mutex::new(std::collections::BTreeSet::new()),
        pr_busy: Mutex::new(std::collections::BTreeSet::new()),
    });
    // Before accept, so a restart cannot hand the worktree to a new claim
    // while the previous group is still alive. Failures leave the row leased.
    // A null pid is left leased. Recovery runs after this so a group the reap
    // kills is not one recovery just started.
    let _ = claim::reap_at(
        &shared.db,
        &shared.config.data_dir,
        &shared.config.work_root,
        true,
    );
    recover_lost_sessions(&shared, false);
    // Do not wait for the first reap. A card left in the inbox is filed now.
    spawn_board_file(&shared);
    let mut next_reap = Instant::now() + Duration::from_secs(30);
    // Polled accept so a test can stop the thread without a signal.
    while !shutdown.load(Ordering::SeqCst) {
        let mut idle = true;
        match unix.accept() {
            Ok((stream, _)) => {
                idle = false;
                let shared = Arc::clone(&shared);
                thread::spawn(move || handle_unix(stream, shared));
            }
            Err(err) if is_idle(&err) => {}
            Err(err) => {
                let _ = fs::remove_file(&config.socket_path);
                return Err(err.into());
            }
        }
        match tcp.accept() {
            Ok((stream, _)) => {
                idle = false;
                let shared = Arc::clone(&shared);
                thread::spawn(move || handle_tcp(stream, shared));
            }
            Err(err) if is_idle(&err) => {}
            Err(err) => {
                let _ = fs::remove_file(&config.socket_path);
                return Err(err.into());
            }
        }
        if Instant::now() >= next_reap {
            next_reap = Instant::now() + Duration::from_secs(30);
            let shared = Arc::clone(&shared);
            thread::spawn(move || {
                let _ = claim::reap_at(
                    &shared.db,
                    &shared.config.data_dir,
                    &shared.config.work_root,
                    false,
                );
                // An expired Herdr lease has no pid. Submit a result, resume
                // a live session, or start the step again. A `keel claim` is
                // not in this set.
                recover_lost_sessions(&shared, true);
                sweep_auto_plan(&shared);
                sweep_auto_revise(&shared);
                sweep_auto_implement(&shared);
                sweep_auto_prepare(&shared);
                sweep_auto_apply(&shared);
                sweep_dirty_local(&shared);
                sweep_auto_review(&shared);
                sweep_feedback(&shared);
                sweep_auto_merge(&shared);
                sweep_feature_prs(&shared);
                sweep_pane_wait(&shared);
                sweep_messages(&shared);
                spawn_intake(&shared);
                spawn_board_file(&shared);
            });
        }
        if idle {
            thread::sleep(Duration::from_millis(20));
        }
    }
    let _ = fs::remove_file(&config.socket_path);
    Ok(())
}

#[cfg(test)]
pub(crate) struct Running {
    shutdown: Arc<AtomicBool>,
    thread: Option<JoinHandle<Result<()>>>,
}

#[cfg(test)]
impl Running {
    pub(crate) fn start(config: Config) -> Result<Self> {
        let shutdown = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&shutdown);
        let cfg = config.clone();
        let mut thread = Some(thread::spawn(move || serve_with(&cfg, &flag, false)));
        let started = std::time::Instant::now();
        loop {
            if UnixStream::connect(&config.socket_path).is_ok() {
                return Ok(Running { shutdown, thread });
            }
            let finished = thread.as_ref().is_some_and(|handle| handle.is_finished());
            if finished {
                let err = match thread.take().unwrap().join() {
                    Ok(Ok(())) => Error::Invalid("daemon exited before listening".into()),
                    Ok(Err(err)) => err,
                    Err(_) => Error::Invalid("daemon panicked".into()),
                };
                return Err(err);
            }
            if started.elapsed() > Duration::from_secs(3) {
                shutdown.store(true, Ordering::SeqCst);
                if let Some(handle) = thread.take() {
                    let _ = handle.join();
                }
                return Err(Error::Invalid("timed out waiting for the socket".into()));
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
}

#[cfg(test)]
impl Drop for Running {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn handle_unix(mut stream: UnixStream, shared: Arc<Shared>) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let mut magic = [0u8; 4];
    let read = match stream.read(&mut magic) {
        Ok(0) => return,
        Ok(n) => n,
        Err(err) if quiet_io(&err) => return,
        Err(_) => return,
    };
    if read < 4 && stream.read_exact(&mut magic[read..]).is_err() {
        return;
    }
    if &magic != keel_wire::MAGIC {
        // The Unix socket speaks only postcard frames now. A raw HTTP client
        // belongs on the document port or on a test helper.
        reject_frame(&shared, "bad magic");
        return;
    }
    frame_session(stream, shared, magic);
}

fn quiet_io(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::UnexpectedEof
            | std::io::ErrorKind::TimedOut
            | std::io::ErrorKind::WouldBlock
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::BrokenPipe
    )
}

/// One long-lived postcard session. The four magic bytes are already in `magic`.
fn frame_session(mut stream: UnixStream, shared: Arc<Shared>, magic: [u8; 4]) {
    let _ = stream.set_read_timeout(None);
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let mut prefix = Some(magic.to_vec());
    loop {
        let (header, payload) = match keel_wire::read_raw(&mut stream, prefix.take()) {
            Ok(frame) => frame,
            Err(keel_wire::ReadError::Io(err)) if quiet_io(&err) => return,
            Err(keel_wire::ReadError::UnknownVersion(version)) => {
                reject_frame(&shared, &format!("version {version}"));
                return;
            }
            Err(keel_wire::ReadError::TooLarge(len)) => {
                reject_frame(&shared, &format!("length {len}"));
                return;
            }
            Err(keel_wire::ReadError::BadMagic) => {
                reject_frame(&shared, "bad magic");
                return;
            }
            Err(keel_wire::ReadError::Decode(message)) => {
                let err = keel_wire::ProtoError::Decode(message);
                if write_error(&mut stream, 0, &err).is_err() {
                    return;
                }
                continue;
            }
            Err(keel_wire::ReadError::Io(err)) => {
                reject_frame(&shared, &err.to_string());
                return;
            }
        };
        if header.tag == keel_wire::TAG_ADMIN {
            let request: keel_wire::AdminRequest = match keel_wire::decode_admin_request(&payload) {
                Ok(request) => request,
                Err(err) => {
                    let err = keel_wire::ProtoError::Decode(err.to_string());
                    if write_error(&mut stream, header.corr, &err).is_err() {
                        return;
                    }
                    continue;
                }
            };
            let response = admin_response(&shared, &request);
            let reply = keel_wire::AdminResponse {
                status: response.status,
                body: String::from_utf8_lossy(&response.body).into_owned(),
            };
            if keel_wire::write_message(
                &mut stream,
                keel_wire::TAG_ADMIN_RESPONSE,
                header.corr,
                &reply,
            )
            .is_err()
            {
                return;
            }
            continue;
        }
        if header.tag != keel_wire::TAG_REQUEST {
            let err = keel_wire::ProtoError::UnknownTag(header.tag);
            if write_error(&mut stream, header.corr, &err).is_err() {
                return;
            }
            continue;
        }
        let request: keel_wire::Request = match keel_wire::decode_request(&payload) {
            Ok(request) => request,
            Err(err) => {
                let err = keel_wire::ProtoError::Decode(err.to_string());
                if write_error(&mut stream, header.corr, &err).is_err() {
                    return;
                }
                continue;
            }
        };
        if std::env::var_os("KEEL_FRAME_TRACE").is_some() {
            reject_frame(
                &shared,
                &format!(
                    "trace {} len={} corr={}",
                    keel_wire::request_name(&request),
                    header.len,
                    header.corr
                ),
            );
        }
        match handle_frame(&shared, &request) {
            Ok(response) => {
                if keel_wire::write_message(
                    &mut stream,
                    keel_wire::TAG_RESPONSE,
                    header.corr,
                    &response,
                )
                .is_err()
                {
                    return;
                }
            }
            Err(err) => {
                if write_error(&mut stream, header.corr, &err).is_err() {
                    return;
                }
            }
        }
    }
}

fn write_error(stream: &mut UnixStream, corr: u32, err: &keel_wire::ProtoError) -> std::io::Result<()> {
    keel_wire::write_message(stream, keel_wire::TAG_ERROR, corr, err)
}

fn reject_frame(shared: &Shared, reason: &str) {
    let logs = shared.config.data_dir.join("logs");
    let _ = fs::create_dir_all(&logs);
    append_log(&logs.join("daemon.log"), &format!("frame rejected {reason}"));
}

fn handle_frame(
    shared: &Arc<Shared>,
    request: &keel_wire::Request,
) -> std::result::Result<keel_wire::Response, keel_wire::ProtoError> {
    let done = match request {
        keel_wire::Request::Ping => return Ok(keel_wire::Response::Pong),
        keel_wire::Request::Board => return board_frame(shared),
        keel_wire::Request::Card { id } => {
            require_frame_id(id)?;
            return card_frame(shared, id);
        }
        keel_wire::Request::Plan { id, rev } => {
            require_frame_id(id)?;
            return plan_frame(shared, id, *rev);
        }
        keel_wire::Request::Review { item_id, job_id } => {
            require_frame_id(item_id)?;
            require_frame_id(job_id)?;
            return review_frame(shared, item_id, job_id);
        }
        keel_wire::Request::Inbox { text } => act_inbox(shared, text),
        keel_wire::Request::Note { id, text } => {
            require_frame_id(id)?;
            act_note(shared, id, text)
        }
        keel_wire::Request::Approve { id } => {
            require_frame_id(id)?;
            act_approve(shared, id)
        }
        keel_wire::Request::Apply { id } => {
            require_frame_id(id)?;
            act_apply(shared, id)
        }
        keel_wire::Request::Reject { id, text } => {
            require_frame_id(id)?;
            act_reject(shared, id, text)
        }
        keel_wire::Request::Drop { id, word } => {
            require_frame_id(id)?;
            act_drop(shared, id, word)
        }
        keel_wire::Request::Repo { id, repo, branch } => {
            require_frame_id(id)?;
            act_repo(shared, id, repo, branch)
        }
        keel_wire::Request::ResolvePr { id } => {
            require_frame_id(id)?;
            act_resolve_pr(shared, id)
        }
        keel_wire::Request::Merge { id } => {
            require_frame_id(id)?;
            act_merge(shared, id)
        }
        keel_wire::Request::Accept { item_id, job_id } => {
            require_frame_id(item_id)?;
            require_frame_id(job_id)?;
            act_accept(shared, item_id, job_id)
        }
        keel_wire::Request::Fix { item_id, job_id } => {
            require_frame_id(item_id)?;
            require_frame_id(job_id)?;
            act_fix(shared, item_id, job_id)
        }
        keel_wire::Request::Return {
            item_id,
            job_id,
            text,
        } => {
            require_frame_id(item_id)?;
            require_frame_id(job_id)?;
            act_return(shared, item_id, job_id, text)
        }
        keel_wire::Request::Send {
            item_id,
            message_id,
            text,
        } => {
            require_frame_id(item_id)?;
            require_frame_id(message_id)?;
            act_send(shared, item_id, message_id, text)
        }
        keel_wire::Request::Discard {
            item_id,
            message_id,
        } => {
            require_frame_id(item_id)?;
            require_frame_id(message_id)?;
            act_discard(shared, item_id, message_id)
        }
        keel_wire::Request::Compose { id, text, to } => {
            require_frame_id(id)?;
            act_compose(shared, id, text, to.as_ref())
        }
        keel_wire::Request::Answer {
            kind,
            id,
            picks,
            others,
            notes,
        } => {
            require_frame_id(id)?;
            act_answer(shared, *kind, id, picks, others, notes)
        }
        keel_wire::Request::Permit { kind, id, choice } => {
            require_frame_id(id)?;
            act_permit(shared, *kind, id, choice)
        }
        keel_wire::Request::Calendar { from, to } => {
            return calendar_frame(shared, from, to);
        }
        keel_wire::Request::CalendarAdd { draft } => act_calendar_add(shared, draft),
        keel_wire::Request::CalendarUpdate { id, draft } => {
            require_frame_id(id)?;
            act_calendar_update(shared, id, draft)
        }
        keel_wire::Request::CalendarDelete { id } => {
            require_frame_id(id)?;
            act_calendar_delete(shared, id)
        }
        keel_wire::Request::CalendarDone { id, done } => {
            require_frame_id(id)?;
            act_calendar_done(shared, id, *done)
        }
        keel_wire::Request::CalendarLink { entry_id, item_id } => {
            require_frame_id(entry_id)?;
            require_frame_id(item_id)?;
            act_calendar_link(shared, entry_id, item_id)
        }
        keel_wire::Request::CalendarUnlink { entry_id, item_id } => {
            require_frame_id(entry_id)?;
            require_frame_id(item_id)?;
            act_calendar_unlink(shared, entry_id, item_id)
        }
        keel_wire::Request::RetryNeeds { id } => {
            require_frame_id(id)?;
            act_retry_needs(shared, id)
        }
    };
    done.map(act_wire).map_err(proto_fail)
}

fn frame_target(kind: keel_wire::TargetKind) -> Target {
    match kind {
        keel_wire::TargetKind::Item => Target::Item,
        keel_wire::TargetKind::Job => Target::Job,
    }
}

fn require_frame_id(id: &str) -> std::result::Result<(), keel_wire::ProtoError> {
    if render::safe_id(id) {
        Ok(())
    } else {
        Err(keel_wire::ProtoError::Failed {
            status: 400,
            message: "bad id".into(),
        })
    }
}

fn board_frame(
    shared: &Shared,
) -> std::result::Result<keel_wire::Response, keel_wire::ProtoError> {
    let conn = lock_db(&shared.db).map_err(proto_fail)?;
    let view = load_board(&conn, &shared.config).map_err(proto_fail)?;
    let plan = load_queue(&conn, &shared.config, QueueKind::Plan).map_err(proto_fail)?;
    let feedback = load_queue(&conn, &shared.config, QueueKind::Feedback).map_err(proto_fail)?;
    let status = load_status(&conn, &shared.config).map_err(proto_fail)?;
    let mut permits = Vec::new();
    if let Some(leases) = status.get("leases").and_then(Value::as_array) {
        for lease in leases {
            let kind = lease.get("kind").and_then(Value::as_str);
            if kind != Some("item") && kind != Some("job") {
                continue;
            }
            let Some(id) = lease.get("id").and_then(Value::as_str) else {
                continue;
            };
            if !render::safe_id(id) {
                continue;
            }
            let resolved = match claim::resolve_id(&conn, id) {
                Ok(resolved) => resolved,
                Err(_) => continue,
            };
            let mut body = match lease_row(&conn, resolved.target, &resolved.id) {
                Ok(body) => body,
                Err(_) => continue,
            };
            if let Some(pending) = grok::pending_public(&resolved.id) {
                body["pending_permit"] = pending;
            }
            if let Some(object) = body.as_object_mut() {
                object.remove("claim_token");
                object.remove("secret");
            }
            if let Some(mark) = permit_mark(&conn, &body) {
                permits.push(mark);
            }
        }
    }
    let mut items = Vec::new();
    for item in &view.items {
        items.push(board_row(&conn, item).map_err(proto_fail)?);
    }
    drop(conn);
    Ok(keel_wire::Response::Board(keel_wire::BoardSnap {
        items,
        permits,
        plan_review: plan.rows.into_iter().map(|row| row.id).collect(),
        feedback: feedback
            .rows
            .into_iter()
            .filter_map(|row| {
                row.item_id.map(|item_id| keel_wire::FeedbackRow {
                    job_id: row.id,
                    item_id,
                })
            })
            .collect(),
    }))
}

fn board_row(conn: &Connection, item: &render::BoardItemView) -> Result<keel_wire::BoardRow> {
    let drop_word = state::drop_confirm_word(conn, &item.id)?.map(str::to_string);
    Ok(keel_wire::BoardRow {
        id: item.id.clone(),
        title: item.title.clone(),
        state: item.state.clone(),
        updated_at: item.updated_at.clone(),
        project: item.project.clone(),
        latest: item.latest.clone(),
        note: item.note.clone(),
        reason: item.reason.clone(),
        pr_url: item.pr_url.clone(),
        link: item.link.clone(),
        fixer_passes: item.fixer.as_ref().map(|fixer| fixer.passes),
        fixer_cap: item.fixer.as_ref().map(|fixer| fixer.cap),
        ops_ready: item.ops_ready,
        ops_note: item.ops_note.clone(),
        needs: needs_wire(&item.needs),
        diff_excerpt: item.diff.as_ref().map(|text| clip_chars(text, 1500)),
        jobs: item.jobs.iter().map(job_row_wire).collect(),
        has_question: item.question.is_some(),
        pane_wait: item.pane_wait.clone(),
        drop_word,
        integrate_worktree: item.integrate_worktree.clone(),
    })
}

fn job_row_wire(job: &render::BoardJobView) -> keel_wire::JobRow {
    keel_wire::JobRow {
        id: job.id.clone(),
        title: job.title.clone(),
        state: job.state.clone(),
        kind: job.kind.clone(),
        parent_id: job.parent_id.clone(),
        container: job.container,
        outcome: job.outcome.clone(),
        failure: job.failure.clone(),
        can_accept: job.accept_path.is_some(),
        can_fix: job.fix_path.is_some(),
        can_return: job.return_path.is_some(),
        has_review: job.review_url.is_some(),
    }
}

fn clip_chars(text: &str, cap: usize) -> String {
    let mut shown: String = text.chars().take(cap).collect();
    if text.chars().count() > cap {
        shown.push('…');
    }
    shown
}

fn permit_mark(conn: &Connection, body: &Value) -> Option<keel_wire::PermitMark> {
    let id = body.get("id").and_then(Value::as_str).unwrap_or("").to_string();
    if !render::safe_id(&id) {
        return None;
    }
    let kind = if body.get("kind").and_then(Value::as_str) == Some("job") {
        keel_wire::TargetKind::Job
    } else {
        keel_wire::TargetKind::Item
    };
    let item_id = if kind == keel_wire::TargetKind::Job {
        conn.query_row(
            "SELECT item_id FROM jobs WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .ok()
    } else {
        None
    };
    let (permit_kind, text, options) = if let Some(mark) = waiting_mark(body) {
        mark
    } else {
        let question = body.get("question").filter(|value| !value.is_null())?;
        let view = crate::ask::tui_view(question);
        ("ask".into(), view.text, view.options)
    };
    Some(keel_wire::PermitMark {
        kind,
        id,
        item_id,
        permit_kind,
        text,
        options,
    })
}

fn waiting_mark(body: &Value) -> Option<(String, String, Vec<String>)> {
    let pending = body.get("pending_permit").filter(|value| !value.is_null())?;
    if pending.get("phase").and_then(Value::as_str) != Some("waiting") {
        return None;
    }
    let kind = pending
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("permission")
        .to_string();
    let options = if kind == "question" {
        pending
            .get("options")
            .and_then(Value::as_array)
            .map(|options| {
                options
                    .iter()
                    .filter_map(|opt| {
                        opt.get("name")
                            .or_else(|| opt.get("label"))
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    })
                    .collect()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    Some((kind, format_permit_text(pending), options))
}

fn format_permit_text(pending: &Value) -> String {
    let kind = pending
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("permission");
    let tool = pending
        .get("tool")
        .and_then(Value::as_str)
        .unwrap_or("tool");
    let mut out = format!("permit {kind}: {tool}");
    if let Some(question) = pending.get("question").and_then(Value::as_str) {
        if !question.is_empty() {
            out.push('\n');
            out.push_str(question);
        }
    }
    if let Some(options) = pending.get("options").and_then(Value::as_array) {
        for (index, opt) in options.iter().enumerate() {
            let name = opt
                .get("name")
                .or_else(|| opt.get("label"))
                .and_then(Value::as_str)
                .unwrap_or("");
            out.push('\n');
            if kind == "question" {
                out.push_str(&format!("  {}. {name}", index + 1));
            } else {
                let id = opt.get("optionId").and_then(Value::as_str).unwrap_or("");
                let opt_kind = opt.get("kind").and_then(Value::as_str).unwrap_or("");
                out.push_str(&format!("  {id}  {name}  [{opt_kind}]"));
            }
        }
    }
    out.push('\n');
    if kind == "question" {
        out.push_str("digit or n");
    } else {
        out.push_str("y / n / A");
    }
    out
}

fn proto_fail(err: Error) -> keel_wire::ProtoError {
    keel_wire::ProtoError::Failed {
        status: http::status_code(&err),
        message: err.to_string(),
    }
}

fn handle_tcp(mut stream: TcpStream, shared: Arc<Shared>) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let req = match http::read_request(&mut stream) {
        Ok(req) => req,
        Err(err) if quiet(&err) => return,
        Err(err) => {
            let _ = http::write_response(&mut stream, &http::error_response(400, &err));
            return;
        }
    };
    let response = route_tcp(&req, &shared);
    let _ = http::write_response(&mut stream, &response);
}

fn quiet(err: &Error) -> bool {
    match err {
        Error::Invalid(msg) if msg == "eof" => true,
        Error::Io(err) => matches!(
            err.kind(),
            std::io::ErrorKind::UnexpectedEof
                | std::io::ErrorKind::TimedOut
                | std::io::ErrorKind::WouldBlock
                | std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::BrokenPipe
        ),
        _ => false,
    }
}

fn admin_response(shared: &Arc<Shared>, request: &keel_wire::AdminRequest) -> Response {
    use keel_wire::AdminRequest as Typed;
    match request {
        Typed::Status => status_response(shared),
        Typed::Doctor => doctor_response(shared),
        Typed::List { state } => list_response(shared, state.as_deref()),
        Typed::Item { id } => {
            if render::safe_id(id) {
                item_response(shared, id)
            } else {
                missing(id)
            }
        }
        Typed::Board => board_json_response(shared),
        Typed::Card { id } => card_id_json_response(shared, id),
        Typed::Review { item_id, job_id } => review_ids_json_response(shared, item_id, job_id),
        Typed::Queue { name } => match name.as_str() {
            "plan-review" => queue_json_response(shared, QueueKind::Plan),
            "feedback" => queue_json_response(shared, QueueKind::Feedback),
            other => missing(other),
        },
        Typed::Resolve { id } => resolve_response(shared, Some(id)),
        Typed::AskTarget { id } => ask_target_response(shared, Some(id)),
        Typed::Worker { id, role } => worker_response(shared, Some(id), Some(role)),
        Typed::Calendar { from, to } => calendar_list_response(
            shared,
            &[("from".to_string(), from.clone()), ("to".to_string(), to.clone())],
        ),
        Typed::Route {
            surface,
            method,
            path,
            body,
        } => {
            let (path, query) = http::split_target(path);
            let mut headers = Vec::new();
            if !surface.is_empty() {
                headers.push(("x-keel-surface".to_string(), surface.clone()));
            }
            let req = Request {
                method: method.clone(),
                path,
                query,
                headers,
                body: body.as_bytes().to_vec(),
            };
            route_unix(&req, shared)
        }
    }
}

fn route_unix(req: &Request, shared: &Arc<Shared>) -> Response {
    match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/v1/items") => create_response(shared, &req.body),
        ("GET", "/v1/items") => list_response(shared, http::query(&req.query, "state")),
        ("GET", "/v1/status") => status_response(shared),
        ("GET", "/v1/board") => board_json_response(shared),
        ("GET", path) if path.starts_with("/v1/cards/") => card_json_response(shared, path),
        ("GET", path) if path.starts_with("/v1/reviews/") => review_json_response(shared, path),
        ("GET", "/v1/queues/plan-review") => queue_json_response(shared, QueueKind::Plan),
        ("GET", "/v1/queues/feedback") => queue_json_response(shared, QueueKind::Feedback),
        ("GET", "/v1/doctor") => doctor_response(shared),
        ("GET", "/v1/resolve") => resolve_response(shared, http::query(&req.query, "id")),
        ("GET", "/v1/ask-target") => ask_target_response(shared, http::query(&req.query, "id")),
        ("GET", "/v1/worker") => worker_response(
            shared,
            http::query(&req.query, "id"),
            http::query(&req.query, "role"),
        ),
        ("GET", "/v1/calendar") => calendar_list_response(shared, &req.query),
        ("POST", "/v1/calendar") => calendar_add_response(shared, &req.body),
        ("GET", path) if path.starts_with("/v1/calendar/") => {
            calendar_get_response(shared, path)
        }
        ("POST", path) if path.starts_with("/v1/calendar/") => {
            calendar_action_response(shared, path, &req.body)
        }
        ("DELETE", path) if path.starts_with("/v1/calendar/") => {
            calendar_delete_response(shared, path)
        }
        ("POST", path) => {
            if let Some((id, action)) = v1_message_route(path) {
                return message_action(shared, id, action, req);
            }
            match action_route(path) {
                Some((target, id, action)) => mutate_response(shared, req, target, id, action),
                None => missing(path),
            }
        }
        ("GET", path) if path.starts_with("/v1/lease/") => {
            let id = &path["/v1/lease/".len()..];
            if id.is_empty() || id.contains('/') || !render::safe_id(id) {
                return missing(id);
            }
            lease_response(shared, id)
        }
        ("GET", path) if path.starts_with("/v1/items/") => {
            let id = &path["/v1/items/".len()..];
            if id.contains('/') || !render::safe_id(id) {
                return missing(id);
            }
            item_response(shared, id)
        }
        ("GET", _) => missing(&req.path),
        _ => method_not_allowed("GET, POST"),
    }
}

fn action_route(path: &str) -> Option<(Target, &str, &str)> {
    let mut parts = path.split('/');
    if parts.next() != Some("") || parts.next() != Some("v1") {
        return None;
    }
    let target = match parts.next() {
        Some("items") => Target::Item,
        Some("jobs") => Target::Job,
        _ => return None,
    };
    let id = parts.next()?;
    let action = parts.next()?;
    if parts.next().is_some() || !render::safe_id(id) {
        return None;
    }
    if !matches!(
        action,
        "claim"
            | "heartbeat"
            | "release"
            | "note"
            | "waive"
            | "approve"
            | "drop"
            | "submit"
            | "permit"
            | "accept"
            | "reject"
            | "retry"
            | "merge"
            | "reopen"
            | "answer"
            | "ask"
            | "message"
            | "retry-needs"
    ) {
        return None;
    }
    Some((target, id, action))
}

fn mutate_response(
    shared: &Arc<Shared>,
    req: &Request,
    target: Target,
    id: &str,
    action: &str,
) -> Response {
    let surface_cli = http::header(&req.headers, "x-keel-surface") == Some("cli");
    match action {
        "claim" => {
            let input = match claim::parse_claim(&req.body) {
                Ok(input) => input,
                Err(err) => return fail(err),
            };
            let spawn = match claim::requests_spawn(&req.body) {
                Ok(spawn) => spawn,
                Err(err) => return fail(err),
            };
            if spawn && input.pid.is_some() {
                return fail(Error::Invalid("external claim is not spawned".into()));
            }
            let grok_job = input.adapter.as_deref() == Some("grok");
            let claude_job = input.adapter.as_deref() == Some("claude");
            if grok_job {
                if let Err(err) = grok::ensure_grok_on_path() {
                    return fail(err);
                }
                let busy = {
                    let conn = match lock_db(&shared.db) {
                        Ok(conn) => conn,
                        Err(err) => return fail(err),
                    };
                    match ticket_session_busy(&conn, target, id) {
                        Ok(busy) => busy,
                        Err(err) => return fail(err),
                    }
                };
                if busy {
                    return fail(Error::Conflict {
                        state: "session".into(),
                        message: "ticket session is in use".into(),
                    });
                }
            }
            if claude_job {
                if let Err(err) = claude::ensure_claude_on_path() {
                    return fail(err);
                }
                if let Err(err) = crate::herdr::ensure_herdr_on_path() {
                    return fail(err);
                }
            }
            match claim::claim_and_prepare_at(
                &shared.db,
                target,
                id,
                &input,
                &shared.config.data_dir,
                &shared.config.work_root,
            ) {
                Ok(prepared) => {
                    if grok_job {
                        let cohort = grok_cohort(shared, &prepared);
                        launch_grok(Arc::clone(shared), &prepared, cohort);
                    } else if claude_job {
                        launch_claude(Arc::clone(shared), &prepared);
                    } else if spawn {
                        if let Err(failure) = spawn_and_attach(
                            shared,
                            &prepared.id,
                            &prepared.claim.token,
                            prepared.worktree.as_deref(),
                        ) {
                            return fail(abandon_failed_spawn(
                                &shared.db,
                                target,
                                id,
                                &shared.config.data_dir,
                                &shared.config.work_root,
                                failure,
                            ));
                        }
                    }
                    Response::json(
                        200,
                        json!({
                            "id": prepared.id,
                            "kind": prepared.target.as_str(),
                            "role": prepared.claim.role.as_str(),
                            "claim_token": prepared.claim.token,
                            "worker_id": prepared.claim.worker_id,
                            "lease_until": prepared.claim.lease_until,
                            "worktree": prepared.worktree.as_ref().map(|path| path.display().to_string()),
                            "prompt_path": prepared.prompt_path.display().to_string(),
                            "diff_path": prepared.diff_path.as_ref().map(|path| path.display().to_string()),
                            "snapshot": snapshot_json(prepared.snapshot.as_ref()),
                        }),
                    )
                }
                Err(err) => fail(err),
            }
        }
        "heartbeat" => {
            let token = match claim::parse_heartbeat(&req.body) {
                Ok(token) => token,
                Err(err) => return fail(err),
            };
            match claim::heartbeat(&shared.db, target, id, &token) {
                Ok(lease_until) => Response::json(
                    200,
                    json!({
                        "id": id,
                        "kind": target.as_str(),
                        "lease_until": lease_until,
                    }),
                ),
                Err(err) => fail(err),
            }
        }
        "release" => {
            let release = match claim::parse_release(&req.body, surface_cli) {
                Ok(release) => release,
                Err(err) => return fail(err),
            };
            match claim::release_at(
                &shared.db,
                target,
                id,
                release,
                &shared.config.data_dir,
                &shared.config.work_root,
            ) {
                Ok(state) => Response::json(
                    200,
                    json!({
                        "id": id,
                        "kind": target.as_str(),
                        "state": state,
                    }),
                ),
                Err(err) => fail(err),
            }
        }
        "note" => item_action(target, action, || note_response(shared, id, req)),
        "waive" => item_action(target, action, || {
            waive_response(shared, id, req, surface_cli)
        }),
        "approve" => item_action(target, action, || {
            approve_response(shared, id, req, surface_cli)
        }),
        "drop" => item_action(target, action, || {
            drop_response(shared, id, req, surface_cli)
        }),
        "submit" => match target {
            Target::Item => submit_response(shared, id, req),
            Target::Job => job_submit_response(shared, id, req),
        },
        "permit" => permit_response(shared, target, id, req, surface_cli),
        "ask" => ask_response(shared, target, id, req),
        "answer" => answer_response(shared, target, id, req),
        "accept" => job_action(target, action, || accept_response(shared, id, surface_cli)),
        "reject" => job_action(target, action, || {
            reject_response(shared, id, req, surface_cli)
        }),
        "retry" => job_action(target, action, || retry_response(shared, id, surface_cli)),
        "merge" => item_action(target, action, || {
            merge_response(shared, id, req, surface_cli)
        }),
        "reopen" => item_action(target, action, || reopen_response(shared, id, surface_cli)),
        "message" => item_action(target, action, || message_create_response(shared, id, req)),
        "retry-needs" => item_action(target, action, || retry_needs_response(shared, id, surface_cli)),
        _ => missing(action),
    }
}

fn job_action(target: Target, action: &str, call: impl FnOnce() -> Response) -> Response {
    if target != Target::Job {
        return fail(Error::Invalid(format!("{action} is a job route")));
    }
    call()
}

fn item_action(target: Target, action: &str, call: impl FnOnce() -> Response) -> Response {
    if target != Target::Item {
        return fail(Error::Invalid(format!("{action} is an item route")));
    }
    call()
}

/// Where a hook should file a question. The named row wins when it is claimed.
/// Otherwise the card's only live claim. Not a general ask route.
fn ask_target_response(shared: &Shared, id: Option<&str>) -> Response {
    let Some(id) = id.filter(|id| !id.is_empty()) else {
        return fail(Error::Invalid("id is required".into()));
    };
    let conn = match lock_db(&shared.db) {
        Ok(conn) => conn,
        Err(err) => return fail(err),
    };
    let resolved = match claim::resolve_id(&conn, id) {
        Ok(resolved) => resolved,
        Err(err) => return fail(err),
    };
    match state::hook_ask_target(&conn, &resolved.id) {
        Ok(target) => Response::json(
            200,
            json!({
                "id": target.id,
                "kind": if target.on_job { "job" } else { "item" },
            }),
        ),
        Err(err) => fail(err),
    }
}

/// The adapter `keel run` uses when `--adapter` is omitted. The card's worker,
/// then `[adapters]` for this role. Not the test child.
fn worker_response(shared: &Shared, id: Option<&str>, role: Option<&str>) -> Response {
    let Some(id) = id.filter(|id| !id.is_empty()) else {
        return fail(Error::Invalid("id is required".into()));
    };
    let Some(role) = role.filter(|role| !role.is_empty()) else {
        return fail(Error::Invalid("role is required".into()));
    };
    let role = match state::Role::parse(role) {
        Ok(role) => role,
        Err(err) => return fail(err),
    };
    let conn = match lock_db(&shared.db) {
        Ok(conn) => conn,
        Err(err) => return fail(err),
    };
    let resolved = match claim::resolve_id(&conn, id) {
        Ok(resolved) => resolved,
        Err(err) => return fail(err),
    };
    let card = match state::worker_adapter(&conn, resolved.target == Target::Job, &resolved.id) {
        Ok(card) => card,
        Err(err) => return fail(err),
    };
    Response::json(
        200,
        json!({
            "id": resolved.id,
            "kind": resolved.target.as_str(),
            "adapter": shared.config.action_adapter(&card, role.as_str()),
        }),
    )
}

fn resolve_response(shared: &Shared, id: Option<&str>) -> Response {
    let Some(id) = id.filter(|id| !id.is_empty()) else {
        return fail(Error::Invalid("id is required".into()));
    };
    let conn = match lock_db(&shared.db) {
        Ok(conn) => conn,
        Err(err) => return fail(err),
    };
    match claim::resolve_id(&conn, id) {
        Ok(resolved) => Response::json(
            200,
            json!({
                "id": resolved.id,
                "kind": resolved.target.as_str(),
            }),
        ),
        Err(err) => fail(err),
    }
}

/// The document port serves pages. The only writes are the board's comment,
/// repo, approve, apply, reject, resolve-pr, inbox, and reply forms. Tailscale
/// Serve forwards the whole port, so nothing else on it accepts a POST.
fn route_tcp(req: &Request, shared: &Arc<Shared>) -> Response {
    if req.method == "POST" {
        return route_board_post(req, shared);
    }
    if req.method != "GET" {
        return method_not_allowed("GET, POST");
    }
    match req.path.as_str() {
        "/health" => Response::json(200, json!({ "ok": true })),
        "/manifest.webmanifest" => Response::text(
            200,
            "application/manifest+json",
            include_str!("../design/manifest.webmanifest"),
        ),
        "/icon-192.png" => Response::bytes(
            200,
            "image/png",
            include_bytes!("../design/icon-192.png").to_vec(),
        ),
        "/icon-512.png" => Response::bytes(
            200,
            "image/png",
            include_bytes!("../design/icon-512.png").to_vec(),
        ),
        "/board" => board_response(shared),
        "/queue/plan-review" => queue_response(shared, QueueKind::Plan),
        "/queue/feedback" => queue_response(shared, QueueKind::Feedback),
        other => match doc_route(other) {
            Some(Doc::Card(id)) => card_response(shared, id),
            Some(Doc::Plan { id, rev }) => plan_response(shared, id, rev),
            Some(Doc::Review { item, job }) => review_response(shared, item, job),
            None => missing(other),
        },
    }
}

/// `/i/<id>/note`, `/i/<id>/approve`, and `/i/<id>/resolve-pr` from the board page.
fn board_post_route(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix("/i/")?;
    let mut parts = rest.split('/');
    let id = parts.next()?;
    let action = parts.next()?;
    if parts.next().is_some() || !render::safe_id(id) {
        return None;
    }
    if !matches!(
        action,
        "note"
            | "approve"
            | "apply"
            | "reject"
            | "message"
            | "resolve-pr"
            | "repo"
            | "answer"
            | "drop"
            | "retry-needs"
    ) {
        return None;
    }
    Some((id, action))
}

/// `/i/<item>/jobs/<job>/accept` or `/fix` from the board.
fn board_job_route(path: &str) -> Option<(&str, &str, &str)> {
    let rest = path.strip_prefix("/i/")?;
    let mut parts = rest.split('/');
    let item_id = parts.next()?;
    if parts.next() != Some("jobs") {
        return None;
    }
    let job_id = parts.next()?;
    let action = parts.next()?;
    if parts.next().is_some() || !matches!(action, "accept" | "fix" | "return") {
        return None;
    }
    if !render::safe_id(item_id) || !render::safe_id(job_id) {
        return None;
    }
    Some((item_id, job_id, action))
}

/// A page on another site cannot submit the form. A browser sets
/// `Sec-Fetch-Site` and cannot change it. A client on the tailnet that sends
/// neither that header nor `Origin` is allowed, which is the same reach as
/// opening the board.
fn same_origin_form(req: &Request) -> bool {
    match http::header(&req.headers, "sec-fetch-site").map(str::trim) {
        Some("same-origin") => true,
        Some(_) => false,
        None => match http::header(&req.headers, "origin").map(str::trim) {
            None => true,
            Some(origin) => origin_matches_request_host(origin, req),
        },
    }
}

fn origin_matches_request_host(origin: &str, req: &Request) -> bool {
    let Some(origin_host) = origin
        .split_once("://")
        .map(|(_, rest)| rest.split(['/', '?', '#']).next().unwrap_or(rest))
        .filter(|host| !host.is_empty())
    else {
        return false;
    };
    http::header(&req.headers, "host")
        .map(str::trim)
        .is_some_and(|host| host.eq_ignore_ascii_case(origin_host))
}

fn route_board_post(req: &Request, shared: &Arc<Shared>) -> Response {
    if req.path == "/board/inbox" {
        if !same_origin_form(req) {
            return board_message(403, "This form only submits from the board page.");
        }
        return board_inbox(shared, req);
    }
    if let Some((item_id, job_id, action)) = board_job_route(&req.path) {
        if !same_origin_form(req) {
            return board_message(403, "This form only submits from the board page.");
        }
        return match action {
            "accept" => board_accept(shared, item_id, job_id),
            "fix" => board_fix(shared, item_id, job_id),
            "return" => board_return(shared, item_id, job_id, req),
            _ => method_not_allowed("GET"),
        };
    }
    if let Some((item_id, message_id, action)) = board_message_route(&req.path) {
        if !same_origin_form(req) {
            return board_message(403, "This form only submits from the board page.");
        }
        return match action {
            "send" => board_send_message(shared, item_id, message_id, req),
            "discard" => board_discard_message(shared, item_id, message_id),
            _ => method_not_allowed("GET"),
        };
    }
    let Some((id, action)) = board_post_route(&req.path) else {
        return method_not_allowed("GET");
    };
    if !same_origin_form(req) {
        return board_message(403, "This form only submits from the board page.");
    }
    match action {
        "note" => board_note(shared, id, req),
        "repo" => board_repo(shared, id, req),
        "approve" => board_approve(shared, id),
        "apply" => board_apply(shared, id),
        "reject" => board_reject(shared, id, req),
        "retry-needs" => match act_retry_needs(shared, id) {
            Ok(_) => see_other("/board"),
            Err(err) => board_fail(err),
        },
        "message" => board_compose(shared, id, req),
        "answer" => board_answer(shared, id, req),
        "drop" => board_drop(shared, id, req),
        "resolve-pr" => board_resolve_pr(shared, id),
        _ => method_not_allowed("GET"),
    }
}

/// File one inbox card from a description. The row stays in inbox until a filing run sets the repo.
struct ActDone {
    id: String,
    state: String,
    detail: String,
}

fn act_wire(done: ActDone) -> keel_wire::Response {
    keel_wire::Response::Done {
        id: done.id,
        state: done.state,
        detail: done.detail,
    }
}

fn card_frame(
    shared: &Shared,
    id: &str,
) -> std::result::Result<keel_wire::Response, keel_wire::ProtoError> {
    let conn = lock_db(&shared.db).map_err(proto_fail)?;
    let card = load_card(&conn, id, &shared.config).map_err(proto_fail)?;
    let jobs = load_board_jobs(&conn, &shared.config, id).map_err(proto_fail)?;
    let integrate = integrate_path(&conn, &shared.config, id, &card.state).map_err(proto_fail)?;
    Ok(keel_wire::Response::Card(card_snap(&card, &jobs, integrate)))
}

fn calendar_frame(
    shared: &Shared,
    from: &str,
    to: &str,
) -> std::result::Result<keel_wire::Response, keel_wire::ProtoError> {
    let conn = lock_db(&shared.db).map_err(proto_fail)?;
    let entries = calendar::month(&conn, from, to).map_err(proto_fail)?;
    Ok(keel_wire::Response::Calendar(
        entries.into_iter().map(calendar_snap).collect(),
    ))
}

fn calendar_snap(entry: calendar::CalendarEntry) -> keel_wire::CalendarEntry {
    keel_wire::CalendarEntry {
        id: entry.id,
        kind: entry.kind,
        title: entry.title,
        body: entry.body,
        date: entry.date,
        start_min: entry.start_min,
        end_min: entry.end_min,
        done: entry.done,
        meta: entry.meta,
        links: entry
            .links
            .into_iter()
            .map(|link| keel_wire::CalendarLink {
                item_id: link.item_id,
                title: link.title,
                state: link.state,
                pr_url: link.pr_url,
            })
            .collect(),
    }
}

fn calendar_draft(draft: &keel_wire::CalendarDraft) -> calendar::CalendarDraft {
    calendar::CalendarDraft {
        id: draft.id.clone(),
        kind: draft.kind.clone(),
        title: draft.title.clone(),
        body: draft.body.clone(),
        date: draft.date.clone(),
        start_min: draft.start_min,
        end_min: draft.end_min,
        done: draft.done,
        meta: if draft.meta.is_empty() {
            "{}".into()
        } else {
            draft.meta.clone()
        },
    }
}

fn act_calendar_add(shared: &Arc<Shared>, draft: &keel_wire::CalendarDraft) -> Result<ActDone> {
    let mut conn = lock_db(&shared.db)?;
    let id = calendar::add(&mut conn, &calendar_draft(draft))?;
    Ok(ActDone {
        id,
        state: "calendar".into(),
        detail: "added".into(),
    })
}

fn act_calendar_update(
    shared: &Arc<Shared>,
    id: &str,
    draft: &keel_wire::CalendarDraft,
) -> Result<ActDone> {
    let mut conn = lock_db(&shared.db)?;
    calendar::update(&mut conn, id, &calendar_draft(draft))?;
    Ok(ActDone {
        id: id.to_string(),
        state: "calendar".into(),
        detail: "updated".into(),
    })
}

fn act_calendar_delete(shared: &Arc<Shared>, id: &str) -> Result<ActDone> {
    let mut conn = lock_db(&shared.db)?;
    calendar::delete(&mut conn, id)?;
    Ok(ActDone {
        id: id.to_string(),
        state: "calendar".into(),
        detail: "deleted".into(),
    })
}

fn act_calendar_done(shared: &Arc<Shared>, id: &str, done: bool) -> Result<ActDone> {
    let mut conn = lock_db(&shared.db)?;
    calendar::set_done(&mut conn, id, done)?;
    Ok(ActDone {
        id: id.to_string(),
        state: "calendar".into(),
        detail: if done { "done".into() } else { "open".into() },
    })
}

fn act_calendar_link(shared: &Arc<Shared>, entry_id: &str, item_id: &str) -> Result<ActDone> {
    let mut conn = lock_db(&shared.db)?;
    calendar::link(&mut conn, entry_id, item_id)?;
    Ok(ActDone {
        id: entry_id.to_string(),
        state: "calendar".into(),
        detail: "linked".into(),
    })
}

fn act_retry_needs(shared: &Arc<Shared>, id: &str) -> Result<ActDone> {
    {
        let mut conn = lock_db(&shared.db)?;
        state::retry_needs(&mut conn, id)?;
    }
    let state_name = {
        let conn = lock_db(&shared.db)?;
        read_item_state(&conn, id)?
    };
    if state_name == "applying" {
        maybe_auto_apply(shared, id);
    } else {
        maybe_auto_prepare(shared, id);
    }
    Ok(ActDone {
        id: id.to_string(),
        state: state_name.clone(),
        detail: format!("retry needs {state_name}"),
    })
}

fn act_calendar_unlink(shared: &Arc<Shared>, entry_id: &str, item_id: &str) -> Result<ActDone> {
    let mut conn = lock_db(&shared.db)?;
    calendar::unlink(&mut conn, entry_id, item_id)?;
    Ok(ActDone {
        id: entry_id.to_string(),
        state: "calendar".into(),
        detail: "unlinked".into(),
    })
}

fn calendar_path(path: &str) -> Option<(&str, Option<&str>)> {
    let rest = path.strip_prefix("/v1/calendar/")?;
    let mut parts = rest.split('/');
    let id = parts.next().filter(|id| !id.is_empty())?;
    let action = parts.next();
    if parts.next().is_some() {
        return None;
    }
    Some((id, action))
}

fn json_body<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T> {
    serde_json::from_slice(body).map_err(|err| Error::Invalid(format!("json: {err}")))
}

fn calendar_list_response(shared: &Shared, query: &[(String, String)]) -> Response {
    let today = calendar::today();
    let from = match http::query(query, "from") {
        Some(value) => value.to_string(),
        None => format!("{:04}-{:02}-01", today.year, today.month),
    };
    let to = match http::query(query, "to") {
        Some(value) => value.to_string(),
        None => format!(
            "{:04}-{:02}-{:02}",
            today.year,
            today.month,
            calendar::days_in_month(today.year, today.month)
        ),
    };
    let conn = match lock_db(&shared.db) {
        Ok(conn) => conn,
        Err(err) => return fail(err),
    };
    match calendar::month(&conn, &from, &to).and_then(|entries| {
        serde_json::to_value(entries).map_err(|err| Error::Invalid(format!("json: {err}")))
    }) {
        Ok(value) => Response::json(200, value),
        Err(err) => fail(err),
    }
}

fn calendar_get_response(shared: &Shared, path: &str) -> Response {
    let Some((id, action)) = calendar_path(path) else {
        return missing(path);
    };
    if action.is_some() || !render::safe_id(id) {
        return missing(path);
    }
    let conn = match lock_db(&shared.db) {
        Ok(conn) => conn,
        Err(err) => return fail(err),
    };
    match calendar::get(&conn, id).and_then(|entry| {
        serde_json::to_value(entry).map_err(|err| Error::Invalid(format!("json: {err}")))
    }) {
        Ok(value) => Response::json(200, value),
        Err(err) => fail(err),
    }
}

fn calendar_add_response(shared: &Shared, body: &[u8]) -> Response {
    let draft: calendar::CalendarDraft = match json_body(body) {
        Ok(draft) => draft,
        Err(err) => return fail(err),
    };
    let mut conn = match lock_db(&shared.db) {
        Ok(conn) => conn,
        Err(err) => return fail(err),
    };
    match calendar::add(&mut conn, &draft) {
        Ok(id) => Response::json(201, json!({ "id": id })),
        Err(err) => fail(err),
    }
}

fn calendar_delete_response(shared: &Shared, path: &str) -> Response {
    let Some((id, action)) = calendar_path(path) else {
        return missing(path);
    };
    if action.is_some() || !render::safe_id(id) {
        return missing(path);
    }
    let mut conn = match lock_db(&shared.db) {
        Ok(conn) => conn,
        Err(err) => return fail(err),
    };
    match calendar::delete(&mut conn, id) {
        Ok(()) => Response::json(200, json!({ "id": id })),
        Err(err) => fail(err),
    }
}

fn calendar_action_response(shared: &Shared, path: &str, body: &[u8]) -> Response {
    let Some((id, action)) = calendar_path(path) else {
        return missing(path);
    };
    if !render::safe_id(id) {
        return missing(path);
    }
    let mut conn = match lock_db(&shared.db) {
        Ok(conn) => conn,
        Err(err) => return fail(err),
    };
    match action {
        None => {
            let draft: calendar::CalendarDraft = match json_body(body) {
                Ok(draft) => draft,
                Err(err) => return fail(err),
            };
            match calendar::update(&mut conn, id, &draft) {
                Ok(()) => Response::json(200, json!({ "id": id })),
                Err(err) => fail(err),
            }
        }
        Some("done") => {
            let value: Value = match json_body(body) {
                Ok(value) => value,
                Err(err) => return fail(err),
            };
            let Some(done) = value.get("done").and_then(Value::as_bool) else {
                return fail(Error::Invalid("done must be a boolean".into()));
            };
            match calendar::set_done(&mut conn, id, done) {
                Ok(()) => Response::json(200, json!({ "id": id, "done": done })),
                Err(err) => fail(err),
            }
        }
        Some(action @ ("link" | "unlink")) => {
            let value: Value = match json_body(body) {
                Ok(value) => value,
                Err(err) => return fail(err),
            };
            let Some(item_id) = value.get("item_id").and_then(Value::as_str) else {
                return fail(Error::Invalid("item_id is required".into()));
            };
            if !render::safe_id(item_id) {
                return fail(Error::Invalid("item_id is not usable".into()));
            }
            let result = if action == "link" {
                calendar::link(&mut conn, id, item_id)
            } else {
                calendar::unlink(&mut conn, id, item_id)
            };
            match result {
                Ok(()) => Response::json(200, json!({ "id": id, "item_id": item_id })),
                Err(err) => fail(err),
            }
        }
        Some(_) => missing(path),
    }
}

fn integrate_path(
    conn: &Connection,
    config: &Config,
    id: &str,
    state_name: &str,
) -> Result<Option<String>> {
    if state_name != "merge_conflict" {
        return Ok(None);
    }
    let kind: Option<String> = conn
        .query_row(
            "SELECT conflict_kind FROM items WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .optional()?;
    let slot = if kind.as_deref() == Some("pr") {
        "pr"
    } else {
        "integrate"
    };
    Ok(Some(
        crate::config::worktree_slot(&config.data_dir, &config.work_root, id, slot)
            .display()
            .to_string(),
    ))
}

fn card_snap(
    card: &render::CardView,
    jobs: &[render::BoardJobView],
    integrate: Option<String>,
) -> keel_wire::CardSnap {
    let has_plan = card.plan_summary.is_some();
    keel_wire::CardSnap {
        id: card.id.clone(),
        title: card.title.clone(),
        state: card.state.clone(),
        project: card.project.clone().filter(|text| !text.is_empty()),
        source: card.source.clone(),
        created_at: card.created_at.clone(),
        updated_at: card.updated_at.clone(),
        repo: card.repo.clone().filter(|text| !text.is_empty()),
        target_branch: card.target_branch.clone().filter(|text| !text.is_empty()),
        kind: card.kind.clone(),
        link: card.link.clone(),
        drop_reason: card.drop_reason.clone(),
        drop_word: card.drop_word.clone(),
        fixer: card
            .fixer
            .as_ref()
            .map(|fixer| render::fixer_label(fixer.passes, fixer.cap)),
        pr_url: card.pr_url.clone(),
        failures: card
            .failures
            .iter()
            .map(|(title, text)| keel_wire::Labeled {
                title: title.clone(),
                text: text.clone(),
            })
            .collect(),
        results: card
            .results
            .iter()
            .map(|(title, text)| keel_wire::Labeled {
                title: title.clone(),
                text: text.clone(),
            })
            .collect(),
        file_note: (card.state == "inbox" && !card.summary.is_empty()).then(|| card.summary.clone()),
        integrate_worktree: integrate,
        body: card.body.clone(),
        has_plan,
        summary: card.plan_summary.clone().unwrap_or_default(),
        sections: card
            .sections
            .iter()
            .map(|section| keel_wire::Section {
                heading: section.heading.clone(),
                body: section.body.clone(),
            })
            .collect(),
        open_points: card
            .open_points
            .iter()
            .map(|point| keel_wire::Point {
                id: point.id.clone(),
                text: point.text.clone(),
                status: point.status.clone(),
            })
            .collect(),
        plan_rev: card.plan_rev,
        plan_jobs: card.plan_jobs.iter().map(plan_job_wire).collect(),
        jobs: jobs.iter().map(job_row_wire).collect(),
        ask: card.question.as_ref().map(ask_snap),
        pane_wait: card.pane_wait.clone(),
        turns: card
            .turns
            .iter()
            .map(|turn| keel_wire::Turn {
                who: turn.who.clone(),
                text: turn.text.clone(),
                dim: turn.dim,
            })
            .collect(),
        messages: card
            .messages
            .iter()
            .map(|message| keel_wire::Message {
                id: message.id.clone(),
                recipient: message.recipient.clone(),
                text: message.text.clone(),
                state: message.state.clone(),
                note: message.note.clone(),
            })
            .collect(),
        teams_on: card.teams_on,
        can_compose: card.can_compose,
        diff: card.diff.clone(),
        ops_ready: card.ops_ready,
        ops_note: card.ops_note.clone(),
        needs: needs_wire(&card.needs),
        repo_open: repo_form_open(card),
        comment_open: !matches!(card.state.as_str(), "merged" | "dropped" | "done"),
    }
}

fn plan_job_wire(job: &render::PlanJobView) -> keel_wire::PlanJob {
    keel_wire::PlanJob {
        id: job.id.clone(),
        parent_id: job.parent_id.clone(),
        title: job.title.clone(),
        acceptance: job.acceptance.clone(),
        kind: job.kind.clone(),
        container: job.container,
    }
}

fn ask_snap(question: &Value) -> keel_wire::Ask {
    let parts = question
        .get("questions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten();
    keel_wire::Ask {
        parts: parts
            .map(|part| {
                let options = part
                    .get("options")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .map(|opt| keel_wire::AskOption {
                        label: opt.get("label").and_then(Value::as_str).unwrap_or("").into(),
                        description: opt
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .into(),
                        preview: opt.get("preview").and_then(Value::as_str).unwrap_or("").into(),
                    })
                    .collect();
                keel_wire::AskPart {
                    header: part
                        .get("header")
                        .and_then(Value::as_str)
                        .filter(|text| !text.is_empty())
                        .unwrap_or("Question")
                        .into(),
                    body: part.get("question").and_then(Value::as_str).unwrap_or("").into(),
                    multi: part.get("multi").and_then(Value::as_bool).unwrap_or(false),
                    options,
                }
            })
            .collect(),
    }
}

fn repo_form_open(card: &render::CardView) -> bool {
    card.kind != "ops"
        && !card.repo.as_deref().is_some_and(|path| !path.is_empty())
        && !matches!(card.state.as_str(), "merged" | "dropped" | "done")
}

fn plan_frame(
    shared: &Shared,
    id: &str,
    rev: Option<u32>,
) -> std::result::Result<keel_wire::Response, keel_wire::ProtoError> {
    let conn = lock_db(&shared.db).map_err(proto_fail)?;
    let current = load_plan(&conn, id, &shared.config).map_err(proto_fail)?;
    let Some(current) = current else {
        return Err(proto_fail(Error::NotFound(id.to_string())));
    };
    let wanted = rev.map(|value| value as i64).unwrap_or(current.plan_rev);
    if wanted == current.plan_rev {
        return Ok(keel_wire::Response::Plan(plan_snap_from_view(&current)));
    }
    if wanted < 1 || wanted > current.plan_rev {
        return Err(proto_fail(Error::Invalid(
            "plan revision is not on this card".into(),
        )));
    }
    drop(conn);
    let html = fs::read_to_string(plan_file(shared, id, wanted)).map_err(|err| proto_fail(Error::Io(err)))?;
    let snap = plan_snap_from_html(id, &html).ok_or_else(|| {
        proto_fail(Error::Invalid("plan file has no document".into()))
    })?;
    Ok(keel_wire::Response::Plan(snap))
}

fn plan_snap_from_view(plan: &render::PlanView) -> keel_wire::PlanSnap {
    keel_wire::PlanSnap {
        id: plan.id.clone(),
        title: plan.title.clone(),
        state: plan.state.clone(),
        summary: plan.summary.clone(),
        rev: plan.plan_rev,
        updated_at: plan.updated_at.clone(),
        sections: plan
            .sections
            .iter()
            .map(|section| keel_wire::Section {
                heading: section.heading.clone(),
                body: section.body.clone(),
            })
            .collect(),
        jobs: plan.jobs.iter().map(plan_job_wire).collect(),
        open_points: plan
            .open_points
            .iter()
            .map(|point| keel_wire::Point {
                id: point.id.clone(),
                text: point.text.clone(),
                status: point.status.clone(),
            })
            .collect(),
    }
}

fn plan_snap_from_html(id: &str, html: &str) -> Option<keel_wire::PlanSnap> {
    const START: &str = "<script type=\"application/json\" id=\"keel-doc\">";
    let rest = html.split_once(START)?.1;
    let json = rest.split_once("</script>")?.0;
    let value: Value = serde_json::from_str(json).ok()?;
    let sections = html_sections(html);
    let jobs = value
        .get("jobs")
        .and_then(Value::as_array)
        .map(|jobs| {
            jobs.iter()
                .map(|job| keel_wire::PlanJob {
                    id: job.get("id").and_then(Value::as_str).map(str::to_string),
                    parent_id: job
                        .get("parent_id")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    title: job.get("title").and_then(Value::as_str).unwrap_or("").into(),
                    acceptance: job
                        .get("acceptance")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .into(),
                    kind: job.get("kind").and_then(Value::as_str).unwrap_or("").into(),
                    container: false,
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let mut jobs = jobs;
    let parents: Vec<String> = jobs.iter().filter_map(|job| job.parent_id.clone()).collect();
    for job in &mut jobs {
        if job.id.as_ref().is_some_and(|id| parents.iter().any(|parent| parent == id)) {
            job.container = true;
        }
    }
    let open_points = value
        .get("open_points")
        .and_then(Value::as_array)
        .map(|points| {
            points
                .iter()
                .map(|point| keel_wire::Point {
                    id: point.get("id").and_then(Value::as_str).unwrap_or("").into(),
                    text: point.get("text").and_then(Value::as_str).unwrap_or("").into(),
                    status: point
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .into(),
                })
                .collect()
        })
        .unwrap_or_default();
    Some(keel_wire::PlanSnap {
        id: value
            .get("item_id")
            .and_then(Value::as_str)
            .unwrap_or(id)
            .into(),
        title: value.get("title").and_then(Value::as_str).unwrap_or("").into(),
        state: value.get("state").and_then(Value::as_str).unwrap_or("").into(),
        summary: value
            .get("summary")
            .and_then(Value::as_str)
            .unwrap_or("")
            .into(),
        rev: value.get("rev").and_then(Value::as_i64).unwrap_or(0),
        updated_at: value
            .get("updated_at")
            .and_then(Value::as_str)
            .unwrap_or("")
            .into(),
        sections,
        jobs,
        open_points,
    })
}

fn html_sections(html: &str) -> Vec<keel_wire::Section> {
    let mut rest = html;
    let mut sections = Vec::new();
    while let Some(start) = rest.find("<section><h2>") {
        rest = &rest[start + "<section><h2>".len()..];
        let Some(end_heading) = rest.find("</h2>") else {
            break;
        };
        let heading = unescape_html(&rest[..end_heading]);
        rest = &rest[end_heading + "</h2>".len()..];
        let Some(pre) = rest.find("<pre class=\"body\">") else {
            break;
        };
        rest = &rest[pre + "<pre class=\"body\">".len()..];
        let Some(end_body) = rest.find("</pre>") else {
            break;
        };
        let body = unescape_html(&rest[..end_body]);
        rest = &rest[end_body + "</pre>".len()..];
        if heading.is_empty() && body.is_empty() {
            continue;
        }
        sections.push(keel_wire::Section { heading, body });
    }
    sections
}

fn unescape_html(text: &str) -> String {
    text.replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn review_frame(
    shared: &Shared,
    item_id: &str,
    job_id: &str,
) -> std::result::Result<keel_wire::Response, keel_wire::ProtoError> {
    let conn = lock_db(&shared.db).map_err(proto_fail)?;
    let review = load_review(&conn, item_id, job_id).map_err(proto_fail)?;
    let Some(review) = review else {
        return Err(proto_fail(Error::NotFound(job_id.to_string())));
    };
    Ok(keel_wire::Response::Review(keel_wire::ReviewSnap {
        item_id: review.item_id,
        job_id: review.job_id,
        verdict: review.verdict,
        summary: review.summary,
        findings: render::finding_lines(&review.stored).join("\n"),
        residual: render::residual_text(&review.stored),
        base: review.base,
        head: review.head,
        stat: review.stat,
    }))
}

fn act_inbox(shared: &Arc<Shared>, text: &str) -> Result<ActDone> {
    if text.trim().is_empty() {
        return Err(Error::Invalid("text is empty".into()));
    }
    let resolved = shared.config.item_adapter("board", None)?;
    let raw = state::RawIntake {
        source: "board".into(),
        external_id: None,
        title: board_placeholder_title(text),
        body: text.to_string(),
        repo: None,
        target_branch: None,
        kind: "code".into(),
        drop_reason: None,
        link: None,
        adapter: resolved,
        reply_target: None,
        project: shared.config.project.clone(),
    };
    let id = {
        let mut conn = lock_db(&shared.db)?;
        state::create_item(&mut conn, raw)?
    };
    let _ = publish_card(shared, &id);
    spawn_board_file(shared);
    Ok(ActDone {
        id: id.clone(),
        state: "inbox".into(),
        detail: format!("filed {id}"),
    })
}

fn act_note(shared: &Arc<Shared>, id: &str, text: &str) -> Result<ActDone> {
    if text.trim().chars().count() > 4000 {
        return Err(Error::Invalid("note text is too long".into()));
    }
    let state_name = {
        let mut conn = lock_db(&shared.db)?;
        state::note(&mut conn, id, text)?;
        read_item_state(&conn, id)?
    };
    publish_plan(shared, id)?;
    let _ = publish_card(shared, id);
    maybe_auto_revise(shared, id);
    Ok(ActDone {
        id: id.to_string(),
        state: state_name.clone(),
        detail: format!("noted {state_name}"),
    })
}

fn act_approve(shared: &Arc<Shared>, id: &str) -> Result<ActDone> {
    let (state_name, kind, repo, branch) = {
        let conn = lock_db(&shared.db)?;
        conn.query_row(
            "SELECT state, kind, repo, target_branch FROM items WHERE id = ?1",
            params![id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                ))
            },
        )
        .optional()?
        .ok_or_else(|| Error::NotFound(id.to_string()))?
    };
    if state_name != "awaiting_plan_review" {
        return Err(Error::Conflict {
            state: state_name,
            message: "approve requires awaiting_plan_review".into(),
        });
    }
    let sha = if kind == "ops" {
        "-".to_string()
    } else {
        if repo.is_empty() || branch.is_empty() {
            return Err(Error::Conflict {
                state: state_name,
                message: "repo and target_branch must be set".into(),
            });
        }
        let repo = std::path::Path::new(&repo);
        crate::git::ensure_local_branch(repo, &branch)?;
        crate::git::rev_parse(repo, &branch)?
    };
    {
        let mut conn = lock_db(&shared.db)?;
        state::approve(&mut conn, id, &sha)?;
    }
    if kind == "ops" {
        maybe_auto_prepare(shared, id);
    } else {
        publish_plan(shared, id)?;
        maybe_auto_implement_item(shared, id);
    }
    let state_name = {
        let conn = lock_db(&shared.db)?;
        read_item_state(&conn, id)?
    };
    Ok(ActDone {
        id: id.to_string(),
        state: state_name.clone(),
        detail: format!("approved {state_name}"),
    })
}

fn act_apply(shared: &Arc<Shared>, id: &str) -> Result<ActDone> {
    {
        let mut conn = lock_db(&shared.db)?;
        state::approve_change(&mut conn, id)?;
    }
    maybe_auto_apply(shared, id);
    let state_name = {
        let conn = lock_db(&shared.db)?;
        read_item_state(&conn, id)?
    };
    Ok(ActDone {
        id: id.to_string(),
        state: state_name.clone(),
        detail: format!("applied {state_name}"),
    })
}

fn act_reject(shared: &Arc<Shared>, id: &str, text: &str) -> Result<ActDone> {
    if text.trim().chars().count() > 4000 {
        return Err(Error::Invalid("reject text is too long".into()));
    }
    {
        let mut conn = lock_db(&shared.db)?;
        state::reject_change(&mut conn, id, text)?;
    }
    maybe_auto_prepare(shared, id);
    let state_name = {
        let conn = lock_db(&shared.db)?;
        read_item_state(&conn, id)?
    };
    Ok(ActDone {
        id: id.to_string(),
        state: state_name.clone(),
        detail: format!("rejected {state_name}"),
    })
}

fn act_drop(shared: &Arc<Shared>, id: &str, word: &str) -> Result<ActDone> {
    let word = word.trim();
    let expected = {
        let conn = lock_db(&shared.db)?;
        state::drop_confirm_word(&conn, id)?.map(str::to_string)
    };
    if let Some(expected) = &expected {
        if word != expected {
            return Err(Error::Invalid(format!("type {expected}")));
        }
    }
    let force = expected.as_deref() == Some("drop force");
    if force {
        claim::empty_spawned_groups(&shared.db, id)?;
    }
    {
        let mut conn = lock_db(&shared.db)?;
        if let Err(err) = state::drop_item(&mut conn, id, force) {
            if let Error::Conflict { message, .. } = &err {
                if message == "drop requires --force" {
                    return Err(Error::Invalid("type drop force".into()));
                }
            }
            return Err(err);
        }
    }
    let _ = publish_card(shared, id);
    Ok(ActDone {
        id: id.to_string(),
        state: "dropped".into(),
        detail: "dropped".into(),
    })
}

fn act_repo(shared: &Arc<Shared>, id: &str, repo: &str, branch: &str) -> Result<ActDone> {
    {
        let conn = lock_db(&shared.db)?;
        let card = load_card(&conn, id, &shared.config)?;
        if !repo_form_open(&card) {
            return Err(Error::Conflict {
                state: card.state,
                message: "repo is already set".into(),
            });
        }
    }
    {
        let mut conn = lock_db(&shared.db)?;
        state::set_item_repo(&mut conn, id, repo, branch)?;
    }
    publish_card(shared, id)?;
    let state_name = {
        let conn = lock_db(&shared.db)?;
        read_item_state(&conn, id)?
    };
    Ok(ActDone {
        id: id.to_string(),
        state: state_name.clone(),
        detail: format!("repo {state_name}"),
    })
}

fn act_resolve_pr(shared: &Arc<Shared>, id: &str) -> Result<ActDone> {
    let (state_name, repo, branch, pr_url, claimed) = {
        let conn = lock_db(&shared.db)?;
        conn.query_row(
            "SELECT state, repo, target_branch, pr_url, claim_token IS NOT NULL
             FROM items WHERE id = ?1",
            params![id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                    row.get::<_, bool>(4)?,
                ))
            },
        )
        .optional()?
        .ok_or_else(|| Error::NotFound(id.to_string()))?
    };
    if state_name != "merged" {
        return Err(Error::Conflict {
            state: state_name,
            message: "pull request conflict requires merged".into(),
        });
    }
    if claimed {
        return Err(Error::Conflict {
            state: state_name,
            message: "item is claimed".into(),
        });
    }
    if repo.is_empty() || branch.is_empty() {
        return Err(Error::Conflict {
            state: state_name,
            message: "repo and target_branch must be set".into(),
        });
    }
    if !state::https_url(&pr_url) {
        return Err(Error::Conflict {
            state: state_name,
            message: "pull request url is not https".into(),
        });
    }
    if crate::git::base_branch(&branch) {
        return Err(Error::Invalid(format!("{branch} is the pull request base")));
    }
    let busy = {
        let conn = lock_db(&shared.db)?;
        conn.query_row(
            "SELECT 1 FROM items
             WHERE repo = ?1 AND id != ?2
               AND (state = 'merge_conflict' OR claim_role IN ('resolve', 'resolve_review'))
             LIMIT 1",
            params![repo, id],
            |_| Ok(()),
        )
        .optional()
        .map_err(Error::Sqlite)?
        .is_some()
    };
    if busy {
        return Err(Error::Conflict {
            state: state_name,
            message: "another card in this repo is already resolving a merge".into(),
        });
    }
    let repo_path = std::path::PathBuf::from(&repo);
    match crate::git::pr_mergeable(&repo_path, &pr_url)? {
        crate::git::PrMergeable::Conflicting => {}
        crate::git::PrMergeable::Clear => {
            return Err(Error::Conflict {
                state: state_name,
                message: "This pull request has no conflicts.".into(),
            });
        }
        crate::git::PrMergeable::Unknown => {
            return Err(Error::Conflict {
                state: state_name,
                message: "GitHub has not said whether this pull request conflicts.".into(),
            });
        }
        crate::git::PrMergeable::Closed => {
            return Err(Error::Conflict {
                state: state_name,
                message: "This pull request is not open.".into(),
            });
        }
    }
    let started = crate::git::begin_pr_merge(
        &shared.config.data_dir,
        &shared.config.work_root,
        id,
        &repo_path,
        &branch,
    )?;
    match started {
        crate::git::PrMergeStart::Clean { sha } => {
            crate::git::push_feature_branch(&repo_path, &branch)?;
            let worktree = crate::config::worktree_slot(
                &shared.config.data_dir,
                &shared.config.work_root,
                id,
                "pr",
            );
            if let Err(err) = crate::git::detach_idle_pr(&repo_path, &worktree, &branch) {
                note_log(
                    &shared.config.data_dir,
                    id,
                    &format!("release pull request worktree: {err}"),
                );
            }
            let mut conn = lock_db(&shared.db)?;
            state::record_feature_tip(&mut conn, id, &sha)?;
            Ok(ActDone {
                id: id.to_string(),
                state: "merged".into(),
                detail: format!("resolve merged {sha}"),
            })
        }
        crate::git::PrMergeStart::Conflict => {
            {
                let mut conn = lock_db(&shared.db)?;
                state::mark_pr_conflict(&mut conn, id)?;
            }
            launch_resolve(shared, id, state::Role::Resolve);
            Ok(ActDone {
                id: id.to_string(),
                state: "merge_conflict".into(),
                detail: "resolve merge_conflict".into(),
            })
        }
    }
}

fn act_merge(shared: &Arc<Shared>, id: &str) -> Result<ActDone> {
    let report = crate::git::merge_local(
        &shared.db,
        &shared.config.data_dir,
        &shared.config.work_root,
        id,
        crate::git::MergeMode::Plain,
    )?;
    let mut detail = format!("merge {}", report.state);
    if let Some(sha) = report.merged_sha.as_deref().filter(|sha| !sha.is_empty()) {
        detail.push(' ');
        detail.push_str(sha);
    }
    if let Some(kind) = report.conflict_kind.as_deref().filter(|kind| !kind.is_empty()) {
        detail.push(' ');
        detail.push_str(kind);
        let path = report.worktree.display().to_string();
        if !path.is_empty() {
            detail.push(' ');
            detail.push_str(&path);
        }
    }
    Ok(ActDone {
        id: report.id,
        state: report.state,
        detail,
    })
}

fn act_accept(shared: &Shared, item_id: &str, job_id: &str) -> Result<ActDone> {
    let state_name = {
        let mut conn = lock_db(&shared.db)?;
        let owner: String = conn
            .query_row(
                "SELECT item_id FROM jobs WHERE id = ?1",
                params![job_id],
                |row| row.get(0),
            )
            .optional()?
            .ok_or_else(|| Error::NotFound(job_id.to_string()))?;
        if owner != item_id {
            return Err(Error::NotFound(job_id.to_string()));
        }
        state::accept_job(&mut conn, job_id)?;
        conn.query_row(
            "SELECT state FROM jobs WHERE id = ?1",
            params![job_id],
            |row| row.get::<_, String>(0),
        )?
    };
    Ok(ActDone {
        id: job_id.to_string(),
        state: state_name.clone(),
        detail: format!("accepted {state_name}"),
    })
}

fn act_fix(shared: &Arc<Shared>, item_id: &str, job_id: &str) -> Result<ActDone> {
    let (owner, state_name, json) = {
        let conn = lock_db(&shared.db)?;
        conn.query_row(
            "SELECT item_id, state, review_json FROM jobs WHERE id = ?1",
            params![job_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .optional()?
        .ok_or_else(|| Error::NotFound(job_id.to_string()))?
    };
    if owner != item_id {
        return Err(Error::NotFound(job_id.to_string()));
    }
    if state_name != "feedback_pending" {
        return Err(Error::Conflict {
            state: state_name,
            message: "fix requires feedback_pending".into(),
        });
    }
    let Some(json) = json.filter(|text| !text.is_empty()) else {
        return Err(Error::Invalid("review is empty".into()));
    };
    let Some(note) = fix_note(&json) else {
        return Err(Error::Invalid("review has no verdict".into()));
    };
    if let Err(err) = publish_review(shared, item_id, job_id) {
        note_log(
            &shared.config.data_dir,
            job_id,
            &format!("review html: {err}"),
        );
    }
    {
        let mut conn = lock_db(&shared.db)?;
        state::reject_job(&mut conn, job_id, &note)?;
    }
    maybe_auto_implement(shared, job_id);
    let state_name = {
        let conn = lock_db(&shared.db)?;
        conn.query_row(
            "SELECT state FROM jobs WHERE id = ?1",
            params![job_id],
            |row| row.get::<_, String>(0),
        )?
    };
    Ok(ActDone {
        id: job_id.to_string(),
        state: state_name.clone(),
        detail: format!("fix {state_name}"),
    })
}

fn act_return(shared: &Arc<Shared>, item_id: &str, job_id: &str, text: &str) -> Result<ActDone> {
    if text.trim().is_empty() {
        return Err(Error::Invalid("reject text is empty".into()));
    }
    if text.trim().chars().count() > 4000 {
        return Err(Error::Invalid("return text is too long".into()));
    }
    let (owner, state_name) = {
        let conn = lock_db(&shared.db)?;
        conn.query_row(
            "SELECT item_id, state FROM jobs WHERE id = ?1",
            params![job_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?
        .ok_or_else(|| Error::NotFound(job_id.to_string()))?
    };
    if owner != item_id {
        return Err(Error::NotFound(job_id.to_string()));
    }
    if state_name != "awaiting_accept" {
        return Err(Error::Conflict {
            state: state_name,
            message: "send back requires awaiting_accept".into(),
        });
    }
    {
        let mut conn = lock_db(&shared.db)?;
        state::reject_job(&mut conn, job_id, text.trim())?;
    }
    maybe_auto_implement(shared, job_id);
    let state_name = {
        let conn = lock_db(&shared.db)?;
        conn.query_row(
            "SELECT state FROM jobs WHERE id = ?1",
            params![job_id],
            |row| row.get::<_, String>(0),
        )?
    };
    Ok(ActDone {
        id: job_id.to_string(),
        state: state_name.clone(),
        detail: format!("returned {state_name}"),
    })
}

fn act_send(shared: &Shared, item_id: &str, message_id: &str, text: &str) -> Result<ActDone> {
    let sent = perform_send(shared, message_id, Some(text))?;
    if sent != item_id {
        return Err(Error::NotFound(message_id.to_string()));
    }
    let _ = publish_card(shared, &sent);
    Ok(ActDone {
        id: sent,
        state: "queued".into(),
        detail: "sent queued".into(),
    })
}

fn act_discard(shared: &Shared, item_id: &str, message_id: &str) -> Result<ActDone> {
    let discarded = perform_discard(shared, message_id)?;
    if discarded != item_id {
        return Err(Error::NotFound(message_id.to_string()));
    }
    let _ = publish_card(shared, &discarded);
    Ok(ActDone {
        id: discarded,
        state: "discarded".into(),
        detail: "discarded".into(),
    })
}

fn act_compose(
    shared: &Shared,
    id: &str,
    text: &str,
    to: Option<&keel_wire::ReplyTo>,
) -> Result<ActDone> {
    if shared
        .config
        .teams
        .as_ref()
        .is_none_or(|teams| !teams.enabled)
    {
        return Err(Error::Invalid("Teams sending is off.".into()));
    }
    let target_json = match to {
        None => None,
        Some(to) => {
            let parsed = crate::teams::parse_reply_to(&reply_to_value(to))?;
            Some(crate::teams::target_json(&parsed))
        }
    };
    let created = create_draft(shared, id, text, target_json, Vec::new())?;
    let item_id = perform_send(shared, &created, None)?;
    let _ = publish_card(shared, &item_id);
    Ok(ActDone {
        id: item_id,
        state: "queued".into(),
        detail: "sent queued".into(),
    })
}

fn reply_to_value(to: &keel_wire::ReplyTo) -> Value {
    let mut value = json!({
        "kind": to.kind,
        "senderId": to.sender_id,
        "senderName": to.sender_name,
        "senderKind": to.sender_kind,
    });
    let obj = value.as_object_mut().expect("object");
    if let Some(id) = &to.chat_id {
        obj.insert("chatId".into(), json!(id));
    }
    if let Some(id) = &to.team_id {
        obj.insert("teamId".into(), json!(id));
    }
    if let Some(id) = &to.channel_id {
        obj.insert("channelId".into(), json!(id));
    }
    if let Some(id) = &to.message_id {
        obj.insert("messageId".into(), json!(id));
    }
    value
}

fn act_answer(
    shared: &Shared,
    kind: keel_wire::TargetKind,
    id: &str,
    picks: &[Vec<String>],
    others: &[String],
    notes: &str,
) -> Result<ActDone> {
    let answer = crate::ask::AnswerIn {
        picks: picks.to_vec(),
        others: others.to_vec(),
        notes: notes.to_string(),
    };
    deliver_answer(shared, kind == keel_wire::TargetKind::Job, id, &answer)?;
    let label = picks
        .first()
        .and_then(|part| part.first())
        .cloned()
        .filter(|text| !text.is_empty())
        .or_else(|| others.first().cloned())
        .unwrap_or_default();
    Ok(ActDone {
        id: id.to_string(),
        state: String::new(),
        detail: format!("answered {label}"),
    })
}

fn act_permit(
    shared: &Shared,
    kind: keel_wire::TargetKind,
    id: &str,
    choice: &str,
) -> Result<ActDone> {
    let _ = grok::answer(&shared.db, frame_target(kind), id, choice)?;
    Ok(ActDone {
        id: id.to_string(),
        state: String::new(),
        detail: format!("permit {choice}"),
    })
}

fn board_inbox(shared: &Arc<Shared>, req: &Request) -> Response {
    let text = match form_optional(&req.body, "text") {
        Ok(value) => value,
        Err(err) => return board_fail(err),
    };
    let form = render::InboxForm {
        error: None,
        text: text.clone(),
    };
    match act_inbox(shared, &text) {
        Ok(_) => see_other("/board"),
        Err(err) => inbox_invalid(shared, &form, err),
    }
}

/// First non-empty line, at most 120 characters. The filing run replaces it.
fn board_placeholder_title(text: &str) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    line.chars().take(120).collect()
}

fn inbox_invalid(shared: &Shared, form: &render::InboxForm, err: Error) -> Response {
    match err {
        Error::Invalid(message) => {
            let mut kept = form.clone();
            kept.error = Some(message);
            board_form_response(shared, 400, &kept)
        }
        other => board_fail(other),
    }
}

fn board_form_response(shared: &Shared, status: u16, form: &render::InboxForm) -> Response {
    let view = {
        let conn = match lock_db(&shared.db) {
            Ok(conn) => conn,
            Err(err) => return board_fail(err),
        };
        match load_board(&conn, &shared.config) {
            Ok(view) => view,
            Err(err) => return board_fail(err),
        }
    };
    let mut response = Response::html(render::board_page_with(&view, form));
    response.status = status;
    response
}

fn board_repo(shared: &Arc<Shared>, id: &str, req: &Request) -> Response {
    let repo = match form_field(&req.body, "repo") {
        Ok(repo) => repo,
        Err(err) => return board_fail(err),
    };
    let branch = match form_field(&req.body, "branch") {
        Ok(branch) => branch,
        Err(err) => return board_fail(err),
    };
    match act_repo(shared, id, &repo, &branch) {
        Ok(_) => see_other(&format!("/i/{id}/card")),
        Err(err) => board_fail(err),
    }
}

fn board_note(shared: &Arc<Shared>, id: &str, req: &Request) -> Response {
    let text = match form_field(&req.body, "text") {
        Ok(text) => text,
        Err(err) => return board_fail(err),
    };
    match act_note(shared, id, &text) {
        Ok(_) => see_other(&format!("/i/{id}/card")),
        Err(err) => board_fail(err),
    }
}

fn board_approve(shared: &Arc<Shared>, id: &str) -> Response {
    match act_approve(shared, id) {
        Ok(_) => see_other("/board"),
        Err(err) => board_fail(err),
    }
}

fn board_resolve_pr(shared: &Arc<Shared>, id: &str) -> Response {
    match act_resolve_pr(shared, id) {
        Ok(_) => see_other("/board"),
        Err(Error::Conflict { message, .. })
            if message.starts_with("This pull request")
                || message.starts_with("GitHub has not said") =>
        {
            board_message(409, &message)
        }
        Err(err) => board_fail(err),
    }
}

fn board_accept(shared: &Shared, item_id: &str, job_id: &str) -> Response {
    match act_accept(shared, item_id, job_id) {
        Ok(_) => see_other("/board"),
        Err(err) => board_fail(err),
    }
}

fn board_fix(shared: &Arc<Shared>, item_id: &str, job_id: &str) -> Response {
    match act_fix(shared, item_id, job_id) {
        Ok(_) => see_other("/board"),
        Err(err) => board_fail(err),
    }
}

fn fix_note(json: &str) -> Option<String> {
    let (_, body) = render::review_feedback(json)?;
    let mut text = String::from(
        "Read the previous review and fix every point it still leaves open. Commit on this branch.\n\n",
    );
    text.push_str(&body);
    if text.chars().count() > 4000 {
        text = text.chars().take(4000).collect();
    }
    Some(text)
}

/// Send a manual job back. The note is what the next run reads. Not a review.
fn board_return(shared: &Arc<Shared>, item_id: &str, job_id: &str, req: &Request) -> Response {
    let text = match form_field(&req.body, "text") {
        Ok(text) => text,
        Err(err) => return board_fail(err),
    };
    match act_return(shared, item_id, job_id, &text) {
        Ok(_) => see_other("/board"),
        Err(err) => board_fail(err),
    }
}

fn see_other(location: &str) -> Response {
    let mut response = Response::text(303, "text/plain; charset=utf-8", "see other");
    response
        .extra
        .push(("Location".into(), location.to_string()));
    response
}

/// A comment during plan review starts one Grok revise. A later comment starts
/// the next one. A revise that exits without a new comment is not started again.
fn maybe_auto_revise(shared: &Arc<Shared>, id: &str) {
    if !shared.auto_revise {
        return;
    }
    let wants = {
        let Ok(conn) = lock_db(&shared.db) else {
            return;
        };
        match wants_auto_revise(&conn, id) {
            Ok(wants) => wants,
            Err(err) => {
                note_log(&shared.config.data_dir, id, &format!("auto revise: {err}"));
                return;
            }
        }
    };
    if !wants {
        return;
    }
    if ticket_is_busy(shared, Target::Item, id) {
        return;
    }
    start_auto(shared, Target::Item, id, state::Role::Revise);
}

/// An inbox item whose source opted in is claimed for plan. The claim moves
/// it to `planning`. A plan claim that already ran is not started again.
fn sweep_auto_plan(shared: &Arc<Shared>) {
    if !shared.auto_revise || shared.config.auto_plan.is_empty() {
        return;
    }
    let ids = {
        let Ok(conn) = lock_db(&shared.db) else {
            return;
        };
        let mut stmt = match conn.prepare(
            "SELECT id FROM items
             WHERE state = 'inbox' AND claim_token IS NULL
             ORDER BY updated_at, id",
        ) {
            Ok(stmt) => stmt,
            Err(_) => return,
        };
        let rows = match stmt.query_map([], |row| row.get::<_, String>(0)) {
            Ok(rows) => rows,
            Err(_) => return,
        };
        let mut ids = Vec::new();
        for id in rows.flatten() {
            ids.push(id);
        }
        ids
    };
    for id in ids {
        maybe_auto_plan(shared, &id);
    }
}

fn maybe_auto_plan(shared: &Arc<Shared>, id: &str) {
    if !shared.auto_revise {
        return;
    }
    let wants = {
        let Ok(conn) = lock_db(&shared.db) else {
            return;
        };
        match wants_auto_plan(&conn, id, &shared.config.auto_plan) {
            Ok(wants) => wants,
            Err(err) => {
                note_log(&shared.config.data_dir, id, &format!("auto plan: {err}"));
                return;
            }
        }
    };
    if !wants || ticket_is_busy(shared, Target::Item, id) {
        return;
    }
    start_auto(shared, Target::Item, id, state::Role::Plan);
}

fn wants_auto_plan(conn: &Connection, id: &str, sources: &BTreeSet<String>) -> Result<bool> {
    let found = conn
        .query_row(
            "SELECT state, claim_token IS NOT NULL, source, filed FROM items WHERE id = ?1",
            params![id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, bool>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            },
        )
        .optional()?;
    let Some((state_name, claimed, source, filed)) = found else {
        return Ok(false);
    };
    // A board card is filed before it can be planned. filed = 2 is that run.
    if state_name != "inbox" || claimed || filed != 1 || !sources.contains(&source) {
        return Ok(false);
    }
    // A claim released in the same second never started. Any later plan claim,
    // including one the trust prompt abandoned, stays stopped until `keel run`.
    Ok(role_claim_at(conn, id, "plan")?.is_none())
}

fn sweep_auto_revise(shared: &Arc<Shared>) {
    if !shared.auto_revise {
        return;
    }
    let ids = {
        let Ok(conn) = lock_db(&shared.db) else {
            return;
        };
        let mut stmt = match conn.prepare(
            "SELECT id FROM items
             WHERE state = 'revision_requested' AND claim_token IS NULL
             ORDER BY updated_at, id",
        ) {
            Ok(stmt) => stmt,
            Err(_) => return,
        };
        let rows = match stmt.query_map([], |row| row.get::<_, String>(0)) {
            Ok(rows) => rows,
            Err(_) => return,
        };
        let mut ids = Vec::new();
        for id in rows.flatten() {
            ids.push(id);
        }
        ids
    };
    for id in ids {
        maybe_auto_revise(shared, &id);
    }
}

fn wants_auto_revise(conn: &Connection, id: &str) -> Result<bool> {
    let found = conn
        .query_row(
            "SELECT state, claim_token IS NOT NULL FROM items WHERE id = ?1",
            params![id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?)),
        )
        .optional()?;
    let Some((state_name, claimed)) = found else {
        return Ok(false);
    };
    if state_name != "revision_requested" || claimed {
        return Ok(false);
    }
    let newest = conn
        .query_row(
            "SELECT MAX(created_at) FROM open_points
             WHERE item_id = ?1 AND status = 'open'",
            params![id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();
    let Some(point_at) = newest else {
        return Ok(false);
    };
    let claimed_at = role_claim_at(conn, id, "revise")?;
    // Same-second claim and remark compare equal. A later claim is newer and
    // stays put, so a revise that dies after it started does not loop. A claim
    // released in that same second never started, so it does not count. A
    // later release marked restart closed the claim without a failed revise.
    Ok(claimed_at.is_none_or(|at| point_at >= at))
}

/// One Grok process loads the card session. Another claim on the card waits.
fn ticket_is_busy(shared: &Shared, target: Target, id: &str) -> bool {
    let Ok(conn) = lock_db(&shared.db) else {
        return true;
    };
    ticket_session_busy(&conn, target, id).unwrap_or(true)
}

fn ticket_session_busy(conn: &Connection, target: Target, id: &str) -> Result<bool> {
    let item_id = match target {
        Target::Item => id.to_string(),
        Target::Job => match conn.query_row(
            "SELECT item_id FROM jobs WHERE id = ?1",
            params![id],
            |row| row.get::<_, String>(0),
        ) {
            Ok(item_id) => item_id,
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                return Err(Error::NotFound(id.to_string()))
            }
            Err(err) => return Err(Error::Sqlite(err)),
        },
    };
    let other_job: i64 = conn.query_row(
        "SELECT COUNT(*) FROM jobs
         WHERE item_id = ?1 AND claim_token IS NOT NULL AND id != ?2",
        params![item_id, id],
        |row| row.get(0),
    )?;
    if other_job > 0 {
        return Ok(true);
    }
    if target == Target::Job {
        let held: bool = conn.query_row(
            "SELECT claim_token IS NOT NULL FROM items WHERE id = ?1",
            params![item_id],
            |row| row.get(0),
        )?;
        return Ok(held);
    }
    Ok(false)
}

/// One triage run per source. A source still in `intake_busy` is left alone.
fn spawn_intake(shared: &Arc<Shared>) {
    for source in shared.config.intakes.clone() {
        {
            let Ok(mut held) = shared.intake_busy.lock() else {
                return;
            };
            if !held.insert(source.name.clone()) {
                continue;
            }
        }
        let shared = Arc::clone(shared);
        thread::spawn(move || {
            let name = source.name.clone();
            if let Err(err) = crate::intake::tick(&shared.db, &shared.config, &source) {
                note_log(
                    &shared.config.data_dir,
                    "daemon",
                    &format!("intake {name}: {err}"),
                );
            }
            if let Ok(mut held) = shared.intake_busy.lock() {
                held.remove(&name);
            }
        });
    }
}

/// One filing run at a time. Planning starts only after that run sets a repo and a branch.
fn spawn_board_file(shared: &Arc<Shared>) {
    if !shared.auto_revise {
        return;
    }
    let shared = Arc::clone(shared);
    thread::spawn(
        move || match crate::intake::file_one_board_item(&shared.db, &shared.config) {
            Ok(Some(id)) => start_auto(&shared, Target::Item, &id, state::Role::Plan),
            Ok(None) => {}
            Err(err) => note_log(
                &shared.config.data_dir,
                "daemon",
                &format!("board file: {err}"),
            ),
        },
    );
}

/// Plan approval, or a rejected diff, starts prepare. A human release stays
/// in `preparing`. A restart is claimed again by `sweep_auto_prepare`.
fn maybe_auto_prepare(shared: &Arc<Shared>, id: &str) {
    if !shared.auto_revise {
        return;
    }
    start_auto(shared, Target::Item, id, state::Role::Prepare);
}

fn maybe_auto_apply(shared: &Arc<Shared>, id: &str) {
    if !shared.auto_revise {
        return;
    }
    start_auto(shared, Target::Item, id, state::Role::Apply);
}

fn sweep_auto_prepare(shared: &Arc<Shared>) {
    sweep_restarted_items(
        shared,
        "preparing",
        "preparing",
        "prepare",
        state::Role::Prepare,
    );
}

fn sweep_auto_apply(shared: &Arc<Shared>) {
    sweep_restarted_items(shared, "applying", "applying", "apply", state::Role::Apply);
}

/// A human release of prepare or apply stays where it is. Only a restart,
/// with no later claim of that role, starts the step again.
fn sweep_restarted_items(
    shared: &Arc<Shared>,
    state_name: &str,
    from_state: &str,
    detail: &str,
    role: state::Role,
) {
    if !shared.auto_revise {
        return;
    }
    let ids = {
        let Ok(conn) = lock_db(&shared.db) else {
            return;
        };
        let mut stmt = match conn.prepare(
            "SELECT id FROM items
             WHERE state = ?1 AND claim_token IS NULL
             ORDER BY updated_at, id",
        ) {
            Ok(stmt) => stmt,
            Err(_) => return,
        };
        let rows = match stmt.query_map(params![state_name], |row| row.get::<_, String>(0)) {
            Ok(rows) => rows,
            Err(_) => return,
        };
        rows.flatten().collect::<Vec<_>>()
    };
    for id in ids {
        let restart = {
            let Ok(conn) = lock_db(&shared.db) else {
                return;
            };
            match pending_restart(&conn, &id, from_state, detail) {
                Ok(restart) => restart,
                Err(err) => {
                    note_log(
                        &shared.config.data_dir,
                        &id,
                        &format!("auto {detail}: {err}"),
                    );
                    continue;
                }
            }
        };
        if !restart || ticket_is_busy(shared, Target::Item, &id) {
            continue;
        }
        start_auto(shared, Target::Item, &id, role);
    }
}

fn board_apply(shared: &Arc<Shared>, id: &str) -> Response {
    match act_apply(shared, id) {
        Ok(_) => see_other("/board"),
        Err(err) => board_fail(err),
    }
}

fn board_drop(shared: &Arc<Shared>, id: &str, req: &Request) -> Response {
    let word = match form_field(&req.body, "confirm") {
        Ok(word) => word,
        Err(err) => return board_fail(err),
    };
    match act_drop(shared, id, &word) {
        Ok(_) => see_other(&format!("/i/{id}/card")),
        Err(Error::Invalid(message)) if message.starts_with("type ") => {
            card_drop_refused(shared, id, &message)
        }
        Err(err) => board_fail(err),
    }
}

fn card_drop_refused(shared: &Shared, id: &str, message: &str) -> Response {
    let card = {
        let conn = match lock_db(&shared.db) {
            Ok(conn) => conn,
            Err(err) => return board_fail(err),
        };
        match load_card(&conn, id, &shared.config) {
            Ok(card) => card,
            Err(err) => return board_fail(err),
        }
    };
    let mut response = Response::html(render::card_page_with(&card, Some(message)));
    response.status = 400;
    response
}

fn board_reject(shared: &Arc<Shared>, id: &str, req: &Request) -> Response {
    let text = match form_field(&req.body, "text") {
        Ok(text) => text,
        Err(err) => return board_fail(err),
    };
    match act_reject(shared, id, &text) {
        Ok(_) => see_other("/board"),
        Err(err) => board_fail(err),
    }
}

fn maybe_auto_implement_item(shared: &Arc<Shared>, item_id: &str) {
    if !shared.auto_revise {
        return;
    }
    let ids = {
        let Ok(conn) = lock_db(&shared.db) else {
            return;
        };
        match queued_job_ids(&conn, Some(item_id)) {
            Ok(ids) => ids,
            Err(err) => {
                note_log(
                    &shared.config.data_dir,
                    item_id,
                    &format!("auto implement: {err}"),
                );
                return;
            }
        }
    };
    for id in ids {
        maybe_auto_implement(shared, &id);
    }
}

fn maybe_auto_implement(shared: &Arc<Shared>, id: &str) {
    if !shared.auto_revise {
        return;
    }
    let wants = {
        let Ok(conn) = lock_db(&shared.db) else {
            return;
        };
        match wants_auto_implement(&conn, id) {
            Ok(wants) => wants,
            Err(err) => {
                note_log(
                    &shared.config.data_dir,
                    id,
                    &format!("auto implement: {err}"),
                );
                return;
            }
        }
    };
    if !wants {
        return;
    }
    if ticket_is_busy(shared, Target::Job, id) {
        return;
    }
    start_auto(shared, Target::Job, id, state::Role::Implement);
}

/// An implement that already exited dirty, when the only dirt is machine-local.
/// A commit on the branch is retried. No commit is queued and not started again.
fn sweep_dirty_local(shared: &Arc<Shared>) {
    if !shared.auto_revise {
        return;
    }
    let rows = {
        let Ok(conn) = lock_db(&shared.db) else {
            return;
        };
        let Ok(mut stmt) = conn.prepare(
            "SELECT id, item_id, worktree, base_sha, branch FROM jobs
             WHERE state = 'implementing' AND claim_token IS NULL
               AND blocked_reason = 'dirty' AND worktree IS NOT NULL",
        ) else {
            return;
        };
        let Ok(found) = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        }) else {
            return;
        };
        found
            .collect::<std::result::Result<Vec<_>, rusqlite::Error>>()
            .unwrap_or_default()
    };
    for (id, item_id, worktree, base, branch) in rows {
        let path = PathBuf::from(&worktree);
        if let Err(err) = crate::git::restore_local_noise(&path) {
            note_log(&shared.config.data_dir, &id, &format!("local noise: {err}"));
            continue;
        }
        let Ok(snap) = crate::git::snapshot(&path) else {
            continue;
        };
        if !snap.porcelain.trim().is_empty() {
            continue;
        }
        let branch = branch.unwrap_or_else(|| format!("keel/{item_id}/{id}"));
        if snap.branch != branch {
            continue;
        }
        let moved = base
            .filter(|sha| !sha.is_empty())
            .is_some_and(|sha| sha != snap.head);
        let acted = {
            let Ok(mut conn) = lock_db(&shared.db) else {
                continue;
            };
            if moved {
                state::retry_job(&mut conn, &id)
            } else {
                state::queue_local_noise(&mut conn, &id)
            }
        };
        if let Err(err) = acted {
            note_log(&shared.config.data_dir, &id, &format!("local noise: {err}"));
            continue;
        }
        if moved {
            maybe_auto_implement(shared, &id);
        }
    }
}

fn sweep_auto_implement(shared: &Arc<Shared>) {
    if !shared.auto_revise {
        return;
    }
    let ids = {
        let Ok(conn) = lock_db(&shared.db) else {
            return;
        };
        queued_job_ids(&conn, None).unwrap_or_default()
    };
    for id in ids {
        maybe_auto_implement(shared, &id);
    }
}

/// A submitted implement starts a different worker. A review that already
/// claimed this submit is not started again, so a dead review stays put.
/// The next ready leaf of this card. One review starts; the rest wait because
/// the card already has that claim.
fn start_ready_reviews(shared: &Arc<Shared>, job_id: &str) {
    let ids = {
        let Ok(conn) = lock_db(&shared.db) else {
            return;
        };
        let item_id = match conn.query_row(
            "SELECT item_id FROM jobs WHERE id = ?1",
            params![job_id],
            |row| row.get::<_, String>(0),
        ) {
            Ok(item_id) => item_id,
            Err(_) => return,
        };
        let mut stmt = match conn.prepare(
            "SELECT id FROM jobs
             WHERE item_id = ?1 AND state = 'ready_for_review' AND claim_token IS NULL
             ORDER BY ord, id",
        ) {
            Ok(stmt) => stmt,
            Err(_) => return,
        };
        let rows = match stmt.query_map(params![item_id], |row| row.get::<_, String>(0)) {
            Ok(rows) => rows,
            Err(_) => return,
        };
        rows.flatten().collect::<Vec<_>>()
    };
    for id in ids {
        maybe_auto_review(shared, &id);
    }
}

fn maybe_auto_review(shared: &Arc<Shared>, id: &str) {
    if !shared.auto_revise {
        return;
    }
    let wants = {
        let Ok(conn) = lock_db(&shared.db) else {
            return;
        };
        match wants_auto_review(&conn, id) {
            Ok(wants) => wants,
            Err(err) => {
                note_log(&shared.config.data_dir, id, &format!("auto review: {err}"));
                return;
            }
        }
    };
    if !wants {
        return;
    }
    if ticket_is_busy(shared, Target::Job, id) {
        return;
    }
    start_auto(shared, Target::Job, id, state::Role::Review);
}

fn sweep_auto_review(shared: &Arc<Shared>) {
    if !shared.auto_revise {
        return;
    }
    let ids = {
        let Ok(conn) = lock_db(&shared.db) else {
            return;
        };
        let mut stmt = match conn.prepare(
            "SELECT j.id FROM jobs j
             JOIN items i ON i.id = j.item_id
             WHERE j.state = 'ready_for_review' AND j.claim_token IS NULL
               AND i.state = 'implementing'
             ORDER BY j.ord, j.id",
        ) {
            Ok(stmt) => stmt,
            Err(_) => return,
        };
        let rows = match stmt.query_map([], |row| row.get::<_, String>(0)) {
            Ok(rows) => rows,
            Err(_) => return,
        };
        let mut ids = Vec::new();
        for id in rows.flatten() {
            ids.push(id);
        }
        ids
    };
    for id in ids {
        maybe_auto_review(shared, &id);
    }
}

fn wants_auto_review(conn: &Connection, id: &str) -> Result<bool> {
    let found = conn
        .query_row(
            "SELECT j.state, j.claim_token IS NOT NULL,
                    COALESCE(j.blocked_reason, '') != '',
                    EXISTS(SELECT 1 FROM jobs c WHERE c.parent_job_id = j.id),
                    i.state, j.implementer_worker IS NOT NULL
             FROM jobs j JOIN items i ON i.id = j.item_id
             WHERE j.id = ?1",
            params![id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, bool>(1)?,
                    row.get::<_, bool>(2)?,
                    row.get::<_, bool>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, bool>(5)?,
                ))
            },
        )
        .optional()?;
    let Some((state_name, claimed, blocked, container, item_state, has_implementer)) = found else {
        return Ok(false);
    };
    if state_name != "ready_for_review"
        || claimed
        || blocked
        || container
        || !has_implementer
        || item_state != "implementing"
    {
        return Ok(false);
    }
    let trigger = conn
        .query_row(
            "SELECT MAX(at) FROM events
             WHERE job_id = ?1 AND kind = 'submit_implement'",
            params![id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();
    let Some(trigger_at) = trigger else {
        return Ok(false);
    };
    // A restart closed the review without a verdict. The next sweep starts it.
    let claimed_at = open_claim_at(conn, "job_id", id, "review", "in_review")?;
    Ok(claimed_at.is_none_or(|at| trigger_at > at))
}

/// A comments verdict, a finding, or a residual risk goes back to the
/// implementer. A clean approve stays for the board button. Anything else waits.
fn settle_review(shared: &Arc<Shared>, id: &str) {
    let pending = {
        let Ok(conn) = lock_db(&shared.db) else {
            return;
        };
        match review_pending(&conn, id) {
            Ok(pending) => pending,
            Err(err) => {
                note_log(&shared.config.data_dir, id, &format!("review: {err}"));
                return;
            }
        }
    };
    let Some((item_id, json)) = pending else {
        return;
    };
    if let Err(err) = publish_review(shared, &item_id, id) {
        note_log(&shared.config.data_dir, id, &format!("review html: {err}"));
    }
    let Some((verdict, mut note)) = render::review_feedback(&json) else {
        return;
    };
    let risk = render::review_has_risk(&json);
    if verdict != "comments" && !risk {
        return;
    }
    if risk {
        note = format!(
            "The review still names a risk. Fix every finding and residual risk. Commit on this branch.\n\n{note}"
        );
        if note.chars().count() > 4000 {
            note = note.chars().take(4000).collect();
        }
    }
    {
        let Ok(mut conn) = lock_db(&shared.db) else {
            return;
        };
        if let Err(err) = state::reject_job(&mut conn, id, &note) {
            note_log(
                &shared.config.data_dir,
                id,
                &format!("review comments: {err}"),
            );
            return;
        }
    }
    maybe_auto_implement(shared, id);
}

fn sweep_feedback(shared: &Arc<Shared>) {
    if !shared.auto_revise {
        return;
    }
    let ids = {
        let Ok(conn) = lock_db(&shared.db) else {
            return;
        };
        let mut stmt = match conn.prepare(
            "SELECT id FROM jobs
             WHERE state = 'feedback_pending' AND claim_token IS NULL
             ORDER BY updated_at, id",
        ) {
            Ok(stmt) => stmt,
            Err(_) => return,
        };
        let rows = match stmt.query_map([], |row| row.get::<_, String>(0)) {
            Ok(rows) => rows,
            Err(_) => return,
        };
        rows.flatten().collect::<Vec<_>>()
    };
    for id in ids {
        settle_review(shared, &id);
    }
}

fn review_pending(conn: &Connection, id: &str) -> Result<Option<(String, String)>> {
    let row = conn
        .query_row(
            "SELECT item_id, state, review_json FROM jobs WHERE id = ?1",
            params![id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .optional()?;
    let Some((item_id, state_name, json)) = row else {
        return Ok(None);
    };
    if state_name != "feedback_pending" {
        return Ok(None);
    }
    let Some(json) = json.filter(|text| !text.is_empty()) else {
        return Ok(None);
    };
    Ok(Some((item_id, json)))
}

fn queued_job_ids(conn: &Connection, item_id: Option<&str>) -> Result<Vec<String>> {
    let sql = match item_id {
        Some(_) => {
            "SELECT j.id FROM jobs j
             JOIN items i ON i.id = j.item_id
             WHERE j.item_id = ?1 AND j.state = 'queued' AND j.claim_token IS NULL
               AND i.state IN ('awaiting_implementation', 'implementing')
             ORDER BY j.ord, j.id"
        }
        None => {
            "SELECT j.id FROM jobs j
             JOIN items i ON i.id = j.item_id
             WHERE j.state = 'queued' AND j.claim_token IS NULL
               AND i.state IN ('awaiting_implementation', 'implementing')
             ORDER BY j.ord, j.id"
        }
    };
    let mut stmt = conn.prepare(sql)?;
    let mut ids = Vec::new();
    match item_id {
        Some(id) => {
            for id in stmt.query_map(params![id], |row| row.get::<_, String>(0))? {
                ids.push(id?);
            }
        }
        None => {
            for id in stmt.query_map([], |row| row.get::<_, String>(0))? {
                ids.push(id?);
            }
        }
    }
    Ok(ids)
}

fn wants_auto_implement(conn: &Connection, id: &str) -> Result<bool> {
    let found = conn
        .query_row(
            "SELECT j.state, j.claim_token IS NOT NULL,
                    COALESCE(j.blocked_reason, '') != '',
                    EXISTS(SELECT 1 FROM jobs c WHERE c.parent_job_id = j.id),
                    i.state
             FROM jobs j JOIN items i ON i.id = j.item_id
             WHERE j.id = ?1",
            params![id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, bool>(1)?,
                    row.get::<_, bool>(2)?,
                    row.get::<_, bool>(3)?,
                    row.get::<_, String>(4)?,
                ))
            },
        )
        .optional()?;
    let Some((state_name, claimed, blocked, container, item_state)) = found else {
        return Ok(false);
    };
    if state_name != "queued" || claimed || blocked || container {
        return Ok(false);
    }
    if item_state != "awaiting_implementation" && item_state != "implementing" {
        return Ok(false);
    }
    let trigger = latest_event(
        conn,
        "SELECT at, id FROM (
            SELECT e.at AS at, e.id AS id FROM events e
            JOIN jobs j ON j.item_id = e.item_id
            WHERE j.id = ?1 AND e.kind = 'approve'
            UNION ALL
            SELECT at, id FROM events
            WHERE job_id = ?1 AND kind IN ('reject', 'retry')
         ) ORDER BY at DESC, id DESC LIMIT 1",
        id,
    )?;
    let Some((trigger_at, trigger_id)) = trigger else {
        return Ok(false);
    };
    // A claim, or a handoff that died before the agent did any work, is newer
    // than approve until a person retries. Same-second rows compare by id.
    // A release marked restart closed the claim. It is not a failed implement.
    let blocker = latest_event(
        conn,
        "SELECT at, id FROM events e
         WHERE e.job_id = ?1 AND (
            (e.kind = 'claim' AND e.detail = 'implement'
             AND NOT EXISTS (
               SELECT 1 FROM events r
               WHERE r.job_id = e.job_id
                 AND r.kind = 'release'
                 AND r.detail = 'restart'
                 AND r.from_state = 'implementing'
                 AND (r.at > e.at OR (r.at = e.at AND r.id > e.id))
                 AND NOT EXISTS (
                   SELECT 1 FROM events c
                   WHERE c.job_id = e.job_id
                     AND c.kind = 'claim'
                     AND (c.at > e.at OR (c.at = e.at AND c.id > e.id))
                     AND (c.at < r.at OR (c.at = r.at AND c.id < r.id))
                 )
             ))
            OR e.kind IN ('fail_clean', 'fail_dirty')
         )
         ORDER BY e.at DESC, e.id DESC LIMIT 1",
        id,
    )?;
    Ok(blocker.is_none_or(|(at, event_id)| {
        trigger_at > at || (trigger_at == at && trigger_id > event_id)
    }))
}

fn latest_event(conn: &Connection, sql: &str, id: &str) -> Result<Option<(String, i64)>> {
    conn.query_row(sql, params![id], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()
        .map_err(Error::from)
}

/// One item per repo, then each repo's oldest conflict. A conflict blocks only
/// its own repo. The feature-branch pull request is a later sweep.
fn sweep_auto_merge(shared: &Arc<Shared>) {
    if !shared.auto_revise {
        return;
    }
    merge_waiting(shared);
    for id in open_conflicts(shared) {
        drive_one_conflict(shared, &id);
    }
}

fn merge_waiting(shared: &Arc<Shared>) {
    if !shared.auto_revise {
        return;
    }
    // A finished card's `pr` slot otherwise keeps the branch, and every later
    // auto-merge stops with "checked out at". Release that before landing.
    release_finished_prs(shared);
    let ids = {
        let Ok(conn) = lock_db(&shared.db) else {
            return;
        };
        let Ok(mut stmt) = conn.prepare(
            "SELECT i.id FROM items i
             WHERE i.state = 'awaiting_merge'
               AND i.id = (
                 SELECT o.id FROM items o
                 WHERE o.state = 'awaiting_merge' AND o.repo IS i.repo
                 ORDER BY o.updated_at, o.id
                 LIMIT 1
               )
               AND NOT EXISTS (
                 SELECT 1 FROM items b
                 WHERE b.repo IS i.repo
                   AND (
                     b.state = 'merge_conflict'
                     OR b.claim_role IN ('resolve', 'resolve_review')
                   )
               )
             ORDER BY i.updated_at, i.id",
        ) else {
            return;
        };
        let Ok(found) = stmt.query_map([], |row| row.get::<_, String>(0)) else {
            return;
        };
        found
            .collect::<std::result::Result<Vec<_>, rusqlite::Error>>()
            .unwrap_or_default()
    };
    for id in ids {
        merge_item(shared, &id, crate::git::MergeMode::Auto);
    }
}

/// Detach `worktrees/<item>/pr` for a merged card that is not resolving.
/// The directory stays. A dirty tree, an open merge, or a held claim does not.
fn release_finished_prs(shared: &Shared) {
    let rows = {
        let Ok(conn) = lock_db(&shared.db) else {
            return;
        };
        let Ok(mut stmt) = conn.prepare(
            "SELECT id, repo, target_branch FROM items
             WHERE state = 'merged'
               AND claim_token IS NULL
               AND (claim_role IS NULL OR claim_role NOT IN ('resolve', 'resolve_review'))
               AND repo IS NOT NULL AND repo != ''
               AND target_branch IS NOT NULL AND target_branch != ''
             ORDER BY updated_at, id",
        ) else {
            return;
        };
        let Ok(found) = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        }) else {
            return;
        };
        found
            .collect::<std::result::Result<Vec<_>, rusqlite::Error>>()
            .unwrap_or_default()
    };
    for (id, repo, branch) in rows {
        if !crate::render::safe_id(&id) || crate::git::base_branch(&branch) {
            continue;
        }
        let worktree = crate::config::worktree_slot(
            &shared.config.data_dir,
            &shared.config.work_root,
            &id,
            "pr",
        );
        if let Err(err) = crate::git::detach_idle_pr(Path::new(&repo), &worktree, &branch) {
            note_log(
                &shared.config.data_dir,
                &id,
                &format!("release pull request worktree: {err}"),
            );
        }
    }
}

fn open_conflicts(shared: &Shared) -> Vec<String> {
    let Ok(conn) = lock_db(&shared.db) else {
        return Vec::new();
    };
    let Ok(mut stmt) = conn.prepare(
        "SELECT i.id FROM items i
         WHERE i.state = 'merge_conflict' AND i.claim_token IS NULL
           AND i.id = (
             SELECT o.id FROM items o
             WHERE o.state = 'merge_conflict' AND o.claim_token IS NULL
               AND o.repo IS i.repo
             ORDER BY o.updated_at, o.id
             LIMIT 1
           )
         ORDER BY i.updated_at, i.id",
    ) else {
        return Vec::new();
    };
    let Ok(found) = stmt.query_map([], |row| row.get::<_, String>(0)) else {
        return Vec::new();
    };
    found
        .collect::<std::result::Result<Vec<_>, rusqlite::Error>>()
        .unwrap_or_default()
}

fn drive_one_conflict(shared: &Arc<Shared>, id: &str) {
    if !shared.auto_revise {
        return;
    }
    let next = {
        let Ok(conn) = lock_db(&shared.db) else {
            return;
        };
        match conflict_step(&conn, id) {
            Ok(step) => step,
            Err(err) => {
                note_log(&shared.config.data_dir, id, &format!("auto merge: {err}"));
                return;
            }
        }
    };
    match next {
        ConflictStep::Continue => {
            // A clean review does not mean the merge commit exists. Unmerged
            // paths stay with the fixer. The daemon does not retry git merge.
            if pr_conflict(shared, id) {
                continue_pr_resolution(shared, id);
            } else if integrate_still_open(shared, id) {
                hand_merge_to_fixer(shared, id);
            } else {
                continue_resolution(shared, id);
            }
        }
        ConflictStep::Review => launch_resolve(shared, id, state::Role::ResolveReview),
        ConflictStep::Resolve => launch_resolve(shared, id, state::Role::Resolve),
        ConflictStep::Wait => note_resolve_cap(shared, id),
    }
}

/// A local merge and a pull request conflict each get their own three passes.
/// The floor is the start of the episode now on the card.
fn resolve_floor(conn: &Connection, id: &str) -> Result<i64> {
    let kind: Option<String> = conn
        .query_row(
            "SELECT conflict_kind FROM items WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    // A pull request episode starts at its own conflict event. A local episode
    // starts after the previous land, abort, or continue, so passes from the
    // other kind — which sit before that boundary — do not carry over.
    let sql = if kind.as_deref() == Some("pr") {
        "SELECT COALESCE(MAX(id), 0) FROM events
         WHERE item_id = ?1 AND kind = 'merge_conflict' AND detail = 'pr'"
    } else {
        "SELECT COALESCE(MAX(id), 0) FROM events
         WHERE item_id = ?1 AND kind IN (
           'awaiting_merge', 'merge', 'merge_abort', 'merge_continue'
         )"
    };
    let floor = conn.query_row(sql, params![id], |row| row.get::<_, i64>(0))?;
    Ok(floor)
}

fn resolve_passes(conn: &Connection, id: &str) -> Result<i64> {
    let floor = resolve_floor(conn, id)?;
    let count = conn.query_row(
        "SELECT COUNT(*) FROM events
         WHERE item_id = ?1 AND kind = 'claim' AND detail = 'resolve'
           AND id > ?2",
        params![id, floor],
        |row| row.get::<_, i64>(0),
    )?;
    Ok(count)
}

fn resolve_capped(conn: &Connection, id: &str) -> Result<bool> {
    Ok(resolve_passes(conn, id)? >= RESOLVE_CAP)
}

fn note_resolve_cap(shared: &Arc<Shared>, id: &str) {
    let Ok(mut conn) = lock_db(&shared.db) else {
        return;
    };
    let Ok(true) = resolve_capped(&conn, id) else {
        return;
    };
    let Ok(true) = conflict_idle(&conn, id) else {
        return;
    };
    let Ok(floor) = resolve_floor(&conn, id) else {
        return;
    };
    let already = conn
        .query_row(
            "SELECT 1 FROM events
             WHERE item_id = ?1 AND kind = 'resolve_cap' AND id > ?2
             LIMIT 1",
            params![id, floor],
            |_| Ok(()),
        )
        .optional();
    if matches!(already, Ok(Some(()))) {
        return;
    }
    if let Err(err) = state::record_resolve_cap(&mut conn, id, RESOLVE_CAP) {
        note_log(&shared.config.data_dir, id, &format!("resolve cap: {err}"));
        return;
    }
    note_log(
        &shared.config.data_dir,
        id,
        &format!("resolve loop stopped after {RESOLVE_CAP} fixer passes"),
    );
}

enum ConflictStep {
    Continue,
    Review,
    Resolve,
    Wait,
}

fn conflict_step(conn: &Connection, id: &str) -> Result<ConflictStep> {
    let found = conn
        .query_row(
            "SELECT state, claim_token IS NOT NULL FROM items WHERE id = ?1",
            params![id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?)),
        )
        .optional()?;
    let Some((state_name, claimed)) = found else {
        return Ok(ConflictStep::Wait);
    };
    if state_name != "merge_conflict" || claimed {
        return Ok(ConflictStep::Wait);
    }
    if resolution_accepted(conn, id)? {
        return Ok(ConflictStep::Continue);
    }
    if wants_auto_resolve_review(conn, id)? {
        return Ok(ConflictStep::Review);
    }
    if wants_auto_resolve(conn, id)? {
        return Ok(ConflictStep::Resolve);
    }
    Ok(ConflictStep::Wait)
}

fn pr_conflict(shared: &Shared, id: &str) -> bool {
    let Ok(conn) = lock_db(&shared.db) else {
        return false;
    };
    conn.query_row(
        "SELECT conflict_kind FROM items WHERE id = ?1 AND state = 'merge_conflict'",
        params![id],
        |row| row.get::<_, Option<String>>(0),
    )
    .optional()
    .ok()
    .flatten()
    .flatten()
    .as_deref()
        == Some("pr")
}

/// Push the feature branch after a clean resolution review. An open merge goes
/// back to the fixer. This does not merge the GitHub pull request.
fn continue_pr_resolution(shared: &Arc<Shared>, id: &str) {
    match crate::git::merge_local(
        &shared.db,
        &shared.config.data_dir,
        &shared.config.work_root,
        id,
        crate::git::MergeMode::AutoContinue,
    ) {
        Ok(_) => {}
        Err(err) => {
            let message = err.to_string();
            note_log(
                &shared.config.data_dir,
                id,
                &format!("pull request merge: {message}"),
            );
            if message.contains("unmerged paths") {
                let Ok(mut conn) = lock_db(&shared.db) else {
                    return;
                };
                if let Err(err) = state::mark_merge_conflict(&mut conn, id, state::ConflictKind::Pr)
                {
                    note_log(
                        &shared.config.data_dir,
                        id,
                        &format!("pull request merge: {err}"),
                    );
                    return;
                }
                drop(conn);
                launch_resolve(shared, id, state::Role::Resolve);
            }
        }
    }
}

fn continue_resolution(shared: &Arc<Shared>, id: &str) {
    let report = match crate::git::merge_local(
        &shared.db,
        &shared.config.data_dir,
        &shared.config.work_root,
        id,
        crate::git::MergeMode::AutoContinue,
    ) {
        Ok(report) => report,
        Err(err) => {
            let message = err.to_string();
            note_log(
                &shared.config.data_dir,
                id,
                &format!("auto merge continue: {message}"),
            );
            if fixer_must_finish(&message) {
                hand_merge_to_fixer(shared, id);
            }
            return;
        }
    };
    if report.state == "merge_conflict" {
        launch_resolve(shared, id, state::Role::Resolve);
    }
}

fn integrate_still_open(shared: &Shared, id: &str) -> bool {
    let path = crate::config::worktree_slot(
        &shared.config.data_dir,
        &shared.config.work_root,
        id,
        "integrate",
    );
    if crate::git::conflicts_open(&path).unwrap_or(false) {
        return true;
    }
    // Machine-local dirt is not an open merge. Restoring it keeps a clean
    // review from spending another fixer pass.
    let _ = crate::git::restore_local_noise(&path);
    match crate::git::snapshot(&path) {
        Ok(snap) => !snap.porcelain.trim().is_empty(),
        Err(_) => false,
    }
}

fn fixer_must_finish(message: &str) -> bool {
    message.contains("unmerged paths")
        || message.contains("integrate worktree is dirty")
        || message.contains("integrate HEAD did not move")
}

/// The merge is still open. Record that and give it to the fixer. A clean
/// merge never comes through here.
fn hand_merge_to_fixer(shared: &Arc<Shared>, id: &str) {
    {
        let Ok(mut conn) = lock_db(&shared.db) else {
            return;
        };
        if let Err(err) = state::mark_merge_conflict(&mut conn, id, state::ConflictKind::Integrate)
        {
            note_log(&shared.config.data_dir, id, &format!("auto merge: {err}"));
            return;
        }
    }
    launch_resolve(shared, id, state::Role::Resolve);
}

fn sweep_feature_prs(shared: &Arc<Shared>) {
    if shared.pr_sweep.swap(true, Ordering::AcqRel) {
        return;
    }
    struct Clear<'a>(&'a AtomicBool);
    impl Drop for Clear<'_> {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Release);
        }
    }
    let _clear = Clear(&shared.pr_sweep);
    let rows = {
        let Ok(conn) = lock_db(&shared.db) else {
            return;
        };
        match feature_branches(&conn) {
            Ok(rows) => rows,
            Err(err) => {
                eprintln!("keel: feature pull requests: {err}");
                return;
            }
        }
    };
    for row in rows {
        if crate::git::base_branch(&row.branch) {
            continue;
        }
        let repo = Path::new(&row.repo);
        let needs_push = crate::git::branch_needs_push(repo, &row.branch).unwrap_or(true);
        if row.pr_url.is_some() {
            if needs_push {
                if let Err(err) = crate::git::push_feature_branch(repo, &row.branch) {
                    note_pr_result(shared, &row, Err(err));
                }
            }
            continue;
        }
        // A request opened before the url was stored is not opened again.
        if let Ok(Some(url)) = crate::git::open_feature_pr(repo, &row.branch) {
            if needs_push {
                if let Err(err) = crate::git::push_feature_branch(repo, &row.branch) {
                    note_pr_result(shared, &row, Err(err));
                }
            }
            note_pr_result(shared, &row, Ok(url));
            continue;
        }
        let slug = crate::git::origin_slug(repo).ok().flatten();
        if let Some(skill) = shared.config.pr_skill_for(slug.as_deref()) {
            let cooling = lock_db(&shared.db)
                .and_then(|conn| crate::pr::cooling_down(&conn, &row.id))
                .unwrap_or(true);
            if !cooling {
                spawn_pr_skill(shared, &row, skill);
            }
            continue;
        }
        let copy = {
            let Ok(conn) = lock_db(&shared.db) else {
                return;
            };
            match crate::pr::copy_for(&conn, &row.repo, &row.branch) {
                Ok(copy) => copy,
                Err(err) => {
                    note_pr_result(shared, &row, Err(err));
                    continue;
                }
            }
        };
        let published = crate::git::publish_feature_pr(repo, &row.branch, &copy.title, &copy.body);
        note_pr_result(shared, &row, published);
    }
}

fn note_pr_result(shared: &Shared, row: &FeatureBranch, result: Result<String>) {
    let Ok(mut conn) = lock_db(&shared.db) else {
        return;
    };
    match result {
        Ok(url) => {
            if let Err(err) = state::record_pr_url(&mut conn, &row.repo, &row.branch, &url) {
                note_log(
                    &shared.config.data_dir,
                    &row.id,
                    &format!("feature pull request: {err}"),
                );
            }
        }
        Err(err) => match state::note_pr_failure(&mut conn, &row.id, &err.to_string()) {
            Ok(true) => note_log(
                &shared.config.data_dir,
                &row.id,
                &format!("feature pull request: {err}"),
            ),
            Ok(false) => {}
            Err(note_err) => note_log(
                &shared.config.data_dir,
                &row.id,
                &format!("feature pull request: {note_err}"),
            ),
        },
    }
}

/// One skill run per feature branch. The sweep does not wait for CI.
/// A failure is not followed by `gh pr create`.
fn spawn_pr_skill(shared: &Arc<Shared>, row: &FeatureBranch, skill: &str) {
    let key = format!("{}\0{}", row.repo, row.branch);
    {
        let Ok(mut held) = shared.pr_busy.lock() else {
            return;
        };
        if !held.insert(key.clone()) {
            return;
        }
    }
    let shared = Arc::clone(shared);
    let id = row.id.clone();
    let repo = row.repo.clone();
    let branch = row.branch.clone();
    let skill = skill.to_string();
    thread::spawn(move || {
        let outcome = crate::pr::run_skill(
            &shared.db,
            &shared.config,
            &id,
            Path::new(&repo),
            &branch,
            &skill,
        );
        if let Ok(mut held) = shared.pr_busy.lock() {
            held.remove(&key);
        }
        if let Err(err) = outcome {
            note_pr_result(
                &shared,
                &FeatureBranch {
                    id,
                    repo,
                    branch,
                    pr_url: None,
                },
                Err(err),
            );
        }
    });
}

struct FeatureBranch {
    id: String,
    repo: String,
    branch: String,
    pr_url: Option<String>,
}

fn feature_branches(conn: &Connection) -> Result<Vec<FeatureBranch>> {
    let mut stmt = conn.prepare(
        "SELECT MIN(id), repo, target_branch,
                CASE WHEN COUNT(*) = COUNT(pr_url) THEN MAX(pr_url) END
         FROM items
         WHERE state = 'merged'
           AND repo IS NOT NULL AND repo != ''
           AND target_branch IS NOT NULL AND target_branch != ''
         GROUP BY repo, target_branch
         ORDER BY MIN(updated_at), MIN(id)",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(FeatureBranch {
            id: row.get(0)?,
            repo: row.get(1)?,
            branch: row.get(2)?,
            pr_url: row.get(3)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn merge_item(shared: &Shared, id: &str, mode: crate::git::MergeMode) {
    if let Err(err) = crate::git::merge_local(
        &shared.db,
        &shared.config.data_dir,
        &shared.config.work_root,
        id,
        mode,
    ) {
        note_log(&shared.config.data_dir, id, &format!("auto merge: {err}"));
    }
}

fn launch_resolve(shared: &Arc<Shared>, id: &str, role: state::Role) {
    if !shared.auto_revise {
        return;
    }
    let wants = {
        let Ok(conn) = lock_db(&shared.db) else {
            return;
        };
        let wants = match role {
            state::Role::Resolve => wants_auto_resolve(&conn, id),
            state::Role::ResolveReview => wants_auto_resolve_review(&conn, id),
            _ => return,
        };
        match wants {
            Ok(true) => true,
            Ok(false) => false,
            Err(err) => {
                note_log(
                    &shared.config.data_dir,
                    id,
                    &format!("auto {role}: {err}", role = role.as_str()),
                );
                return;
            }
        }
    };
    if !wants {
        return;
    }
    if ticket_is_busy(shared, Target::Item, id) {
        return;
    }
    start_auto(shared, Target::Item, id, role);
}

fn wants_auto_resolve(conn: &Connection, id: &str) -> Result<bool> {
    if !conflict_idle(conn, id)? || resolution_accepted(conn, id)? || resolve_capped(conn, id)? {
        return Ok(false);
    }
    let trigger = later_at(
        max_event(conn, id, "merge_conflict", None)?,
        max_event(conn, id, "submit_resolve_review", Some("risk"))?,
    );
    let Some(trigger_at) = trigger else {
        return Ok(false);
    };
    let claimed_at = role_claim_at(conn, id, "resolve")?;
    Ok(claimed_at.is_none_or(|at| trigger_at > at))
}

fn wants_auto_resolve_review(conn: &Connection, id: &str) -> Result<bool> {
    if !conflict_idle(conn, id)? {
        return Ok(false);
    }
    let Some(submit_at) = max_event(conn, id, "submit_resolve", None)? else {
        return Ok(false);
    };
    if let Some(conflict_at) = max_event(conn, id, "merge_conflict", None)? {
        if conflict_at > submit_at {
            return Ok(false);
        }
    }
    if let Some(reviewed_at) = max_event(conn, id, "submit_resolve_review", None)? {
        if reviewed_at >= submit_at {
            return Ok(false);
        }
    }
    let claimed_at = role_claim_at(conn, id, "resolve_review")?;
    Ok(claimed_at.is_none_or(|at| submit_at > at))
}

fn resolution_accepted(conn: &Connection, id: &str) -> Result<bool> {
    if !conflict_idle(conn, id)? {
        return Ok(false);
    }
    let Some((review_id, at, detail)) = conn
        .query_row(
            "SELECT id, at, detail FROM events
             WHERE item_id = ?1 AND kind = 'submit_resolve_review'
             ORDER BY at DESC, id DESC LIMIT 1",
            params![id],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .optional()?
    else {
        return Ok(false);
    };
    if detail.as_deref() != Some("clean") {
        return Ok(false);
    }
    let Some(submit_at) = max_event(conn, id, "submit_resolve", None)? else {
        return Ok(false);
    };
    if at <= submit_at {
        return Ok(false);
    }
    // A conflict recorded in the same second is still later. `at` is only
    // second resolution, so the row id is what says the continue failed.
    let conflict_after = conn
        .query_row(
            "SELECT 1 FROM events
             WHERE item_id = ?1 AND kind = 'merge_conflict'
               AND (at > ?2 OR (at = ?2 AND id > ?3))
             LIMIT 1",
            params![id, at, review_id],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    Ok(!conflict_after)
}

fn conflict_idle(conn: &Connection, id: &str) -> Result<bool> {
    let found = conn
        .query_row(
            "SELECT state, claim_token IS NOT NULL FROM items WHERE id = ?1",
            params![id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?)),
        )
        .optional()?;
    Ok(matches!(found, Some((state, false)) if state == "merge_conflict"))
}

fn max_event(
    conn: &Connection,
    id: &str,
    kind: &str,
    detail: Option<&str>,
) -> Result<Option<String>> {
    let at = if let Some(detail) = detail {
        conn.query_row(
            "SELECT MAX(at) FROM events
             WHERE item_id = ?1 AND kind = ?2 AND detail = ?3",
            params![id, kind, detail],
            |row| row.get::<_, Option<String>>(0),
        )?
    } else {
        conn.query_row(
            "SELECT MAX(at) FROM events WHERE item_id = ?1 AND kind = ?2",
            params![id, kind],
            |row| row.get::<_, Option<String>>(0),
        )?
    };
    Ok(at)
}

fn role_claim_at(conn: &Connection, id: &str, detail: &str) -> Result<Option<String>> {
    open_claim_at(conn, "item_id", id, detail, restart_from_state(detail))
}

/// Latest claim of this role that was not closed in the same second, and not
/// closed later by a restart of the same step. A restart on another step of
/// the same card does not count: its `from_state` is different, and a claim
/// of any role between the two events keeps the earlier claim.
fn open_claim_at(
    conn: &Connection,
    column: &str,
    id: &str,
    detail: &str,
    from_state: &str,
) -> Result<Option<String>> {
    let column = match column {
        "item_id" | "job_id" => column,
        _ => return Err(Error::Invalid("claim scope".into())),
    };
    let sql = format!(
        "SELECT MAX(e.at) FROM events e
         WHERE e.{column} = ?1 AND e.kind = 'claim' AND e.detail = ?2
           AND NOT EXISTS (
             SELECT 1 FROM events r
             WHERE r.{column} = e.{column} AND r.kind = 'release' AND r.at = e.at
           )
           AND NOT EXISTS (
             SELECT 1 FROM events r
             WHERE r.{column} = e.{column}
               AND r.kind = 'release'
               AND r.detail = 'restart'
               AND r.from_state = ?3
               AND (r.at > e.at OR (r.at = e.at AND r.id > e.id))
               AND NOT EXISTS (
                 SELECT 1 FROM events c
                 WHERE c.{column} = e.{column}
                   AND c.kind = 'claim'
                   AND (c.at > e.at OR (c.at = e.at AND c.id > e.id))
                   AND (c.at < r.at OR (c.at = r.at AND c.id < r.id))
               )
           )"
    );
    let at = conn.query_row(&sql, params![id, detail, from_state], |row| {
        row.get::<_, Option<String>>(0)
    })?;
    Ok(at)
}

fn restart_from_state(detail: &str) -> &'static str {
    match detail {
        "plan" => "planning",
        "revise" => "revising",
        "prepare" => "preparing",
        "apply" => "applying",
        "implement" => "implementing",
        "review" => "in_review",
        "resolve" | "resolve_review" => "merge_conflict",
        _ => "",
    }
}

/// A restart released this step and nothing has claimed it since.
fn pending_restart(conn: &Connection, id: &str, from_state: &str, detail: &str) -> Result<bool> {
    let found: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM events r
             WHERE r.item_id = ?1
               AND r.kind = 'release'
               AND r.detail = 'restart'
               AND r.from_state = ?2
               AND NOT EXISTS (
                 SELECT 1 FROM events c
                 WHERE c.item_id = r.item_id
                   AND c.kind = 'claim'
                   AND c.detail = ?3
                   AND (c.at > r.at OR (c.at = r.at AND c.id > r.id))
               )
             LIMIT 1",
            params![id, from_state, detail],
            |row| row.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

fn later_at(left: Option<String>, right: Option<String>) -> Option<String> {
    match (left, right) {
        (Some(left), Some(right)) => Some(if left > right { left } else { right }),
        (Some(left), None) => Some(left),
        (None, Some(right)) => Some(right),
        (None, None) => None,
    }
}

fn start_auto(shared: &Arc<Shared>, target: Target, id: &str, role: state::Role) {
    let adapter = {
        let Ok(conn) = lock_db(&shared.db) else {
            return;
        };
        state::worker_adapter(&conn, target == Target::Job, id)
    };
    let adapter = match adapter {
        Ok(card) => shared
            .config
            .action_adapter(&card, role.as_str())
            .to_string(),
        Err(err) => {
            record_handoff_failure(shared, target, id, role, &err);
            return;
        }
    };
    let ready = if adapter == "claude" {
        crate::herdr::ensure_herdr_on_path()
            .and_then(|_| claude::ensure_claude_on_path())
            .map(|_| ())
    } else {
        grok::ensure_grok_on_path().map(|_| ())
    };
    if let Err(err) = ready {
        record_handoff_failure(shared, target, id, role, &err);
        return;
    }
    let input = claim::ClaimInput {
        role,
        adapter: Some(adapter.clone()),
        worker_id: None,
        pid: None,
    };
    match claim::claim_and_prepare_at(
        &shared.db,
        target,
        id,
        &input,
        &shared.config.data_dir,
        &shared.config.work_root,
    ) {
        Ok(prepared) if adapter == "claude" => launch_claude(Arc::clone(shared), &prepared),
        Ok(prepared) => {
            let cohort = grok_cohort(shared, &prepared);
            launch_grok(Arc::clone(shared), &prepared, cohort)
        }
        Err(err) => record_handoff_failure(shared, target, id, role, &err),
    }
}

/// A handoff that never claimed the job still has to stay stopped. The lease
/// cap is the exception: the sweep tries again when a slot frees.
fn record_handoff_failure(
    shared: &Shared,
    target: Target,
    id: &str,
    role: state::Role,
    err: &Error,
) {
    let logged = with_trust_repo(&err.to_string(), item_repo(shared, target, id).as_deref());
    note_log(
        &shared.config.data_dir,
        id,
        &format!("auto {}: {logged}", role.as_str()),
    );
    if target != Target::Job || role != state::Role::Implement {
        return;
    }
    if err.to_string().contains("lease cap") {
        return;
    }
    let Ok(mut conn) = lock_db(&shared.db) else {
        return;
    };
    if let Err(record) = state::note_implement_failure(&mut conn, id, &err.to_string()) {
        note_log(
            &shared.config.data_dir,
            id,
            &format!("auto {}: {record}", role.as_str()),
        );
    }
}

struct LostSession {
    target: Target,
    id: String,
    item_id: String,
    token: String,
    role: state::Role,
    claude: bool,
    job_worktree: Option<String>,
    permission_mode: Option<String>,
    plan_json: Option<String>,
}

/// Pid-less Claude and Grok leases the daemon opened. `expired_only` is the
/// timer: a live waiter is still renewing, so only an expired Claude lease
/// is touched. Startup passes false and also picks up a lease that has not
/// expired yet. `keel claim` uses another worker prefix and is left leased.
fn recover_lost_sessions(shared: &Arc<Shared>, expired_only: bool) {
    let rows = {
        let Ok(conn) = lock_db(&shared.db) else {
            return;
        };
        match lost_sessions(&conn, expired_only) {
            Ok(rows) => rows,
            Err(err) => {
                note_log(
                    &shared.config.data_dir,
                    "daemon",
                    &format!("recover: {err}"),
                );
                return;
            }
        }
    };
    for row in rows {
        recover_one(shared, row);
    }
}

fn lost_sessions(conn: &Connection, expired_only: bool) -> Result<Vec<LostSession>> {
    let expired = if expired_only { 1 } else { 0 };
    let mut stmt = conn.prepare(
        "SELECT kind, id, item_id, claim_token, claim_role, claim_worker,
                worktree, permission_mode, plan_json
         FROM (
            SELECT 'item' AS kind, i.id AS id, i.id AS item_id,
                   i.claim_token AS claim_token, i.claim_role AS claim_role,
                   i.claim_worker AS claim_worker, NULL AS worktree,
                   NULL AS permission_mode, i.plan_json AS plan_json
            FROM items i
            WHERE i.claim_token IS NOT NULL
              AND i.claim_pid IS NULL
              AND i.claim_external = 0
              AND i.claim_role IS NOT NULL
              AND (i.claim_worker LIKE 'claude:%' OR i.claim_worker LIKE 'grok:%')
              AND (?1 = 0 OR (
                    i.claim_worker LIKE 'claude:%'
                    AND i.lease_until IS NOT NULL
                    AND i.lease_until <= strftime('%Y-%m-%dT%H:%M:%SZ','now')
                  ))
            UNION ALL
            SELECT 'job', j.id, j.item_id, j.claim_token, j.claim_role,
                   j.claim_worker, j.worktree, j.permission_mode, i.plan_json
            FROM jobs j
            JOIN items i ON i.id = j.item_id
            WHERE j.claim_token IS NOT NULL
              AND j.claim_pid IS NULL
              AND j.claim_external = 0
              AND j.claim_role IS NOT NULL
              AND (j.claim_worker LIKE 'claude:%' OR j.claim_worker LIKE 'grok:%')
              AND (?1 = 0 OR (
                    j.claim_worker LIKE 'claude:%'
                    AND j.lease_until IS NOT NULL
                    AND j.lease_until <= strftime('%Y-%m-%dT%H:%M:%SZ','now')
                  ))
         )
         ORDER BY kind, id",
    )?;
    let rows = stmt.query_map(params![expired], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, String>(5)?,
            row.get::<_, Option<String>>(6)?,
            row.get::<_, Option<String>>(7)?,
            row.get::<_, Option<String>>(8)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (kind, id, item_id, token, role, worker, worktree, mode, plan_json) = row?;
        let Ok(role) = state::Role::parse(&role) else {
            continue;
        };
        out.push(LostSession {
            target: if kind == "job" {
                Target::Job
            } else {
                Target::Item
            },
            id,
            item_id,
            token,
            role,
            claude: worker.starts_with("claude:"),
            job_worktree: worktree,
            permission_mode: mode,
            plan_json,
        });
    }
    Ok(out)
}

fn recover_one(shared: &Arc<Shared>, row: LostSession) {
    let path = claim::result_path(&shared.config.data_dir, &row.id, row.role);
    match claude::read_result(&path) {
        Ok(Some(text)) => {
            note_log(
                &shared.config.data_dir,
                &row.id,
                &format!("recover {}: submit saved result", row.role.as_str()),
            );
            submit_saved_result(shared, &row, text);
            return;
        }
        Ok(None) => {}
        Err(err) => {
            note_log(
                &shared.config.data_dir,
                &row.id,
                &format!("recover result: {err}"),
            );
            return;
        }
    }
    if !row.claude {
        restart_step(shared, &row);
        return;
    }
    let herdr_bin = match crate::herdr::ensure_herdr_on_path() {
        Ok(bin) => bin,
        Err(err) => {
            note_log(&shared.config.data_dir, &row.id, &format!("recover: {err}"));
            return;
        }
    };
    let mode = match session_mode(&row) {
        Ok(mode) => mode,
        Err(err) => {
            note_log(&shared.config.data_dir, &row.id, &format!("recover: {err}"));
            return;
        }
    };
    let agent = crate::herdr::agent_name(&row.item_id, &claude::session_suffix(row.role, &mode));
    match crate::herdr::agent_presence(&herdr_bin, &agent) {
        Ok(crate::herdr::AgentPresence::Busy) => {
            note_log(
                &shared.config.data_dir,
                &row.id,
                &format!("recover {}: resume session", row.role.as_str()),
            );
            resume_session(Arc::clone(shared), row, herdr_bin, agent);
        }
        Ok(crate::herdr::AgentPresence::Absent | crate::herdr::AgentPresence::Finished) => {
            restart_step(shared, &row);
        }
        Err(err) => note_log(&shared.config.data_dir, &row.id, &format!("recover: {err}")),
    }
}

fn session_mode(row: &LostSession) -> Result<String> {
    if let Some(mode) = row
        .permission_mode
        .as_deref()
        .filter(|mode| !mode.is_empty())
    {
        return Ok(mode.to_string());
    }
    claude::mode_from_plan(row.role, row.plan_json.as_deref())
}

fn submit_saved_result(shared: &Arc<Shared>, row: &LostSession, text: String) {
    let worktree = session_dir(&shared.config, row);
    let shared = Arc::clone(shared);
    let target = row.target;
    let id = row.id.clone();
    let role = row.role;
    let token = row.token.clone();
    let adapter = if row.claude { "claude" } else { "grok" };
    thread::spawn(move || {
        let expected = worktree
            .as_ref()
            .and_then(|path| crate::git::rev_parse(path, "HEAD").ok());
        let launch = WorkerLaunch {
            adapter,
            target,
            id,
            role,
            token,
            worktree,
            cohort: Vec::new(),
        };
        finish_worker(&shared, &launch, expected.as_deref(), Ok(Some(text)));
    });
}

fn resume_session(shared: Arc<Shared>, row: LostSession, herdr_bin: PathBuf, agent: String) {
    let output = claim::result_path(&shared.config.data_dir, &row.id, row.role);
    let worktree = session_dir(&shared.config, &row);
    thread::spawn(move || {
        let expected = worktree
            .as_ref()
            .and_then(|path| crate::git::rev_parse(path, "HEAD").ok());
        let launch = WorkerLaunch {
            adapter: "claude",
            target: row.target,
            id: row.id.clone(),
            role: row.role,
            token: row.token.clone(),
            worktree,
            cohort: Vec::new(),
        };
        let result = claude::watch(
            &shared.db, row.target, &row.id, &row.token, &herdr_bin, &agent, &output,
        );
        finish_worker(&shared, &launch, expected.as_deref(), result);
    });
}

fn restart_step(shared: &Arc<Shared>, row: &LostSession) {
    if let Err(err) = claim::release_at(
        &shared.db,
        row.target,
        &row.id,
        state::Release::restart(),
        &shared.config.data_dir,
        &shared.config.work_root,
    ) {
        note_log(
            &shared.config.data_dir,
            &row.id,
            &format!("recover release: {err}"),
        );
        return;
    }
    note_log(
        &shared.config.data_dir,
        &row.id,
        &format!("recover {}: restart", row.role.as_str()),
    );
    start_auto(shared, row.target, &row.id, row.role);
}

fn session_dir(config: &Config, row: &LostSession) -> Option<PathBuf> {
    if let Some(path) = row.job_worktree.as_deref().filter(|path| !path.is_empty()) {
        let path = PathBuf::from(path);
        if path.is_dir() {
            return Some(path);
        }
    }
    let scratch = crate::config::scratch_dir(&config.work_root)
        .join(&row.item_id)
        .join(row.role.as_str());
    if scratch.is_dir() {
        return Some(scratch);
    }
    for slot in session_slots(&row.id, row.role) {
        let path =
            crate::config::worktree_slot(&config.data_dir, &config.work_root, &row.item_id, &slot);
        if path.is_dir() {
            return Some(path);
        }
    }
    None
}

fn session_slots(id: &str, role: state::Role) -> Vec<String> {
    match role {
        state::Role::Plan => vec!["plan".into()],
        state::Role::Revise => vec!["revise".into()],
        state::Role::Implement => vec![id.into()],
        state::Role::Review => vec![format!("{id}-review")],
        state::Role::Resolve | state::Role::ResolveReview => {
            vec!["integrate".into(), "pr".into()]
        }
        state::Role::Prepare | state::Role::Apply => Vec::new(),
    }
}

fn launch_claude(shared: Arc<Shared>, prepared: &claim::Prepared) {
    let launch = claude::Launch {
        target: prepared.target,
        id: prepared.id.clone(),
        item_id: prepared.item_id.clone(),
        role: prepared.claim.role,
        token: prepared.claim.token.clone(),
        worktree: prepared.worktree.clone(),
        prompt_path: prepared.prompt_path.clone(),
    };
    thread::spawn(move || {
        let expected = launch
            .worktree
            .as_ref()
            .and_then(|path| crate::git::rev_parse(path, "HEAD").ok());
        let held = WorkerLaunch::from_claude(&launch);
        let result = claude::execute(&shared.db, &shared.config.data_dir, &launch);
        finish_worker(
            &shared,
            &held,
            expected.as_deref(),
            result.map(|done| done.output),
        );
    });
}

fn grok_cohort(shared: &Shared, prepared: &claim::Prepared) -> Vec<HeldLeaf> {
    if prepared.claim.role == state::Role::Implement {
        claim_parallel_leaves(shared, prepared)
    } else {
        Vec::new()
    }
}

fn launch_grok(shared: Arc<Shared>, prepared: &claim::Prepared, cohort: Vec<HeldLeaf>) {
    let resume_session = {
        let conn = lock_db(&shared.db).ok();
        conn.and_then(|conn| {
            state::item_grok_session(&conn, &prepared.item_id)
                .ok()
                .flatten()
        })
    };
    let launch = grok::Launch {
        target: prepared.target,
        id: prepared.id.clone(),
        item_id: prepared.item_id.clone(),
        role: prepared.claim.role,
        token: prepared.claim.token.clone(),
        worktree: prepared.worktree.clone(),
        prompt_path: prepared.prompt_path.clone(),
        resume_session,
        cohort: cohort
            .iter()
            .map(|leaf| grok::CohortMember {
                id: leaf.id.clone(),
                token: leaf.token.clone(),
            })
            .collect(),
    };
    thread::spawn(move || {
        let expected = launch
            .worktree
            .as_ref()
            .and_then(|path| crate::git::rev_parse(path, "HEAD").ok());
        let mut held = WorkerLaunch::from_grok(&launch);
        held.cohort = cohort;
        let result = grok::execute(&shared.db, &shared.config.data_dir, &launch);
        finish_worker(
            &shared,
            &held,
            expected.as_deref(),
            result.map(|done| done.output),
        );
    });
}

/// Ready leaves of this card, claimed by the implement process that is about
/// to start. A container is not a leaf. The lease cap stops the batch.
fn claim_parallel_leaves(shared: &Shared, primary: &claim::Prepared) -> Vec<HeldLeaf> {
    let Some(primary_tree) = primary.worktree.as_ref() else {
        return Vec::new();
    };
    let ids = {
        let Ok(conn) = lock_db(&shared.db) else {
            return Vec::new();
        };
        // A findings or manual job writes its own result. It does not share a
        // code batch, whose prompt tells every leaf to commit.
        let primary_kind: String = conn
            .query_row(
                "SELECT COALESCE(kind, 'code') FROM jobs WHERE id = ?1",
                params![primary.id],
                |row| row.get(0),
            )
            .unwrap_or_else(|_| "code".into());
        if primary_kind != "code" {
            return Vec::new();
        }
        let mut stmt = match conn.prepare(
            "SELECT id FROM jobs
             WHERE item_id = ?1 AND id != ?2 AND state = 'queued' AND claim_token IS NULL
               AND COALESCE(blocked_reason, '') = ''
               AND COALESCE(kind, 'code') = 'code'
               AND NOT EXISTS (SELECT 1 FROM jobs c WHERE c.parent_job_id = jobs.id)
             ORDER BY ord, id",
        ) {
            Ok(stmt) => stmt,
            Err(err) => {
                note_log(
                    &shared.config.data_dir,
                    &primary.item_id,
                    &format!("parallel leaves: {err}"),
                );
                return Vec::new();
            }
        };
        let rows = match stmt.query_map(params![primary.item_id, primary.id], |row| {
            row.get::<_, String>(0)
        }) {
            Ok(rows) => rows,
            Err(err) => {
                note_log(
                    &shared.config.data_dir,
                    &primary.item_id,
                    &format!("parallel leaves: {err}"),
                );
                return Vec::new();
            }
        };
        rows.flatten().collect::<Vec<_>>()
    };
    let mut held = Vec::new();
    let input = claim::ClaimInput {
        role: state::Role::Implement,
        adapter: Some("grok".into()),
        worker_id: None,
        pid: None,
    };
    for id in ids {
        match claim::claim_and_prepare_at(
            &shared.db,
            Target::Job,
            &id,
            &input,
            &shared.config.data_dir,
            &shared.config.work_root,
        ) {
            Ok(prepared) => held.push(HeldLeaf::from_prepared(prepared)),
            Err(err) if err.to_string().contains("lease cap") => {
                note_log(
                    &shared.config.data_dir,
                    &primary.item_id,
                    &format!("parallel leaves: {err}"),
                );
                break;
            }
            Err(err) => note_log(
                &shared.config.data_dir,
                &id,
                &format!("parallel leaves: {err}"),
            ),
        }
    }
    if held.is_empty() {
        return held;
    }
    let listed = {
        let Ok(conn) = lock_db(&shared.db) else {
            release_parallel(shared, &held);
            return Vec::new();
        };
        let mut leaves = match parallel_leaf(&conn, &primary.id, primary_tree) {
            Ok(leaf) => vec![leaf],
            Err(err) => {
                note_log(
                    &shared.config.data_dir,
                    &primary.item_id,
                    &format!("parallel leaves: {err}"),
                );
                release_parallel(shared, &held);
                return Vec::new();
            }
        };
        for leaf in &held {
            let Some(path) = leaf.worktree.as_ref() else {
                continue;
            };
            match parallel_leaf(&conn, &leaf.id, path) {
                Ok(row) => leaves.push(row),
                Err(err) => {
                    note_log(
                        &shared.config.data_dir,
                        &leaf.id,
                        &format!("parallel leaves: {err}"),
                    );
                    release_parallel(shared, &held);
                    return Vec::new();
                }
            }
        }
        leaves
    };
    if let Err(err) = claim::note_parallel_leaves(&primary.prompt_path, &listed) {
        note_log(
            &shared.config.data_dir,
            &primary.item_id,
            &format!("parallel leaves: {err}"),
        );
        release_parallel(shared, &held);
        return Vec::new();
    }
    held
}

fn parallel_leaf(conn: &Connection, id: &str, worktree: &Path) -> Result<claim::ParallelLeaf> {
    let (title, acceptance, branch, base_sha) = conn.query_row(
        "SELECT title, acceptance, branch, base_sha FROM jobs WHERE id = ?1",
        params![id],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        },
    )?;
    let branch = branch.unwrap_or_default();
    let base_sha = base_sha.unwrap_or_default();
    if branch.is_empty() || base_sha.is_empty() {
        return Err(Error::Invalid(format!(
            "parallel leaf {id} has no branch or base"
        )));
    }
    let worktree = worktree
        .to_str()
        .ok_or_else(|| Error::Invalid("worktree path is not utf-8".into()))?
        .to_string();
    Ok(claim::ParallelLeaf {
        id: id.to_string(),
        title,
        acceptance,
        branch,
        worktree,
        base_sha,
    })
}

fn release_parallel(shared: &Shared, held: &[HeldLeaf]) {
    for leaf in held {
        if let Err(err) = claim::release_at(
            &shared.db,
            Target::Job,
            &leaf.id,
            state::Release::human(),
            &shared.config.data_dir,
            &shared.config.work_root,
        ) {
            note_log(
                &shared.config.data_dir,
                &leaf.id,
                &format!("parallel leaves: {err}"),
            );
        }
    }
}

struct HeldLeaf {
    id: String,
    token: String,
    worktree: Option<PathBuf>,
}

impl HeldLeaf {
    fn from_prepared(prepared: claim::Prepared) -> Self {
        Self {
            id: prepared.id,
            token: prepared.claim.token,
            worktree: prepared.worktree,
        }
    }

    fn as_worker(&self) -> WorkerLaunch {
        WorkerLaunch {
            adapter: "grok",
            target: Target::Job,
            id: self.id.clone(),
            role: state::Role::Implement,
            token: self.token.clone(),
            worktree: self.worktree.clone(),
            cohort: Vec::new(),
        }
    }
}

fn board_message_route(path: &str) -> Option<(&str, &str, &str)> {
    let rest = path.strip_prefix("/i/")?;
    let mut parts = rest.split('/');
    let item_id = parts.next()?;
    if parts.next() != Some("messages") {
        return None;
    }
    let message_id = parts.next()?;
    let action = parts.next()?;
    if parts.next().is_some() || !matches!(action, "send" | "discard") {
        return None;
    }
    if !render::safe_id(item_id) || !render::safe_id(message_id) {
        return None;
    }
    Some((item_id, message_id, action))
}

fn v1_message_route(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix("/v1/messages/")?;
    let mut parts = rest.split('/');
    let id = parts.next()?;
    let action = parts.next()?;
    if parts.next().is_some() || !render::safe_id(id) || !matches!(action, "send" | "discard") {
        return None;
    }
    Some((id, action))
}

fn board_compose(shared: &Shared, item_id: &str, req: &Request) -> Response {
    let text = match form_field(&req.body, "text") {
        Ok(text) => text,
        Err(err) => return board_fail(err),
    };
    match act_compose(shared, item_id, &text, None) {
        Ok(done) => see_other(&format!("/i/{}/card", done.id)),
        Err(err) => board_fail(err),
    }
}

fn board_send_message(shared: &Shared, item_id: &str, message_id: &str, req: &Request) -> Response {
    let text = match form_field(&req.body, "text") {
        Ok(text) => text,
        Err(err) => return board_fail(err),
    };
    match act_send(shared, item_id, message_id, &text) {
        Ok(done) => see_other(&format!("/i/{}/card", done.id)),
        Err(err) => board_fail(err),
    }
}

fn board_discard_message(shared: &Shared, item_id: &str, message_id: &str) -> Response {
    match act_discard(shared, item_id, message_id) {
        Ok(done) => see_other(&format!("/i/{}/card", done.id)),
        Err(err) => board_fail(err),
    }
}

fn message_action(shared: &Shared, id: &str, action: &str, req: &Request) -> Response {
    match action {
        "send" => {
            let text = json_optional_str(&req.body, "text");
            match text {
                Err(err) => fail(err),
                Ok(text) => match perform_send(shared, id, text.as_deref()) {
                    Ok(item_id) => {
                        let _ = publish_card(shared, &item_id);
                        Response::json(
                            200,
                            json!({ "id": id, "item_id": item_id, "state": "queued" }),
                        )
                    }
                    Err(err) => fail(err),
                },
            }
        }
        "discard" => match perform_discard(shared, id) {
            Ok(item_id) => {
                let _ = publish_card(shared, &item_id);
                Response::json(
                    200,
                    json!({ "id": id, "item_id": item_id, "state": "discarded" }),
                )
            }
            Err(err) => fail(err),
        },
        _ => missing(action),
    }
}

fn message_create_response(shared: &Shared, item_id: &str, req: &Request) -> Response {
    let value: serde_json::Value = match serde_json::from_slice(&req.body) {
        Ok(value) => value,
        Err(_) => return fail(Error::Invalid("message is not JSON".into())),
    };
    let text = value
        .get("text")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let target_json = match value.get("to") {
        None | Some(serde_json::Value::Null) => None,
        Some(target) => match crate::teams::parse_reply_to(target) {
            Ok(parsed) => Some(crate::teams::target_json(&parsed)),
            Err(err) => return fail(err),
        },
    };
    let mentions = match draft_mentions(&value) {
        Ok(mentions) => mentions,
        Err(err) => return fail(err),
    };
    match create_draft(shared, item_id, text, target_json, mentions) {
        Ok(id) => Response::json(
            200,
            json!({ "id": id, "item_id": item_id, "state": "draft" }),
        ),
        Err(err) => fail(err),
    }
}

fn json_optional_str(body: &[u8], key: &str) -> Result<Option<String>> {
    if body.is_empty() {
        return Ok(None);
    }
    let value: serde_json::Value =
        serde_json::from_slice(body).map_err(|_| Error::Invalid("message is not JSON".into()))?;
    match value.get(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(Error::Invalid(format!("{key} must be a string"))),
    }
}

fn draft_mentions(value: &serde_json::Value) -> Result<Vec<(String, String)>> {
    let mention_id = value
        .get("mention_id")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty());
    let mention_name = value
        .get("mention_name")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty());
    let listed = match value.get("mentions") {
        None | Some(serde_json::Value::Null) => false,
        Some(_) => true,
    };
    if listed && (mention_id.is_some() || mention_name.is_some()) {
        return Err(Error::Invalid(
            "use mentions, or mention_id and mention_name, not both".into(),
        ));
    }
    if listed {
        let entries = value
            .get("mentions")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| Error::Invalid("mentions must be an array".into()))?;
        let mut mentions = Vec::with_capacity(entries.len());
        for entry in entries {
            let mention = entry
                .as_object()
                .ok_or_else(|| Error::Invalid("mention must be an object".into()))?;
            let id = mention
                .get("id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let name = mention
                .get("name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            crate::teams::mention_entra(&id, &name)?;
            crate::teams::push_mention(&mut mentions, id, name)?;
        }
        return Ok(mentions);
    }
    match (mention_id, mention_name) {
        (None, None) => Ok(Vec::new()),
        (Some(id), Some(name)) => {
            crate::teams::mention_pair(id, name)?;
            Ok(vec![(id.to_string(), name.to_string())])
        }
        _ => Err(Error::Invalid("mention needs an id and a name".into())),
    }
}

fn create_draft(
    shared: &Shared,
    item_id: &str,
    text: &str,
    target_json: Option<String>,
    mentions: Vec<(String, String)>,
) -> Result<String> {
    let mut conn = lock_db(&shared.db)?;
    state::create_message(
        &mut conn,
        item_id,
        state::NewMessage {
            text: text.to_string(),
            target_json,
            mentions,
        },
    )
}

fn perform_send(shared: &Shared, message_id: &str, text: Option<&str>) -> Result<String> {
    let Some(teams) = shared.config.teams.clone().filter(|teams| teams.enabled) else {
        return Err(Error::Invalid("Teams sending is off.".into()));
    };
    let prepared = {
        let conn = lock_db(&shared.db)?;
        state::prepare_send(&conn, message_id, text)?
    };
    crate::teams::write_outbox(&teams.outbox, &prepared.file_name, &prepared.document)?;
    let mut conn = lock_db(&shared.db)?;
    match state::commit_send(&mut conn, message_id, &prepared) {
        Ok(item_id) => Ok(item_id),
        Err(err) => {
            if state::is_stuck_block(&err) {
                let _ = fs::remove_file(teams.outbox.join(&prepared.file_name));
            }
            Err(err)
        }
    }
}

fn perform_discard(shared: &Shared, message_id: &str) -> Result<String> {
    let mut conn = lock_db(&shared.db)?;
    state::discard_message(&mut conn, message_id)
}

fn sweep_messages(shared: &Shared) {
    let Some(teams) = shared.config.teams.clone().filter(|teams| teams.enabled) else {
        return;
    };
    let changed = {
        let mut conn = match lock_db(&shared.db) {
            Ok(conn) => conn,
            Err(err) => {
                eprintln!("keel: message sweep: {err}");
                return;
            }
        };
        match state::sweep_delivery(&mut conn, &teams.outbox, teams.stuck_after) {
            Ok(ids) => ids,
            Err(err) => {
                eprintln!("keel: message sweep: {err}");
                return;
            }
        }
    };
    for id in changed {
        let _ = publish_card(shared, &id);
    }
}

fn board_fail(err: Error) -> Response {
    board_message(http::status_code(&err), &err.to_string())
}

fn board_message(status: u16, message: &str) -> Response {
    let mut response = Response::html(format!(
        "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>board</title></head><body><p>{}</p><p><a href=\"/board\">board</a></p></body></html>",
        render::escape(message)
    ));
    response.status = status;
    response
}

fn form_values(body: &[u8], name: &str) -> Vec<String> {
    let Ok(text) = std::str::from_utf8(body) else {
        return Vec::new();
    };
    let mut values = Vec::new();
    for pair in text.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if decode_form(key).ok().as_deref() == Some(name) {
            if let Ok(decoded) = decode_form(value) {
                let decoded = decoded.trim().to_string();
                if !decoded.is_empty() {
                    values.push(decoded);
                }
            }
        }
    }
    values
}

fn form_optional(body: &[u8], name: &str) -> Result<String> {
    match form_field(body, name) {
        Ok(value) => Ok(value),
        Err(Error::Invalid(message)) if message == format!("{name} is required") => {
            Ok(String::new())
        }
        Err(err) => Err(err),
    }
}

fn form_field(body: &[u8], name: &str) -> Result<String> {
    let text = std::str::from_utf8(body).map_err(|_| Error::Invalid("form is not utf-8".into()))?;
    for pair in text.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if decode_form(key)? == name {
            return decode_form(value);
        }
    }
    Err(Error::Invalid(format!("{name} is required")))
}

fn decode_form(raw: &str) -> Result<String> {
    let mut out = Vec::new();
    let bytes = raw.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => out.push(b' '),
            b'%' if index + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3])
                    .ok()
                    .and_then(|text| u8::from_str_radix(text, 16).ok());
                let Some(byte) = hex else {
                    return Err(Error::Invalid("form escape is invalid".into()));
                };
                out.push(byte);
                index += 3;
                continue;
            }
            b'%' => return Err(Error::Invalid("form escape is invalid".into())),
            byte => out.push(byte),
        }
        index += 1;
    }
    String::from_utf8(out).map_err(|_| Error::Invalid("form is not utf-8".into()))
}

fn method_not_allowed(allow: &str) -> Response {
    let mut response = http::error_response(405, &Error::Invalid("method not allowed".into()));
    response.extra.push(("Allow".into(), allow.into()));
    response
}

fn missing(id: &str) -> Response {
    http::error_response(404, &Error::NotFound(id.to_string()))
}

fn spawn_and_attach(
    shared: &Shared,
    id: &str,
    token: &str,
    worktree: Option<&Path>,
) -> std::result::Result<(), proc::SpawnFailure> {
    let marker = match worktree {
        Some(path) => path.join(proc::GRANDCHILD_FILE),
        None => shared
            .config
            .data_dir
            .join("spawns")
            .join(id)
            .join(proc::GRANDCHILD_FILE),
    };
    let spawned = proc::spawn_marker(&marker)?;
    let mut conn = match lock_db(&shared.db) {
        Ok(conn) => conn,
        Err(err) => return Err(proc::kill_unless_empty(spawned.pid, err)),
    };
    if let Err(err) = state::attach_process(
        &mut conn,
        id,
        token,
        spawned.pid,
        spawned.pgid,
        &spawned.starttime,
    ) {
        drop(conn);
        return Err(proc::kill_unless_empty(spawned.pid, err));
    }
    Ok(())
}

/// A live group stays leased. The row goes back to the queue only when the
/// group was never created or `empty_group` already saw it empty.
pub(crate) fn abandon_failed_spawn(
    db: &Mutex<Connection>,
    target: Target,
    id: &str,
    data_dir: &Path,
    work_root: &Path,
    failure: proc::SpawnFailure,
) -> Error {
    if !failure.group_live {
        let _ = claim::release_at(db, target, id, state::Release::human(), data_dir, work_root);
    }
    failure.error
}

fn accept_response(shared: &Shared, id: &str, surface_cli: bool) -> Response {
    if let Err(err) = require_cli(surface_cli) {
        return fail(err);
    }
    let accepted = {
        let mut conn = match lock_db(&shared.db) {
            Ok(conn) => conn,
            Err(err) => return fail(err),
        };
        match state::accept_job(&mut conn, id) {
            Ok(()) => job_view(&conn, id),
            Err(err) => Err(err),
        }
    };
    match accepted {
        Ok((job_state, item_id, item_state)) => Response::json(
            200,
            json!({
                "id": id,
                "state": job_state,
                "item_id": item_id,
                "item_state": item_state,
            }),
        ),
        Err(err) => fail(err),
    }
}

fn reject_response(shared: &Arc<Shared>, id: &str, req: &Request, surface_cli: bool) -> Response {
    if let Err(err) = require_cli(surface_cli) {
        return fail(err);
    }
    let obj = match json_object(&req.body) {
        Ok(obj) => obj,
        Err(err) => return fail(err),
    };
    let text = match required_string(&obj, "text") {
        Ok(text) => text,
        Err(err) => return fail(err),
    };
    let rejected = {
        let mut conn = match lock_db(&shared.db) {
            Ok(conn) => conn,
            Err(err) => return fail(err),
        };
        match state::reject_job(&mut conn, id, &text) {
            Ok(()) => job_view(&conn, id),
            Err(err) => Err(err),
        }
    };
    match rejected {
        Ok((job_state, item_id, item_state)) => {
            maybe_auto_implement(shared, id);
            Response::json(
                200,
                json!({
                    "id": id,
                    "state": job_state,
                    "item_id": item_id,
                    "item_state": item_state,
                }),
            )
        }
        Err(err) => fail(err),
    }
}

fn retry_needs_response(shared: &Arc<Shared>, id: &str, surface_cli: bool) -> Response {
    if let Err(err) = require_cli(surface_cli) {
        return fail(err);
    }
    match act_retry_needs(shared, id) {
        Ok(done) => Response::json(
            200,
            json!({ "id": done.id, "state": done.state, "detail": done.detail }),
        ),
        Err(err) => fail(err),
    }
}

fn retry_response(shared: &Arc<Shared>, id: &str, surface_cli: bool) -> Response {
    if let Err(err) = require_cli(surface_cli) {
        return fail(err);
    }
    let retried = {
        let mut conn = match lock_db(&shared.db) {
            Ok(conn) => conn,
            Err(err) => return fail(err),
        };
        match state::retry_job(&mut conn, id) {
            Ok(()) => job_view(&conn, id),
            Err(err) => Err(err),
        }
    };
    match retried {
        Ok((job_state, item_id, item_state)) => {
            maybe_auto_implement(shared, id);
            Response::json(
                200,
                json!({
                    "id": id,
                    "state": job_state,
                    "item_id": item_id,
                    "item_state": item_state,
                }),
            )
        }
        Err(err) => fail(err),
    }
}

fn merge_response(shared: &Shared, id: &str, req: &Request, surface_cli: bool) -> Response {
    if let Err(err) = require_cli(surface_cli) {
        return fail(err);
    }
    let obj = match json_object_or_empty(&req.body) {
        Ok(obj) => obj,
        Err(err) => return fail(err),
    };
    let cont = match optional_bool(&obj, "continue") {
        Ok(cont) => cont,
        Err(err) => return fail(err),
    };
    let abort = match optional_bool(&obj, "abort") {
        Ok(abort) => abort,
        Err(err) => return fail(err),
    };
    if cont && abort {
        return fail(Error::Invalid("merge cannot continue and abort".into()));
    }
    let mode = if abort {
        crate::git::MergeMode::Abort
    } else if cont {
        crate::git::MergeMode::Continue
    } else {
        crate::git::MergeMode::Plain
    };
    // Git runs outside the SQLite mutex. The flock lives inside merge_local.
    match crate::git::merge_local(
        &shared.db,
        &shared.config.data_dir,
        &shared.config.work_root,
        id,
        mode,
    ) {
        Ok(report) => Response::json(
            200,
            json!({
                "id": report.id,
                "state": report.state,
                "merged_sha": report.merged_sha,
                "integrate_sha": report.integrate_sha,
                "conflict_kind": report.conflict_kind,
                "worktree": report.worktree.display().to_string(),
            }),
        ),
        Err(err) => fail(err),
    }
}

fn job_view(conn: &Connection, id: &str) -> Result<(String, String, String)> {
    conn.query_row(
        "SELECT j.state, i.id, i.state
         FROM jobs j JOIN items i ON i.id = j.item_id
         WHERE j.id = ?1",
        params![id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .optional()?
    .ok_or_else(|| Error::NotFound(id.to_string()))
}

fn ask_response(shared: &Shared, target: Target, id: &str, req: &Request) -> Response {
    let obj = match json_object(&req.body) {
        Ok(obj) => obj,
        Err(err) => return fail(err),
    };
    let question = match obj.get("question") {
        Some(value) => match crate::ask::require_question(value) {
            Ok(text) => text,
            Err(err) => return fail(err),
        },
        None => return fail(Error::Invalid("question is required".into())),
    };
    let item_id = {
        let mut conn = match lock_db(&shared.db) {
            Ok(conn) => conn,
            Err(err) => return fail(err),
        };
        match state::record_question(&mut conn, target == Target::Job, id, &question) {
            Ok(item_id) => item_id,
            Err(err) => return fail(err),
        }
    };
    if let Err(err) = publish_card(shared, &item_id) {
        eprintln!("keel: card {item_id} not published: {err}");
    }
    Response::json(200, json!({ "id": id, "ok": true }))
}

fn answer_response(shared: &Shared, target: Target, id: &str, req: &Request) -> Response {
    let obj = match json_object(&req.body) {
        Ok(obj) => obj,
        Err(err) => return fail(err),
    };
    let answer = match crate::ask::answer_from_json(&obj) {
        Ok(answer) => answer,
        Err(err) => return fail(err),
    };
    match deliver_answer(shared, target == Target::Job, id, &answer) {
        Ok(()) => Response::json(200, json!({ "id": id, "ok": true })),
        Err(err) => fail(err),
    }
}

fn board_answer(shared: &Shared, id: &str, req: &Request) -> Response {
    let hold = {
        let conn = match lock_db(&shared.db) {
            Ok(conn) => conn,
            Err(err) => return board_fail(err),
        };
        match state::question_hold(&conn, false, id) {
            Ok(hold) => hold,
            Err(err) => return board_fail(err),
        }
    };
    let question = match crate::ask::stored_question(Some(&hold.question)) {
        Some(question) => question,
        None => return board_fail(Error::Invalid("question is not readable".into())),
    };
    let parts = question
        .get("questions")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let mut picks = Vec::new();
    let mut others = Vec::new();
    for index in 0..parts {
        picks.push(form_values(&req.body, &format!("q{index}")));
        others.push(match form_optional(&req.body, &format!("other{index}")) {
            Ok(text) => text,
            Err(err) => return board_fail(err),
        });
    }
    let notes = match form_optional(&req.body, "notes") {
        Ok(text) => text,
        Err(err) => return board_fail(err),
    };
    let answer = crate::ask::AnswerIn {
        picks,
        others,
        notes,
    };
    match deliver_answer(shared, false, id, &answer) {
        Ok(()) => see_other(&format!("/i/{id}/card")),
        Err(err) => board_fail(err),
    }
}

fn deliver_answer(
    shared: &Shared,
    on_job: bool,
    id: &str,
    answer: &crate::ask::AnswerIn,
) -> Result<()> {
    let hold = {
        let conn = lock_db(&shared.db)?;
        state::question_hold(&conn, on_job, id)?
    };
    let question = crate::ask::stored_question(Some(&hold.question))
        .ok_or_else(|| Error::Invalid("question is not readable".into()))?;
    let text = crate::ask::format_answer(&question, answer)?;
    let mode = hold
        .permission_mode
        .as_deref()
        .filter(|mode| !mode.is_empty())
        .unwrap_or("auto");
    let agent = crate::herdr::agent_name(&hold.item_id, &claude::session_suffix(hold.role, mode));
    let bin = crate::herdr::ensure_herdr_on_path()?;
    crate::herdr::prompt_settled(&bin, &shared.config.data_dir, &agent, &text)?;
    {
        let mut conn = lock_db(&shared.db)?;
        state::clear_answered(&mut conn, &hold)?;
    }
    if let Err(err) = publish_card(shared, &hold.item_id) {
        eprintln!("keel: card {} not published: {err}", hold.item_id);
    }
    Ok(())
}

/// Claimed Claude panes. A blocked pane with no stored question leaves its text
/// on the card. A question, or a pane that is not blocked, clears that text.
fn sweep_pane_wait(shared: &Shared) {
    let watches = {
        let Ok(conn) = lock_db(&shared.db) else {
            return;
        };
        match state::pane_watches(&conn) {
            Ok(watches) => watches,
            Err(_) => return,
        }
    };
    if watches.is_empty() {
        return;
    }
    let Ok(bin) = crate::herdr::ensure_herdr_on_path() else {
        return;
    };
    for watch in watches {
        let agent = crate::herdr::agent_name(
            &watch.item_id,
            &claude::session_suffix(watch.role, &watch.mode),
        );
        let Ok(snap) = crate::herdr::agent_snap(&bin, &agent) else {
            continue;
        };
        let write = if snap.absent {
            crate::ask::PaneWrite::Clear
        } else if snap.blocked && !watch.has_question {
            match snap.pane_id.as_deref() {
                Some(pane) => match crate::herdr::pane_text(&bin, pane, 40) {
                    Ok(text) => {
                        let note = crate::ask::pane_note(pane, &text);
                        let Ok(mut conn) = lock_db(&shared.db) else {
                            continue;
                        };
                        let _ = state::note_pane(&mut conn, &watch.item_id, Some(&note));
                        continue;
                    }
                    Err(_) => crate::ask::PaneWrite::Leave,
                },
                None => crate::ask::PaneWrite::Leave,
            }
        } else {
            crate::ask::pane_write(snap.blocked, watch.has_question, false)
        };
        if write == crate::ask::PaneWrite::Clear {
            let Ok(mut conn) = lock_db(&shared.db) else {
                continue;
            };
            let _ = state::note_pane(&mut conn, &watch.item_id, None);
        }
    }
}

fn permit_response(
    shared: &Shared,
    target: Target,
    id: &str,
    req: &Request,
    surface_cli: bool,
) -> Response {
    if let Err(err) = require_cli(surface_cli) {
        return fail(err);
    }
    let obj = match json_object(&req.body) {
        Ok(obj) => obj,
        Err(err) => return fail(err),
    };
    let choice = match required_string(&obj, "choice") {
        Ok(choice) if choice.trim().is_empty() => {
            return fail(Error::Invalid("missing permit choice".into()));
        }
        Ok(choice) => choice,
        Err(err) => return fail(err),
    };
    match grok::answer(&shared.db, target, id, &choice) {
        Ok(result) => Response::json(200, json!({ "id": id, "result": result })),
        Err(err) => fail(err),
    }
}

fn lease_response(shared: &Shared, id: &str) -> Response {
    let conn = match lock_db(&shared.db) {
        Ok(conn) => conn,
        Err(err) => return fail(err),
    };
    let resolved = match claim::resolve_id(&conn, id) {
        Ok(resolved) => resolved,
        Err(err) => return fail(err),
    };
    let mut body = match lease_row(&conn, resolved.target, &resolved.id) {
        Ok(body) => body,
        Err(err) => return fail(err),
    };
    drop(conn);
    if let Some(pending) = grok::pending_public(&resolved.id) {
        body["pending_permit"] = pending;
    }
    if let Some(object) = body.as_object_mut() {
        object.remove("claim_token");
        object.remove("secret");
    }
    Response::json(200, body)
}

fn lease_row(conn: &Connection, target: Target, id: &str) -> Result<Value> {
    match target {
        Target::Job => conn
            .query_row(
                "SELECT state, blocked_reason, pending_permit, claim_token IS NOT NULL, claim_worker,
                        question_json
                 FROM jobs WHERE id = ?1",
                params![id],
                |row| {
                    let pending = row.get::<_, Option<String>>(2)?;
                    let question = row.get::<_, Option<String>>(5)?;
                    Ok(json!({
                        "id": id,
                        "kind": "job",
                        "state": row.get::<_, String>(0)?,
                        "blocked_reason": row.get::<_, Option<String>>(1)?,
                        "pending_permit": parse_permit(&pending),
                        "question": crate::ask::stored_question(question.as_deref()),
                        "claimed": row.get::<_, i64>(3)? != 0,
                        "worker_id": row.get::<_, Option<String>>(4)?,
                    }))
                },
            )
            .optional()?
            .ok_or_else(|| Error::NotFound(id.to_string())),
        Target::Item => conn
            .query_row(
                "SELECT state, claim_token IS NOT NULL, claim_worker, question_json
                 FROM items WHERE id = ?1",
                params![id],
                |row| {
                    let question = row.get::<_, Option<String>>(3)?;
                    Ok(json!({
                        "id": id,
                        "kind": "item",
                        "state": row.get::<_, String>(0)?,
                        "blocked_reason": Value::Null,
                        "pending_permit": Value::Null,
                        "question": crate::ask::stored_question(question.as_deref()),
                        "claimed": row.get::<_, i64>(1)? != 0,
                        "worker_id": row.get::<_, Option<String>>(2)?,
                    }))
                },
            )
            .optional()?
            .ok_or_else(|| Error::NotFound(id.to_string())),
    }
}

fn parse_permit(blob: &Option<String>) -> Value {
    blob.as_deref()
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or(Value::Null)
}

struct WorkerLaunch {
    adapter: &'static str,
    target: Target,
    id: String,
    role: state::Role,
    token: String,
    worktree: Option<PathBuf>,
    /// Sibling leaves implemented by this same process. Empty except implement.
    cohort: Vec<HeldLeaf>,
}

impl WorkerLaunch {
    fn from_grok(launch: &grok::Launch) -> Self {
        Self {
            adapter: "grok",
            target: launch.target,
            id: launch.id.clone(),
            role: launch.role,
            token: launch.token.clone(),
            worktree: launch.worktree.clone(),
            cohort: Vec::new(),
        }
    }

    fn from_claude(launch: &claude::Launch) -> Self {
        Self {
            adapter: "claude",
            target: launch.target,
            id: launch.id.clone(),
            role: launch.role,
            token: launch.token.clone(),
            worktree: launch.worktree.clone(),
            cohort: Vec::new(),
        }
    }
}

fn finish_worker(
    shared: &Arc<Shared>,
    launch: &WorkerLaunch,
    expected_head: Option<&str>,
    result: Result<Option<String>>,
) {
    let failure = result.as_ref().err().map(|err| err.to_string());
    let outcome = match result {
        Ok(output) => apply_outcome(shared, launch, expected_head, output.as_deref()),
        Err(err) => Err(err),
    };
    // A live group still owns every leaf. Settling would clear the lease
    // without stopping the process.
    if outcome.as_ref().err().is_some_and(grok::group_still_live) {
        note_log(
            &shared.config.data_dir,
            &launch.id,
            &format!("{} process group is still live; lease kept", launch.adapter),
        );
        return;
    }
    if launch.role == state::Role::Implement {
        for leaf in &launch.cohort {
            if let Err(err) = settle_implement(shared, &leaf.as_worker(), failure.as_deref(), None)
            {
                note_log(
                    &shared.config.data_dir,
                    &leaf.id,
                    &format!("settle implement: {err}"),
                );
            }
        }
    }
    if outcome.is_ok() && launch.role == state::Role::Implement {
        start_ready_reviews(shared, &launch.id);
    }
    if outcome.is_ok() && launch.role == state::Role::Review {
        settle_review(shared, &launch.id);
        start_ready_reviews(shared, &launch.id);
    }
    if outcome.is_ok()
        && matches!(
            launch.role,
            state::Role::Resolve | state::Role::ResolveReview
        )
    {
        drive_one_conflict(shared, &launch.id);
    }
    if let Err(err) = outcome {
        // A crash after the commit still counts. Local noise is restored first.
        let reason = err.to_string();
        if launch.role == state::Role::Implement {
            match settle_implement(shared, launch, Some(&reason), None) {
                Ok(true) => {
                    start_ready_reviews(shared, &launch.id);
                    return;
                }
                Ok(false) => return,
                Err(settle_err) => note_log(
                    &shared.config.data_dir,
                    &launch.id,
                    &format!("settle implement: {settle_err}"),
                ),
            }
        }
        let _ = abandon_worker(shared, launch, &reason);
    }
}

fn apply_outcome(
    shared: &Shared,
    launch: &WorkerLaunch,
    expected_head: Option<&str>,
    output: Option<&str>,
) -> Result<()> {
    match launch.role {
        state::Role::Plan | state::Role::Revise => {
            let document = output.ok_or_else(|| {
                Error::Invalid(format!("{} did not write a result", launch.adapter))
            })?;
            let tree = match (launch.worktree.as_ref(), expected_head) {
                (Some(path), Some(expected)) => detached_tree(path, expected)?,
                _ => state::DetachedWorktree::unchanged(),
            };
            {
                let mut conn = lock_db(&shared.db)?;
                match launch.role {
                    state::Role::Plan => {
                        state::submit_plan(&mut conn, &launch.id, &launch.token, document, tree)?;
                    }
                    _ => {
                        state::submit_revision(
                            &mut conn,
                            &launch.id,
                            &launch.token,
                            document,
                            tree,
                        )?;
                    }
                }
            }
            if let Err(err) = publish_plan(shared, &launch.id) {
                note_log(
                    &shared.config.data_dir,
                    &launch.id,
                    &format!("plan html: {err}"),
                );
            }
            // A finished plan or revise must not leave the slot for the next one.
            if let Some(path) = launch.worktree.as_ref() {
                let repo = {
                    let conn = lock_db(&shared.db)?;
                    conn.query_row(
                        "SELECT repo FROM items WHERE id = ?1",
                        params![launch.id],
                        |row| row.get::<_, Option<String>>(0),
                    )?
                };
                if let Some(repo) = repo.filter(|path| !path.is_empty()) {
                    if let Err(err) = crate::git::remove_worktree(Path::new(&repo), path) {
                        note_log(
                            &shared.config.data_dir,
                            &launch.id,
                            &format!("plan worktree: {err}"),
                        );
                    }
                }
            }
            Ok(())
        }
        state::Role::Implement => settle_implement(shared, launch, None, output).map(|_| ()),
        state::Role::Review => {
            let document = output.ok_or_else(|| {
                Error::Invalid(format!("{} did not write a review", launch.adapter))
            })?;
            let expected = expected_head
                .ok_or_else(|| Error::Invalid("review worktree head was not recorded".into()))?;
            let path = launch
                .worktree
                .as_ref()
                .ok_or_else(|| Error::Invalid("review worktree is missing".into()))?;
            let tree = detached_tree(path, expected)?;
            let mut conn = lock_db(&shared.db)?;
            state::submit_review(&mut conn, &launch.id, &launch.token, document, tree)?;
            Ok(())
        }
        state::Role::Resolve => {
            let head = resolve_committed(shared, launch, expected_head)?;
            let mut conn = lock_db(&shared.db)?;
            state::submit_resolve(&mut conn, &launch.id, &launch.token, &head)?;
            Ok(())
        }
        state::Role::ResolveReview => {
            let document = output.ok_or_else(|| {
                Error::Invalid(format!("{} did not write a review", launch.adapter))
            })?;
            let expected = expected_head
                .ok_or_else(|| Error::Invalid("resolution review head was not recorded".into()))?;
            let path = launch
                .worktree
                .as_ref()
                .ok_or_else(|| Error::Invalid("resolution review worktree is missing".into()))?;
            let tree = detached_tree(path, expected)?;
            // No verdict, a finding, or a residual risk is not clean. The fixer
            // gets another turn. A clean review continues the merge.
            let clean = render::review_feedback(document).is_some_and(|(verdict, _)| {
                verdict == "approve" && !render::review_has_risk(document)
            });
            let mut conn = lock_db(&shared.db)?;
            state::submit_resolve_review(
                &mut conn,
                &launch.id,
                &launch.token,
                document,
                clean,
                tree,
            )?;
            Ok(())
        }
        state::Role::Prepare => {
            let document = output.ok_or_else(|| {
                Error::Invalid(format!("{} did not write a prepare result", launch.adapter))
            })?;
            let mut conn = lock_db(&shared.db)?;
            state::submit_prepare(&mut conn, &launch.id, &launch.token, document)?;
            Ok(())
        }
        state::Role::Apply => {
            let document = output.ok_or_else(|| {
                Error::Invalid(format!("{} did not write an apply result", launch.adapter))
            })?;
            let mut conn = lock_db(&shared.db)?;
            state::submit_apply(&mut conn, &launch.id, &launch.token, document)?;
            Ok(())
        }
    }
}

fn resolve_committed(
    shared: &Shared,
    launch: &WorkerLaunch,
    expected_head: Option<&str>,
) -> Result<String> {
    let path = launch
        .worktree
        .as_ref()
        .ok_or_else(|| Error::Invalid("integrate worktree is missing".into()))?;
    let expected =
        expected_head.ok_or_else(|| Error::Invalid("integrate HEAD was not recorded".into()))?;
    if crate::git::conflicts_open(path)? {
        return Err(Error::Invalid(
            "integrate worktree still has a conflict".into(),
        ));
    }
    // The fixer works in the integrate worktree. The human may keep using
    // the primary checkout, so that tree is not part of this gate.
    let _ = crate::git::restore_local_noise(path);
    let snap = crate::git::snapshot(path)?;
    if !snap.porcelain.is_empty() {
        return Err(Error::Invalid("integrate worktree is dirty".into()));
    }
    if snap.head == expected {
        return Err(Error::Invalid("integrate HEAD did not move".into()));
    }
    let kind_branch = {
        let conn = lock_db(&shared.db)?;
        conn.query_row(
            "SELECT conflict_kind, target_branch FROM items WHERE id = ?1",
            params![launch.id],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                ))
            },
        )
        .optional()?
    };
    let (noun, branch) = match kind_branch {
        Some((Some(kind), Some(target))) if kind == "pr" && !target.is_empty() => {
            ("pull request", target)
        }
        _ => ("integrate", format!("keel/{}/integrate", launch.id)),
    };
    if snap.branch != branch {
        return Err(Error::Invalid(format!(
            "{noun} worktree is on {}, not {branch}",
            snap.branch
        )));
    }
    Ok(snap.head)
}

fn detached_tree(path: &Path, expected_head: &str) -> Result<state::DetachedWorktree> {
    let snap = crate::git::snapshot(path)?;
    Ok(state::DetachedWorktree {
        clean: snap.porcelain.is_empty(),
        head_unchanged: snap.head == expected_head,
    })
}

struct ImplementFacts {
    tree: state::ImplementWorktree,
    head: String,
    kind: String,
}

/// `Ok(true)` when the job moved forward. A code commit goes to review.
/// A code result with no commit is accepted, the same close as findings.
/// Findings are accepted with no commit. Manual waits for a person.
/// Local-only dirt is restored first. A worker error is never a result.
fn settle_implement(
    shared: &Shared,
    launch: &WorkerLaunch,
    reason: Option<&str>,
    output: Option<&str>,
) -> Result<bool> {
    if let Some(path) = launch.worktree.as_ref() {
        if let Err(err) = crate::git::restore_local_noise(path) {
            note_log(
                &shared.config.data_dir,
                &launch.id,
                &format!("local noise: {err}"),
            );
        }
    }
    let facts = implement_facts(shared, launch)?;
    if facts.kind == "code" {
        let committed = facts.tree.clean && facts.tree.on_branch && !facts.tree.head_is_base;
        let mut conn = lock_db(&shared.db)?;
        if committed {
            state::submit_implement(
                &mut conn,
                &launch.id,
                &launch.token,
                &facts.head,
                facts.tree,
            )?;
            return Ok(true);
        }
        let unchanged = facts.tree.clean && facts.tree.on_branch && facts.tree.head_is_base;
        if reason.is_none() && unchanged {
            if let Some(output) = output {
                if let Err(err) = state::written_result(output, "code") {
                    state::fail_implement(
                        &mut conn,
                        &launch.id,
                        &launch.token,
                        false,
                        Some(&err.to_string()),
                    )?;
                    return Ok(false);
                }
                state::submit_no_change(&mut conn, &launch.id, &launch.token, output, facts.tree)?;
                return Ok(true);
            }
        }
        state::fail_implement(
            &mut conn,
            &launch.id,
            &launch.token,
            !facts.tree.clean,
            reason,
        )?;
        return Ok(false);
    }
    settle_written(shared, launch, &facts, reason, output)
}

/// Findings and manual must not land a commit. A worker error does not accept.
fn settle_written(
    shared: &Shared,
    launch: &WorkerLaunch,
    facts: &ImplementFacts,
    reason: Option<&str>,
    output: Option<&str>,
) -> Result<bool> {
    let fail = |dirty: bool, detail: Option<&str>| {
        let mut conn = lock_db(&shared.db)?;
        state::fail_implement(&mut conn, &launch.id, &launch.token, dirty, detail)?;
        Ok(false)
    };
    if !facts.tree.clean {
        return fail(true, reason.or(Some("dirty")));
    }
    if !facts.tree.on_branch {
        return fail(false, Some("not on the job branch"));
    }
    if !facts.tree.head_is_base {
        return fail(false, Some("HEAD moved"));
    }
    if let Some(reason) = reason {
        return fail(false, Some(reason));
    }
    let Some(output) = output else {
        return fail(false, Some("no result"));
    };
    if let Err(err) = state::written_result(output, &facts.kind) {
        return fail(false, Some(&err.to_string()));
    }
    let mut conn = lock_db(&shared.db)?;
    if facts.kind == "findings" {
        state::submit_findings(&mut conn, &launch.id, &launch.token, output, facts.tree)?;
    } else {
        state::submit_manual(&mut conn, &launch.id, &launch.token, output, facts.tree)?;
    }
    Ok(true)
}

fn implement_facts(shared: &Shared, launch: &WorkerLaunch) -> Result<ImplementFacts> {
    let (base, item_id, branch, kind) = {
        let conn = lock_db(&shared.db)?;
        conn.query_row(
            "SELECT j.base_sha, j.item_id, j.branch, COALESCE(j.kind, 'code')
             FROM jobs j WHERE j.id = ?1",
            params![launch.id],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )?
    };
    let path = launch
        .worktree
        .as_ref()
        .ok_or_else(|| Error::Invalid("implement worktree is missing".into()))?;
    let snap = crate::git::snapshot(path)?;
    let branch = branch.unwrap_or_else(|| format!("keel/{item_id}/{}", launch.id));
    let base = base.unwrap_or_default();
    let kind = match kind.as_str() {
        "findings" | "manual" => kind,
        _ => "code".into(),
    };
    Ok(ImplementFacts {
        head: snap.head.clone(),
        kind,
        tree: state::ImplementWorktree {
            clean: snap.porcelain.is_empty(),
            on_branch: snap.branch == branch,
            head_is_base: snap.head == base,
        },
    })
}

fn abandon_worker(shared: &Shared, launch: &WorkerLaunch, reason: &str) -> Result<()> {
    let logged = with_trust_repo(
        reason,
        item_repo(shared, launch.target, &launch.id).as_deref(),
    );
    note_log(
        &shared.config.data_dir,
        &launch.id,
        &format!("{}: {logged}", launch.adapter),
    );
    if reason.contains("process group is not empty") {
        return Err(Error::Conflict {
            state: "leased".into(),
            message: "process group is not empty".into(),
        });
    }
    if launch.role == state::Role::Implement {
        let dirty = launch
            .worktree
            .as_ref()
            .and_then(|path| crate::git::snapshot(path).ok())
            .map(|snap| !snap.porcelain.is_empty())
            .unwrap_or(false);
        let mut conn = lock_db(&shared.db)?;
        if state::fail_implement(&mut conn, &launch.id, &launch.token, dirty, Some(reason)).is_ok()
        {
            return Ok(());
        }
    }
    claim::release_at(
        &shared.db,
        launch.target,
        &launch.id,
        state::Release::human(),
        &shared.config.data_dir,
        &shared.config.work_root,
    )?;
    Ok(())
}

/// Claude's trust dialog makes Herdr return `agent_not_ready` and nothing else.
/// The repository it is asking about is the item's repo, not the worktree.
fn with_trust_repo(reason: &str, repo: Option<&str>) -> String {
    let Some(repo) = repo.map(str::trim).filter(|repo| !repo.is_empty()) else {
        return reason.to_string();
    };
    if !reason.contains("agent_not_ready") || reason.contains(repo) {
        return reason.to_string();
    }
    format!("{reason}; trust the repository: {repo}")
}

fn item_repo(shared: &Shared, target: Target, id: &str) -> Option<String> {
    let conn = lock_db(&shared.db).ok()?;
    let sql = match target {
        Target::Item => "SELECT repo FROM items WHERE id = ?1",
        Target::Job => "SELECT i.repo FROM jobs j JOIN items i ON i.id = j.item_id WHERE j.id = ?1",
    };
    conn.query_row(sql, params![id], |row| row.get::<_, Option<String>>(0))
        .ok()
        .flatten()
        .filter(|repo| !repo.is_empty())
}

pub(crate) fn note_log(data_dir: &Path, id: &str, line: &str) {
    let logs = data_dir.join("logs");
    let _ = std::fs::create_dir_all(&logs);
    if render::safe_id(id) {
        append_log(&logs.join(format!("{id}.log")), line);
    }
    append_log(&logs.join("daemon.log"), &format!("{id} {line}"));
}

fn append_log(path: &Path, line: &str) {
    let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    else {
        return;
    };
    let _ = std::io::Write::write_all(&mut file, line.as_bytes());
    let _ = std::io::Write::write_all(&mut file, b"\n");
}

fn snapshot_json(snapshot: Option<&crate::git::PrimarySnapshot>) -> Value {
    match snapshot {
        None => Value::Null,
        Some(snapshot) => json!({
            "head": snapshot.head,
            "branch": snapshot.branch,
            "porcelain": snapshot.porcelain,
        }),
    }
}

fn fail(err: Error) -> Response {
    let status = http::status_code(&err);
    http::error_response(status, &err)
}

#[derive(Clone, Copy)]
enum QueueKind {
    Plan,
    Feedback,
}

fn create_response(shared: &Shared, body: &[u8]) -> Response {
    let (mut raw, explicit, project_omitted) = match intake_from_json(body) {
        Ok(parsed) => parsed,
        Err(err) => return fail(err),
    };
    // Flag, then the intake block of this source (even if scheduling is off),
    // then default_adapter. None stores Grok. A duplicate source id returns
    // inside create_item and does not overwrite the stored worker.
    raw.adapter = match shared.config.item_adapter(&raw.source, explicit.as_deref()) {
        Ok(adapter) => adapter,
        Err(err) => return fail(err),
    };
    // An omitted tag uses the profile default. An explicit empty tag stays empty,
    // including on a later restart. A duplicate source id does not overwrite it.
    if project_omitted {
        raw.project = shared.config.project.clone();
    }
    let id = {
        let mut conn = match lock_db(&shared.db) {
            Ok(conn) => conn,
            Err(err) => return fail(err),
        };
        match state::create_item(&mut conn, raw) {
            Ok(id) => id,
            Err(err) => return fail(err),
        }
    };
    // The row is already committed. A retry has no external_id, so a 500 here
    // would insert a second inbox item.
    let mut body = json!({
        "id": id,
        "card_url": shared.config.card_url(&id),
    });
    if let Err(err) = publish_card(shared, &id) {
        body["warning"] = json!(format!("card was not written: {err}"));
    }
    Response::json(200, body)
}

fn intake_from_json(body: &[u8]) -> Result<(RawIntake, Option<String>, bool)> {
    let value: Value =
        serde_json::from_slice(body).map_err(|err| Error::Invalid(format!("json: {err}")))?;
    let obj = value
        .as_object()
        .ok_or_else(|| Error::Invalid("expected a JSON object".into()))?;
    let title = required_string(obj, "title")?;
    let body = optional_string(obj, "body")?.unwrap_or_default();
    let source = optional_string(obj, "source")?.unwrap_or_else(|| "cli".into());
    let external_id = optional_string(obj, "external_id")?;
    let repo = optional_string(obj, "repo")?.filter(|value| !value.is_empty());
    let target_branch = optional_string(obj, "target_branch")?.filter(|value| !value.is_empty());
    let adapter = optional_string(obj, "adapter")?.filter(|value| !value.is_empty());
    let kind = optional_string(obj, "kind")?
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "code".into());
    let drop_reason = optional_string(obj, "drop_reason")?.filter(|value| !value.is_empty());
    let link = optional_string(obj, "link")?.filter(|value| !value.is_empty());
    let reply_target = match obj.get("reply_to") {
        None | Some(Value::Null) => None,
        Some(value) => Some(crate::teams::target_json(&crate::teams::parse_reply_to(
            value,
        )?)),
    };
    let project_omitted = !obj.contains_key("project");
    let project = match optional_string(obj, "project")? {
        None => None,
        Some(value) => state::normalize_project(&value)?,
    };
    Ok((
        RawIntake {
            source,
            external_id,
            title,
            body,
            repo: repo.map(PathBuf::from),
            target_branch,
            kind,
            drop_reason,
            link,
            adapter: None,
            reply_target,
            project,
        },
        adapter,
        project_omitted,
    ))
}

fn required_string(obj: &serde_json::Map<String, Value>, key: &str) -> Result<String> {
    match obj.get(key) {
        Some(Value::String(value)) => Ok(value.clone()),
        _ => Err(Error::Invalid(format!("{key} is required"))),
    }
}

fn optional_string(obj: &serde_json::Map<String, Value>, key: &str) -> Result<Option<String>> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(Error::Invalid(format!("{key} must be a string"))),
    }
}

fn list_response(shared: &Shared, state: Option<&str>) -> Response {
    let state = state.filter(|value| !value.is_empty()).map(str::to_string);
    let conn = match lock_db(&shared.db) {
        Ok(conn) => conn,
        Err(err) => return fail(err),
    };
    match list_items(&conn, state.as_deref()) {
        Ok(items) => Response::json(200, json!({ "items": items })),
        Err(err) => fail(err),
    }
}

fn item_response(shared: &Shared, id: &str) -> Response {
    let conn = match lock_db(&shared.db) {
        Ok(conn) => conn,
        Err(err) => return fail(err),
    };
    match load_item_json(&conn, id, &shared.config) {
        Ok(item) => Response::json(200, item),
        Err(err) => fail(err),
    }
}

fn board_json_response(shared: &Shared) -> Response {
    match board_frame(shared) {
        Ok(keel_wire::Response::Board(snap)) => match serde_json::to_value(snap) {
            Ok(value) => Response::json(200, value),
            Err(err) => fail(Error::Invalid(format!("json: {err}"))),
        },
        Ok(_) => fail(Error::Invalid("board frame is not a board".into())),
        Err(err) => proto_json_fail(err),
    }
}

fn card_json_response(shared: &Shared, path: &str) -> Response {
    let id = &path["/v1/cards/".len()..];
    if id.is_empty() || id.contains('/') {
        return missing(id);
    }
    card_id_json_response(shared, id)
}

fn card_id_json_response(shared: &Shared, id: &str) -> Response {
    if !render::safe_id(id) {
        return missing(id);
    }
    match card_frame(shared, id) {
        Ok(keel_wire::Response::Card(snap)) => match serde_json::to_value(snap) {
            Ok(value) => Response::json(200, value),
            Err(err) => fail(Error::Invalid(format!("json: {err}"))),
        },
        Ok(_) => fail(Error::Invalid("card frame is not a card".into())),
        Err(err) => proto_json_fail(err),
    }
}

fn review_json_response(shared: &Shared, path: &str) -> Response {
    let rest = &path["/v1/reviews/".len()..];
    let mut parts = rest.split('/');
    let Some(item_id) = parts.next() else {
        return missing(path);
    };
    let Some(job_id) = parts.next() else {
        return missing(path);
    };
    if parts.next().is_some() || item_id.is_empty() || job_id.is_empty() {
        return missing(path);
    }
    review_ids_json_response(shared, item_id, job_id)
}

fn review_ids_json_response(shared: &Shared, item_id: &str, job_id: &str) -> Response {
    if !render::safe_id(item_id) || !render::safe_id(job_id) {
        return missing(item_id);
    }
    match review_frame(shared, item_id, job_id) {
        Ok(keel_wire::Response::Review(snap)) => match serde_json::to_value(snap) {
            Ok(value) => Response::json(200, value),
            Err(err) => fail(Error::Invalid(format!("json: {err}"))),
        },
        Ok(_) => fail(Error::Invalid("review frame is not a review".into())),
        Err(err) => proto_json_fail(err),
    }
}

fn proto_json_fail(err: keel_wire::ProtoError) -> Response {
    let status = match &err {
        keel_wire::ProtoError::Failed { status, .. } => *status,
        _ => 400,
    };
    Response::json(status, json!({ "error": err.message() }))
}

fn doctor_response(shared: &Shared) -> Response {
    match crate::doctor::run(&shared.db, &shared.config) {
        Ok(lines) => Response::json(200, json!({ "lines": lines })),
        Err(err) => fail(err),
    }
}

fn status_response(shared: &Shared) -> Response {
    let conn = match lock_db(&shared.db) {
        Ok(conn) => conn,
        Err(err) => return fail(err),
    };
    match load_status(&conn, &shared.config) {
        Ok(status) => Response::json(200, status),
        Err(err) => fail(err),
    }
}

fn card_response(shared: &Shared, id: &str) -> Response {
    let path = shared.config.docs_dir.join(id).join("card.html");
    // The card is the discussion. Re-render it so a new remark or revision
    // shows up without waiting for the next submit.
    if let Err(err) = publish_card(shared, id) {
        if !path.is_file() {
            return fail(err);
        }
    }
    match fs::read_to_string(&path) {
        Ok(text) => Response::html(text),
        Err(err) => fail(err.into()),
    }
}

fn board_response(shared: &Shared) -> Response {
    let view = {
        let conn = match lock_db(&shared.db) {
            Ok(conn) => conn,
            Err(err) => return fail(err),
        };
        match load_board(&conn, &shared.config) {
            Ok(view) => view,
            Err(err) => return fail(err),
        }
    };
    let form = render::InboxForm::fresh();
    Response::html(render::board_page_with(&view, &form))
}

fn load_board(conn: &Connection, config: &Config) -> Result<BoardView> {
    let mut stmt = conn.prepare(
        "SELECT id, title, state, plan_rev, pr_url, prepare_json, apply_json, link, drop_reason,
                summary, conflict_kind, project, updated_at
             FROM items ORDER BY updated_at DESC, id",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, Option<String>>(4)?,
            row.get::<_, Option<String>>(5)?,
            row.get::<_, Option<String>>(6)?,
            row.get::<_, Option<String>>(7)?,
            row.get::<_, Option<String>>(8)?,
            row.get::<_, String>(9)?,
            row.get::<_, Option<String>>(10)?,
            row.get::<_, Option<String>>(11)?,
            row.get::<_, String>(12)?,
        ))
    })?;
    let mut items = Vec::new();
    for row in rows {
        let (
            id,
            title,
            state_name,
            plan_rev,
            pr_url,
            prepare_json,
            apply_json,
            link,
            drop_reason,
            summary,
            conflict_kind,
            project,
            updated_at,
        ) = row?;
        if !render::safe_id(&id) {
            continue;
        }
        let plan_url = if plan_rev >= 1 {
            Some(config.plan_url(&id))
        } else {
            None
        };
        // Merge keeps this checkout on disk. There is no path column to migrate.
        let integrate_worktree = if state_name == "merge_conflict" {
            let slot = if conflict_kind.as_deref() == Some("pr") {
                "pr"
            } else {
                "integrate"
            };
            Some(
                crate::config::worktree_slot(&config.data_dir, &config.work_root, &id, slot)
                    .display()
                    .to_string(),
            )
        } else {
            None
        };
        let fixer = fixer_count(conn, &id, &state_name)?;
        let (diff, ops_ready, ops_note) =
            ops_fields(&state_name, prepare_json.as_deref(), apply_json.as_deref());
        let needs = ops_needs(prepare_json.as_deref(), apply_json.as_deref());
        let note = if state_name == "inbox" && !summary.is_empty() {
            Some(summary)
        } else if state_name == "awaiting_merge" {
            latest_detail(conn, &id, "merge_wait")?
        } else {
            None
        };
        items.push(BoardItemView {
            id: id.clone(),
            title,
            state: state_name,
            updated_at,
            card_url: config.card_url(&id),
            plan_url,
            pr_url: pr_url.filter(|url| state::https_url(url)),
            jobs: load_board_jobs(conn, config, &id)?,
            latest: load_latest_note(conn, &id)?,
            integrate_worktree,
            fixer,
            diff,
            ops_ready,
            ops_note,
            needs,
            link: link.filter(|url| state::https_url(url)),
            reason: drop_reason.filter(|text| !text.is_empty()),
            note,
            project: project.filter(|text| !text.is_empty()),
            question: None,
            pane_wait: None,
        });
        if let Ok((question, pane_wait)) = state::visible_ask(conn, &id) {
            let last = items.last_mut().unwrap();
            last.question = crate::ask::stored_question(question.as_deref());
            last.pane_wait = pane_wait;
        }
    }
    Ok(BoardView {
        columns: ITEM_STATES
            .iter()
            .map(|state| (*state).to_string())
            .collect(),
        items,
    })
}

fn latest_detail(conn: &Connection, id: &str, kind: &str) -> Result<Option<String>> {
    let detail: Option<String> = conn
        .query_row(
            "SELECT detail FROM events
             WHERE item_id = ?1 AND kind = ?2 AND detail IS NOT NULL AND detail != ''
             ORDER BY id DESC LIMIT 1",
            params![id, kind],
            |row| row.get(0),
        )
        .optional()?;
    Ok(detail.filter(|text| !text.is_empty()))
}

fn ops_needs(
    prepare_json: Option<&str>,
    apply_json: Option<&str>,
) -> Vec<state::NeedsStep> {
    let needs = state::needs_steps(apply_json);
    if !needs.is_empty() {
        return needs;
    }
    state::needs_steps(prepare_json)
}

fn needs_wire(needs: &[state::NeedsStep]) -> Vec<keel_wire::NeedsStep> {
    needs
        .iter()
        .map(|step| keel_wire::NeedsStep {
            label: step.label.clone(),
            command: step.command.clone(),
            check: step.check.clone(),
        })
        .collect()
}

fn ops_fields(
    state: &str,
    prepare_json: Option<&str>,
    apply_json: Option<&str>,
) -> (Option<String>, bool, Option<String>) {
    let dry = state::dry_run_view(prepare_json);
    let failure = state::apply_failure_summary(apply_json);
    let needs = ops_needs(prepare_json, apply_json);
    let note = if state == "awaiting_approval" {
        let mut parts = Vec::new();
        if !dry.ready {
            match dry.summary.as_deref() {
                Some(text) => parts.push(format!("not ready: {text}")),
                None => parts.push("not ready".into()),
            }
        }
        if let Some(text) = failure {
            parts.push(format!("not applied: {text}"));
        }
        if let Some(step) = needs.first() {
            parts.push(format!("needs you: {}", step.label));
        }
        if parts.is_empty() {
            None
        } else {
            let joined = parts.join(" ");
            let mut shown: String = joined.chars().take(500).collect();
            if joined.chars().count() > 500 {
                shown.push('…');
            }
            Some(shown)
        }
    } else {
        None
    };
    let ready = state != "awaiting_approval" || (dry.ready && needs.is_empty());
    (dry.diff, ready, note)
}

fn load_board_jobs(conn: &Connection, config: &Config, item_id: &str) -> Result<Vec<BoardJobView>> {
    let mut stmt = conn.prepare(
        "SELECT id, parent_job_id, title, state, review_rev, review_json,
                COALESCE(kind, 'code'), result_json
         FROM jobs WHERE item_id = ?1 ORDER BY ord, id",
    )?;
    let rows = stmt.query_map(params![item_id], |row| {
        let id: String = row.get(0)?;
        let state_name: String = row.get(3)?;
        let review_rev: i64 = row.get(4)?;
        let review_json: Option<String> = row.get(5)?;
        let kind: String = row.get(6)?;
        let result_json: Option<String> = row.get(7)?;
        let verdict = review_json
            .as_deref()
            .and_then(render::review_feedback)
            .map(|(verdict, _)| verdict);
        let reviewed = review_rev >= 1 && render::safe_id(&id);
        let approved =
            reviewed && state_name == "feedback_pending" && verdict.as_deref() == Some("approve");
        let risk = review_json.as_deref().is_some_and(render::review_has_risk);
        let fixable = approved || (reviewed && state_name == "feedback_pending" && risk);
        let manual = kind == "manual" && state_name == "awaiting_accept";
        let outcome = result_json
            .as_deref()
            .filter(|_| state_name == "accepted" || state_name == "awaiting_accept")
            .and_then(state::written_outcome);
        Ok(BoardJobView {
            id: id.clone(),
            title: row.get(2)?,
            state: state_name,
            parent_id: row.get(1)?,
            container: false,
            kind,
            review_url: reviewed.then(|| config.review_url(item_id, &id)),
            accept_path: (manual || (approved && !risk))
                .then(|| format!("/i/{item_id}/jobs/{id}/accept")),
            fix_path: fixable.then(|| format!("/i/{item_id}/jobs/{id}/fix")),
            return_path: manual.then(|| format!("/i/{item_id}/jobs/{id}/return")),
            outcome,
            failure: None,
        })
    })?;
    let mut jobs = Vec::new();
    for job in rows {
        jobs.push(job?);
    }
    let parents: Vec<String> = jobs
        .iter()
        .filter_map(|job| job.parent_id.clone())
        .collect();
    for job in &mut jobs {
        if parents.iter().any(|parent| parent == &job.id) {
            job.container = true;
        }
        job.failure = job_failure(conn, &job.id)?;
        if state::job_has_open_messages(conn, &job.id)? {
            job.accept_path = None;
            job.return_path = None;
        }
    }
    Ok(jobs)
}

fn load_card_messages(conn: &Connection, item_id: &str) -> Result<Vec<render::MessageView>> {
    let rows = state::list_messages(conn, item_id)?;
    let mut messages = Vec::with_capacity(rows.len());
    for row in rows {
        let recipient = match crate::teams::parse_stored(&row.target_json) {
            Ok(target) => crate::teams::recipient_label(&target, row.mention_name.as_deref()),
            Err(_) => "recipient".into(),
        };
        let note = match row.state.as_str() {
            "stuck" => Some(
                row.error
                    .filter(|text| !text.is_empty())
                    .unwrap_or_else(|| "check the flow's run history".into()),
            ),
            "queued" => Some("queued".into()),
            "delivered" => Some("delivered".into()),
            _ => None,
        };
        messages.push(render::MessageView {
            id: row.id,
            recipient,
            text: row.text,
            state: row.state,
            note,
        });
    }
    Ok(messages)
}

fn load_card_failures(conn: &Connection, item_id: &str) -> Result<Vec<(String, String)>> {
    let mut stmt =
        conn.prepare("SELECT id, title FROM jobs WHERE item_id = ?1 ORDER BY ord, id")?;
    let rows = stmt.query_map(params![item_id], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut failures = Vec::new();
    for row in rows {
        let (id, title) = row?;
        if let Some(reason) = job_failure(conn, &id)? {
            failures.push((title, reason));
        }
    }
    Ok(failures)
}

/// The handoff error, when that failure is still the latest thing that happened.
fn job_failure(conn: &Connection, job_id: &str) -> Result<Option<String>> {
    let row = conn
        .query_row(
            "SELECT kind, detail FROM events
             WHERE job_id = ?1 AND kind IN (
                'fail_clean', 'fail_dirty', 'retry', 'submit_implement', 'claim'
             )
             ORDER BY at DESC, id DESC LIMIT 1",
            params![job_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
        )
        .optional()?;
    let Some((kind, detail)) = row else {
        return Ok(None);
    };
    if kind != "fail_clean" && kind != "fail_dirty" {
        return Ok(None);
    }
    Ok(detail.filter(|text| !text.is_empty() && text != "dirty" && text != "local noise"))
}

/// Findings and manual summaries, while the result is still the close of that job.
fn load_card_results(conn: &Connection, item_id: &str) -> Result<Vec<(String, String)>> {
    let mut stmt = conn.prepare(
        "SELECT title, result_json FROM jobs
         WHERE item_id = ?1 AND result_json IS NOT NULL
           AND state IN ('accepted', 'awaiting_accept')
         ORDER BY ord, id",
    )?;
    let rows = stmt.query_map(params![item_id], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut results = Vec::new();
    for row in rows {
        let (title, json) = row?;
        if let Some(outcome) = state::written_outcome(&json) {
            results.push((title, outcome));
        }
    }
    Ok(results)
}

fn load_latest_note(conn: &Connection, item_id: &str) -> Result<Option<String>> {
    conn.query_row(
        "SELECT text FROM open_points
         WHERE item_id = ?1
         ORDER BY created_at DESC, id DESC
         LIMIT 1",
        params![item_id],
        |row| row.get(0),
    )
    .optional()
    .map_err(Error::Sqlite)
}

fn queue_response(shared: &Shared, kind: QueueKind) -> Response {
    let view = {
        let conn = match lock_db(&shared.db) {
            Ok(conn) => conn,
            Err(err) => return fail(err),
        };
        match load_queue(&conn, &shared.config, kind) {
            Ok(view) => view,
            Err(err) => return fail(err),
        }
    };
    Response::html(render::queue_page(&view))
}

/// Same rows as the HTML queue. MCP reads this instead of scraping the document port.
fn queue_json_response(shared: &Shared, kind: QueueKind) -> Response {
    let conn = match lock_db(&shared.db) {
        Ok(conn) => conn,
        Err(err) => return fail(err),
    };
    match load_queue(&conn, &shared.config, kind) {
        Ok(view) => {
            let feedback = view.name == "feedback";
            let rows: Vec<Value> = view
                .rows
                .iter()
                .map(|row| {
                    let mut obj = json!({
                        "id": row.id,
                        "title": row.title,
                        "summary": row.summary,
                    });
                    if let Some(item_id) = &row.item_id {
                        obj["item_id"] = json!(item_id);
                    }
                    // The review route is not served. A feedback URL would 404.
                    if !feedback {
                        obj["url"] = json!(row.url);
                    }
                    obj
                })
                .collect();
            Response::json(
                200,
                json!({
                    "queue": view.name,
                    "heading": view.heading,
                    "rows": rows,
                }),
            )
        }
        Err(err) => fail(err),
    }
}

fn publish_card(shared: &Shared, id: &str) -> Result<()> {
    if !render::safe_id(id) {
        return Err(Error::NotFound(id.to_string()));
    }
    let card = {
        let conn = lock_db(&shared.db)?;
        load_card(&conn, id, &shared.config)?
    };
    let html = render::card_page(&card);
    let canonical = shared.config.docs_dir.join(&card.id).join("card.html");
    // The database lock is not held across the disk write.
    write_atomic(&canonical, html.as_bytes())?;
    // The file is durable. A failed column update is repaired on the next card read.
    if let Err(err) = set_card_relpath(shared, &card.id) {
        eprintln!("keel: card {} relpath not recorded: {err}", card.id);
    }
    let published = shared
        .config
        .publish_root
        .join("keel")
        .join(&card.id)
        .join("card.html");
    // The artifact copy is best-effort. The canonical file is the record.
    if let Err(err) = write_atomic(&published, html.as_bytes()) {
        eprintln!("keel: publish {} failed: {err}", card.id);
    }
    Ok(())
}

fn load_card(conn: &Connection, id: &str, config: &Config) -> Result<CardView> {
    let row = conn
        .query_row(
            "SELECT id, title, body, source, repo, target_branch, state, summary,
                    plan_rev, created_at, updated_at, pr_url, kind, prepare_json,
                    link, drop_reason, apply_json, project, reply_target
             FROM items WHERE id = ?1",
            params![id],
            |row| {
                let state: String = row.get(6)?;
                let prepare_json: Option<String> = row.get(13)?;
                let apply_json: Option<String> = row.get(16)?;
                let reply_target: Option<String> = row.get(18)?;
                let (diff, ops_ready, ops_note) =
                    ops_fields(&state, prepare_json.as_deref(), apply_json.as_deref());
                let needs = ops_needs(prepare_json.as_deref(), apply_json.as_deref());
                Ok(CardView {
                    id: row.get(0)?,
                    title: row.get(1)?,
                    body: row.get(2)?,
                    source: row.get(3)?,
                    repo: row.get(4)?,
                    target_branch: row.get(5)?,
                    state,
                    summary: row.get(7)?,
                    plan_rev: row.get(8)?,
                    created_at: row.get(9)?,
                    updated_at: row.get(10)?,
                    open_points: Vec::new(),
                    turns: Vec::new(),
                    fixer: None,
                    pr_url: row.get(11)?,
                    failures: Vec::new(),
                    results: Vec::new(),
                    kind: row.get(12)?,
                    diff,
                    ops_ready,
                    ops_note,
                    needs,
                    link: row.get(14)?,
                    drop_reason: row.get(15)?,
                    messages: Vec::new(),
                    teams_on: config.teams.is_some(),
                    can_compose: reply_target.as_deref().is_some_and(|text| !text.is_empty()),
                    project: row.get(17)?,
                    question: None,
                    pane_wait: None,
                    drop_word: None,
                    plan_summary: None,
                    sections: Vec::new(),
                    plan_jobs: Vec::new(),
                    previous_plan_url: None,
                })
            },
        )
        .optional()?;
    let Some(mut card) = row else {
        return Err(Error::NotFound(id.to_string()));
    };
    if let Some(plan) = load_plan(conn, id, config)? {
        card.plan_summary = Some(plan.summary);
        card.sections = plan.sections;
        card.plan_jobs = plan.jobs;
        card.previous_plan_url = plan.previous_url;
        card.open_points = plan.open_points;
    } else {
        card.open_points = load_points(conn, id)?;
    }
    card.messages = load_card_messages(conn, id)?;
    card.turns = load_discussion(conn, config, &card)?;
    card.fixer = fixer_count(conn, id, &card.state)?;
    card.failures = load_card_failures(conn, id)?;
    card.results = load_card_results(conn, id)?;
    if !card.pr_url.as_deref().is_some_and(state::https_url) {
        card.pr_url = None;
    }
    if !card.link.as_deref().is_some_and(state::https_url) {
        card.link = None;
    }
    if card.drop_reason.as_deref().is_some_and(str::is_empty) {
        card.drop_reason = None;
    }
    let (question, pane_wait) = state::visible_ask(conn, id)?;
    card.question = crate::ask::stored_question(question.as_deref());
    card.pane_wait = pane_wait;
    card.drop_word = state::drop_confirm_word(conn, id)?.map(str::to_string);
    Ok(card)
}

fn fixer_count(conn: &Connection, id: &str, state: &str) -> Result<Option<render::FixerCount>> {
    if state != "merge_conflict" {
        return Ok(None);
    }
    Ok(Some(render::FixerCount {
        passes: resolve_passes(conn, id)?,
        cap: RESOLVE_CAP,
    }))
}

fn load_discussion(
    conn: &Connection,
    config: &Config,
    card: &CardView,
) -> Result<Vec<DiscussionTurn>> {
    let mut stmt = conn.prepare(
        "SELECT text, status, created_at FROM open_points
         WHERE item_id = ?1
         ORDER BY created_at, id",
    )?;
    let point_rows = stmt.query_map(params![card.id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    let mut stamped = Vec::new();
    for (seq, row) in point_rows.enumerate() {
        let (text, status, at) = row?;
        stamped.push((at, 0u8, seq, text, status != "open"));
    }
    let mut events = conn.prepare(
        "SELECT at FROM events
         WHERE item_id = ?1 AND kind IN ('submit_plan', 'submit_revision')
         ORDER BY id",
    )?;
    let event_rows = events.query_map(params![card.id], |row| row.get::<_, String>(0))?;
    let mut times = Vec::new();
    for at in event_rows {
        times.push(at?);
    }
    for rev in 1..=card.plan_rev {
        let Some(text) = revision_summary(config, &card.id, rev, card.plan_rev, &card.summary)
        else {
            continue;
        };
        let at = times
            .get((rev - 1) as usize)
            .cloned()
            .unwrap_or_else(|| card.updated_at.clone());
        stamped.push((at, 1u8, rev as usize, text, false));
    }
    stamped.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
    Ok(stamped
        .into_iter()
        .map(|(_, rank, _, text, dim)| DiscussionTurn {
            who: if rank == 0 { "you" } else { "revise" }.into(),
            text,
            dim,
        })
        .collect())
}

fn revision_summary(
    config: &Config,
    id: &str,
    rev: i64,
    current: i64,
    current_summary: &str,
) -> Option<String> {
    let path = config
        .docs_dir
        .join(id)
        .join("plan")
        .join(format!("r{rev}.html"));
    if let Ok(html) = fs::read_to_string(&path) {
        if let Some(summary) = summary_from_plan_html(&html) {
            if !summary.is_empty() {
                return Some(summary);
            }
        }
    }
    if rev == current && !current_summary.is_empty() {
        return Some(current_summary.to_string());
    }
    None
}

fn summary_from_plan_html(html: &str) -> Option<String> {
    const START: &str = "<script type=\"application/json\" id=\"keel-doc\">";
    let rest = html.split_once(START)?.1;
    let json = rest.split_once("</script>")?.0;
    let value: Value = serde_json::from_str(json).ok()?;
    value
        .get("summary")
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn list_items(conn: &Connection, state: Option<&str>) -> Result<Vec<Value>> {
    let mut stmt = conn.prepare(
        "SELECT id, title, state, source, summary, repo, target_branch, created_at, updated_at,
                project
         FROM items
         WHERE (?1 IS NULL OR state = ?1)
         ORDER BY updated_at DESC, id DESC",
    )?;
    let rows = stmt.query_map(params![state], |row| {
        Ok(json!({
            "id": row.get::<_, String>(0)?,
            "title": row.get::<_, String>(1)?,
            "state": row.get::<_, String>(2)?,
            "source": row.get::<_, String>(3)?,
            "summary": row.get::<_, String>(4)?,
            "repo": row.get::<_, Option<String>>(5)?,
            "target_branch": row.get::<_, Option<String>>(6)?,
            "created_at": row.get::<_, String>(7)?,
            "updated_at": row.get::<_, String>(8)?,
            "project": row.get::<_, Option<String>>(9)?,
        }))
    })?;
    let mut items = Vec::new();
    for row in rows {
        items.push(row?);
    }
    Ok(items)
}

fn load_item_json(conn: &Connection, id: &str, config: &Config) -> Result<Value> {
    let row = conn
        .query_row(
            "SELECT id, title, body, source, external_id, repo, target_branch, state,
                    summary, plan_rev, created_at, updated_at, kind, link, drop_reason,
                    project
             FROM items WHERE id = ?1",
            params![id],
            |row| {
                Ok(json!({
                    "id": row.get::<_, String>(0)?,
                    "title": row.get::<_, String>(1)?,
                    "body": row.get::<_, String>(2)?,
                    "source": row.get::<_, String>(3)?,
                    "external_id": row.get::<_, Option<String>>(4)?,
                    "repo": row.get::<_, Option<String>>(5)?,
                    "target_branch": row.get::<_, Option<String>>(6)?,
                    "state": row.get::<_, String>(7)?,
                    "summary": row.get::<_, String>(8)?,
                    "plan_rev": row.get::<_, i64>(9)?,
                    "created_at": row.get::<_, String>(10)?,
                    "updated_at": row.get::<_, String>(11)?,
                    "kind": row.get::<_, String>(12)?,
                    "link": row.get::<_, Option<String>>(13)?,
                    "drop_reason": row.get::<_, Option<String>>(14)?,
                    "project": row.get::<_, Option<String>>(15)?,
                }))
            },
        )
        .optional()?;
    let Some(mut item) = row else {
        return Err(Error::NotFound(id.to_string()));
    };
    item["card_url"] = json!(config.card_url(id));
    item["events"] = json!(load_events(conn, id)?);
    Ok(item)
}

fn load_events(conn: &Connection, id: &str) -> Result<Vec<Value>> {
    let mut stmt = conn.prepare(
        "SELECT id, at, actor, job_id, kind, from_state, to_state, detail
         FROM events
         WHERE item_id = ?1
         ORDER BY id DESC
         LIMIT 10",
    )?;
    let rows = stmt.query_map(params![id], |row| {
        Ok(json!({
            "id": row.get::<_, i64>(0)?,
            "at": row.get::<_, String>(1)?,
            "actor": row.get::<_, String>(2)?,
            "job_id": row.get::<_, Option<String>>(3)?,
            "kind": row.get::<_, String>(4)?,
            "from_state": row.get::<_, Option<String>>(5)?,
            "to_state": row.get::<_, Option<String>>(6)?,
            "detail": row.get::<_, Option<String>>(7)?,
        }))
    })?;
    let mut events = Vec::new();
    for row in rows {
        events.push(row?);
    }
    Ok(events)
}

fn load_status(conn: &Connection, config: &Config) -> Result<Value> {
    let mut counts = serde_json::Map::new();
    for state in ITEM_STATES {
        counts.insert((*state).to_string(), json!(0));
    }
    let mut stmt = conn.prepare("SELECT state, COUNT(*) FROM items GROUP BY state")?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    for row in rows {
        let (state, count) = row?;
        counts.insert(state, json!(count));
    }
    let mut lease_stmt = conn.prepare(
        "SELECT 'item', id, claim_worker, claim_role, claim_pid, claim_starttime, lease_until,
                claim_external
         FROM items WHERE claim_token IS NOT NULL
         UNION ALL
         SELECT 'job', id, claim_worker, claim_role, claim_pid, claim_starttime, lease_until,
                claim_external
         FROM jobs WHERE claim_token IS NOT NULL
         ORDER BY 1, 2",
    )?;
    let leases = lease_stmt.query_map([], |row| {
        let pid = row.get::<_, Option<i64>>(4)?;
        let external = row.get::<_, i64>(7)? != 0;
        let mut lease = json!({
            "kind": row.get::<_, String>(0)?,
            "id": row.get::<_, String>(1)?,
            "worker": row.get::<_, Option<String>>(2)?,
            "role": row.get::<_, Option<String>>(3)?,
            "pid": pid,
            "starttime": row.get::<_, Option<String>>(5)?,
            "lease_until": row.get::<_, Option<String>>(6)?,
        });
        // The crash window between insert and spawn. The reaper will not requeue it.
        if pid.is_none() && !external {
            lease["unsupervised"] = json!(true);
        }
        Ok(lease)
    })?;
    let mut lease_rows = Vec::new();
    for lease in leases {
        lease_rows.push(lease?);
    }
    Ok(json!({
        "profile": config.profile,
        "pid": std::process::id(),
        "socket": config.socket_path,
        "port": config.port,
        "lease_cap": LEASE_CAP,
        "counts": counts,
        "leases": lease_rows,
    }))
}

fn load_queue(conn: &Connection, config: &Config, kind: QueueKind) -> Result<QueueView> {
    match kind {
        QueueKind::Plan => {
            let mut stmt = conn.prepare(
                "SELECT id, title, summary FROM items
                 WHERE state = 'awaiting_plan_review'
                 ORDER BY updated_at, id",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?;
            let mut links = Vec::new();
            for row in rows {
                let (id, title, summary) = row?;
                if !render::safe_id(&id) {
                    continue;
                }
                links.push(QueueLink {
                    url: format!("{}/i/{id}/plan", config.origin()),
                    id,
                    title,
                    summary,
                    item_id: None,
                });
            }
            Ok(QueueView {
                heading: "awaiting plan review".into(),
                name: "plan-review".into(),
                rows: links,
            })
        }
        QueueKind::Feedback => {
            let mut stmt = conn.prepare(
                "SELECT j.id, j.item_id, j.title, i.title
                 FROM jobs j
                 JOIN items i ON i.id = j.item_id
                 WHERE j.state = 'feedback_pending'
                 ORDER BY j.updated_at, j.id",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })?;
            let mut links = Vec::new();
            for row in rows {
                let (job_id, item_id, title, item_title) = row?;
                if !render::safe_id(&job_id) || !render::safe_id(&item_id) {
                    continue;
                }
                links.push(QueueLink {
                    url: format!("{}/i/{item_id}/jobs/{job_id}/review", config.origin()),
                    id: job_id,
                    title,
                    summary: item_title,
                    item_id: Some(item_id),
                });
            }
            Ok(QueueView {
                heading: "awaiting feedback".into(),
                name: "feedback".into(),
                rows: links,
            })
        }
    }
}

enum Doc<'a> {
    Card(&'a str),
    Plan { id: &'a str, rev: Option<i64> },
    Review { item: &'a str, job: &'a str },
}

fn doc_route(path: &str) -> Option<Doc<'_>> {
    let rest = path.strip_prefix("/i/")?;
    let mut parts = rest.split('/');
    let id = parts.next()?;
    if !render::safe_id(id) {
        return None;
    }
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some("card"), None, None, None) => Some(Doc::Card(id)),
        (Some("plan"), None, None, None) => Some(Doc::Plan { id, rev: None }),
        (Some("plan"), Some("r"), Some(rev), None) => {
            let rev = parse_rev(rev)?;
            Some(Doc::Plan { id, rev: Some(rev) })
        }
        (Some("jobs"), Some(job), Some("review"), None) if render::safe_id(job) => {
            Some(Doc::Review { item: id, job })
        }
        _ => None,
    }
}

fn parse_rev(text: &str) -> Option<i64> {
    if text.is_empty() || text.len() > 9 || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let rev = text.parse().ok()?;
    if rev < 1 {
        None
    } else {
        Some(rev)
    }
}

fn note_response(shared: &Arc<Shared>, id: &str, req: &Request) -> Response {
    let obj = match json_object(&req.body) {
        Ok(obj) => obj,
        Err(err) => return fail(err),
    };
    let text = match required_string(&obj, "text") {
        Ok(text) => text,
        Err(err) => return fail(err),
    };
    let noted = {
        let mut conn = match lock_db(&shared.db) {
            Ok(conn) => conn,
            Err(err) => return fail(err),
        };
        match state::note(&mut conn, id, &text) {
            Ok(point_id) => match read_item_state(&conn, id) {
                Ok(state_name) => Ok((point_id, state_name)),
                Err(err) => Err(err),
            },
            Err(err) => Err(err),
        }
    };
    match noted {
        Ok((point_id, state_name)) => {
            let _ = publish_card(shared, id);
            maybe_auto_revise(shared, id);
            finish_plan(
                shared,
                id,
                json!({
                    "id": id,
                    "point_id": point_id,
                    "state": state_name,
                }),
                None,
            )
        }
        Err(err) => fail(err),
    }
}

fn waive_response(shared: &Shared, id: &str, req: &Request, surface_cli: bool) -> Response {
    if let Err(err) = require_cli(surface_cli) {
        return fail(err);
    }
    let obj = match json_object(&req.body) {
        Ok(obj) => obj,
        Err(err) => return fail(err),
    };
    let point_id = match required_string(&obj, "point_id") {
        Ok(point_id) => point_id,
        Err(err) => return fail(err),
    };
    let waived = {
        let mut conn = match lock_db(&shared.db) {
            Ok(conn) => conn,
            Err(err) => return fail(err),
        };
        match state::waive(&mut conn, id, &point_id) {
            Ok(()) => read_item_state(&conn, id),
            Err(err) => Err(err),
        }
    };
    match waived {
        Ok(state_name) => finish_plan(
            shared,
            id,
            json!({
                "id": id,
                "point_id": point_id,
                "state": state_name,
            }),
            None,
        ),
        Err(err) => fail(err),
    }
}

fn approve_response(shared: &Arc<Shared>, id: &str, req: &Request, surface_cli: bool) -> Response {
    if let Err(err) = require_cli(surface_cli) {
        return fail(err);
    }
    let obj = match json_object(&req.body) {
        Ok(obj) => obj,
        Err(err) => return fail(err),
    };
    // No git in this slice. The caller passes the sha `approve` pins.
    let base_sha = match required_string(&obj, "base_sha") {
        Ok(base_sha) => base_sha,
        Err(err) => return fail(err),
    };
    let approved = {
        let mut conn = match lock_db(&shared.db) {
            Ok(conn) => conn,
            Err(err) => return fail(err),
        };
        match state::approve(&mut conn, id, &base_sha) {
            Ok(job_ids) => match read_item_state(&conn, id) {
                Ok(state_name) => Ok((job_ids, state_name)),
                Err(err) => Err(err),
            },
            Err(err) => Err(err),
        }
    };
    match approved {
        Ok((job_ids, state_name)) => {
            if state_name == "preparing" {
                maybe_auto_prepare(shared, id);
            } else {
                maybe_auto_implement_item(shared, id);
            }
            finish_plan(
                shared,
                id,
                json!({
                    "id": id,
                    "state": state_name,
                    "base_sha": base_sha,
                    "job_ids": job_ids,
                }),
                None,
            )
        }
        Err(err) => fail(err),
    }
}

fn reopen_response(shared: &Arc<Shared>, id: &str, surface_cli: bool) -> Response {
    if let Err(err) = require_cli(surface_cli) {
        return fail(err);
    }
    let reopened = {
        let mut conn = match lock_db(&shared.db) {
            Ok(conn) => conn,
            Err(err) => return fail(err),
        };
        state::reopen_item(&mut conn, id)
    };
    if let Err(err) = reopened {
        return fail(err);
    }
    maybe_auto_prepare(shared, id);
    let state_name = {
        let conn = match lock_db(&shared.db) {
            Ok(conn) => conn,
            Err(err) => return fail(err),
        };
        match read_item_state(&conn, id) {
            Ok(state_name) => state_name,
            Err(err) => return fail(err),
        }
    };
    Response::json(
        200,
        json!({
            "id": id,
            "state": state_name,
        }),
    )
}

fn drop_response(shared: &Shared, id: &str, req: &Request, surface_cli: bool) -> Response {
    if let Err(err) = require_cli(surface_cli) {
        return fail(err);
    }
    let obj = match json_object_or_empty(&req.body) {
        Ok(obj) => obj,
        Err(err) => return fail(err),
    };
    let force = match optional_bool(&obj, "force") {
        Ok(force) => force,
        Err(err) => return fail(err),
    };
    // Non-force drops that will 409 must not signal. External pids are skipped
    // inside empty_spawned_groups. A null pid with no pgid is cleared as-is.
    if force {
        if let Err(err) = claim::empty_spawned_groups(&shared.db, id) {
            return fail(err);
        }
    }
    let dropped = {
        let mut conn = match lock_db(&shared.db) {
            Ok(conn) => conn,
            Err(err) => return fail(err),
        };
        match state::drop_item(&mut conn, id, force) {
            Ok(()) => read_item_state(&conn, id),
            Err(err) => Err(err),
        }
    };
    match dropped {
        Ok(state_name) => Response::json(
            200,
            json!({
                "id": id,
                "state": state_name,
            }),
        ),
        Err(err) => fail(err),
    }
}

fn submit_response(shared: &Shared, id: &str, req: &Request) -> Response {
    let obj = match json_object(&req.body) {
        Ok(obj) => obj,
        Err(err) => return fail(err),
    };
    let token = match required_string(&obj, "claim_token") {
        Ok(token) if token.is_empty() => {
            return fail(Error::Invalid("claim_token is empty".into()));
        }
        Ok(token) => token,
        Err(err) => return fail(err),
    };
    let Some(document_value) = obj.get("document") else {
        return fail(Error::Invalid("document is required".into()));
    };
    let document = match document_text(document_value) {
        Ok(document) => document,
        Err(err) => return fail(err),
    };
    // Read the claim-time snapshot, then compare git outside the writer mutex.
    let (tree, slot) = match item_submit_facts(shared, id) {
        Ok(facts) => facts,
        Err(err) => return fail(err),
    };
    let submitted = {
        let mut conn = match lock_db(&shared.db) {
            Ok(conn) => conn,
            Err(err) => return fail(err),
        };
        let result = match read_item_state(&conn, id) {
            Ok(state_name) => match state_name.as_str() {
                "planning" => state::submit_plan(&mut conn, id, &token, &document, tree),
                "revising" => state::submit_revision(&mut conn, id, &token, &document, tree),
                "preparing" => state::submit_prepare(&mut conn, id, &token, &document),
                "applying" => state::submit_apply(&mut conn, id, &token, &document),
                _ => Err(Error::Conflict {
                    state: state_name,
                    message: "submit requires planning, revising, preparing, or applying".into(),
                }),
            },
            Err(err) => Err(err),
        };
        match result {
            Ok(()) => read_plan_rev(&conn, id),
            Err(err) => Err(err),
        }
    };
    match submitted {
        Ok((state_name, rev)) => finish_plan(
            shared,
            id,
            json!({
                "id": id,
                "state": state_name,
                "plan_rev": rev,
                "plan_url": shared.config.plan_url(id),
            }),
            slot,
        ),
        Err(err) => fail(err),
    }
}

/// Plan and revise claims store the primary checkout and the detached HEAD.
/// A later submit cannot reconstruct either, so a missing snapshot is a refusal.
fn item_submit_facts(
    shared: &Shared,
    id: &str,
) -> Result<(state::DetachedWorktree, Option<(PathBuf, PathBuf)>)> {
    let row = {
        let conn = lock_db(&shared.db)?;
        conn.query_row(
            "SELECT repo, claim_role, claim_snapshot, state FROM items WHERE id = ?1",
            params![id],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )
        .optional()?
    };
    let Some((repo, role, snapshot, state)) = row else {
        return Err(Error::NotFound(id.to_string()));
    };
    // A stale submit still reports the state-machine conflict. Git facts only
    // apply while a plan or revise claim can still accept the document.
    if state != "planning" && state != "revising" {
        return Ok((state::DetachedWorktree::unchanged(), None));
    }
    let Some(repo) = repo.filter(|path| !path.is_empty()) else {
        return Ok((state::DetachedWorktree::unchanged(), None));
    };
    if !render::safe_id(id) {
        return Err(Error::NotFound(id.to_string()));
    }
    let slot = match role.as_deref() {
        Some("plan") => "plan",
        Some("revise") => "revise",
        _ => {
            return Err(Error::Conflict {
                state,
                message: "plan submit has no claim role".into(),
            })
        }
    };
    let stored = snapshot
        .as_deref()
        .and_then(parse_claim_snapshot)
        .ok_or_else(|| Error::Conflict {
            state: state.clone(),
            message: "claim snapshot is missing".into(),
        })?;
    let worktree =
        crate::config::worktree_slot(&shared.config.data_dir, &shared.config.work_root, id, slot);
    let repo = PathBuf::from(repo);
    let live = crate::git::snapshot(&worktree)?;
    let primary = crate::git::snapshot(&repo)?;
    if primary.head != stored.head
        || primary.branch != stored.branch
        || primary.porcelain != stored.porcelain
    {
        return Err(Error::Conflict {
            state,
            message: "primary checkout changed".into(),
        });
    }
    Ok((
        state::DetachedWorktree {
            clean: live.porcelain.is_empty(),
            head_unchanged: live.head == stored.worktree_head,
        },
        Some((repo, worktree)),
    ))
}

struct StoredSnapshot {
    head: String,
    branch: String,
    porcelain: String,
    worktree_head: String,
}

fn parse_claim_snapshot(text: &str) -> Option<StoredSnapshot> {
    let value: Value = serde_json::from_str(text).ok()?;
    let field = |key: &str| {
        value
            .get(key)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
    };
    Some(StoredSnapshot {
        head: field("head")?,
        branch: field("branch")?,
        porcelain: value.get("porcelain").and_then(Value::as_str)?.to_string(),
        worktree_head: field("worktree_head")?,
    })
}

/// Job submit stays on the socket. Git facts are read here so an MCP client
/// cannot declare the tree clean or choose `diff_ref`.
fn job_submit_response(shared: &Shared, id: &str, req: &Request) -> Response {
    let obj = match json_object(&req.body) {
        Ok(obj) => obj,
        Err(err) => return fail(err),
    };
    let token = match required_string(&obj, "claim_token") {
        Ok(token) if token.is_empty() => {
            return fail(Error::Invalid("claim_token is empty".into()));
        }
        Ok(token) => token,
        Err(err) => return fail(err),
    };
    let row = {
        let conn = match lock_db(&shared.db) {
            Ok(conn) => conn,
            Err(err) => return fail(err),
        };
        match load_job_submit(&conn, id) {
            Ok(row) => row,
            Err(err) => return fail(err),
        }
    };
    let submitted = match row.role.as_str() {
        "implement" => submit_held_implement(&shared.db, id, &token, &row),
        "review" => {
            let Some(document_value) = obj.get("document") else {
                return fail(Error::Invalid("document is required".into()));
            };
            let document = match document_text(document_value) {
                Ok(document) => document,
                Err(err) => return fail(err),
            };
            submit_held_review(&shared.db, id, &token, &document, &row)
        }
        _ => {
            return fail(Error::Invalid(
                "job submit requires an implement or review claim".into(),
            ))
        }
    };
    match submitted {
        Ok(()) => {
            let conn = match lock_db(&shared.db) {
                Ok(conn) => conn,
                Err(err) => return fail(err),
            };
            match job_view(&conn, id) {
                Ok((job_state, item_id, item_state)) => Response::json(
                    200,
                    json!({
                        "id": id,
                        "kind": "job",
                        "state": job_state,
                        "item_id": item_id,
                        "item_state": item_state,
                    }),
                ),
                Err(err) => fail(err),
            }
        }
        Err(err) => fail(err),
    }
}

struct JobSubmitRow {
    role: String,
    worktree: PathBuf,
    base_sha: String,
    branch: String,
}

fn load_job_submit(conn: &Connection, id: &str) -> Result<JobSubmitRow> {
    let row = conn
        .query_row(
            "SELECT claim_role, worktree, base_sha, item_id, branch FROM jobs WHERE id = ?1",
            params![id],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            },
        )
        .optional()?;
    let Some((role, worktree, base, item_id, branch)) = row else {
        return Err(Error::NotFound(id.to_string()));
    };
    let role = role.ok_or_else(|| Error::Conflict {
        state: "unclaimed".into(),
        message: "job is not claimed".into(),
    })?;
    let worktree = worktree
        .filter(|path| !path.is_empty())
        .ok_or_else(|| Error::Invalid("worktree is missing".into()))?;
    let base_sha = base
        .filter(|sha| !sha.is_empty())
        .ok_or_else(|| Error::Invalid("base_sha is unset".into()))?;
    let branch = branch
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| format!("keel/{item_id}/{id}"));
    Ok(JobSubmitRow {
        role,
        worktree: PathBuf::from(worktree),
        base_sha,
        branch,
    })
}

fn submit_held_implement(
    db: &Mutex<Connection>,
    id: &str,
    token: &str,
    row: &JobSubmitRow,
) -> Result<()> {
    // Git stays outside the writer mutex. The client does not supply the sha.
    let snap = crate::git::snapshot(&row.worktree)?;
    let tree = state::ImplementWorktree {
        clean: snap.porcelain.is_empty(),
        on_branch: snap.branch == row.branch,
        head_is_base: snap.head == row.base_sha,
    };
    let mut conn = lock_db(db)?;
    state::submit_implement(&mut conn, id, token, &snap.head, tree)
}

fn submit_held_review(
    db: &Mutex<Connection>,
    id: &str,
    token: &str,
    document: &str,
    row: &JobSubmitRow,
) -> Result<()> {
    let snap = crate::git::snapshot(&row.worktree)?;
    let tree = state::DetachedWorktree {
        clean: snap.porcelain.is_empty(),
        // Review checkouts are detached at base_sha. A moved HEAD is not this claim.
        head_unchanged: snap.head == row.base_sha,
    };
    let mut conn = lock_db(db)?;
    state::submit_review(&mut conn, id, token, document, tree)
}

fn finish_plan(
    shared: &Shared,
    id: &str,
    mut body: Value,
    worktree: Option<(PathBuf, PathBuf)>,
) -> Response {
    if let Err(err) = publish_plan(shared, id) {
        body["warning"] = json!(format!("plan was not written: {err}"));
    }
    // The claim is already cleared. A failed remove must not roll that back.
    if let Some((repo, path)) = worktree {
        if let Err(err) = crate::git::remove_worktree(&repo, &path) {
            let message = format!("plan worktree was not removed: {err}");
            body["warning"] = match body.get("warning").and_then(Value::as_str) {
                Some(existing) => json!(format!("{existing}; {message}")),
                None => json!(message),
            };
        }
    }
    Response::json(200, body)
}

fn plan_response(shared: &Shared, id: &str, rev: Option<i64>) -> Response {
    let current = {
        let conn = match lock_db(&shared.db) {
            Ok(conn) => conn,
            Err(err) => return fail(err),
        };
        match read_plan_rev(&conn, id) {
            Ok((_, rev)) => rev,
            Err(err) => return fail(err),
        }
    };
    // `plan_rev` 0 means the column has never been written.
    if current < 1 {
        return missing(&format!("{id}/plan"));
    }
    let rev = rev.unwrap_or(current);
    let path = plan_file(shared, id, rev);
    // The current page is a projection of the stored JSON. Re-render it so a
    // layout fix reaches a plan that was written by an older binary. Older
    // revisions stay as they were submitted.
    if rev == current {
        if let Err(err) = publish_plan(shared, id) {
            if !path.is_file() {
                return fail(err);
            }
        }
    }
    match fs::read_to_string(&path) {
        Ok(text) => Response::html(text),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => missing(&format!("plan r{rev}")),
        Err(err) => fail(err.into()),
    }
}

fn plan_file(shared: &Shared, id: &str, rev: i64) -> PathBuf {
    shared
        .config
        .docs_dir
        .join(id)
        .join("plan")
        .join(format!("r{rev}.html"))
}

fn review_response(shared: &Shared, item_id: &str, job_id: &str) -> Response {
    let rev = {
        let conn = match lock_db(&shared.db) {
            Ok(conn) => conn,
            Err(err) => return fail(err),
        };
        match read_review_rev(&conn, item_id, job_id) {
            Ok(rev) => rev,
            Err(err) => return fail(err),
        }
    };
    let Some(rev) = rev else {
        return missing(&format!("{item_id}/jobs/{job_id}/review"));
    };
    let path = review_file(shared, item_id, job_id, rev);
    if let Err(err) = publish_review(shared, item_id, job_id) {
        if !path.is_file() {
            return fail(err);
        }
    }
    match fs::read_to_string(&path) {
        Ok(text) => Response::html(text),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            missing(&format!("review r{rev}"))
        }
        Err(err) => fail(err.into()),
    }
}

fn review_file(shared: &Shared, item_id: &str, job_id: &str, rev: i64) -> PathBuf {
    shared
        .config
        .docs_dir
        .join(item_id)
        .join("jobs")
        .join(job_id)
        .join("review")
        .join(format!("r{rev}.html"))
}

fn read_review_rev(conn: &Connection, item_id: &str, job_id: &str) -> Result<Option<i64>> {
    let row = conn
        .query_row(
            "SELECT item_id, review_rev FROM jobs WHERE id = ?1",
            params![job_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        )
        .optional()?;
    let Some((owner, rev)) = row else {
        return Err(Error::NotFound(job_id.to_string()));
    };
    if owner != item_id || rev < 1 {
        return Ok(None);
    }
    Ok(Some(rev))
}

fn publish_review(shared: &Shared, item_id: &str, job_id: &str) -> Result<()> {
    if !render::safe_id(item_id) || !render::safe_id(job_id) {
        return Err(Error::NotFound(job_id.to_string()));
    }
    let review = {
        let conn = lock_db(&shared.db)?;
        match load_review(&conn, item_id, job_id)? {
            Some(review) => review,
            None => return Ok(()),
        }
    };
    let html = render::review_page(&review);
    let canonical = review_file(shared, item_id, job_id, review.rev);
    write_atomic(&canonical, html.as_bytes())?;
    if let Err(err) = set_review_relpath(shared, job_id, item_id, review.rev) {
        eprintln!("keel: review {job_id} relpath not recorded: {err}");
    }
    let published = shared
        .config
        .publish_root
        .join("keel")
        .join(item_id)
        .join(format!("review-{job_id}.html"));
    if let Err(err) = write_atomic(&published, html.as_bytes()) {
        eprintln!("keel: publish review {job_id} failed: {err}");
    }
    Ok(())
}

fn load_review(conn: &Connection, item_id: &str, job_id: &str) -> Result<Option<ReviewView>> {
    let row = conn
        .query_row(
            "SELECT j.title, j.state, j.review_rev, j.review_json, j.updated_at,
                    j.base_sha, j.diff_ref, i.repo, i.state
             FROM jobs j JOIN items i ON i.id = j.item_id
             WHERE j.id = ?1 AND j.item_id = ?2",
            params![job_id, item_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, String>(8)?,
                ))
            },
        )
        .optional()?;
    let Some((title, state_name, rev, json, updated_at, base, head, repo, item_state)) = row else {
        return Ok(None);
    };
    let Some(json) = json.filter(|text| !text.is_empty()) else {
        return Ok(None);
    };
    if rev < 1 {
        return Ok(None);
    }
    let stored: Value = serde_json::from_str(&json)
        .map_err(|err| Error::Invalid(format!("review is not JSON: {err}")))?;
    if !stored.is_object() {
        return Err(Error::Invalid(
            "review document must be a JSON object".into(),
        ));
    }
    let verdict = stored
        .get("verdict")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let summary = stored
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let base = base.unwrap_or_default();
    let head = head.unwrap_or_default();
    let stat = match repo {
        Some(repo) if !base.is_empty() && !head.is_empty() => {
            crate::git::diff_stat(std::path::Path::new(&repo), &base, &head).unwrap_or_default()
        }
        _ => String::new(),
    };
    Ok(Some(ReviewView {
        item_id: item_id.to_string(),
        job_id: job_id.to_string(),
        title,
        state: state_name,
        summary,
        rev,
        updated_at,
        verdict,
        base,
        head,
        stat,
        stored,
        fixer: fixer_count(conn, item_id, &item_state)?,
    }))
}

fn set_review_relpath(shared: &Shared, job_id: &str, item_id: &str, rev: i64) -> Result<()> {
    let rel = format!("docs/{item_id}/jobs/{job_id}/review/r{rev}.html");
    let conn = lock_db(&shared.db)?;
    conn.execute(
        "UPDATE jobs SET review_relpath = ?1
         WHERE id = ?2 AND item_id = ?3 AND review_relpath IS NOT ?1",
        params![rel, job_id, item_id],
    )?;
    Ok(())
}

/// Same path as the card: canonical file, then a best-effort artifact copy.
/// Only the current revision is published. Older `rN` files stay where submit wrote them.
fn publish_plan(shared: &Shared, id: &str) -> Result<()> {
    if !render::safe_id(id) {
        return Err(Error::NotFound(id.to_string()));
    }
    let plan = {
        let conn = lock_db(&shared.db)?;
        match load_plan(&conn, id, &shared.config)? {
            Some(plan) => plan,
            None => return Ok(()),
        }
    };
    let html = render::plan_page(&plan);
    let canonical = plan_file(shared, &plan.id, plan.plan_rev);
    // The database lock is not held across the disk write.
    write_atomic(&canonical, html.as_bytes())?;
    // The file is durable. A failed column update is repaired on the next plan read.
    if let Err(err) = set_plan_relpath(shared, &plan.id, plan.plan_rev) {
        eprintln!("keel: plan {} relpath not recorded: {err}", plan.id);
    }
    let published = shared
        .config
        .publish_root
        .join("keel")
        .join(&plan.id)
        .join("plan.html");
    // The artifact copy is best-effort. The canonical file is the record.
    if let Err(err) = write_atomic(&published, html.as_bytes()) {
        eprintln!("keel: publish plan {} failed: {err}", plan.id);
    }
    Ok(())
}

pub(crate) fn load_plan(conn: &Connection, id: &str, config: &Config) -> Result<Option<PlanView>> {
    let row = conn
        .query_row(
            "SELECT id, title, state, summary, plan_rev, plan_json, updated_at
             FROM items WHERE id = ?1",
            params![id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, String>(6)?,
                ))
            },
        )
        .optional()?;
    let Some((item_id, title, state_name, _summary, plan_rev, plan_json, updated_at)) = row else {
        return Err(Error::NotFound(id.to_string()));
    };
    let Some(plan_json) = plan_json.filter(|text| !text.is_empty()) else {
        return Ok(None);
    };
    if plan_rev < 1 {
        return Ok(None);
    }
    let document = state::validate_plan_json(&plan_json)?;
    let db_jobs = load_job_views(conn, id)?;
    let jobs = if db_jobs.is_empty() {
        // No rows yet. Still list subjobs so plan review shows the tree.
        views_from_plan(&document.jobs)
    } else {
        db_jobs
    };
    let previous_url = if plan_rev > 1 {
        Some(config.plan_rev_url(id, plan_rev - 1))
    } else {
        None
    };
    Ok(Some(PlanView {
        id: item_id,
        title,
        state: state_name,
        summary: document.summary,
        plan_rev,
        updated_at,
        previous_url,
        open_points: load_points(conn, id)?,
        sections: sections_of(&plan_json),
        jobs,
    }))
}

fn sections_of(document: &str) -> Vec<PlanSection> {
    let Ok(value) = serde_json::from_str::<Value>(document) else {
        return Vec::new();
    };
    let Some(list) = value.get("sections").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut sections = Vec::new();
    for entry in list {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let heading = obj
            .get("heading")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let body = obj
            .get("body")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if heading.is_empty() && body.is_empty() {
            continue;
        }
        sections.push(PlanSection { heading, body });
    }
    sections
}

fn load_points(conn: &Connection, id: &str) -> Result<Vec<PointView>> {
    let mut stmt =
        conn.prepare("SELECT id, text, status FROM open_points WHERE item_id = ?1 ORDER BY id")?;
    let points = stmt.query_map(params![id], |row| {
        Ok(PointView {
            id: row.get(0)?,
            text: row.get(1)?,
            status: row.get(2)?,
        })
    })?;
    let mut out = Vec::new();
    for point in points {
        out.push(point?);
    }
    Ok(out)
}

fn views_from_plan(jobs: &[state::PlanJob]) -> Vec<PlanJobView> {
    let mut out = Vec::new();
    for job in jobs {
        let container = !job.subjobs.is_empty();
        out.push(PlanJobView {
            id: None,
            parent_id: None,
            title: job.title.clone(),
            acceptance: job.acceptance.clone(),
            kind: job.kind.clone(),
            container,
        });
        // No row id yet. The title is what the child points at so the page can indent.
        for child in &job.subjobs {
            out.push(PlanJobView {
                id: None,
                parent_id: Some(job.title.clone()),
                title: child.title.clone(),
                acceptance: child.acceptance.clone(),
                kind: child.kind.clone(),
                container: false,
            });
        }
    }
    out
}

fn load_job_views(conn: &Connection, id: &str) -> Result<Vec<PlanJobView>> {
    let mut stmt = conn.prepare(
        "SELECT id, parent_job_id, title, acceptance, COALESCE(kind, 'code')
         FROM jobs WHERE item_id = ?1 ORDER BY ord, id",
    )?;
    let rows = stmt.query_map(params![id], |row| {
        Ok(PlanJobView {
            id: row.get(0)?,
            parent_id: row.get(1)?,
            title: row.get(2)?,
            acceptance: row.get(3)?,
            kind: row.get(4)?,
            container: false,
        })
    })?;
    let mut jobs = Vec::new();
    for job in rows {
        jobs.push(job?);
    }
    let parents: Vec<String> = jobs
        .iter()
        .filter_map(|job| job.parent_id.clone())
        .collect();
    for job in &mut jobs {
        if job
            .id
            .as_ref()
            .is_some_and(|id| parents.iter().any(|parent| parent == id))
        {
            job.container = true;
        }
    }
    Ok(jobs)
}

fn read_item_state(conn: &Connection, id: &str) -> Result<String> {
    conn.query_row(
        "SELECT state FROM items WHERE id = ?1",
        params![id],
        |row| row.get(0),
    )
    .optional()?
    .ok_or_else(|| Error::NotFound(id.to_string()))
}

fn read_plan_rev(conn: &Connection, id: &str) -> Result<(String, i64)> {
    conn.query_row(
        "SELECT state, plan_rev FROM items WHERE id = ?1",
        params![id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()?
    .ok_or_else(|| Error::NotFound(id.to_string()))
}

fn set_plan_relpath(shared: &Shared, id: &str, rev: i64) -> Result<()> {
    let rel = format!("docs/{id}/plan/r{rev}.html");
    let conn = lock_db(&shared.db)?;
    conn.execute(
        "UPDATE items SET plan_relpath = ?1 WHERE id = ?2 AND plan_relpath IS NOT ?1",
        params![rel, id],
    )?;
    Ok(())
}

fn require_cli(surface_cli: bool) -> Result<()> {
    if surface_cli {
        Ok(())
    } else {
        Err(Error::Invalid("this route is cli only".into()))
    }
}

fn json_object(body: &[u8]) -> Result<Map<String, Value>> {
    let value: Value =
        serde_json::from_slice(body).map_err(|err| Error::Invalid(format!("json: {err}")))?;
    value
        .as_object()
        .cloned()
        .ok_or_else(|| Error::Invalid("expected a JSON object".into()))
}

fn json_object_or_empty(body: &[u8]) -> Result<Map<String, Value>> {
    if body.is_empty() {
        return Ok(Map::new());
    }
    json_object(body)
}

fn document_text(value: &Value) -> Result<String> {
    match value {
        Value::String(text) => Ok(text.clone()),
        Value::Object(_) => {
            serde_json::to_string(value).map_err(|err| Error::Invalid(format!("document: {err}")))
        }
        _ => Err(Error::Invalid(
            "document must be a JSON object or a JSON string".into(),
        )),
    }
}

fn optional_bool(obj: &Map<String, Value>, key: &str) -> Result<bool> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(Error::Invalid(format!("{key} must be a boolean"))),
    }
}

fn set_card_relpath(shared: &Shared, id: &str) -> Result<()> {
    let rel = format!("docs/{id}/card.html");
    let conn = lock_db(&shared.db)?;
    conn.execute(
        "UPDATE items SET card_relpath = ?1 WHERE id = ?2 AND card_relpath IS NOT ?1",
        params![rel, id],
    )?;
    Ok(())
}

fn lock_db(db: &Mutex<Connection>) -> Result<std::sync::MutexGuard<'_, Connection>> {
    db.lock()
        .map_err(|_| Error::Invalid("database lock poisoned".into()))
}

pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut tmp_name = path.as_os_str().to_owned();
    tmp_name.push(".tmp");
    let tmp = PathBuf::from(tmp_name);
    {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    if let Some(parent) = path.parent() {
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

fn bind_socket(path: &Path) -> Result<UnixListener> {
    let listener = UnixListener::bind(path)?;
    let mut perms = fs::metadata(path)?.permissions();
    perms.set_mode(0o600);
    fs::set_permissions(path, perms)?;
    Ok(listener)
}

fn ensure_private_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path)?;
    let mut perms = fs::metadata(path)?.permissions();
    perms.set_mode(0o700);
    fs::set_permissions(path, perms)?;
    Ok(())
}

/// Exclusive flock on the sidecar next to `keel.db`. Never replace that inode:
/// a new file would not conflict with a lock still held on the old one.
pub(crate) fn acquire_lock(path: &Path) -> Result<LockGuard> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .open(path)?;
    let mut perms = file.metadata()?.permissions();
    perms.set_mode(0o600);
    file.set_permissions(perms)?;
    let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::WouldBlock {
            let pid = fs::read_to_string(path)
                .ok()
                .and_then(|text| parse_lock(&text))
                .map(|(pid, _)| pid.to_string())
                .unwrap_or_else(|| "unknown".into());
            return Err(Error::Invalid(format!(
                "daemon already running (pid {pid})"
            )));
        }
        return Err(err.into());
    }
    let pid = std::process::id();
    let start = read_proc_starttime(pid).ok_or_else(|| {
        #[cfg(target_os = "linux")]
        let message = "could not read this process starttime from /proc";
        #[cfg(target_os = "macos")]
        let message = "could not read this process starttime";
        Error::Invalid(message.into())
    })?;
    write_lock(&mut file, pid, &start)?;
    Ok(LockGuard { file, pid, start })
}

fn write_lock(file: &mut File, pid: u32, start: &str) -> Result<()> {
    file.seek(SeekFrom::Start(0))?;
    file.set_len(0)?;
    writeln!(file, "{pid} {start}")?;
    file.sync_all()?;
    Ok(())
}

fn read_lock_file(file: &mut File) -> Result<Option<(u32, String)>> {
    file.seek(SeekFrom::Start(0))?;
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    Ok(parse_lock(&text))
}

fn parse_lock(text: &str) -> Option<(u32, String)> {
    let mut parts = text.split_whitespace();
    let pid = parts.next()?.parse::<u32>().ok()?;
    let start = parts.next()?.to_string();
    if pid == 0 || start.is_empty() {
        return None;
    }
    Some((pid, start))
}

pub(crate) fn read_proc_starttime(pid: u32) -> Option<String> {
    crate::psinfo::read_starttime(pid)
}

fn is_idle(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
    )
}

#[cfg(test)]
pub(crate) struct Rm(pub PathBuf);

#[cfg(test)]
impl Drop for Rm {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
pub(crate) fn scratch_dir() -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "keel-d-{}-{}-{}",
        std::process::id(),
        n,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&path).unwrap();
    path
}

#[cfg(test)]
pub(crate) fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

#[cfg(test)]
pub(crate) fn boot_at(root: &Path) -> Result<(Config, Running)> {
    let mut last = None;
    for _ in 0..5 {
        let cfg = crate::config::isolated(root, free_port());
        match Running::start(cfg.clone()) {
            Ok(running) => return Ok((cfg, running)),
            Err(err) => last = Some(err),
        }
    }
    Err(last.unwrap_or_else(|| Error::Invalid("daemon did not start".into())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::isolated;
    use crate::state::RawIntake;
    use std::os::unix::net::UnixListener as StdUnix;

    #[test]
    fn auto_plan_starts_once_and_a_trust_block_names_the_repo() {
        assert_eq!(
            with_trust_repo("herdr agent prompt: agent_not_ready", None),
            "herdr agent prompt: agent_not_ready"
        );
        assert_eq!(
            with_trust_repo("herdr agent prompt: agent_not_ready", Some("/src/plutus")),
            "herdr agent prompt: agent_not_ready; trust the repository: /src/plutus"
        );
        assert_eq!(
            with_trust_repo("claude is not on PATH", Some("/src/plutus")),
            "claude is not on PATH"
        );

        let mut conn = crate::db::open_in_memory().unwrap();
        let raw = RawIntake {
            source: "teams".into(),
            external_id: None,
            title: "Rotate the key".into(),
            body: "body".into(),
            repo: None,
            target_branch: None,
            kind: "ops".into(),
            drop_reason: None,
            link: None,
            adapter: None,
            reply_target: None,
            project: None,
        };
        let id = state::create_item(&mut conn, raw.clone()).unwrap();
        let teams = BTreeSet::from(["teams".to_string()]);
        assert!(wants_auto_plan(&conn, &id, &teams).unwrap());
        assert!(!wants_auto_plan(&conn, &id, &BTreeSet::new()).unwrap());
        conn.execute(
            "INSERT INTO events (at, actor, item_id, kind, detail)
             VALUES ('2026-12-04T00:00:00Z', 'daemon', ?1, 'claim', 'plan')",
            params![id],
        )
        .unwrap();
        assert!(!wants_auto_plan(&conn, &id, &teams).unwrap());
        conn.execute(
            "INSERT INTO events (at, actor, item_id, kind, detail)
             VALUES ('2026-12-04T00:00:00Z', 'daemon', ?1, 'release', '')",
            params![id],
        )
        .unwrap();
        assert!(wants_auto_plan(&conn, &id, &teams).unwrap());
        conn.execute(
            "INSERT INTO events (at, actor, item_id, kind, detail)
             VALUES ('2026-12-04T00:00:01Z', 'daemon', ?1, 'claim', 'plan')",
            params![id],
        )
        .unwrap();
        assert!(!wants_auto_plan(&conn, &id, &teams).unwrap());
        // Another step's restart does not reopen this plan.
        conn.execute(
            "INSERT INTO events (at, actor, item_id, kind, detail, from_state)
             VALUES ('2026-12-04T00:00:02Z', 'reaper', ?1, 'release', 'restart', 'implementing')",
            params![id],
        )
        .unwrap();
        assert!(!wants_auto_plan(&conn, &id, &teams).unwrap());
        conn.execute(
            "INSERT INTO events (at, actor, item_id, kind, detail, from_state)
             VALUES ('2026-12-04T00:00:03Z', 'reaper', ?1, 'release', 'restart', 'planning')",
            params![id],
        )
        .unwrap();
        assert!(wants_auto_plan(&conn, &id, &teams).unwrap());
        conn.execute(
            "INSERT INTO events (at, actor, item_id, kind, detail, from_state)
             VALUES ('2026-12-04T00:00:04Z', 'daemon', ?1, 'claim', 'plan', 'inbox'),
                    ('2026-12-04T00:00:05Z', 'human', ?1, 'release', '', 'planning')",
            params![id],
        )
        .unwrap();
        assert!(!wants_auto_plan(&conn, &id, &teams).unwrap());
        assert!(!pending_restart(&conn, &id, "preparing", "prepare").unwrap());
        conn.execute(
            "INSERT INTO events (at, actor, item_id, kind, detail, from_state)
             VALUES ('2026-12-04T00:00:06Z', 'reaper', ?1, 'release', 'restart', 'preparing')",
            params![id],
        )
        .unwrap();
        assert!(pending_restart(&conn, &id, "preparing", "prepare").unwrap());
        conn.execute(
            "INSERT INTO events (at, actor, item_id, kind, detail)
             VALUES ('2026-12-04T00:00:07Z', 'daemon', ?1, 'claim', 'prepare')",
            params![id],
        )
        .unwrap();
        assert!(!pending_restart(&conn, &id, "preparing", "prepare").unwrap());

        let mut board = raw.clone();
        board.source = "board".into();
        let unfiled = state::create_item(&mut conn, board).unwrap();
        assert!(!wants_auto_plan(&conn, &unfiled, &teams).unwrap());
        conn.execute("UPDATE items SET filed = 1 WHERE id = ?1", params![unfiled])
            .unwrap();
        let board_sources = BTreeSet::from(["board".to_string()]);
        assert!(wants_auto_plan(&conn, &unfiled, &board_sources).unwrap());
    }

    #[test]
    fn lost_sessions_skip_a_cli_claim_and_an_unexpired_timer_row() {
        let mut conn = crate::db::open_in_memory().unwrap();
        let raw = RawIntake {
            source: "cli".into(),
            external_id: None,
            title: "Held".into(),
            body: "body".into(),
            repo: None,
            target_branch: None,
            kind: "code".into(),
            drop_reason: None,
            link: None,
            adapter: None,
            reply_target: None,
            project: None,
        };
        let cli = state::create_item(&mut conn, raw.clone()).unwrap();
        state::claim_item(
            &mut conn,
            &cli,
            state::ClaimSpec::daemon("cli:one", state::Role::Plan),
        )
        .unwrap();
        let claude = state::create_item(&mut conn, raw.clone()).unwrap();
        state::claim_item(
            &mut conn,
            &claude,
            state::ClaimSpec::daemon("claude:one", state::Role::Plan),
        )
        .unwrap();
        let grok = state::create_item(&mut conn, raw).unwrap();
        state::claim_item(
            &mut conn,
            &grok,
            state::ClaimSpec::daemon("grok:one", state::Role::Plan),
        )
        .unwrap();
        let startup = lost_sessions(&conn, false).unwrap();
        let ids: Vec<_> = startup.iter().map(|row| row.id.clone()).collect();
        assert!(ids.contains(&claude), "{ids:?}");
        assert!(ids.contains(&grok), "{ids:?}");
        assert!(!ids.contains(&cli), "{ids:?}");
        conn.execute("UPDATE items SET lease_until = '2999-01-01T00:00:00Z'", [])
            .unwrap();
        assert!(lost_sessions(&conn, true).unwrap().is_empty());
        conn.execute(
            "UPDATE items SET lease_until = '2000-01-01T00:00:00Z' WHERE id = ?1",
            params![claude],
        )
        .unwrap();
        let expired = lost_sessions(&conn, true).unwrap();
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].id, claude);
        assert!(expired[0].claude);
        assert_eq!(expired[0].role, state::Role::Plan);
    }

    #[test]
    fn an_omitted_project_uses_config_and_an_explicit_tag_wins() {
        let _rm = Rm(scratch_dir());
        let mut cfg = isolated(&_rm.0, free_port());
        cfg.project = Some("plant".into());
        let running = Running::start(cfg.clone()).unwrap();

        let created = api(
            &cfg,
            "POST",
            "/v1/items",
            Some(br#"{"title":"From config","body":"b"}"#),
        );
        assert_eq!(
            created.status,
            200,
            "{}",
            String::from_utf8_lossy(&created.body)
        );
        let created: Value = serde_json::from_slice(&created.body).unwrap();
        let id = created["id"].as_str().unwrap();
        let shown = api(&cfg, "GET", &format!("/v1/items/{id}"), None);
        let shown: Value = serde_json::from_slice(&shown.body).unwrap();
        assert_eq!(shown["project"], "plant");
        let card =
            String::from_utf8(tcp(&cfg, "GET", &format!("/i/{id}/card"), None).body).unwrap();
        assert!(card.contains("<span class=\"chip\">#plant</span>"));
        let board = String::from_utf8(tcp(&cfg, "GET", "/board", None).body).unwrap();
        assert!(board.contains("<span class=\"tag\">#plant</span>"));

        let named = api(
            &cfg,
            "POST",
            "/v1/items",
            Some(b"{\"title\":\"Named\",\"body\":\"b\",\"project\":\"#Other\"}"),
        );
        assert_eq!(
            named.status,
            200,
            "{}",
            String::from_utf8_lossy(&named.body)
        );
        let named: Value = serde_json::from_slice(&named.body).unwrap();
        let named_id = named["id"].as_str().unwrap();
        let shown = api(&cfg, "GET", &format!("/v1/items/{named_id}"), None);
        let shown: Value = serde_json::from_slice(&shown.body).unwrap();
        assert_eq!(shown["project"], "other");

        let cleared = api(
            &cfg,
            "POST",
            "/v1/items",
            Some(br#"{"title":"Clear","body":"b","project":""}"#),
        );
        assert_eq!(
            cleared.status,
            200,
            "{}",
            String::from_utf8_lossy(&cleared.body)
        );
        let cleared: Value = serde_json::from_slice(&cleared.body).unwrap();
        let cleared_id = cleared["id"].as_str().unwrap();
        let shown = api(&cfg, "GET", &format!("/v1/items/{cleared_id}"), None);
        let shown: Value = serde_json::from_slice(&shown.body).unwrap();
        assert!(shown["project"].is_null());
        let card = String::from_utf8(tcp(&cfg, "GET", &format!("/i/{cleared_id}/card"), None).body)
            .unwrap();
        assert!(!card.contains("#plant"));
        assert!(!card.contains("#other"));

        let bad = api(
            &cfg,
            "POST",
            "/v1/items",
            Some(b"{\"title\":\"Bad\",\"body\":\"b\",\"project\":\"##no\"}"),
        );
        assert_eq!(bad.status, 400, "{}", String::from_utf8_lossy(&bad.body));
        assert!(String::from_utf8_lossy(&bad.body).contains("project"));
        drop(running);
    }

    #[test]
    fn a_frame_ping_shares_the_socket_with_http_and_the_document_port_stays_http() {
        let root = scratch_dir();
        let _rm = Rm(root.clone());
        let (cfg, running) = boot_at(&root).unwrap();
        let mut stream = UnixStream::connect(&cfg.socket_path).unwrap();
        keel_wire::write_message(
            &mut stream,
            keel_wire::TAG_REQUEST,
            4,
            &keel_wire::Request::Ping,
        )
        .unwrap();
        let (header, response): (keel_wire::Header, keel_wire::Response) =
            keel_wire::read_message(&mut stream, None).unwrap();
        assert_eq!(header.corr, 4);
        assert_eq!(response, keel_wire::Response::Pong);
        keel_wire::write_message(
            &mut stream,
            keel_wire::TAG_REQUEST,
            5,
            &keel_wire::Request::Board,
        )
        .unwrap();
        let (_, board): (keel_wire::Header, keel_wire::Response) =
            keel_wire::read_message(&mut stream, None).unwrap();
        assert_eq!(
            board,
            keel_wire::Response::Board(keel_wire::BoardSnap {
                items: Vec::new(),
                permits: Vec::new(),
                plan_review: Vec::new(),
                feedback: Vec::new(),
            })
        );
        drop(stream);
        let status = api(&cfg, "GET", "/v1/status", None);
        assert_eq!(status.status, 200);
        let mut tcp = std::net::TcpStream::connect(("127.0.0.1", cfg.port)).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        tcp.set_write_timeout(Some(Duration::from_secs(3))).unwrap();
        keel_wire::write_message(
            &mut tcp,
            keel_wire::TAG_REQUEST,
            1,
            &keel_wire::Request::Ping,
        )
        .unwrap();
        std::io::Write::write_all(&mut tcp, b"\r\n\r\n").unwrap();
        let response = http::read_response(&mut tcp).unwrap();
        assert_ne!(response.status, 200);
        assert!(!response.body.starts_with(&[0]));
        drop(running);
    }

    fn api(cfg: &Config, method: &str, path: &str, body: Option<&[u8]>) -> Response {
        let mut stream = UnixStream::connect(&cfg.socket_path).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        crate::cli::admin_exchange(&mut stream, "internal", method, path, body).unwrap()
    }

    #[test]
    fn the_unix_socket_rejects_raw_http() {
        let _rm = Rm(scratch_dir());
        let (cfg, running) = boot_at(&_rm.0).unwrap();
        let mut stream = UnixStream::connect(&cfg.socket_path).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        stream
            .write_all(b"GET /v1/status HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let mut buf = [0u8; 16];
        let read = stream.read(&mut buf).unwrap_or(0);
        assert_eq!(read, 0, "unix socket answered HTTP: {:?}", &buf[..read]);
        let log = fs::read_to_string(cfg.data_dir.join("logs/daemon.log")).unwrap_or_default();
        assert!(log.contains("frame rejected bad magic"), "{log}");
        drop(running);
    }

    fn tcp(cfg: &Config, method: &str, path: &str, body: Option<&[u8]>) -> Response {
        tcp_with(cfg, method, path, body, &[])
    }

    fn tcp_with(
        cfg: &Config,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
        headers: &[(&str, &str)],
    ) -> Response {
        let mut stream = TcpStream::connect(("127.0.0.1", cfg.port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        http::exchange_with(&mut stream, method, path, body, headers).unwrap()
    }

    fn post_item(cfg: &Config, title: &str, body: &str) -> Value {
        let payload = json!({
            "source": "cli",
            "title": title,
            "body": body,
        });
        let response = api(
            cfg,
            "POST",
            "/v1/items",
            Some(payload.to_string().as_bytes()),
        );
        assert_eq!(
            response.status,
            200,
            "{}",
            String::from_utf8_lossy(&response.body)
        );
        serde_json::from_slice(&response.body).unwrap()
    }

    #[test]
    fn dead_pid_and_stale_socket_are_replaced() {
        let _rm = Rm(scratch_dir());
        let cfg = isolated(&_rm.0, free_port());
        fs::create_dir_all(&cfg.data_dir).unwrap();
        fs::create_dir_all(&cfg.runtime_dir).unwrap();
        fs::write(&cfg.lock_path, "2147483646 1\n").unwrap();
        assert!(!crate::psinfo::pid_visible(2_147_483_646));
        let listener = StdUnix::bind(&cfg.socket_path).unwrap();
        drop(listener);
        let running = Running::start(cfg.clone()).unwrap();
        let text = fs::read_to_string(&cfg.lock_path).unwrap();
        let start = read_proc_starttime(std::process::id()).unwrap();
        assert_eq!(text.trim(), format!("{} {start}", std::process::id()));
        let mode = fs::metadata(&cfg.socket_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let dir_mode = fs::metadata(&cfg.data_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert!(loopback_only(cfg.port));
        drop(running);
    }

    #[test]
    fn held_flock_does_not_open_the_database_or_unlink_the_socket() {
        let _rm = Rm(scratch_dir());
        let cfg = isolated(&_rm.0, free_port());
        fs::create_dir_all(&cfg.data_dir).unwrap();
        fs::create_dir_all(&cfg.runtime_dir).unwrap();
        let held = acquire_lock(&cfg.lock_path).unwrap();
        let listener = StdUnix::bind(&cfg.socket_path).unwrap();
        drop(listener);
        let err = match Running::start(cfg.clone()) {
            Err(err) => err,
            Ok(_running) => panic!("daemon started while the database lock was held"),
        };
        assert!(err.to_string().contains("already running"), "{err}");
        assert!(!cfg.db_path.exists());
        assert!(cfg.socket_path.exists());
        drop(held);
    }

    #[test]
    fn second_serve_loses_the_database_flock() {
        let _rm = Rm(scratch_dir());
        let cfg = isolated(&_rm.0, free_port());
        let running = Running::start(cfg.clone()).unwrap();
        let real = read_proc_starttime(std::process::id()).unwrap();
        let text = fs::read_to_string(&cfg.lock_path).unwrap();
        assert_eq!(text.trim(), format!("{} {real}", std::process::id()));
        let stop = AtomicBool::new(false);
        let again = serve(&cfg, &stop).expect_err("second daemon");
        assert!(again.to_string().contains("already running"), "{again}");
        let text = fs::read_to_string(&cfg.lock_path).unwrap();
        assert_eq!(text.trim(), format!("{} {real}", std::process::id()));
        assert!(cfg.socket_path.exists());
        drop(running);
    }

    #[test]
    fn intake_card_queue_and_get_only_port() {
        let _rm = Rm(scratch_dir());
        let (cfg, running) = boot_at(&_rm.0).unwrap();
        let created = post_item(&cfg, "Pin <walk>", "</script> & more");
        let id = created["id"].as_str().unwrap().to_string();
        let card_url = created["card_url"].as_str().unwrap();
        assert_eq!(card_url, cfg.card_url(&id));

        let canonical = fs::read_to_string(cfg.docs_dir.join(&id).join("card.html")).unwrap();
        let published =
            fs::read_to_string(cfg.publish_root.join("keel").join(&id).join("card.html")).unwrap();
        assert_eq!(canonical, published);
        assert!(canonical.contains("kind"));
        assert!(canonical.contains(&id));
        assert!(!canonical.contains("</script><script>"));
        assert!(canonical.contains("Pin &lt;walk&gt;"));

        let card = tcp(&cfg, "GET", &format!("/i/{id}/card"), None);
        assert_eq!(card.status, 200);
        assert_eq!(card.body, canonical.as_bytes());

        let health = tcp(&cfg, "GET", "/health", None);
        assert_eq!(health.status, 200);
        assert_eq!(health.body, br#"{"ok":true}"#);

        let posted = tcp(
            &cfg,
            "POST",
            "/v1/items",
            Some(br#"{"title":"nope","body":"x"}"#),
        );
        assert_eq!(posted.status, 405);
        let sneaky = tcp(&cfg, "POST", "/health", Some(b"{}"));
        assert_eq!(sneaky.status, 405);
        let head = tcp(&cfg, "HEAD", "/health", None);
        assert_eq!(head.status, 405);
        assert!(String::from_utf8_lossy(&head.body).contains("method not allowed"));
        let head_unix = api(&cfg, "HEAD", "/v1/status", None);
        assert_eq!(head_unix.status, 405);
        let counts_on_tcp = tcp(&cfg, "GET", "/v1/status", None);
        assert_eq!(counts_on_tcp.status, 404);

        let dup = api(
            &cfg,
            "POST",
            "/v1/items",
            Some(
                json!({"source":"cli","external_id":"ext-1","title":"Once","body":""})
                    .to_string()
                    .as_bytes(),
            ),
        );
        assert_eq!(dup.status, 200);
        let first: Value = serde_json::from_slice(&dup.body).unwrap();
        let again = api(
            &cfg,
            "POST",
            "/v1/items",
            Some(
                json!({"source":"cli","external_id":"ext-1","title":"Once","body":"ignored"})
                    .to_string()
                    .as_bytes(),
            ),
        );
        let second: Value = serde_json::from_slice(&again.body).unwrap();
        assert_eq!(first["id"], second["id"]);

        let listed = api(&cfg, "GET", "/v1/items?state=inbox", None);
        let listed: Value = serde_json::from_slice(&listed.body).unwrap();
        assert!(listed["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["id"] == id));

        let show = api(&cfg, "GET", &format!("/v1/items/{id}"), None);
        let show: Value = serde_json::from_slice(&show.body).unwrap();
        assert_eq!(show["events"][0]["kind"], "create");
        assert_eq!(show["events"][0]["to_state"], "inbox");

        let status = api(&cfg, "GET", "/v1/status", None);
        let status: Value = serde_json::from_slice(&status.body).unwrap();
        assert!(status["counts"]["inbox"].as_i64().unwrap() >= 1);
        assert!(status.get("ok").is_none());
        assert_eq!(status["lease_cap"], LEASE_CAP);
        assert_eq!(status["socket"], cfg.socket_path.to_str().unwrap());

        {
            let conn = open(&cfg.db_path).unwrap();
            conn.execute(
                "UPDATE items SET state = 'awaiting_plan_review', summary = 'sum' WHERE id = ?1",
                params![id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO jobs (id, item_id, title, acceptance, state, depth, ord, updated_at)
                 VALUES ('j_deadbeef', ?1, 'Leaf <x>', '', 'feedback_pending', 1, 0, '2026-11-25T00:00:00Z')",
                params![id],
            )
            .unwrap();
        }
        let plan = tcp(&cfg, "GET", "/queue/plan-review", None);
        let plan_html = String::from_utf8(plan.body).unwrap();
        assert_eq!(plan.status, 200);
        assert!(plan_html.contains("awaiting plan review"));
        assert!(plan_html.contains(&format!("/i/{id}/plan")));
        assert!(!plan_html.to_ascii_lowercase().contains("<button"));
        let feedback = tcp(&cfg, "GET", "/queue/feedback", None);
        let feedback_html = String::from_utf8(feedback.body).unwrap();
        assert!(feedback_html.contains("awaiting feedback"));
        assert!(feedback_html.contains(&format!("/i/{id}/jobs/j_deadbeef/review")));
        assert!(feedback_html.contains("Leaf &lt;x&gt;"));

        let empty = api(
            &cfg,
            "POST",
            "/v1/items",
            Some(br#"{"title":"","body":""}"#),
        );
        assert_eq!(empty.status, 400);

        let rel: String = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT card_relpath FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(rel, format!("docs/{id}/card.html"));
        open(&cfg.db_path)
            .unwrap()
            .execute(
                "UPDATE items SET card_relpath = NULL WHERE id = ?1",
                params![id],
            )
            .unwrap();
        let repaired = tcp(&cfg, "GET", &format!("/i/{id}/card"), None);
        assert_eq!(repaired.status, 200);
        let rel: String = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT card_relpath FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(rel, format!("docs/{id}/card.html"));
        drop(running);
    }

    #[test]
    fn board_lists_every_column_and_rejects_post() {
        let _rm = Rm(scratch_dir());
        let (cfg, running) = boot_at(&_rm.0).unwrap();
        let created = post_item(&cfg, "Pin <walk>", "body");
        let id = created["id"].as_str().unwrap().to_string();
        let stuck = post_item(&cfg, "Stuck", "body");
        let stuck_id = stuck["id"].as_str().unwrap().to_string();
        {
            let conn = open(&cfg.db_path).unwrap();
            conn.execute(
                "INSERT INTO jobs (id, item_id, parent_job_id, title, acceptance, state, depth, ord, updated_at)
                 VALUES ('j_box', ?1, NULL, 'Hold', '', 'implementing', 1, 0, '2026-11-25T00:00:00Z'),
                        ('j_leaf', ?1, 'j_box', 'Leaf <x>', '', 'queued', 2, 1, '2026-11-25T00:00:00Z')",
                params![id],
            )
            .unwrap();
            conn.execute(
                "UPDATE items SET state = 'merge_conflict', plan_rev = 1 WHERE id = ?1",
                params![stuck_id],
            )
            .unwrap();
        }
        let board = tcp(&cfg, "GET", "/board", None);
        assert_eq!(board.status, 200);
        let html = String::from_utf8(board.body).unwrap();
        assert!(!html.contains("<h2>inbox</h2>"), "{html}");
        assert!(!html.contains("class=\"col "), "{html}");
        let conflict = html.find("data-state=\"merge_conflict\"").unwrap();
        let inbox = html.find("data-state=\"inbox\"").unwrap();
        assert!(conflict < inbox, "a conflict stays above a moving card");
        assert!(html.contains("class=\"stop\""));
        assert!(html.contains("Pin &lt;walk&gt;"));
        assert!(html.contains(&format!("/i/{id}/card")));
        assert!(html.contains("Leaf &lt;x&gt;"));
        assert!(html.contains("<li class=\"sub\">"));
        assert!(html.contains("<span class=\"chip\">queued</span>"));
        assert!(!html.contains("<span class=\"chip\">implementing</span>"));
        assert!(html.contains(
            &cfg.data_dir
                .join("worktrees")
                .join(&stuck_id)
                .join("integrate")
                .display()
                .to_string()
        ));
        assert!(html.contains(&format!("/i/{stuck_id}/plan")));
        assert!(!html.contains(&format!("href=\"/i/{stuck_id}/plan\"")));
        assert!(!html.contains("action=\"/i/"));
        assert!(!html.contains(">approve</button>"));
        assert!(!html.contains(">comment</button>"));
        let policy = crate::render::csp_header(&html);
        assert!(policy.contains("script-src 'sha256-"));
        assert!(!html.contains("http-equiv=\"refresh\""));
        assert!(html.contains(&policy));
        let mut rest = html.as_str();
        let mut scripts = 0;
        while let Some(idx) = rest.find("<script") {
            scripts += 1;
            let tail = &rest[idx..];
            let allowed = tail.starts_with("<script type=\"application/json\" id=\"keel-doc\">")
                || tail.starts_with("<script>");
            assert!(allowed, "executable script");
            rest = &rest[idx + 7..];
        }
        assert_eq!(scripts, 2);
        let doc = keel_doc(&html);
        assert_eq!(doc["kind"], "board");
        assert_eq!(doc["columns"].as_array().unwrap().len(), ITEM_STATES.len());
        let item = doc["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["id"] == id)
            .unwrap();
        assert_eq!(item["jobs"][0]["container"], true);
        assert_eq!(item["jobs"][1]["parent_id"], "j_box");
        assert_eq!(item["jobs"][1]["container"], false);
        assert!(item["plan_url"].is_null());

        let posted = tcp(&cfg, "POST", "/board", Some(b"{}"));
        assert_eq!(posted.status, 405);
        assert!(String::from_utf8_lossy(&posted.body).contains("method not allowed"));
        drop(running);
    }

    #[test]
    fn the_inbox_form_files_a_card_and_keeps_a_bad_one() {
        let _rm = Rm(scratch_dir());
        let (cfg, running) = boot_at(&_rm.0).unwrap();
        let board = tcp(&cfg, "GET", "/board", None);
        let html = String::from_utf8(board.body).unwrap();
        assert!(html.contains("action=\"/board/inbox\""), "{html}");
        assert!(html.contains("name=\"text\""), "{html}");
        assert!(html.contains("No matching repo stays here."), "{html}");
        assert!(!html.contains("default (grok)"), "{html}");

        let empty = tcp(&cfg, "POST", "/board/inbox", Some(b"text="));
        assert_eq!(empty.status, 400);
        let empty_html = String::from_utf8(empty.body).unwrap();
        assert!(empty_html.contains("text is empty"), "{empty_html}");
        assert!(empty_html.contains("name=\"text\""), "{empty_html}");

        let mut big = b"text=".to_vec();
        big.extend(std::iter::repeat(b'a').take(32 * 1024 + 1));
        let too_long = tcp(&cfg, "POST", "/board/inbox", Some(&big));
        assert_eq!(too_long.status, 400);
        let too_html = String::from_utf8(too_long.body).unwrap();
        assert!(too_html.contains("body exceeds 32 KiB"), "{too_html}");
        assert!(too_html.contains(&"a".repeat(120)), "{too_html}");

        let cross = tcp_with(
            &cfg,
            "POST",
            "/board/inbox",
            Some(b"text=From+elsewhere"),
            &[
                ("sec-fetch-site", "cross-site"),
                ("origin", "https://evil.example"),
            ],
        );
        assert_eq!(cross.status, 403);

        let filed = tcp(
            &cfg,
            "POST",
            "/board/inbox",
            Some(b"text=File+%3Cme%3E%0Ado+it"),
        );
        assert_eq!(filed.status, 303);
        let mut long = b"text=".to_vec();
        long.extend(std::iter::repeat(b'b').take(150));
        long.extend_from_slice(b"%0Asecond+line");
        let long_filed = tcp(&cfg, "POST", "/board/inbox", Some(&long));
        assert_eq!(long_filed.status, 303);
        let short_id;
        {
            let conn = open(&cfg.db_path).unwrap();
            let count: i64 = conn
                .query_row("SELECT COUNT(*) FROM items", [], |row| row.get(0))
                .unwrap();
            assert_eq!(count, 2);
            let (
                id,
                title,
                body,
                state_name,
                kind,
                source,
                adapter,
                repo,
                branch,
                filed_flag,
                claimed,
            ): (
                String,
                String,
                String,
                String,
                String,
                String,
                String,
                Option<String>,
                Option<String>,
                i64,
                bool,
            ) = conn
                .query_row(
                    "SELECT id, title, body, state, kind, source, adapter, repo, target_branch,
                            filed, claim_token IS NOT NULL
                     FROM items WHERE title = 'File <me>'",
                    [],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                            row.get(6)?,
                            row.get(7)?,
                            row.get(8)?,
                            row.get(9)?,
                            row.get(10)?,
                        ))
                    },
                )
                .unwrap();
            short_id = id;
            assert_eq!(title, "File <me>");
            assert_eq!(body, "File <me>\ndo it");
            assert_eq!(state_name, "inbox");
            assert_eq!(kind, "code");
            assert_eq!(source, "board");
            assert_eq!(adapter, "grok");
            assert_eq!(repo, None);
            assert_eq!(branch, None);
            assert_eq!(filed_flag, 0);
            assert!(!claimed);
            let long_title: String = conn
                .query_row(
                    "SELECT title FROM items WHERE body LIKE '%second line'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(long_title, "b".repeat(120));
        }
        let shown = tcp(&cfg, "GET", "/board", None);
        assert!(String::from_utf8_lossy(&shown.body).contains("File &lt;me&gt;"));
        {
            let conn = open(&cfg.db_path).unwrap();
            conn.execute(
                "UPDATE items SET summary = 'No repo matched. This stays in the inbox.' WHERE id = ?1",
                params![short_id],
            )
            .unwrap();
        }
        let noted = tcp(&cfg, "GET", "/board", None);
        assert!(String::from_utf8_lossy(&noted.body)
            .contains("No repo matched. This stays in the inbox."));
        let card = tcp(&cfg, "GET", &format!("/i/{short_id}/card"), None);
        assert!(String::from_utf8_lossy(&card.body)
            .contains("No repo matched. This stays in the inbox."));
        drop(running);
    }

    #[test]
    fn the_board_manifest_is_an_icon_and_not_a_worker() {
        let _rm = Rm(scratch_dir());
        let (cfg, running) = boot_at(&_rm.0).unwrap();
        let manifest = tcp(&cfg, "GET", "/manifest.webmanifest", None);
        assert_eq!(manifest.status, 200);
        let text = String::from_utf8(manifest.body).unwrap();
        assert!(text.contains("\"start_url\": \"/board\""));
        assert!(!text.contains("serviceWorker"));
        let icon = tcp(&cfg, "GET", "/icon-192.png", None);
        assert_eq!(icon.status, 200);
        assert!(icon.body.starts_with(b"\x89PNG"));
        let large = tcp(&cfg, "GET", "/icon-512.png", None);
        assert_eq!(large.status, 200);
        assert!(large.body.starts_with(b"\x89PNG"));
        let board = String::from_utf8(tcp(&cfg, "GET", "/board", None).body).unwrap();
        assert!(board.contains("href=\"/manifest.webmanifest\""));
        assert!(board.contains("manifest-src 'self'"));
        assert!(!board.contains("serviceWorker"));
        drop(running);
    }

    #[test]
    fn a_card_drops_only_after_the_word() {
        let _rm = Rm(scratch_dir());
        let (cfg, running) = boot_at(&_rm.0).unwrap();
        let created = post_item(&cfg, "Leave this", "body");
        let id = created["id"].as_str().unwrap().to_string();
        let card = tcp(&cfg, "GET", &format!("/i/{id}/card"), None);
        let html = String::from_utf8(card.body).unwrap();
        assert!(html.contains(&format!("action=\"/i/{id}/drop\"")));
        assert!(html.contains(">type drop<"));
        let wrong = tcp(
            &cfg,
            "POST",
            &format!("/i/{id}/drop"),
            Some(b"confirm=please"),
        );
        assert_eq!(wrong.status, 400);
        assert!(String::from_utf8_lossy(&wrong.body).contains("type drop"));
        {
            let conn = open(&cfg.db_path).unwrap();
            let state_name: String = conn
                .query_row(
                    "SELECT state FROM items WHERE id = ?1",
                    params![id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(state_name, "inbox");
            conn.execute(
                "UPDATE items SET claim_token = 'held' WHERE id = ?1",
                params![id],
            )
            .unwrap();
        }
        let held = tcp(&cfg, "GET", &format!("/i/{id}/card"), None);
        assert!(String::from_utf8_lossy(&held.body).contains(">type drop force<"));
        let short = tcp(
            &cfg,
            "POST",
            &format!("/i/{id}/drop"),
            Some(b"confirm=drop"),
        );
        assert_eq!(short.status, 400);
        assert!(String::from_utf8_lossy(&short.body).contains("type drop force"));
        {
            let conn = open(&cfg.db_path).unwrap();
            let state_name: String = conn
                .query_row(
                    "SELECT state FROM items WHERE id = ?1",
                    params![id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(state_name, "inbox");
        }
        let dropped = tcp(
            &cfg,
            "POST",
            &format!("/i/{id}/drop"),
            Some(b"confirm=drop+force"),
        );
        assert_eq!(dropped.status, 303);
        {
            let conn = open(&cfg.db_path).unwrap();
            let state_name: String = conn
                .query_row(
                    "SELECT state FROM items WHERE id = ?1",
                    params![id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(state_name, "dropped");
        }
        let gone = tcp(&cfg, "GET", &format!("/i/{id}/card"), None);
        assert!(!String::from_utf8_lossy(&gone.body).contains(&format!("action=\"/i/{id}/drop\"")));
        drop(running);
    }

    #[test]
    fn board_comment_and_approve_are_same_origin_forms() {
        let _rm = Rm(scratch_dir());
        let (cfg, running) = boot_at(&_rm.0).unwrap();
        let created = post_item(&cfg, "Plan me", "body");
        let id = created["id"].as_str().unwrap().to_string();
        let repo = _rm.0.join("repo");
        let sha = crate::git::init_repo(&repo);
        {
            let conn = open(&cfg.db_path).unwrap();
            conn.execute(
                "UPDATE items
                 SET state = 'awaiting_plan_review', plan_rev = 1, summary = 'Pinned the wire',
                     plan_json = ?1, repo = ?2, target_branch = 'feat'
                 WHERE id = ?3",
                params![
                    r#"{"summary":"Pinned the wire","jobs":[]}"#,
                    repo.display().to_string(),
                    id
                ],
            )
            .unwrap();
        }

        let cross = tcp_with(
            &cfg,
            "POST",
            &format!("/i/{id}/note"),
            Some(b"text=from+elsewhere"),
            &[
                ("sec-fetch-site", "cross-site"),
                ("origin", "https://evil.example"),
            ],
        );
        assert_eq!(cross.status, 403);
        {
            let conn = open(&cfg.db_path).unwrap();
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM open_points WHERE item_id = ?1",
                    params![id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(count, 0);
        }

        let noted = tcp(
            &cfg,
            "POST",
            &format!("/i/{id}/note"),
            Some(b"text=Watch+the+%3Cwire%3E"),
        );
        assert_eq!(noted.status, 303);
        {
            let conn = open(&cfg.db_path).unwrap();
            let (state_name, text): (String, String) = conn
                .query_row(
                    "SELECT i.state, p.text FROM items i
                     JOIN open_points p ON p.item_id = i.id
                     WHERE i.id = ?1",
                    params![id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(state_name, "revision_requested");
            assert_eq!(text, "Watch the <wire>");
        }
        let board = tcp(&cfg, "GET", "/board", None);
        let html = String::from_utf8(board.body).unwrap();
        assert!(html.contains("Watch the &lt;wire&gt;"));
        assert!(html.contains(&format!("href=\"/i/{id}/card\"")));
        assert!(!html.contains(&format!("action=\"/i/{id}/note\"")));
        assert!(!html.contains(&format!("action=\"/i/{id}/approve\"")));
        let card = tcp(&cfg, "GET", &format!("/i/{id}/card"), None);
        let card_html = String::from_utf8(card.body).unwrap();
        assert!(card_html.contains("Watch the &lt;wire&gt;"));
        assert!(card_html.contains("<span class=\"who\">you</span>"));
        assert!(card_html.contains("<span class=\"who\">revise</span>"));
        assert!(card_html.contains("Pinned the wire"));
        assert!(card_html.contains(&format!("action=\"/i/{id}/note\"")));
        assert!(card_html.contains(">comment</button>"));
        assert!(!card_html.contains(">approve</button>"));
        {
            let conn = open(&cfg.db_path).unwrap();
            let token: Option<String> = conn
                .query_row(
                    "SELECT claim_token FROM items WHERE id = ?1",
                    params![id],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(token.is_none());
            assert!(wants_auto_revise(&conn, &id).unwrap());
            conn.execute(
                "INSERT INTO events (at, actor, item_id, kind, detail)
                 VALUES ('2999-01-01T00:00:00Z', 'daemon', ?1, 'claim', 'revise')",
                params![id],
            )
            .unwrap();
            assert!(!wants_auto_revise(&conn, &id).unwrap());
            conn.execute(
                "DELETE FROM events WHERE item_id = ?1 AND kind = 'claim'",
                params![id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO events (at, actor, item_id, kind, detail)
                 SELECT created_at, 'daemon', item_id, 'claim', 'revise'
                 FROM open_points WHERE item_id = ?1 AND status = 'open'",
                params![id],
            )
            .unwrap();
            assert!(wants_auto_revise(&conn, &id).unwrap());
            conn.execute(
                "INSERT INTO events (at, actor, item_id, kind, detail)
                 SELECT created_at, 'daemon', item_id, 'release', ''
                 FROM open_points WHERE item_id = ?1 AND status = 'open'",
                params![id],
            )
            .unwrap();
            assert!(wants_auto_revise(&conn, &id).unwrap());
            conn.execute(
                "INSERT INTO events (at, actor, item_id, kind, detail)
                 VALUES ('2999-01-01T00:00:01Z', 'daemon', ?1, 'claim', 'revise'),
                        ('2999-01-01T00:00:01Z', 'daemon', ?1, 'release', '')",
                params![id],
            )
            .unwrap();
            assert!(wants_auto_revise(&conn, &id).unwrap());
            conn.execute(
                "DELETE FROM events WHERE item_id = ?1 AND kind = 'claim'",
                params![id],
            )
            .unwrap();
        }

        {
            let conn = open(&cfg.db_path).unwrap();
            conn.execute(
                "UPDATE open_points SET status = 'waived' WHERE item_id = ?1",
                params![id],
            )
            .unwrap();
            conn.execute(
                "UPDATE items SET state = 'awaiting_plan_review' WHERE id = ?1",
                params![id],
            )
            .unwrap();
        }
        let approved = tcp(&cfg, "POST", &format!("/i/{id}/approve"), Some(b""));
        assert_eq!(approved.status, 303);
        {
            let conn = open(&cfg.db_path).unwrap();
            let (state_name, base): (String, String) = conn
                .query_row(
                    "SELECT state, base_sha FROM items WHERE id = ?1",
                    params![id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(state_name, "awaiting_implementation");
            assert_eq!(base, sha);
            let jobs: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM jobs WHERE item_id = ?1",
                    params![id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(jobs, 1);
            let job_id: String = conn
                .query_row(
                    "SELECT id FROM jobs WHERE item_id = ?1",
                    params![id],
                    |row| row.get(0),
                )
                .unwrap();
            let token: Option<String> = conn
                .query_row(
                    "SELECT claim_token FROM jobs WHERE id = ?1",
                    params![job_id],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(token.is_none());
            assert!(wants_auto_implement(&conn, &job_id).unwrap());
        }
        assert_eq!(crate::git::rev_parse(&repo, "HEAD").unwrap(), sha);

        let other = tcp(&cfg, "POST", &format!("/i/{id}/merge"), Some(b""));
        assert_eq!(other.status, 405);
        drop(running);
    }

    #[test]
    fn auto_implement_follows_approve_reject_and_retry_not_a_dead_claim() {
        let _rm = Rm(scratch_dir());
        let (cfg, running) = boot_at(&_rm.0).unwrap();
        let created = post_item(&cfg, "Build the leaves", "body");
        let id = created["id"].as_str().unwrap().to_string();
        {
            let conn = open(&cfg.db_path).unwrap();
            conn.execute(
                "UPDATE items
                 SET state = 'awaiting_plan_review', plan_rev = 1,
                     plan_json = ?1, repo = '/tmp/keel-repo', target_branch = 'feat'
                 WHERE id = ?2",
                params![
                    r#"{"summary":"s","jobs":[{"title":"Box","acceptance":"","subjobs":[{"title":"Leaf","acceptance":"do it"}]}]}"#,
                    id
                ],
            )
            .unwrap();
        }
        let approved = post_cli(
            &cfg,
            &format!("/v1/items/{id}/approve"),
            json!({"base_sha": "abc"}),
        );
        assert_eq!(
            approved.status,
            200,
            "{}",
            String::from_utf8_lossy(&approved.body)
        );
        let (parent, leaf) = {
            let conn = open(&cfg.db_path).unwrap();
            let rows: Vec<(String, bool)> = {
                let mut stmt = conn
                    .prepare(
                        "SELECT id, parent_job_id IS NOT NULL FROM jobs
                         WHERE item_id = ?1 ORDER BY ord",
                    )
                    .unwrap();
                stmt.query_map(params![id], |row| Ok((row.get(0)?, row.get(1)?)))
                    .unwrap()
                    .map(|row| row.unwrap())
                    .collect()
            };
            assert_eq!(rows.len(), 2);
            assert!(!rows[0].1);
            assert!(rows[1].1);
            assert!(!wants_auto_implement(&conn, &rows[0].0).unwrap());
            assert!(wants_auto_implement(&conn, &rows[1].0).unwrap());
            (rows[0].0.clone(), rows[1].0.clone())
        };

        {
            let conn = open(&cfg.db_path).unwrap();
            conn.execute(
                "INSERT INTO events (at, actor, item_id, job_id, kind, detail)
                 VALUES ('2999-01-01T00:00:00Z', 'daemon', ?1, ?2, 'claim', 'implement')",
                params![id, leaf],
            )
            .unwrap();
            assert!(!wants_auto_implement(&conn, &leaf).unwrap());
            conn.execute(
                "DELETE FROM events WHERE job_id = ?1 AND at = '2999-01-01T00:00:00Z'",
                params![leaf],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO events (at, actor, item_id, job_id, kind, detail)
                 SELECT at, 'daemon', item_id, ?2, 'claim', 'implement' FROM events
                 WHERE item_id = ?1 AND kind = 'approve'",
                params![id, leaf],
            )
            .unwrap();
            assert!(!wants_auto_implement(&conn, &leaf).unwrap());
            conn.execute(
                "UPDATE jobs SET state = 'feedback_pending' WHERE id = ?1",
                params![leaf],
            )
            .unwrap();
        }
        let rejected = post_cli(
            &cfg,
            &format!("/v1/jobs/{leaf}/reject"),
            json!({"text": "do the other edge"}),
        );
        assert_eq!(
            rejected.status,
            200,
            "{}",
            String::from_utf8_lossy(&rejected.body)
        );
        {
            let conn = open(&cfg.db_path).unwrap();
            // Approve and reject can share a timestamp. The comparison is strict.
            conn.execute(
                "UPDATE events SET at = '2099-01-01T00:00:00Z'
                 WHERE job_id = ?1 AND kind = 'reject'",
                params![leaf],
            )
            .unwrap();
            assert!(wants_auto_implement(&conn, &leaf).unwrap());
            assert!(!wants_auto_implement(&conn, &parent).unwrap());
            let state_name: String = conn
                .query_row(
                    "SELECT state FROM jobs WHERE id = ?1",
                    params![leaf],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(state_name, "queued");
            let token: Option<String> = conn
                .query_row(
                    "SELECT claim_token FROM jobs WHERE id = ?1",
                    params![leaf],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(token.is_none());
            conn.execute(
                "UPDATE jobs SET state = 'implementing', blocked_reason = 'dirty'
                 WHERE id = ?1",
                params![leaf],
            )
            .unwrap();
            assert!(!wants_auto_implement(&conn, &leaf).unwrap());
        }
        let refused = post(&cfg, &format!("/v1/jobs/{leaf}/retry"), json!({}));
        assert_eq!(refused.status, 400);
        let retried = post_cli(&cfg, &format!("/v1/jobs/{leaf}/retry"), json!({}));
        assert_eq!(
            retried.status,
            200,
            "{}",
            String::from_utf8_lossy(&retried.body)
        );
        {
            let conn = open(&cfg.db_path).unwrap();
            let (state_name, blocked): (String, Option<String>) = conn
                .query_row(
                    "SELECT state, blocked_reason FROM jobs WHERE id = ?1",
                    params![leaf],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(state_name, "queued");
            assert!(blocked.is_none());
            conn.execute(
                "UPDATE events SET at = '2100-01-01T00:00:00Z'
                 WHERE job_id = ?1 AND kind = 'retry'",
                params![leaf],
            )
            .unwrap();
            assert!(wants_auto_implement(&conn, &leaf).unwrap());
            conn.execute(
                "INSERT INTO events (at, actor, item_id, job_id, kind, detail)
                 VALUES ('2100-01-01T00:00:01Z', 'worker', ?1, ?2, 'fail_clean', 'herdr agent start failed')",
                params![id, leaf],
            )
            .unwrap();
            assert!(!wants_auto_implement(&conn, &leaf).unwrap());
            conn.execute(
                "INSERT INTO events (at, actor, item_id, job_id, kind)
                 VALUES ('2100-01-01T00:00:01Z', 'human', ?1, ?2, 'retry')",
                params![id, leaf],
            )
            .unwrap();
            assert!(wants_auto_implement(&conn, &leaf).unwrap());
            conn.execute(
                "INSERT INTO events (at, actor, item_id, job_id, kind, detail, from_state)
                 VALUES ('2100-01-02T00:00:00Z', 'daemon', ?1, ?2, 'claim', 'implement', 'queued')",
                params![id, leaf],
            )
            .unwrap();
            assert!(!wants_auto_implement(&conn, &leaf).unwrap());
            conn.execute(
                "INSERT INTO events (at, actor, item_id, job_id, kind, detail, from_state)
                 VALUES ('2100-01-02T00:00:01Z', 'reaper', ?1, ?2, 'release', 'restart', 'implementing')",
                params![id, leaf],
            )
            .unwrap();
            assert!(wants_auto_implement(&conn, &leaf).unwrap());
            conn.execute(
                "INSERT INTO events (at, actor, item_id, job_id, kind, detail, from_state)
                 VALUES ('2100-01-02T00:00:02Z', 'daemon', ?1, ?2, 'claim', 'implement', 'queued'),
                        ('2100-01-02T00:00:03Z', 'human', ?1, ?2, 'release', '', 'implementing')",
                params![id, leaf],
            )
            .unwrap();
            assert!(!wants_auto_implement(&conn, &leaf).unwrap());
        }
        drop(running);
    }

    #[test]
    fn auto_review_follows_a_submit_and_not_a_dead_review() {
        let _rm = Rm(scratch_dir());
        let (cfg, running) = boot_at(&_rm.0).unwrap();
        let created = post_item(&cfg, "Review the leaf", "body");
        let id = created["id"].as_str().unwrap().to_string();
        let conn = open(&cfg.db_path).unwrap();
        conn.execute(
            "UPDATE items SET state = 'implementing' WHERE id = ?1",
            params![id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO jobs
                (id, item_id, title, state, depth, ord, implementer_worker, updated_at)
             VALUES
                ('j_box', ?1, 'Box', 'ready_for_review', 1, 0, NULL, '2026-11-29T00:00:00Z'),
                ('j_leaf', ?1, 'Leaf', 'ready_for_review', 2, 1, 'grok:impl', '2026-11-29T00:00:00Z')",
            params![id],
        )
        .unwrap();
        conn.execute(
            "UPDATE jobs SET parent_job_id = 'j_box' WHERE id = 'j_leaf'",
            [],
        )
        .unwrap();
        assert!(!wants_auto_review(&conn, "j_box").unwrap());
        assert!(!wants_auto_review(&conn, "j_leaf").unwrap());
        conn.execute(
            "INSERT INTO events (at, actor, item_id, job_id, kind, from_state, to_state)
             VALUES ('2026-11-29T00:00:01Z', 'worker', ?1, 'j_leaf',
                     'submit_implement', 'implementing', 'ready_for_review')",
            params![id],
        )
        .unwrap();
        assert!(wants_auto_review(&conn, "j_leaf").unwrap());
        assert!(!wants_auto_review(&conn, "j_box").unwrap());
        conn.execute(
            "INSERT INTO events (at, actor, item_id, job_id, kind, detail)
             VALUES ('2026-11-29T00:00:02Z', 'daemon', ?1, 'j_leaf', 'claim', 'review')",
            params![id],
        )
        .unwrap();
        assert!(!wants_auto_review(&conn, "j_leaf").unwrap());
        conn.execute(
            "INSERT INTO events (at, actor, item_id, job_id, kind, detail, from_state)
             VALUES ('2026-11-29T00:00:02Z', 'reaper', ?1, 'j_leaf', 'release', 'restart', 'in_review')",
            params![id],
        )
        .unwrap();
        assert!(wants_auto_review(&conn, "j_leaf").unwrap());
        conn.execute(
            "INSERT INTO events (at, actor, item_id, job_id, kind, from_state, to_state)
             VALUES ('2026-11-29T00:00:03Z', 'worker', ?1, 'j_leaf',
                     'submit_implement', 'implementing', 'ready_for_review')",
            params![id],
        )
        .unwrap();
        assert!(wants_auto_review(&conn, "j_leaf").unwrap());
        let token: Option<String> = conn
            .query_row(
                "SELECT claim_token FROM jobs WHERE id = 'j_leaf'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(token.is_none());
        drop(running);
    }

    #[test]
    fn auto_merge_lands_a_clean_checkout_and_a_conflict_waits_for_review() {
        let _rm = Rm(scratch_dir());
        let cfg = isolated(&_rm.0, 9);
        std::fs::create_dir_all(&cfg.data_dir).unwrap();
        open(&cfg.db_path).unwrap();
        let shared = Arc::new(Shared {
            db: Mutex::new(open(&cfg.db_path).unwrap()),
            config: cfg.clone(),
            auto_revise: true,
            pr_sweep: AtomicBool::new(false),
            intake_busy: Mutex::new(std::collections::BTreeSet::new()),
            pr_busy: Mutex::new(std::collections::BTreeSet::new()),
        });
        {
            let conn = open(&cfg.db_path).unwrap();
            conn.execute(
                "INSERT INTO items (
                    id, title, body, source, state, created_at, updated_at
                 ) VALUES (
                    'k_gate', 'gate', '', 'cli', 'merge_conflict',
                    '2026-11-25T00:00:00Z', '2026-11-25T00:00:00Z'
                 )",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO events (at, actor, item_id, kind, detail)
                 VALUES ('2026-11-25T00:00:01Z', 'daemon', 'k_gate', 'merge_conflict', 'integrate')",
                [],
            )
            .unwrap();
            assert!(wants_auto_resolve(&conn, "k_gate").unwrap());
            conn.execute(
                "INSERT INTO events (at, actor, item_id, kind, detail)
                 VALUES ('2026-11-25T00:00:01Z', 'dispatcher', 'k_gate', 'claim', 'resolve'),
                        ('2026-11-25T00:00:01Z', 'human', 'k_gate', 'release', NULL)",
                [],
            )
            .unwrap();
            assert!(wants_auto_resolve(&conn, "k_gate").unwrap());
            conn.execute(
                "INSERT INTO events (at, actor, item_id, kind, detail)
                 VALUES ('2026-11-25T00:00:02Z', 'dispatcher', 'k_gate', 'claim', 'resolve')",
                [],
            )
            .unwrap();
            assert!(!wants_auto_resolve(&conn, "k_gate").unwrap());
            conn.execute(
                "INSERT INTO events (at, actor, item_id, kind, detail)
                 VALUES ('2026-11-25T00:00:03Z', 'worker', 'k_gate', 'submit_resolve', 'abc')",
                [],
            )
            .unwrap();
            assert!(wants_auto_resolve_review(&conn, "k_gate").unwrap());
            assert!(!wants_auto_resolve(&conn, "k_gate").unwrap());
            conn.execute(
                "INSERT INTO events (at, actor, item_id, kind, detail)
                 VALUES ('2026-11-25T00:00:04Z', 'worker', 'k_gate', 'submit_resolve_review', 'risk')",
                [],
            )
            .unwrap();
            assert!(wants_auto_resolve(&conn, "k_gate").unwrap());
            assert!(!wants_auto_resolve_review(&conn, "k_gate").unwrap());
            conn.execute(
                "INSERT INTO events (at, actor, item_id, kind, detail)
                 VALUES ('2026-11-25T00:00:05Z', 'worker', 'k_gate', 'submit_resolve', 'def'),
                        ('2026-11-25T00:00:06Z', 'worker', 'k_gate', 'submit_resolve_review', 'clean')",
                [],
            )
            .unwrap();
            assert!(resolution_accepted(&conn, "k_gate").unwrap());
            assert!(!wants_auto_resolve(&conn, "k_gate").unwrap());
            conn.execute(
                "INSERT INTO events (at, actor, item_id, kind, detail)
                 VALUES ('2026-11-25T00:00:06Z', 'daemon', 'k_gate', 'merge_conflict', 'integrate')",
                [],
            )
            .unwrap();
            assert!(!resolution_accepted(&conn, "k_gate").unwrap());
            assert!(wants_auto_resolve(&conn, "k_gate").unwrap());
            conn.execute(
                "DELETE FROM events WHERE item_id = 'k_gate' AND kind = 'merge_conflict'
                   AND at = '2026-11-25T00:00:06Z'",
                [],
            )
            .unwrap();
            conn.execute("UPDATE items SET state = 'dropped' WHERE id = 'k_gate'", [])
                .unwrap();
        }

        let repo = _rm.0.join("repo");
        let base = crate::git::init_repo(&repo);
        let branch = "keel/k_conflict/j_leaf";
        let leaf = _rm.0.join("leaf");
        crate::git::add_branch(&repo, &leaf, branch, &base).unwrap();
        crate::git::commit_file(&leaf, "README", b"leaf\n");
        let moved = crate::git::commit_file(&repo, "README", b"primary\n");
        {
            let conn = open(&cfg.db_path).unwrap();
            conn.execute(
                "INSERT INTO items (
                    id, title, body, source, repo, target_branch, base_sha, state,
                    created_at, updated_at
                 ) VALUES (
                    'k_conflict', 'Conflict', '', 'cli', ?1, 'main', ?2, 'awaiting_merge',
                    '2026-11-25T00:00:00Z', '2026-11-25T00:00:00Z'
                 )",
                params![repo.to_str().unwrap(), base],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO jobs (
                    id, item_id, title, acceptance, state, depth, ord, branch, base_sha, updated_at
                 ) VALUES (
                    'j_leaf', 'k_conflict', 'leaf', '', 'accepted', 1, 0, ?1, ?2,
                    '2026-11-25T00:00:00Z'
                 )",
                params![branch, base],
            )
            .unwrap();
        }
        merge_waiting(&shared);
        {
            let conn = open(&cfg.db_path).unwrap();
            let state_name: String = conn
                .query_row(
                    "SELECT state FROM items WHERE id = 'k_conflict'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(state_name, "merge_conflict");
            assert!(wants_auto_resolve(&conn, "k_conflict").unwrap());
            assert!(!resolution_accepted(&conn, "k_conflict").unwrap());
        }
        assert_eq!(crate::git::snapshot(&repo).unwrap().head, moved);
        let integ = cfg
            .data_dir
            .join("worktrees")
            .join("k_conflict")
            .join("integrate");
        std::fs::write(integ.join("README"), "resolved\n").unwrap();
        let added = std::process::Command::new("git")
            .arg("-C")
            .arg(&integ)
            .args(["add", "--", "README"])
            .status()
            .unwrap();
        assert!(added.success());
        {
            let conn = open(&cfg.db_path).unwrap();
            conn.execute(
                "INSERT INTO events (at, actor, item_id, kind, detail)
                 VALUES ('2099-01-01T00:00:00Z', 'worker', 'k_conflict', 'submit_resolve', 'head'),
                        ('2099-01-01T00:00:01Z', 'worker', 'k_conflict', 'submit_resolve_review', 'clean')",
                [],
            )
            .unwrap();
            assert!(resolution_accepted(&conn, "k_conflict").unwrap());
        }
        continue_resolution(&shared, "k_conflict");
        {
            let conn = open(&cfg.db_path).unwrap();
            let state_name: String = conn
                .query_row(
                    "SELECT state FROM items WHERE id = 'k_conflict'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(state_name, "merged");
        }
        assert_eq!(
            std::fs::read_to_string(repo.join("README")).unwrap(),
            "resolved\n"
        );

        let clean = _rm.0.join("clean");
        let clean_base = crate::git::init_repo(&clean);
        for (id, job, when) in [
            ("k_one", "j_one", "2026-11-25T00:00:01Z"),
            ("k_two", "j_two", "2026-11-25T00:00:02Z"),
        ] {
            let branch = format!("keel/{id}/{job}");
            let tree = _rm.0.join(job);
            crate::git::add_branch(&clean, &tree, &branch, &clean_base).unwrap();
            crate::git::commit_file(&tree, job, b"leaf\n");
            let conn = open(&cfg.db_path).unwrap();
            conn.execute(
                "INSERT INTO items (
                    id, title, body, source, repo, target_branch, base_sha, state,
                    created_at, updated_at
                 ) VALUES (?1, ?1, '', 'cli', ?2, 'main', ?3, 'awaiting_merge', ?4, ?4)",
                params![id, clean.to_str().unwrap(), clean_base, when],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO jobs (
                    id, item_id, title, acceptance, state, depth, ord, branch, base_sha, updated_at
                 ) VALUES (?1, ?2, 'leaf', '', 'accepted', 1, 0, ?3, ?4, ?5)",
                params![job, id, branch, clean_base, when],
            )
            .unwrap();
        }
        std::fs::write(clean.join("README"), "dirty\n").unwrap();
        merge_waiting(&shared);
        {
            let conn = open(&cfg.db_path).unwrap();
            let state_name: String = conn
                .query_row("SELECT state FROM items WHERE id = 'k_one'", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(state_name, "awaiting_merge");
        }
        std::fs::write(clean.join("README"), "one\n").unwrap();
        merge_waiting(&shared);
        {
            let conn = open(&cfg.db_path).unwrap();
            let one: String = conn
                .query_row("SELECT state FROM items WHERE id = 'k_one'", [], |row| {
                    row.get(0)
                })
                .unwrap();
            let two: String = conn
                .query_row("SELECT state FROM items WHERE id = 'k_two'", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(one, "merged");
            assert_eq!(two, "awaiting_merge");
        }
        merge_waiting(&shared);
        {
            let conn = open(&cfg.db_path).unwrap();
            let two: String = conn
                .query_row("SELECT state FROM items WHERE id = 'k_two'", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(two, "merged");
        }
    }

    #[test]
    fn resolve_loop_stops_after_three_fixer_passes() {
        let _rm = Rm(scratch_dir());
        let cfg = isolated(&_rm.0, 13);
        std::fs::create_dir_all(&cfg.data_dir).unwrap();
        let conn = open(&cfg.db_path).unwrap();
        conn.execute(
            "INSERT INTO items (
                id, title, body, source, state, created_at, updated_at
             ) VALUES (
                'k_loop', 'loop', '', 'cli', 'merge_conflict',
                '2026-11-25T00:00:00Z', '2026-11-25T00:00:00Z'
             )",
            [],
        )
        .unwrap();
        for (at, kind, detail) in [
            ("2026-11-25T00:00:01Z", "merge_conflict", "integrate"),
            ("2026-11-25T00:00:02Z", "claim", "resolve"),
            ("2026-11-25T00:00:03Z", "submit_resolve", "aaa"),
            ("2026-11-25T00:00:04Z", "submit_resolve_review", "risk"),
            ("2026-11-25T00:00:05Z", "claim", "resolve"),
            ("2026-11-25T00:00:06Z", "submit_resolve", "bbb"),
            ("2026-11-25T00:00:07Z", "submit_resolve_review", "risk"),
        ] {
            conn.execute(
                "INSERT INTO events (at, actor, item_id, kind, detail)
                 VALUES (?1, 'worker', 'k_loop', ?2, ?3)",
                params![at, kind, detail],
            )
            .unwrap();
        }
        assert!(wants_auto_resolve(&conn, "k_loop").unwrap());
        conn.execute(
            "INSERT INTO events (at, actor, item_id, kind, detail)
             VALUES ('2026-11-25T00:00:08Z', 'dispatcher', 'k_loop', 'claim', 'resolve')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO events (at, actor, item_id, kind, detail)
             VALUES ('2026-11-25T00:00:09Z', 'worker', 'k_loop', 'submit_resolve', 'ccc'),
                    ('2026-11-25T00:00:10Z', 'worker', 'k_loop', 'submit_resolve_review', 'risk')",
            [],
        )
        .unwrap();
        assert!(!wants_auto_resolve(&conn, "k_loop").unwrap());
        assert!(!wants_auto_resolve_review(&conn, "k_loop").unwrap());
        conn.execute(
            "INSERT INTO events (at, actor, item_id, kind, detail)
             VALUES ('2026-11-25T00:00:11Z', 'worker', 'k_loop', 'submit_resolve', 'ddd')",
            [],
        )
        .unwrap();
        assert!(wants_auto_resolve_review(&conn, "k_loop").unwrap());
        assert!(!wants_auto_resolve(&conn, "k_loop").unwrap());
        conn.execute(
            "INSERT INTO events (at, actor, item_id, kind, detail)
             VALUES ('2026-11-25T00:00:12Z', 'human', 'k_loop', 'merge_abort', NULL),
                    ('2026-11-25T00:00:13Z', 'daemon', 'k_loop', 'merge_conflict', 'integrate'),
                    ('2026-11-25T00:00:14Z', 'worker', 'k_loop', 'submit_resolve_review', 'risk')",
            [],
        )
        .unwrap();
        assert!(wants_auto_resolve(&conn, "k_loop").unwrap());
    }

    #[test]
    fn one_session_claims_the_ready_leaves_together() {
        let _rm = Rm(scratch_dir());
        let cfg = isolated(&_rm.0, 17);
        std::fs::create_dir_all(&cfg.data_dir).unwrap();
        let shared = Shared {
            db: Mutex::new(open(&cfg.db_path).unwrap()),
            config: cfg.clone(),
            auto_revise: false,
            pr_sweep: AtomicBool::new(false),
            intake_busy: Mutex::new(std::collections::BTreeSet::new()),
            pr_busy: Mutex::new(std::collections::BTreeSet::new()),
        };
        let repo = _rm.0.join("repo");
        let base = crate::git::init_repo(&repo);
        let item = {
            let mut conn = shared.db.lock().unwrap();
            let item = state::create_item(
                &mut conn,
                RawIntake {
                    source: "cli".into(),
                    external_id: None,
                    title: "parallel".into(),
                    body: "body".into(),
                    repo: Some(repo.clone()),
                    target_branch: Some("main".into()),
                    kind: "code".into(),
                    drop_reason: None,
                    link: None,
                    adapter: Some("grok".into()),
                    reply_target: None,
                    project: None,
                },
            )
            .unwrap();
            conn.execute(
                "UPDATE items SET state = 'awaiting_implementation', base_sha = ?1 WHERE id = ?2",
                params![base, item],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO jobs (
                    id, item_id, parent_job_id, title, acceptance, state, depth, ord, base_sha, updated_at
                 ) VALUES
                    ('j_one', ?1, NULL, 'One', 'first file', 'queued', 1, 0, ?2, '2026-11-25T00:00:00Z'),
                    ('j_two', ?1, NULL, 'Two', 'second file', 'queued', 1, 1, ?2, '2026-11-25T00:00:00Z'),
                    ('j_box', ?1, NULL, 'Box', '', 'queued', 1, 2, ?2, '2026-11-25T00:00:00Z'),
                    ('j_kid', ?1, 'j_box', 'Kid', 'nested file', 'queued', 2, 3, ?2, '2026-11-25T00:00:00Z')",
                params![item, base],
            )
            .unwrap();
            item
        };
        let prepared = claim::claim_and_prepare_at(
            &shared.db,
            Target::Job,
            "j_one",
            &claim::ClaimInput {
                role: state::Role::Implement,
                adapter: Some("grok".into()),
                worker_id: Some("grok:test".into()),
                pid: None,
            },
            &cfg.data_dir,
            &cfg.work_root,
        )
        .unwrap();
        let cohort = claim_parallel_leaves(&shared, &prepared);
        let ids: Vec<_> = cohort.iter().map(|leaf| leaf.id.as_str()).collect();
        assert_eq!(ids, ["j_two", "j_kid"]);
        let prompt = std::fs::read_to_string(&prepared.prompt_path).unwrap();
        assert!(prompt.contains("in parallel, in this session"), "{prompt}");
        assert!(prompt.contains("resolves a conflict then"), "{prompt}");
        assert!(prompt.contains(&format!("keel/{item}/j_one")), "{prompt}");
        assert!(prompt.contains(&format!("keel/{item}/j_two")), "{prompt}");
        assert!(prompt.contains(&format!("keel/{item}/j_kid")), "{prompt}");
        assert!(!prompt.contains("j_box"), "{prompt}");
        let conn = shared.db.lock().unwrap();
        let state_of = |id: &str| -> (String, bool) {
            conn.query_row(
                "SELECT state, claim_token IS NOT NULL FROM jobs WHERE id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
        };
        assert_eq!(state_of("j_one"), ("implementing".into(), true));
        assert_eq!(state_of("j_two"), ("implementing".into(), true));
        assert_eq!(state_of("j_kid"), ("implementing".into(), true));
        assert_eq!(state_of("j_box"), ("queued".into(), false));
        assert!(ticket_session_busy(&conn, Target::Job, "j_two").unwrap());
    }

    #[test]
    fn pull_request_resolver_has_its_own_passes() {
        let _rm = Rm(scratch_dir());
        let cfg = isolated(&_rm.0, 15);
        std::fs::create_dir_all(&cfg.data_dir).unwrap();
        let conn = open(&cfg.db_path).unwrap();
        conn.execute(
            "INSERT INTO items (
                id, title, body, source, state, conflict_kind, target_branch,
                created_at, updated_at
             ) VALUES (
                'k_pr', 'pr', '', 'cli', 'merge_conflict', 'pr', 'feat/room',
                '2026-11-25T00:00:00Z', '2026-11-25T00:00:00Z'
             )",
            [],
        )
        .unwrap();
        for (at, kind, detail) in [
            ("2026-11-25T00:00:01Z", "merge_conflict", "integrate"),
            ("2026-11-25T00:00:02Z", "claim", "resolve"),
            ("2026-11-25T00:00:03Z", "claim", "resolve"),
            ("2026-11-25T00:00:04Z", "claim", "resolve"),
            ("2026-11-25T00:00:05Z", "merge_conflict", "pr"),
        ] {
            conn.execute(
                "INSERT INTO events (at, actor, item_id, kind, detail)
                 VALUES (?1, 'worker', 'k_pr', ?2, ?3)",
                params![at, kind, detail],
            )
            .unwrap();
        }
        assert_eq!(resolve_passes(&conn, "k_pr").unwrap(), 0);
        assert!(wants_auto_resolve(&conn, "k_pr").unwrap());
        conn.execute(
            "INSERT INTO events (at, actor, item_id, kind, detail)
             VALUES ('2026-11-25T00:00:06Z', 'dispatcher', 'k_pr', 'claim', 'resolve'),
                    ('2026-11-25T00:00:07Z', 'worker', 'k_pr', 'submit_resolve', 'aaa'),
                    ('2026-11-25T00:00:08Z', 'worker', 'k_pr', 'submit_resolve_review', 'risk')",
            [],
        )
        .unwrap();
        assert_eq!(resolve_passes(&conn, "k_pr").unwrap(), 1);
        assert!(wants_auto_resolve(&conn, "k_pr").unwrap());
        for (at, detail) in [
            ("2026-11-25T00:00:09Z", "resolve"),
            ("2026-11-25T00:00:10Z", "resolve"),
        ] {
            conn.execute(
                "INSERT INTO events (at, actor, item_id, kind, detail)
                 VALUES (?1, 'dispatcher', 'k_pr', 'claim', ?2)",
                params![at, detail],
            )
            .unwrap();
        }
        assert!(!wants_auto_resolve(&conn, "k_pr").unwrap());

        conn.execute(
            "UPDATE items SET conflict_kind = NULL, state = 'merge_conflict' WHERE id = 'k_pr'",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO events (at, actor, item_id, kind, detail)
             VALUES ('2026-11-25T00:00:11Z', 'human', 'k_pr', 'merge_continue', 'abc'),
                    ('2026-11-25T00:00:12Z', 'daemon', 'k_pr', 'merge_conflict', 'integrate')",
            [],
        )
        .unwrap();
        assert_eq!(resolve_passes(&conn, "k_pr").unwrap(), 0);
        assert!(wants_auto_resolve(&conn, "k_pr").unwrap());
    }

    #[test]
    fn pull_request_resolver_accepts_the_feature_branch() {
        let _rm = Rm(scratch_dir());
        let cfg = isolated(&_rm.0, 16);
        std::fs::create_dir_all(&cfg.data_dir).unwrap();
        let shared = Shared {
            db: Mutex::new(open(&cfg.db_path).unwrap()),
            config: cfg.clone(),
            auto_revise: false,
            pr_sweep: AtomicBool::new(false),
            intake_busy: Mutex::new(std::collections::BTreeSet::new()),
            pr_busy: Mutex::new(std::collections::BTreeSet::new()),
        };
        {
            let conn = open(&cfg.db_path).unwrap();
            conn.execute(
                "INSERT INTO items (
                    id, title, body, source, state, conflict_kind, target_branch,
                    created_at, updated_at
                 ) VALUES (
                    'k_pr', 'pr', '', 'cli', 'merge_conflict', 'pr', 'feat/room',
                    '2026-11-25T00:00:00Z', '2026-11-25T00:00:00Z'
                 )",
                [],
            )
            .unwrap();
        }
        let repo = _rm.0.join("repo");
        let base = crate::git::init_repo(&repo);
        let work = cfg.data_dir.join("worktrees").join("k_pr").join("pr");
        crate::git::add_branch(&repo, &work, "feat/room", &base).unwrap();
        let head = crate::git::commit_file(&work, "room.txt", b"room\n");
        let launch = WorkerLaunch {
            adapter: "grok",
            target: Target::Item,
            id: "k_pr".into(),
            role: state::Role::Resolve,
            token: "t".into(),
            worktree: Some(work),
            cohort: Vec::new(),
        };
        let got = resolve_committed(&shared, &launch, Some(&base)).unwrap();
        assert_eq!(got, head);
    }

    #[test]
    fn unfinished_merge_goes_back_to_the_fixer() {
        assert!(fixer_must_finish("unmerged paths in /tmp/integrate"));
        assert!(fixer_must_finish("integrate worktree is dirty"));
        assert!(fixer_must_finish(
            "integrate HEAD did not move; run keel merge --abort"
        ));
        assert!(!fixer_must_finish("primary checkout is dirty"));
    }

    #[test]
    fn a_conflict_blocks_only_its_own_repo() {
        let _rm = Rm(scratch_dir());
        let cfg = isolated(&_rm.0, 12);
        std::fs::create_dir_all(&cfg.data_dir).unwrap();
        open(&cfg.db_path).unwrap();
        let shared = Arc::new(Shared {
            db: Mutex::new(open(&cfg.db_path).unwrap()),
            config: cfg.clone(),
            auto_revise: true,
            pr_sweep: AtomicBool::new(false),
            intake_busy: Mutex::new(std::collections::BTreeSet::new()),
            pr_busy: Mutex::new(std::collections::BTreeSet::new()),
        });
        let blocked = _rm.0.join("blocked");
        let other = _rm.0.join("other");
        let blocked_base = crate::git::init_repo(&blocked);
        let other_base = crate::git::init_repo(&other);
        let leaf = _rm.0.join("leaf");
        crate::git::add_branch(&other, &leaf, "keel/k_other/j_leaf", &other_base).unwrap();
        crate::git::commit_file(&leaf, "leaf.txt", b"leaf\n");
        {
            let conn = open(&cfg.db_path).unwrap();
            conn.execute(
                "INSERT INTO items (
                    id, title, body, source, repo, target_branch, base_sha, state,
                    created_at, updated_at
                 ) VALUES
                    ('k_conflict', 'conflict', '', 'cli', ?1, 'main', ?2, 'merge_conflict',
                     '2026-11-25T00:00:00Z', '2026-11-25T00:00:00Z'),
                    ('k_same', 'same repo', '', 'cli', ?1, 'main', ?2, 'awaiting_merge',
                     '2026-11-25T00:00:01Z', '2026-11-25T00:00:01Z'),
                    ('k_other', 'other repo', '', 'cli', ?3, 'main', ?4, 'awaiting_merge',
                     '2026-11-25T00:00:02Z', '2026-11-25T00:00:02Z')",
                params![
                    blocked.to_str().unwrap(),
                    blocked_base,
                    other.to_str().unwrap(),
                    other_base
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO jobs (
                    id, item_id, title, acceptance, state, depth, ord, branch, base_sha, updated_at
                 ) VALUES (
                    'j_leaf', 'k_other', 'leaf', '', 'accepted', 1, 0,
                    'keel/k_other/j_leaf', ?1, '2026-11-25T00:00:02Z'
                 )",
                params![other_base],
            )
            .unwrap();
        }
        merge_waiting(&shared);
        let conn = open(&cfg.db_path).unwrap();
        let state = |id: &str| -> String {
            conn.query_row(
                "SELECT state FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert_eq!(state("k_conflict"), "merge_conflict");
        assert_eq!(state("k_same"), "awaiting_merge");
        assert_eq!(state("k_other"), "merged");
        let same_sha: Option<String> = conn
            .query_row(
                "SELECT integrate_sha FROM items WHERE id = 'k_same'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(same_sha.is_none());
    }

    #[test]
    fn auto_merge_uses_the_target_branch_when_the_checkout_is_elsewhere() {
        let _rm = Rm(scratch_dir());
        let cfg = isolated(&_rm.0, 11);
        std::fs::create_dir_all(&cfg.data_dir).unwrap();
        open(&cfg.db_path).unwrap();
        let shared = Arc::new(Shared {
            db: Mutex::new(open(&cfg.db_path).unwrap()),
            config: cfg.clone(),
            auto_revise: true,
            pr_sweep: AtomicBool::new(false),
            intake_busy: Mutex::new(std::collections::BTreeSet::new()),
            pr_busy: Mutex::new(std::collections::BTreeSet::new()),
        });
        let repo = _rm.0.join("repo");
        let base = crate::git::init_repo(&repo);
        let target_tree = _rm.0.join("target");
        crate::git::add_branch(&repo, &target_tree, "docs/topic", &base).unwrap();
        crate::git::commit_file(&target_tree, "topic.txt", b"topic\n");
        crate::git::remove_worktree(&repo, &target_tree).unwrap();
        let leaf_tree = _rm.0.join("leaf");
        crate::git::add_branch(&repo, &leaf_tree, "keel/k_side/j_leaf", &base).unwrap();
        crate::git::commit_file(&leaf_tree, "leaf.txt", b"leaf\n");
        std::fs::write(repo.join("notes.md"), "keep me\n").unwrap();
        let main_head = crate::git::snapshot(&repo).unwrap().head;
        {
            let conn = open(&cfg.db_path).unwrap();
            conn.execute(
                "INSERT INTO items (
                    id, title, body, source, repo, target_branch, base_sha, state,
                    created_at, updated_at
                 ) VALUES (
                    'k_side', 'side', '', 'cli', ?1, 'docs/topic', ?2, 'awaiting_merge',
                    '2026-11-25T00:00:00Z', '2026-11-25T00:00:00Z'
                 )",
                params![repo.to_str().unwrap(), base],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO jobs (
                    id, item_id, title, acceptance, state, depth, ord, branch, base_sha, updated_at
                 ) VALUES (
                    'j_leaf', 'k_side', 'leaf', '', 'accepted', 1, 0,
                    'keel/k_side/j_leaf', ?1, '2026-11-25T00:00:00Z'
                 )",
                params![base],
            )
            .unwrap();
        }
        merge_waiting(&shared);
        let primary = crate::git::snapshot(&repo).unwrap();
        assert_eq!(primary.branch, "main");
        assert_eq!(primary.head, main_head);
        assert!(
            primary.porcelain.contains("notes.md"),
            "{}",
            primary.porcelain
        );
        let topic = crate::git::rev_parse(&repo, "docs/topic").unwrap();
        assert_ne!(topic, base);
        let conn = open(&cfg.db_path).unwrap();
        let (state_name, merged): (String, String) = conn
            .query_row(
                "SELECT state, merged_sha FROM items WHERE id = 'k_side'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(state_name, "merged");
        assert_eq!(merged, topic);
    }

    #[test]
    fn finished_pr_worktree_releases_before_auto_merge() {
        let _rm = Rm(scratch_dir());
        let cfg = isolated(&_rm.0, 18);
        std::fs::create_dir_all(&cfg.data_dir).unwrap();
        open(&cfg.db_path).unwrap();
        let shared = Arc::new(Shared {
            db: Mutex::new(open(&cfg.db_path).unwrap()),
            config: cfg.clone(),
            auto_revise: true,
            pr_sweep: AtomicBool::new(false),
            intake_busy: Mutex::new(std::collections::BTreeSet::new()),
            pr_busy: Mutex::new(std::collections::BTreeSet::new()),
        });
        let repo = _rm.0.join("repo");
        let base = crate::git::init_repo(&repo);
        let target_tree = _rm.0.join("target");
        crate::git::add_branch(&repo, &target_tree, "docs/topic", &base).unwrap();
        crate::git::commit_file(&target_tree, "topic.txt", b"topic\n");
        crate::git::remove_worktree(&repo, &target_tree).unwrap();
        let slot = crate::config::worktree_slot(&cfg.data_dir, &cfg.work_root, "k_old", "pr");
        std::fs::create_dir_all(slot.parent().unwrap()).unwrap();
        crate::git::add_existing_branch(&repo, &slot, "docs/topic").unwrap();
        let held = crate::git::rev_parse(&slot, "HEAD").unwrap();
        let topic_bytes = std::fs::read(slot.join("topic.txt")).unwrap();
        let leaf_tree = _rm.0.join("leaf");
        crate::git::add_branch(&repo, &leaf_tree, "keel/k_side/j_leaf", &base).unwrap();
        crate::git::commit_file(&leaf_tree, "leaf.txt", b"leaf\n");
        std::fs::write(repo.join("notes.md"), "keep me\n").unwrap();
        let main_head = crate::git::snapshot(&repo).unwrap().head;
        {
            let conn = open(&cfg.db_path).unwrap();
            conn.execute(
                "INSERT INTO items (
                    id, title, body, source, repo, target_branch, base_sha, state,
                    created_at, updated_at
                 ) VALUES (
                    'k_old', 'old', '', 'cli', ?1, 'docs/topic', ?2, 'merged',
                    '2026-11-25T00:00:00Z', '2026-11-25T00:00:00Z'
                 )",
                params![repo.to_str().unwrap(), base],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO items (
                    id, title, body, source, repo, target_branch, base_sha, state,
                    created_at, updated_at
                 ) VALUES (
                    'k_side', 'side', '', 'cli', ?1, 'docs/topic', ?2, 'awaiting_merge',
                    '2026-11-25T00:00:01Z', '2026-11-25T00:00:01Z'
                 )",
                params![repo.to_str().unwrap(), base],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO jobs (
                    id, item_id, title, acceptance, state, depth, ord, branch, base_sha, updated_at
                 ) VALUES (
                    'j_leaf', 'k_side', 'leaf', '', 'accepted', 1, 0,
                    'keel/k_side/j_leaf', ?1, '2026-11-25T00:00:01Z'
                 )",
                params![base],
            )
            .unwrap();
        }

        std::fs::write(slot.join("topic.txt"), b"dirty\n").unwrap();
        merge_waiting(&shared);
        merge_waiting(&shared);
        {
            let conn = open(&cfg.db_path).unwrap();
            let (state_name, updated): (String, String) = conn
                .query_row(
                    "SELECT state, updated_at FROM items WHERE id = 'k_side'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(state_name, "awaiting_merge");
            assert_eq!(updated, "2026-11-25T00:00:01Z");
            assert_eq!(crate::git::snapshot(&slot).unwrap().branch, "docs/topic");
            let waits: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM events WHERE item_id = 'k_side' AND kind = 'merge_wait'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(waits, 1);
            let view = load_board(&conn, &cfg).unwrap();
            let note = view
                .items
                .iter()
                .find(|item| item.id == "k_side")
                .and_then(|item| item.note.clone())
                .unwrap_or_default();
            assert!(note.contains("is checked out at"), "{note}");
            assert!(note.contains("k_old"), "{note}");
            let html = render::board_page(&view);
            assert!(html.contains("is checked out at"), "{html}");
        }
        std::fs::write(slot.join("topic.txt"), &topic_bytes).unwrap();

        {
            let conn = open(&cfg.db_path).unwrap();
            conn.execute(
                "UPDATE items SET claim_token = 'held', claim_role = 'resolve' WHERE id = 'k_old'",
                [],
            )
            .unwrap();
        }
        merge_waiting(&shared);
        assert_eq!(crate::git::snapshot(&slot).unwrap().branch, "docs/topic");
        {
            let conn = open(&cfg.db_path).unwrap();
            conn.execute(
                "UPDATE items SET claim_token = NULL, claim_role = NULL, state = 'merge_conflict'
                 WHERE id = 'k_old'",
                [],
            )
            .unwrap();
        }
        merge_waiting(&shared);
        assert_eq!(crate::git::snapshot(&slot).unwrap().branch, "docs/topic");
        {
            let conn = open(&cfg.db_path).unwrap();
            let state_name: String = conn
                .query_row("SELECT state FROM items WHERE id = 'k_side'", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(state_name, "awaiting_merge");
            conn.execute("UPDATE items SET state = 'merged' WHERE id = 'k_old'", [])
                .unwrap();
        }

        merge_waiting(&shared);
        let primary = crate::git::snapshot(&repo).unwrap();
        assert_eq!(primary.branch, "main");
        assert_eq!(primary.head, main_head);
        assert!(primary.porcelain.contains("notes.md"), "{}", primary.porcelain);
        let released = crate::git::snapshot(&slot).unwrap();
        assert_eq!(released.branch, "HEAD");
        assert_eq!(released.head, held);
        assert_eq!(std::fs::read(slot.join("topic.txt")).unwrap(), topic_bytes);
        assert!(slot.is_dir());
        assert_ne!(crate::git::rev_parse(&repo, "docs/topic").unwrap(), held);
        let conn = open(&cfg.db_path).unwrap();
        let state_name: String = conn
            .query_row("SELECT state FROM items WHERE id = 'k_side'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(state_name, "merged");
        let view = load_board(&conn, &cfg).unwrap();
        let note = view
            .items
            .iter()
            .find(|item| item.id == "k_side")
            .and_then(|item| item.note.clone());
        assert!(note.is_none());
    }

    #[test]
    fn resolve_accepts_a_moved_primary_and_local_noise() {
        let _rm = Rm(scratch_dir());
        let cfg = isolated(&_rm.0, 14);
        std::fs::create_dir_all(&cfg.data_dir).unwrap();
        let shared = Shared {
            db: Mutex::new(open(&cfg.db_path).unwrap()),
            config: cfg.clone(),
            auto_revise: false,
            pr_sweep: AtomicBool::new(false),
            intake_busy: Mutex::new(std::collections::BTreeSet::new()),
            pr_busy: Mutex::new(std::collections::BTreeSet::new()),
        };
        let repo = _rm.0.join("repo");
        let base = crate::git::init_repo(&repo);
        let integrate = cfg
            .data_dir
            .join("worktrees")
            .join("k_fix")
            .join("integrate");
        crate::git::add_branch(&repo, &integrate, "keel/k_fix/integrate", &base).unwrap();
        std::fs::create_dir_all(integrate.join("android")).unwrap();
        let head = crate::git::commit_file(
            &integrate,
            "android/local.properties",
            b"flutter.versionCode=1\n",
        );
        std::fs::write(
            integrate.join("android/local.properties"),
            b"sdk.dir=/tmp\n",
        )
        .unwrap();
        crate::git::commit_file(&repo, "human.txt", b"human\n");
        assert!(!integrate_still_open(&shared, "k_fix"));
        let launch = WorkerLaunch {
            adapter: "grok",
            target: Target::Item,
            id: "k_fix".into(),
            role: state::Role::Resolve,
            token: "t".into(),
            worktree: Some(integrate.clone()),
            cohort: Vec::new(),
        };
        let got = resolve_committed(&shared, &launch, Some(&base)).unwrap();
        assert_eq!(got, head);
        assert!(crate::git::snapshot(&integrate)
            .unwrap()
            .porcelain
            .trim()
            .is_empty());
    }

    #[test]
    fn comments_go_back_to_the_implementer_and_approve_stays_on_the_board() {
        let _rm = Rm(scratch_dir());
        let (cfg, running) = boot_at(&_rm.0).unwrap();
        let created = post_item(&cfg, "Fix the comments", "body");
        let id = created["id"].as_str().unwrap().to_string();
        {
            let conn = open(&cfg.db_path).unwrap();
            conn.execute(
                "UPDATE items SET state = 'implementing', repo = '/tmp/keel-repo',
                 target_branch = 'main' WHERE id = ?1",
                params![id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO jobs
                    (id, item_id, title, state, depth, ord, implementer_worker,
                     review_rev, review_json, updated_at)
                 VALUES
                    ('j_fix', ?1, 'Fix it', 'feedback_pending', 1, 0, 'grok:impl',
                     1, ?2, '2026-11-29T00:00:00Z'),
                    ('j_ok', ?1, 'Ship it', 'feedback_pending', 1, 1, 'grok:impl',
                     1, ?3, '2026-11-29T00:00:01Z'),
                    ('j_risk', ?1, 'Close the latch', 'feedback_pending', 1, 2, 'grok:impl',
                     1, ?4, '2026-11-29T00:00:02Z')",
                params![
                    id,
                    r#"{"verdict":"comments","summary":"Close the <gate>","findings":["the latch sticks"]}"#,
                    r#"{"verdict":"approve","summary":"The wire is sound","residual_risk":"none"}"#,
                    r#"{"verdict":"approve","summary":"The wire is sound","residual_risk":"the latch is still open"}"#
                ],
            )
            .unwrap();
        }
        let shared = Arc::new(Shared {
            db: Mutex::new(open(&cfg.db_path).unwrap()),
            config: cfg.clone(),
            auto_revise: false,
            pr_sweep: AtomicBool::new(false),
            intake_busy: Mutex::new(std::collections::BTreeSet::new()),
            pr_busy: Mutex::new(std::collections::BTreeSet::new()),
        });
        settle_review(&shared, "j_fix");
        settle_review(&shared, "j_ok");
        settle_review(&shared, "j_risk");
        drop(shared);
        {
            let conn = open(&cfg.db_path).unwrap();
            let state_name: String = conn
                .query_row("SELECT state FROM jobs WHERE id = 'j_fix'", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(state_name, "queued");
            let note: String = conn
                .query_row(
                    "SELECT text FROM job_notes WHERE job_id = 'j_fix'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(note.contains("Close the <gate>"));
            assert!(note.contains("the latch sticks"));
            assert!(wants_auto_implement(&conn, "j_fix").unwrap());
            let kept: String = conn
                .query_row("SELECT state FROM jobs WHERE id = 'j_ok'", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(kept, "feedback_pending");
            let risk_state: String = conn
                .query_row("SELECT state FROM jobs WHERE id = 'j_risk'", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(risk_state, "queued");
            let risk_note: String = conn
                .query_row(
                    "SELECT text FROM job_notes WHERE job_id = 'j_risk'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(risk_note.contains("still names a risk"), "{risk_note}");
            assert!(risk_note.contains("the latch is still open"), "{risk_note}");
            let rel: String = conn
                .query_row(
                    "SELECT review_relpath FROM jobs WHERE id = 'j_ok'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(rel.ends_with("jobs/j_ok/review/r1.html"));
        }
        let page = tcp(&cfg, "GET", &format!("/i/{id}/jobs/j_ok/review"), None);
        assert_eq!(page.status, 200, "{}", String::from_utf8_lossy(&page.body));
        let html = String::from_utf8(page.body).unwrap();
        assert!(html.contains("The wire is sound"));
        assert!(html.contains("approve"));
        let board = tcp(&cfg, "GET", "/board", None);
        let board_html = String::from_utf8(board.body).unwrap();
        assert!(board_html.contains(&format!("href=\"/i/{id}/jobs/j_ok/review\"")));
        assert!(board_html.contains(&format!("action=\"/i/{id}/jobs/j_ok/accept\"")));
        assert!(!board_html.contains(&format!("action=\"/i/{id}/jobs/j_risk/accept\"")));
        assert!(board_html.contains(&format!("action=\"/i/{id}/jobs/j_ok/fix\"")));
        assert!(board_html.contains(">fix</button>"));
        assert!(!board_html.contains(&format!("action=\"/i/{id}/jobs/j_fix/accept\"")));
        assert!(!board_html.contains(&format!("action=\"/i/{id}/jobs/j_fix/fix\"")));
        let accepted = tcp(
            &cfg,
            "POST",
            &format!("/i/{id}/jobs/j_ok/accept"),
            Some(b"".as_slice()),
        );
        assert_eq!(
            accepted.status,
            303,
            "{}",
            String::from_utf8_lossy(&accepted.body)
        );
        {
            let conn = open(&cfg.db_path).unwrap();
            let state_name: String = conn
                .query_row("SELECT state FROM jobs WHERE id = 'j_ok'", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(state_name, "accepted");
        }
        drop(running);
    }

    #[test]
    fn a_reply_click_writes_one_outbox_file_and_notify_off_does_not() {
        let _rm = Rm(scratch_dir());
        let outbox = _rm.0.join("outbox");
        fs::create_dir_all(&outbox).unwrap();
        let (cfg, running) = {
            let mut last = None;
            let mut started = None;
            for _ in 0..5 {
                let mut cfg = isolated(&_rm.0, free_port());
                cfg.teams = Some(crate::config::TeamsNotify {
                    enabled: true,
                    outbox: outbox.clone(),
                    stuck_after: std::time::Duration::from_secs(180),
                });
                match Running::start(cfg.clone()) {
                    Ok(running) => {
                        started = Some((cfg, running));
                        break;
                    }
                    Err(err) => last = Some(err),
                }
            }
            started.unwrap_or_else(|| panic!("daemon did not start: {last:?}"))
        };
        let payload = json!({
            "source": "teams",
            "external_id": "m-1",
            "title": "Ship it",
            "body": "body",
            "kind": "ops",
            "reply_to": {
                "kind": "chat",
                "chatId": "19:abc@unq.gbl.spaces",
                "senderId": "aad-1",
                "senderName": "Yuki",
                "senderKind": "person"
            }
        });
        let created = api(
            &cfg,
            "POST",
            "/v1/items",
            Some(payload.to_string().as_bytes()),
        );
        assert_eq!(
            created.status,
            200,
            "{}",
            String::from_utf8_lossy(&created.body)
        );
        let created: Value = serde_json::from_slice(&created.body).unwrap();
        let id = created["id"].as_str().unwrap().to_string();
        let message_id = {
            let conn = open(&cfg.db_path).unwrap();
            let target: String = conn
                .query_row(
                    "SELECT reply_target FROM items WHERE id = ?1",
                    params![id],
                    |row| row.get(0),
                )
                .unwrap();
            conn.execute(
                "INSERT INTO messages (
                    id, item_id, target_json, text, state, author, created_at
                 ) VALUES ('m_one', ?1, ?2, 'landed <x>', 'draft', 'human', '2026-01-01T00:00:00Z')",
                params![id, target],
            )
            .unwrap();
            "m_one".to_string()
        };
        let card = tcp(&cfg, "GET", &format!("/i/{id}/card"), None);
        let card_html = String::from_utf8(card.body).unwrap();
        assert!(card_html.contains(&format!("action=\"/i/{id}/messages/{message_id}/send\"")));
        assert!(card_html.contains(">send</button>"));
        assert!(card_html.contains(&format!("action=\"/i/{id}/message\"")));

        let sent = tcp(
            &cfg,
            "POST",
            &format!("/i/{id}/messages/{message_id}/send"),
            Some(b"text=landed+%3Cx%3E"),
        );
        assert_eq!(sent.status, 303, "{}", String::from_utf8_lossy(&sent.body));
        let file = outbox.join(format!("keel-{id}-{message_id}.json"));
        let value: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(value["kind"], "chat");
        assert_eq!(value["chatId"], "19:abc@unq.gbl.spaces");
        assert_eq!(value["html"], "<p>🤖 {{@aad-1}} landed &lt;x&gt;</p>");
        assert_eq!(value["mentions"][0]["id"], "aad-1");
        assert_eq!(value["mentions"][0]["name"], "Yuki");
        assert!(value.get("mention").is_none());
        assert!(value.get("teamId").is_none());
        {
            let conn = open(&cfg.db_path).unwrap();
            let stored: String = conn
                .query_row(
                    "SELECT text FROM messages WHERE id = ?1",
                    params![message_id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(stored, "🤖 landed <x>");
            let detail: String = conn
                .query_row(
                    "SELECT detail FROM events WHERE item_id = ?1 AND kind = 'reply'",
                    params![id],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(!detail.contains("landed"), "{detail}");
        }
        let again = tcp(
            &cfg,
            "POST",
            &format!("/i/{id}/messages/{message_id}/send"),
            Some(b"text=again"),
        );
        assert_eq!(again.status, 409);
        assert!(String::from_utf8_lossy(&again.body).contains("message already sent"));
        let reread: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(reread["html"], "<p>🤖 {{@aad-1}} landed &lt;x&gt;</p>");
        drop(running);

        let _off = Rm(scratch_dir());
        let (off_cfg, off_running) = boot_at(&_off.0).unwrap();
        let created = api(
            &off_cfg,
            "POST",
            "/v1/items",
            Some(payload.to_string().as_bytes()),
        );
        assert_eq!(
            created.status,
            200,
            "{}",
            String::from_utf8_lossy(&created.body)
        );
        let created: Value = serde_json::from_slice(&created.body).unwrap();
        let off_id = created["id"].as_str().unwrap().to_string();
        {
            let conn = open(&off_cfg.db_path).unwrap();
            let target: String = conn
                .query_row(
                    "SELECT reply_target FROM items WHERE id = ?1",
                    params![off_id],
                    |row| row.get(0),
                )
                .unwrap();
            conn.execute(
                "INSERT INTO messages (
                    id, item_id, target_json, text, state, author, created_at
                 ) VALUES ('m_off', ?1, ?2, 'waiting', 'draft', 'human', '2026-01-01T00:00:00Z')",
                params![off_id, target],
            )
            .unwrap();
        }
        let card = tcp(&off_cfg, "GET", &format!("/i/{off_id}/card"), None);
        assert!(String::from_utf8_lossy(&card.body).contains("Teams sending is off."));
        let blocked = tcp(
            &off_cfg,
            "POST",
            &format!("/i/{off_id}/messages/m_off/send"),
            Some(b"text=waiting"),
        );
        assert_eq!(blocked.status, 400);
        assert!(String::from_utf8_lossy(&blocked.body).contains("Teams sending is off."));
        {
            let conn = open(&off_cfg.db_path).unwrap();
            let state_name: String = conn
                .query_row("SELECT state FROM messages WHERE id = 'm_off'", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(state_name, "draft");
        }
        drop(off_running);
    }

    #[test]
    fn fix_sends_an_approved_review_back_to_the_implementer() {
        let _rm = Rm(scratch_dir());
        let (cfg, running) = boot_at(&_rm.0).unwrap();
        let created = post_item(&cfg, "Fix the residual", "body");
        let id = created["id"].as_str().unwrap().to_string();
        {
            let conn = open(&cfg.db_path).unwrap();
            conn.execute(
                "UPDATE items SET state = 'implementing' WHERE id = ?1",
                params![id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO jobs
                    (id, item_id, title, state, depth, ord, implementer_worker,
                     review_rev, review_json, updated_at)
                 VALUES
                    ('j_gap', ?1, 'Close the gap', 'feedback_pending', 1, 0, 'grok:impl',
                     1, ?2, '2026-11-29T00:00:00Z')",
                params![
                    id,
                    r#"{"verdict":"approve","summary":"The wire is sound","residual_risk":"the latch is still open"}"#
                ],
            )
            .unwrap();
        }
        let path = format!("/i/{id}/jobs/j_gap/fix");
        let blocked = tcp_with(
            &cfg,
            "POST",
            &path,
            Some(b"".as_slice()),
            &[("sec-fetch-site", "cross-site")],
        );
        assert_eq!(blocked.status, 403);
        let sent = tcp(&cfg, "POST", &path, Some(b"".as_slice()));
        assert_eq!(sent.status, 303, "{}", String::from_utf8_lossy(&sent.body));
        {
            let conn = open(&cfg.db_path).unwrap();
            let state_name: String = conn
                .query_row("SELECT state FROM jobs WHERE id = 'j_gap'", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(state_name, "queued");
            let note: String = conn
                .query_row(
                    "SELECT text FROM job_notes WHERE job_id = 'j_gap'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(note.contains("still leaves open"), "{note}");
            assert!(note.contains("the latch is still open"), "{note}");
            assert!(note.contains("The wire is sound"), "{note}");
            assert!(wants_auto_implement(&conn, "j_gap").unwrap());
        }
        let board = String::from_utf8(tcp(&cfg, "GET", "/board", None).body).unwrap();
        assert!(!board.contains(&format!("action=\"/i/{id}/jobs/j_gap/fix\"")));
        assert!(!board.contains(&format!("action=\"/i/{id}/jobs/j_gap/accept\"")));
        drop(running);
    }

    #[test]
    fn show_keeps_the_last_ten_events_newest_first() {
        let _rm = Rm(scratch_dir());
        let cfg = isolated(&_rm.0, free_port());
        fs::create_dir_all(&cfg.data_dir).unwrap();
        let id = {
            let mut conn = open(&cfg.db_path).unwrap();
            let id = state::create_item(
                &mut conn,
                RawIntake {
                    source: "cli".into(),
                    external_id: None,
                    title: "Events".into(),
                    body: "body".into(),
                    repo: None,
                    target_branch: None,
                    kind: "code".into(),
                    drop_reason: None,
                    link: None,
                    adapter: None,
                    reply_target: None,
                    project: None,
                },
            )
            .unwrap();
            for n in 0..12 {
                conn.execute(
                    "INSERT INTO events (at, actor, item_id, kind, detail)
                     VALUES ('2026-11-25T00:00:00Z', 'human', ?1, 'note', ?2)",
                    params![id, format!("n{n}")],
                )
                .unwrap();
            }
            id
        };
        let (cfg, running) = {
            let running = Running::start(cfg.clone()).unwrap();
            (cfg, running)
        };
        let show = api(&cfg, "GET", &format!("/v1/items/{id}"), None);
        let show: Value = serde_json::from_slice(&show.body).unwrap();
        let events = show["events"].as_array().unwrap();
        assert_eq!(events.len(), 10);
        let ids: Vec<i64> = events
            .iter()
            .map(|event| event["id"].as_i64().unwrap())
            .collect();
        let mut sorted = ids.clone();
        sorted.sort_unstable_by(|a, b| b.cmp(a));
        assert_eq!(ids, sorted);
        assert_eq!(events[0]["detail"], "n11");
        assert!(events
            .iter()
            .all(|event| event["detail"] != "n0" && event["detail"] != "n1"));
        assert!(events.iter().all(|event| event["kind"] != "create"));
        drop(running);
    }

    fn post(cfg: &Config, path: &str, body: Value) -> Response {
        api(cfg, "POST", path, Some(body.to_string().as_bytes()))
    }

    fn post_cli(cfg: &Config, path: &str, body: Value) -> Response {
        let mut stream = UnixStream::connect(&cfg.socket_path).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        crate::cli::admin_exchange(
            &mut stream,
            "cli",
            "POST",
            path,
            Some(body.to_string().as_bytes()),
        )
        .unwrap()
    }

    #[test]
    fn claim_heartbeat_release_stay_off_the_document_port() {
        let _rm = Rm(scratch_dir());
        let (cfg, running) = boot_at(&_rm.0).unwrap();
        let created = post_item(&cfg, "Claim me", "body");
        let id = created["id"].as_str().unwrap().to_string();

        let claimed = post(
            &cfg,
            &format!("/v1/items/{id}/claim"),
            json!({"role": "plan", "adapter": "cli"}),
        );
        assert_eq!(
            claimed.status,
            200,
            "{}",
            String::from_utf8_lossy(&claimed.body)
        );
        let claimed: Value = serde_json::from_slice(&claimed.body).unwrap();
        let token = claimed["claim_token"].as_str().unwrap().to_string();
        // No repo, so plan uses a scratch directory rather than a git worktree.
        let scratch = cfg.work_root.join("scratch").join(&id).join("plan");
        assert_eq!(claimed["worktree"].as_str(), scratch.to_str());
        assert!(scratch.is_dir());
        assert!(claimed["snapshot"].is_null());
        let prompt_path = claimed["prompt_path"].as_str().unwrap();
        assert!(Path::new(prompt_path).is_file());
        let pid: Option<i64> = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT claim_pid FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(pid.is_none());

        let expired = post(
            &cfg,
            &format!("/v1/items/{id}/release"),
            json!({"cause": "expiry", "pid_gone": true}),
        );
        assert_eq!(
            expired.status,
            409,
            "{}",
            String::from_utf8_lossy(&expired.body)
        );
        assert!(String::from_utf8_lossy(&expired.body).contains("null claim_pid"));
        let state: String = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT state FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state, "planning");

        let bare = post(&cfg, &format!("/v1/items/{id}/release"), json!({}));
        assert_eq!(bare.status, 400, "{}", String::from_utf8_lossy(&bare.body));
        assert!(String::from_utf8_lossy(&bare.body).contains("claim_token"));

        open(&cfg.db_path)
            .unwrap()
            .execute(
                "UPDATE items SET lease_until = '2000-01-01T00:00:00Z' WHERE id = ?1",
                params![id],
            )
            .unwrap();
        let beat = post(
            &cfg,
            &format!("/v1/items/{id}/heartbeat"),
            json!({"claim_token": token}),
        );
        assert_eq!(beat.status, 200, "{}", String::from_utf8_lossy(&beat.body));
        let beat: Value = serde_json::from_slice(&beat.body).unwrap();
        assert_ne!(beat["lease_until"], "2000-01-01T00:00:00Z");

        let tcp_claim = tcp(
            &cfg,
            "POST",
            &format!("/v1/items/{id}/claim"),
            Some(br#"{"role":"plan"}"#),
        );
        assert_eq!(tcp_claim.status, 405);
        let tcp_release = tcp(
            &cfg,
            "POST",
            &format!("/v1/items/{id}/release"),
            Some(b"{}"),
        );
        assert_eq!(tcp_release.status, 405);
        let tcp_resolve = tcp(&cfg, "GET", &format!("/v1/resolve?id={id}"), None);
        assert_eq!(tcp_resolve.status, 404);

        let released = post_cli(&cfg, &format!("/v1/items/{id}/release"), json!({}));
        assert_eq!(
            released.status,
            200,
            "{}",
            String::from_utf8_lossy(&released.body)
        );
        let released: Value = serde_json::from_slice(&released.body).unwrap();
        assert_eq!(released["state"], "inbox");
        drop(running);
    }

    #[test]
    fn missing_token_does_not_expire_an_external_lease() {
        let _rm = Rm(scratch_dir());
        let (cfg, running) = boot_at(&_rm.0).unwrap();
        let created = post_item(&cfg, "External", "body");
        let id = created["id"].as_str().unwrap().to_string();
        let claimed = post(
            &cfg,
            &format!("/v1/items/{id}/claim"),
            json!({"role": "plan", "adapter": "mcp", "pid": std::process::id()}),
        );
        assert_eq!(
            claimed.status,
            200,
            "{}",
            String::from_utf8_lossy(&claimed.body)
        );
        let external: i64 = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT claim_external FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(external, 1);
        let pgid: Option<i64> = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT claim_pgid FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(pgid.is_none());

        // The recorded pid is dead, so a real expiry would clear the row.
        // A body with no token must not take that path.
        open(&cfg.db_path)
            .unwrap()
            .execute(
                "UPDATE items SET claim_pid = 2147483646, claim_starttime = '1' WHERE id = ?1",
                params![id],
            )
            .unwrap();
        let bare = post(&cfg, &format!("/v1/items/{id}/release"), json!({}));
        assert_eq!(bare.status, 400, "{}", String::from_utf8_lossy(&bare.body));
        let state: String = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT state FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state, "planning");

        let expired = post(
            &cfg,
            &format!("/v1/items/{id}/release"),
            json!({"cause": "expiry"}),
        );
        assert_eq!(
            expired.status,
            200,
            "{}",
            String::from_utf8_lossy(&expired.body)
        );
        let state: String = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT state FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state, "inbox");
        drop(running);
    }

    #[test]
    fn fake_adapter_heartbeats_the_job_route() {
        let _rm = Rm(scratch_dir());
        let (cfg, running) = boot_at(&_rm.0).unwrap();
        let created = post_item(&cfg, "Implement", "body");
        let item_id = created["id"].as_str().unwrap().to_string();
        let repo = _rm.0.join("repo");
        let head = crate::git::init_repo(&repo);
        let before = head.clone();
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
                 VALUES ('j_impl', ?1, 'Leaf', '', 'queued', 1, 0, ?2, '2026-11-25T00:00:00Z')",
                params![item_id, head],
            )
            .unwrap();
        let claimed = post(
            &cfg,
            "/v1/jobs/j_impl/claim",
            json!({"role": "implement", "adapter": "fake", "worker_id": "fake:impl"}),
        );
        assert_eq!(
            claimed.status,
            200,
            "{}",
            String::from_utf8_lossy(&claimed.body)
        );
        let claimed: Value = serde_json::from_slice(&claimed.body).unwrap();
        let token = claimed["claim_token"].as_str().unwrap().to_string();
        assert_eq!(claimed["snapshot"]["head"], before);
        assert_eq!(crate::git::rev_parse(&repo, "HEAD").unwrap(), before);
        let worktree = claimed["worktree"].as_str().unwrap();
        assert!(Path::new(worktree).is_dir());
        assert!(claimed["prompt_path"]
            .as_str()
            .unwrap()
            .ends_with("j_impl.txt"));
        open(&cfg.db_path)
            .unwrap()
            .execute(
                "UPDATE jobs SET lease_until = '2000-01-01T00:00:00Z' WHERE id = 'j_impl'",
                [],
            )
            .unwrap();

        let adapter = claim::FakeAdapter {
            socket_path: cfg.socket_path.clone(),
            pause: Duration::from_millis(250),
        };
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let handle = thread::spawn(move || {
            started_tx.send(()).unwrap();
            adapter.heartbeat(crate::state::Role::Implement, "j_impl", &token)
        });
        started_rx.recv().unwrap();
        thread::sleep(Duration::from_millis(40));
        let status_at = std::time::Instant::now();
        let status = api(&cfg, "GET", "/v1/status", None);
        assert_eq!(status.status, 200);
        assert!(
            status_at.elapsed() < Duration::from_millis(200),
            "status blocked for {:?}",
            status_at.elapsed()
        );
        let path = handle.join().unwrap().unwrap();
        assert_eq!(path, "/v1/jobs/j_impl/heartbeat");
        let lease: String = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT lease_until FROM jobs WHERE id = 'j_impl'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_ne!(lease, "2000-01-01T00:00:00Z");
        let item_lease: Option<String> = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT lease_until FROM items WHERE id = ?1",
                params![item_id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(item_lease.is_none());

        let released = post_cli(&cfg, "/v1/jobs/j_impl/release", json!({}));
        assert_eq!(
            released.status,
            200,
            "{}",
            String::from_utf8_lossy(&released.body)
        );
        let released: Value = serde_json::from_slice(&released.body).unwrap();
        assert_eq!(released["state"], "queued");

        open(&cfg.db_path)
            .unwrap()
            .execute(
                "UPDATE jobs SET state = 'ready_for_review', implementer_worker = 'fake:impl'
                 WHERE id = 'j_impl'",
                [],
            )
            .unwrap();
        let review = post(
            &cfg,
            "/v1/jobs/j_impl/claim",
            json!({"role": "review", "adapter": "fake", "worker_id": "fake:rev"}),
        );
        assert_eq!(
            review.status,
            200,
            "{}",
            String::from_utf8_lossy(&review.body)
        );
        let review: Value = serde_json::from_slice(&review.body).unwrap();
        let token = review["claim_token"].as_str().unwrap().to_string();
        let adapter = claim::FakeAdapter {
            socket_path: cfg.socket_path.clone(),
            pause: Duration::ZERO,
        };
        let path = adapter
            .heartbeat(crate::state::Role::Review, "j_impl", &token)
            .unwrap();
        assert_eq!(path, "/v1/jobs/j_impl/heartbeat");
        let released = post_cli(&cfg, "/v1/jobs/j_impl/release", json!({}));
        assert_eq!(
            released.status,
            200,
            "{}",
            String::from_utf8_lossy(&released.body)
        );
        let same = post(
            &cfg,
            "/v1/jobs/j_impl/claim",
            json!({"role": "review", "worker_id": "fake:impl"}),
        );
        assert_eq!(same.status, 409, "{}", String::from_utf8_lossy(&same.body));
        assert!(String::from_utf8_lossy(&same.body).contains("implementer"));
        drop(running);
    }

    #[test]
    fn resolve_asks_for_the_full_id_when_a_prefix_matches_both() {
        let _rm = Rm(scratch_dir());
        let (cfg, running) = boot_at(&_rm.0).unwrap();
        // The socket is bound before the schema commit. Wait until the accept loop.
        assert_eq!(api(&cfg, "GET", "/v1/status", None).status, 200);
        open(&cfg.db_path)
            .unwrap()
            .execute(
                "INSERT INTO items (id, title, body, source, state, created_at, updated_at)
                 VALUES ('ab_item', 't', 'b', 'cli', 'inbox', '2026-11-25T00:00:00Z', '2026-11-25T00:00:00Z')",
                [],
            )
            .unwrap();
        open(&cfg.db_path)
            .unwrap()
            .execute(
                "INSERT INTO jobs (id, item_id, title, state, depth, ord, updated_at)
                 VALUES ('ab_job', 'ab_item', 't', 'queued', 1, 0, '2026-11-25T00:00:00Z')",
                [],
            )
            .unwrap();
        let both = api(&cfg, "GET", "/v1/resolve?id=ab", None);
        assert_eq!(both.status, 409, "{}", String::from_utf8_lossy(&both.body));
        assert!(String::from_utf8_lossy(&both.body).contains("full id"));
        let item = api(&cfg, "GET", "/v1/resolve?id=ab_item", None);
        assert_eq!(item.status, 200);
        let item: Value = serde_json::from_slice(&item.body).unwrap();
        assert_eq!(item["kind"], "item");
        assert_eq!(item["id"], "ab_item");
        let job = api(&cfg, "GET", "/v1/resolve?id=ab_job", None);
        let job: Value = serde_json::from_slice(&job.body).unwrap();
        assert_eq!(job["kind"], "job");
        let missing = api(&cfg, "GET", "/v1/resolve?id=nope", None);
        assert_eq!(missing.status, 404);
        drop(running);
    }

    #[test]
    fn an_omitted_run_uses_the_card_worker() {
        let _rm = Rm(scratch_dir());
        let (cfg, running) = boot_at(&_rm.0).unwrap();
        assert_eq!(api(&cfg, "GET", "/v1/status", None).status, 200);
        open(&cfg.db_path)
            .unwrap()
            .execute(
                "INSERT INTO items (id, title, body, source, state, created_at, updated_at)
                 VALUES ('k_card', 't', 'b', 'cli', 'inbox', '2026-11-25T00:00:00Z', '2026-11-25T00:00:00Z')",
                [],
            )
            .unwrap();
        open(&cfg.db_path)
            .unwrap()
            .execute(
                "INSERT INTO jobs (id, item_id, title, state, depth, ord, updated_at)
                 VALUES ('j_card', 'k_card', 't', 'queued', 1, 0, '2026-11-25T00:00:00Z')",
                [],
            )
            .unwrap();
        let grok = api(&cfg, "GET", "/v1/worker?id=k_card&role=plan", None);
        assert_eq!(grok.status, 200, "{}", String::from_utf8_lossy(&grok.body));
        let grok: Value = serde_json::from_slice(&grok.body).unwrap();
        assert_eq!(grok["adapter"], "grok");
        open(&cfg.db_path)
            .unwrap()
            .execute("UPDATE items SET adapter = 'claude' WHERE id = 'k_card'", [])
            .unwrap();
        let claude = api(&cfg, "GET", "/v1/worker?id=j_card&role=implement", None);
        assert_eq!(claude.status, 200, "{}", String::from_utf8_lossy(&claude.body));
        let claude: Value = serde_json::from_slice(&claude.body).unwrap();
        assert_eq!(claude["adapter"], "claude");
        assert_eq!(claude["kind"], "job");
        let missing = api(&cfg, "GET", "/v1/worker?id=nope&role=plan", None);
        assert_eq!(missing.status, 404);
        drop(running);
    }

    fn claim_role(cfg: &Config, id: &str, role: &str) -> String {
        let claimed = post(
            cfg,
            &format!("/v1/items/{id}/claim"),
            json!({"role": role, "adapter": "cli", "worker_id": format!("cli:{role}")}),
        );
        assert_eq!(
            claimed.status,
            200,
            "{}",
            String::from_utf8_lossy(&claimed.body)
        );
        let claimed: Value = serde_json::from_slice(&claimed.body).unwrap();
        claimed["claim_token"].as_str().unwrap().to_string()
    }

    fn item_state_of(cfg: &Config, id: &str) -> String {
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
    fn note_waive_revise_approve_and_drop() {
        let _rm = Rm(scratch_dir());
        let (cfg, running) = boot_at(&_rm.0).unwrap();
        let repo = _rm.0.join("repo");
        crate::git::init_repo(&repo);
        let repo_s = repo.to_str().unwrap();
        let created = api(
            &cfg,
            "POST",
            "/v1/items",
            Some(
                json!({
                    "source": "cli",
                    "title": "Pin <walk>",
                    "body": "body",
                    "repo": repo_s,
                    "target_branch": "feat",
                })
                .to_string()
                .as_bytes(),
            ),
        );
        assert_eq!(
            created.status,
            200,
            "{}",
            String::from_utf8_lossy(&created.body)
        );
        let created: Value = serde_json::from_slice(&created.body).unwrap();
        let id = created["id"].as_str().unwrap().to_string();

        let early = tcp(&cfg, "GET", &format!("/i/{id}/plan"), None);
        assert_eq!(early.status, 404);

        let token = claim_role(&cfg, &id, "plan");
        let document = r#"{"summary":"Pin </script>","jobs":[{"title":"Walk","acceptance":"listed"}],"sections":[{"heading":"Scope <a>","body":"no twin"}]}"#;
        let submitted = post(
            &cfg,
            &format!("/v1/items/{id}/submit"),
            json!({"claim_token": token, "document": document}),
        );
        assert_eq!(
            submitted.status,
            200,
            "{}",
            String::from_utf8_lossy(&submitted.body)
        );
        let submitted: Value = serde_json::from_slice(&submitted.body).unwrap();
        assert_eq!(submitted["state"], "awaiting_plan_review");
        assert_eq!(submitted["plan_rev"], 1);
        assert_eq!(submitted["plan_url"], cfg.plan_url(&id));
        let stored: String = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT plan_json FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored, document);
        let rel: String = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT plan_relpath FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(rel, format!("docs/{id}/plan/r1.html"));

        let canonical = cfg.docs_dir.join(&id).join("plan").join("r1.html");
        let published = cfg.publish_root.join("keel").join(&id).join("plan.html");
        let html = fs::read_to_string(&canonical).unwrap();
        assert_eq!(html, fs::read_to_string(&published).unwrap());
        assert!(!cfg.docs_dir.join(&id).join("plan.md").exists());
        assert!(!published.with_extension("md").exists());
        assert_eq!(html.matches("</script>").count(), 1);
        assert!(html.contains("Pin &lt;/script&gt;"));
        assert!(html.contains("Scope &lt;a&gt;"));
        assert!(html.contains("no twin"));
        assert!(html.contains("script-src 'none'"));
        assert!(!html.to_ascii_lowercase().contains("<button"));
        assert!(!html.to_ascii_lowercase().contains("<form"));
        let doc = keel_doc(&html);
        assert_eq!(doc["keel"], 1);
        assert_eq!(doc["kind"], "plan");
        assert_eq!(doc["item_id"], id);
        assert!(doc["job_id"].is_null());
        assert_eq!(doc["rev"], 1);
        assert_eq!(doc["summary"], "Pin </script>");
        assert_eq!(doc["jobs"][0]["title"], "Walk");
        assert!(doc["jobs"][0]["id"].is_null());
        assert!(doc["diff"].is_null());

        fs::remove_file(&canonical).unwrap();
        let repaired = tcp(&cfg, "GET", &format!("/i/{id}/plan"), None);
        assert_eq!(repaired.status, 200);
        assert_eq!(repaired.body, fs::read(&canonical).unwrap());
        let old = tcp(&cfg, "GET", &format!("/i/{id}/plan/r/1"), None);
        assert_eq!(old.status, 200);
        let card_html =
            String::from_utf8(tcp(&cfg, "GET", &format!("/i/{id}/card"), None).body).unwrap();
        let summary_at = card_html.find("Pin &lt;/script&gt;").expect("plan summary");
        let section_at = card_html.find("Scope &lt;a&gt;").expect("section");
        let comment_at = card_html
            .find(&format!("action=\"/i/{id}/note\""))
            .expect("comment");
        let filed_at = card_html
            .find("<pre class=\"body\">body</pre>")
            .expect("filed body");
        assert!(summary_at < section_at && section_at < comment_at && comment_at < filed_at);
        assert!(card_html.contains(">Walk</span>"));
        assert!(!card_html.contains(&format!("href=\"/i/{id}/plan\"")));
        let card_doc = keel_doc(&card_html);
        assert_eq!(card_doc["kind"], "card");
        assert_eq!(card_doc["summary"], "Pin </script>");
        assert_eq!(card_doc["jobs"][0]["title"], "Walk");

        let not_held = post(
            &cfg,
            &format!("/v1/items/{id}/submit"),
            json!({
                "claim_token": "stale",
                "document": r#"{"summary":"s","jobs":[{"title":"t","subjobs":[{"title":"child"}]}]}"#,
            }),
        );
        assert_eq!(
            not_held.status,
            409,
            "{}",
            String::from_utf8_lossy(&not_held.body)
        );
        assert!(String::from_utf8_lossy(&not_held.body).contains("planning"));
        assert_eq!(item_state_of(&cfg, &id), "awaiting_plan_review");

        let first = post(
            &cfg,
            &format!("/v1/items/{id}/note"),
            json!({"text": "first"}),
        );
        assert_eq!(
            first.status,
            200,
            "{}",
            String::from_utf8_lossy(&first.body)
        );
        let first: Value = serde_json::from_slice(&first.body).unwrap();
        let first_id = first["point_id"].as_str().unwrap().to_string();
        assert_eq!(first["state"], "revision_requested");
        let second = post(
            &cfg,
            &format!("/v1/items/{id}/note"),
            json!({"text": "second"}),
        );
        let second: Value = serde_json::from_slice(&second.body).unwrap();
        let second_id = second["point_id"].as_str().unwrap().to_string();
        let bare_waive = post(
            &cfg,
            &format!("/v1/items/{id}/waive"),
            json!({"point_id": first_id}),
        );
        assert_eq!(bare_waive.status, 400);
        let waived = post_cli(
            &cfg,
            &format!("/v1/items/{id}/waive"),
            json!({"point_id": first_id}),
        );
        assert_eq!(
            waived.status,
            200,
            "{}",
            String::from_utf8_lossy(&waived.body)
        );
        let waived: Value = serde_json::from_slice(&waived.body).unwrap();
        assert_eq!(waived["state"], "revision_requested");
        let last = post_cli(
            &cfg,
            &format!("/v1/items/{id}/waive"),
            json!({"point_id": second_id}),
        );
        let last: Value = serde_json::from_slice(&last.body).unwrap();
        assert_eq!(last["state"], "awaiting_plan_review");

        let keep = post(
            &cfg,
            &format!("/v1/items/{id}/note"),
            json!({"text": "keep"}),
        );
        let keep: Value = serde_json::from_slice(&keep.body).unwrap();
        let keep_id = keep["point_id"].as_str().unwrap().to_string();
        let mid_point = post(
            &cfg,
            &format!("/v1/items/{id}/note"),
            json!({"text": "mid"}),
        );
        let mid_point: Value = serde_json::from_slice(&mid_point.body).unwrap();
        let mid_id = mid_point["point_id"].as_str().unwrap().to_string();
        let fix = post(
            &cfg,
            &format!("/v1/items/{id}/note"),
            json!({"text": "fix"}),
        );
        let fix: Value = serde_json::from_slice(&fix.body).unwrap();
        let fix_id = fix["point_id"].as_str().unwrap().to_string();
        assert_eq!(item_state_of(&cfg, &id), "revision_requested");
        let token = claim_role(&cfg, &id, "revise");
        assert_eq!(item_state_of(&cfg, &id), "revising");
        let mid = post_cli(
            &cfg,
            &format!("/v1/items/{id}/waive"),
            json!({"point_id": mid_id}),
        );
        let mid: Value = serde_json::from_slice(&mid.body).unwrap();
        assert_eq!(mid["state"], "revising");
        let missing_point = post(
            &cfg,
            &format!("/v1/items/{id}/submit"),
            json!({
                "claim_token": token,
                "document": r#"{"summary":"nope","jobs":[],"resolved_point_ids":["p_missing"]}"#,
            }),
        );
        assert_eq!(missing_point.status, 400);
        assert_eq!(item_state_of(&cfg, &id), "revising");
        let rev: i64 = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT plan_rev FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(rev, 1);
        let revised = format!(
            r#"{{"summary":"revised","jobs":[{{"title":"Walk","acceptance":"listed"}}],"resolved_point_ids":["{fix_id}"]}}"#
        );
        let submitted = post(
            &cfg,
            &format!("/v1/items/{id}/submit"),
            json!({"claim_token": token, "document": revised}),
        );
        assert_eq!(
            submitted.status,
            200,
            "{}",
            String::from_utf8_lossy(&submitted.body)
        );
        let submitted: Value = serde_json::from_slice(&submitted.body).unwrap();
        assert_eq!(submitted["state"], "awaiting_plan_review");
        assert_eq!(submitted["plan_rev"], 2);
        let fix_status: String = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT status FROM open_points WHERE id = ?1",
                params![fix_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(fix_status, "resolved");
        let keep_status: String = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT status FROM open_points WHERE id = ?1",
                params![keep_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(keep_status, "open");
        let open_blocked = post_cli(
            &cfg,
            &format!("/v1/items/{id}/approve"),
            json!({"base_sha": "fixture-base"}),
        );
        assert_eq!(
            open_blocked.status,
            409,
            "{}",
            String::from_utf8_lossy(&open_blocked.body)
        );
        assert!(String::from_utf8_lossy(&open_blocked.body).contains("open"));
        let cleared_keep = post_cli(
            &cfg,
            &format!("/v1/items/{id}/waive"),
            json!({"point_id": keep_id}),
        );
        let cleared_keep: Value = serde_json::from_slice(&cleared_keep.body).unwrap();
        assert_eq!(cleared_keep["state"], "awaiting_plan_review");
        let current = tcp(&cfg, "GET", &format!("/i/{id}/plan"), None);
        let current_html = String::from_utf8(current.body).unwrap();
        assert!(current_html.contains("revised"));
        assert!(current_html.contains("/plan/r/1"));
        let r1 = fs::read_to_string(cfg.docs_dir.join(&id).join("plan").join("r1.html")).unwrap();
        assert!(r1.contains("Pin &lt;/script&gt;"));
        assert!(!r1.contains("revised"));
        let token_after: Option<String> = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT claim_token FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(token_after.is_none());

        let block = post(
            &cfg,
            &format!("/v1/items/{id}/note"),
            json!({"text": "block"}),
        );
        let block: Value = serde_json::from_slice(&block.body).unwrap();
        let block_id = block["point_id"].as_str().unwrap().to_string();
        assert_eq!(block["state"], "revision_requested");
        let noted_html =
            fs::read_to_string(cfg.docs_dir.join(&id).join("plan").join("r2.html")).unwrap();
        assert!(noted_html.contains("block"));
        let blocked = post_cli(
            &cfg,
            &format!("/v1/items/{id}/approve"),
            json!({"base_sha": "fixture-base"}),
        );
        assert_eq!(
            blocked.status,
            409,
            "{}",
            String::from_utf8_lossy(&blocked.body)
        );
        let cleared = post_cli(
            &cfg,
            &format!("/v1/items/{id}/waive"),
            json!({"point_id": block_id}),
        );
        let cleared: Value = serde_json::from_slice(&cleared.body).unwrap();
        assert_eq!(cleared["state"], "awaiting_plan_review");
        let sneaky = post(
            &cfg,
            &format!("/v1/items/{id}/approve"),
            json!({"base_sha": "fixture-base"}),
        );
        assert_eq!(sneaky.status, 400);
        assert_eq!(item_state_of(&cfg, &id), "awaiting_plan_review");
        let approved = post_cli(
            &cfg,
            &format!("/v1/items/{id}/approve"),
            json!({"base_sha": "fixture-base"}),
        );
        assert_eq!(
            approved.status,
            200,
            "{}",
            String::from_utf8_lossy(&approved.body)
        );
        let approved: Value = serde_json::from_slice(&approved.body).unwrap();
        assert_eq!(approved["state"], "awaiting_implementation");
        assert_eq!(approved["base_sha"], "fixture-base");
        let job_id = approved["job_ids"][0].as_str().unwrap().to_string();
        assert!(approved["job_ids"].as_array().unwrap().len() == 1);
        let (job_title, job_base, job_state): (String, String, String) = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT title, base_sha, state FROM jobs WHERE id = ?1",
                params![job_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(job_title, "Walk");
        assert_eq!(job_base, "fixture-base");
        assert_eq!(job_state, "queued");
        let item_base: String = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT base_sha FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(item_base, "fixture-base");
        let planned = keel_doc(
            &fs::read_to_string(cfg.docs_dir.join(&id).join("plan").join("r2.html")).unwrap(),
        );
        assert_eq!(planned["jobs"][0]["id"], job_id);
        assert_eq!(planned["jobs"][0]["title"], "Walk");
        assert_eq!(planned["state"], "awaiting_implementation");

        let tcp_drop = tcp_with(
            &cfg,
            "POST",
            &format!("/v1/items/{id}/drop"),
            Some(br#"{"force":true}"#),
            &[("x-keel-surface", "cli")],
        );
        assert_eq!(tcp_drop.status, 405);
        assert_eq!(item_state_of(&cfg, &id), "awaiting_implementation");
        let dropped = post_cli(
            &cfg,
            &format!("/v1/items/{id}/drop"),
            json!({"force": false}),
        );
        assert_eq!(
            dropped.status,
            200,
            "{}",
            String::from_utf8_lossy(&dropped.body)
        );
        assert_eq!(item_state_of(&cfg, &id), "dropped");
        let job_state: String = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT state FROM jobs WHERE id = ?1",
                params![job_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(job_state, "cancelled");

        let bare = post_item(&cfg, "No repo", "body");
        let bare_id = bare["id"].as_str().unwrap();
        let token = claim_role(&cfg, bare_id, "plan");
        let submitted = post(
            &cfg,
            &format!("/v1/items/{bare_id}/submit"),
            json!({"claim_token": token, "document": {"summary":"s","jobs":[{"title":"T","acceptance":""}]}}),
        );
        assert_eq!(
            submitted.status,
            200,
            "{}",
            String::from_utf8_lossy(&submitted.body)
        );
        let refused = post_cli(
            &cfg,
            &format!("/v1/items/{bare_id}/approve"),
            json!({"base_sha": "fixture-base"}),
        );
        assert_eq!(
            refused.status,
            409,
            "{}",
            String::from_utf8_lossy(&refused.body)
        );
        assert!(String::from_utf8_lossy(&refused.body).contains("repo"));

        let empty = api(
            &cfg,
            "POST",
            "/v1/items",
            Some(
                json!({
                    "source": "cli",
                    "title": "One leaf",
                    "body": "",
                    "repo": repo_s,
                    "target_branch": "feat",
                })
                .to_string()
                .as_bytes(),
            ),
        );
        let empty: Value = serde_json::from_slice(&empty.body).unwrap();
        let empty_id = empty["id"].as_str().unwrap();
        let token = claim_role(&cfg, empty_id, "plan");
        let submitted = post(
            &cfg,
            &format!("/v1/items/{empty_id}/submit"),
            json!({"claim_token": token, "document": {"summary":"solo","jobs":[]}}),
        );
        assert_eq!(
            submitted.status,
            200,
            "{}",
            String::from_utf8_lossy(&submitted.body)
        );
        let approved = post_cli(
            &cfg,
            &format!("/v1/items/{empty_id}/approve"),
            json!({"base_sha": "fixture-empty"}),
        );
        assert_eq!(
            approved.status,
            200,
            "{}",
            String::from_utf8_lossy(&approved.body)
        );
        let approved: Value = serde_json::from_slice(&approved.body).unwrap();
        let leaf = approved["job_ids"][0].as_str().unwrap();
        let leaf_title: String = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT title FROM jobs WHERE id = ?1",
                params![leaf],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(leaf_title, "One leaf");

        let nested_item = post_item(&cfg, "Nested", "body");
        let nested_id = nested_item["id"].as_str().unwrap();
        let token = claim_role(&cfg, nested_id, "plan");
        let rejected = post(
            &cfg,
            &format!("/v1/items/{nested_id}/submit"),
            json!({
                "claim_token": token,
                "document": r#"{"summary":"s","jobs":[{"title":"t","subjobs":[{"title":"child","subjobs":[{"title":"no"}]}]}]}"#,
            }),
        );
        assert_eq!(
            rejected.status,
            409,
            "{}",
            String::from_utf8_lossy(&rejected.body)
        );
        assert!(String::from_utf8_lossy(&rejected.body).contains("depth 3"));
        assert_eq!(item_state_of(&cfg, nested_id), "planning");
        assert!(!cfg.docs_dir.join(nested_id).join("plan").exists());
        let accepted = post(
            &cfg,
            &format!("/v1/items/{nested_id}/submit"),
            json!({
                "claim_token": token,
                "document": r#"{"summary":"s","jobs":[{"title":"t","subjobs":[{"title":"child"}]}]}"#,
            }),
        );
        assert_eq!(
            accepted.status,
            200,
            "{}",
            String::from_utf8_lossy(&accepted.body)
        );
        assert_eq!(item_state_of(&cfg, nested_id), "awaiting_plan_review");
        let html =
            fs::read_to_string(cfg.docs_dir.join(nested_id).join("plan").join("r1.html")).unwrap();
        assert!(html.contains("child"));
        assert!(html.contains("container"));
        assert!(html.contains("class=\"sub\""));
        let doc = keel_doc(&html);
        assert!(doc["jobs"][1]["parent_id"].as_str() == Some("t"));

        let loose = post_item(&cfg, "Loose", "");
        let loose_id = loose["id"].as_str().unwrap().to_string();
        let noted = post(
            &cfg,
            &format!("/v1/items/{loose_id}/note"),
            json!({"text": "while inbox"}),
        );
        let noted: Value = serde_json::from_slice(&noted.body).unwrap();
        assert_eq!(noted["state"], "inbox");
        let bare_drop = post(
            &cfg,
            &format!("/v1/items/{loose_id}/drop"),
            json!({"force": false}),
        );
        assert_eq!(bare_drop.status, 400);
        let dropped = post_cli(
            &cfg,
            &format!("/v1/items/{loose_id}/drop"),
            json!({"force": false}),
        );
        assert_eq!(
            dropped.status,
            200,
            "{}",
            String::from_utf8_lossy(&dropped.body)
        );
        assert_eq!(item_state_of(&cfg, &loose_id), "dropped");

        let held = post_item(&cfg, "Held", "");
        let held_id = held["id"].as_str().unwrap();
        let _token = claim_role(&cfg, held_id, "plan");
        assert_eq!(item_state_of(&cfg, held_id), "planning");
        let refused = post_cli(
            &cfg,
            &format!("/v1/items/{held_id}/drop"),
            json!({"force": false}),
        );
        assert_eq!(
            refused.status,
            409,
            "{}",
            String::from_utf8_lossy(&refused.body)
        );
        assert_eq!(item_state_of(&cfg, held_id), "planning");
        let forced = post_cli(
            &cfg,
            &format!("/v1/items/{held_id}/drop"),
            json!({"force": true}),
        );
        assert_eq!(
            forced.status,
            200,
            "{}",
            String::from_utf8_lossy(&forced.body)
        );
        assert_eq!(item_state_of(&cfg, held_id), "dropped");
        let pid: Option<i64> = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT claim_pid FROM items WHERE id = ?1",
                params![held_id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(pid.is_none());
        let job_note = post(
            &cfg,
            &format!("/v1/jobs/{job_id}/note"),
            json!({"text": "nope"}),
        );
        assert_eq!(job_note.status, 400);
        drop(running);
    }

    #[test]
    fn drop_force_signals_spawned_groups_and_spares_the_rest() {
        use std::process::{Command, Stdio};

        fn alive(pid: i64) -> bool {
            crate::psinfo::still_running(pid)
        }

        struct KillChild(Option<std::process::Child>);
        impl Drop for KillChild {
            fn drop(&mut self) {
                if let Some(child) = self.0.as_mut() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }

        let _rm = Rm(scratch_dir());
        let (cfg, running) = boot_at(&_rm.0).unwrap();

        let spawned = post_item(&cfg, "Spawned", "body");
        let spawned_id = spawned["id"].as_str().unwrap().to_string();
        let claimed = post(
            &cfg,
            &format!("/v1/items/{spawned_id}/claim"),
            json!({"role": "plan", "adapter": "cli", "spawn": true}),
        );
        assert_eq!(
            claimed.status,
            200,
            "{}",
            String::from_utf8_lossy(&claimed.body)
        );
        let spawned_pid: i64 = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT claim_pid FROM items WHERE id = ?1",
                params![spawned_id],
                |row| row.get(0),
            )
            .unwrap();
        let _spawned_guard = crate::proc::GroupGuard {
            pgid: Some(spawned_pid),
            pid: Some(spawned_pid),
        };
        assert!(alive(spawned_pid));
        let refused = post_cli(
            &cfg,
            &format!("/v1/items/{spawned_id}/drop"),
            json!({"force": false}),
        );
        assert_eq!(
            refused.status,
            409,
            "{}",
            String::from_utf8_lossy(&refused.body)
        );
        assert!(alive(spawned_pid), "non-force drop signaled the group");

        let ext = post_item(&cfg, "External", "body");
        let ext_id = ext["id"].as_str().unwrap().to_string();
        let ext_child = Command::new("sleep")
            .arg("300")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let ext_pid = i64::from(ext_child.id());
        let _ext = KillChild(Some(ext_child));
        let claimed = post(
            &cfg,
            &format!("/v1/items/{ext_id}/claim"),
            json!({"role": "plan", "adapter": "mcp", "pid": ext_pid}),
        );
        assert_eq!(
            claimed.status,
            200,
            "{}",
            String::from_utf8_lossy(&claimed.body)
        );
        let dropped = post_cli(
            &cfg,
            &format!("/v1/items/{ext_id}/drop"),
            json!({"force": true}),
        );
        assert_eq!(
            dropped.status,
            200,
            "{}",
            String::from_utf8_lossy(&dropped.body)
        );
        assert!(alive(ext_pid), "drop --force signaled an external pid");

        let reused = post_item(&cfg, "Reused", "body");
        let reused_id = reused["id"].as_str().unwrap().to_string();
        let claimed = post(
            &cfg,
            &format!("/v1/items/{reused_id}/claim"),
            json!({"role": "plan", "adapter": "cli", "spawn": true}),
        );
        assert_eq!(
            claimed.status,
            200,
            "{}",
            String::from_utf8_lossy(&claimed.body)
        );
        let reused_pid: i64 = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT claim_pid FROM items WHERE id = ?1",
                params![reused_id],
                |row| row.get(0),
            )
            .unwrap();
        let _reused_guard = crate::proc::GroupGuard {
            pgid: Some(reused_pid),
            pid: Some(reused_pid),
        };
        open(&cfg.db_path)
            .unwrap()
            .execute(
                "UPDATE items SET claim_starttime = '1' WHERE id = ?1",
                params![reused_id],
            )
            .unwrap();
        let dropped = post_cli(
            &cfg,
            &format!("/v1/items/{reused_id}/drop"),
            json!({"force": true}),
        );
        assert_eq!(
            dropped.status,
            200,
            "{}",
            String::from_utf8_lossy(&dropped.body)
        );
        assert!(alive(reused_pid), "drop --force signaled a reused pid");

        let bare = post_item(&cfg, "Null pid", "body");
        let bare_id = bare["id"].as_str().unwrap().to_string();
        let claimed = post(
            &cfg,
            &format!("/v1/items/{bare_id}/claim"),
            json!({"role": "plan", "adapter": "cli"}),
        );
        assert_eq!(
            claimed.status,
            200,
            "{}",
            String::from_utf8_lossy(&claimed.body)
        );
        let dropped = post_cli(
            &cfg,
            &format!("/v1/items/{bare_id}/drop"),
            json!({"force": true}),
        );
        assert_eq!(
            dropped.status,
            200,
            "{}",
            String::from_utf8_lossy(&dropped.body)
        );
        assert_eq!(item_state_of(&cfg, &bare_id), "dropped");

        let dropped = post_cli(
            &cfg,
            &format!("/v1/items/{spawned_id}/drop"),
            json!({"force": true}),
        );
        assert_eq!(
            dropped.status,
            200,
            "{}",
            String::from_utf8_lossy(&dropped.body)
        );
        assert_eq!(item_state_of(&cfg, &spawned_id), "dropped");
        assert!(!alive(spawned_pid), "drop --force left the spawned group");
        drop(running);
    }

    fn keel_doc(html: &str) -> Value {
        let marker = "<script type=\"application/json\" id=\"keel-doc\">";
        let start = html.find(marker).unwrap() + marker.len();
        let end = html[start..].find("</script>").unwrap() + start;
        serde_json::from_str(&html[start..end]).unwrap()
    }

    #[cfg(target_os = "linux")]
    fn loopback_only(port: u16) -> bool {
        let text = fs::read_to_string("/proc/net/tcp").unwrap();
        let suffix = format!(":{port:04X}");
        let mut found = false;
        for line in text.lines().skip(1) {
            let Some(local) = line.split_whitespace().nth(1) else {
                continue;
            };
            if local.ends_with(&suffix) {
                found = true;
                let ip = local.split(':').next().unwrap_or("");
                if ip != "0100007F" {
                    return false;
                }
            }
        }
        found
    }

    fn typed_admin(cfg: &Config, request: keel_wire::AdminRequest) -> keel_wire::AdminResponse {
        let mut stream = UnixStream::connect(&cfg.socket_path).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        keel_wire::write_message(&mut stream, keel_wire::TAG_ADMIN, 1, &request).unwrap();
        let (_header, reply): (keel_wire::Header, keel_wire::AdminResponse) =
            keel_wire::read_message(&mut stream, None).unwrap();
        reply
    }

    #[test]
    fn typed_admin_frames_reach_the_hot_read_routes() {
        let _rm = Rm(scratch_dir());
        let (cfg, running) = boot_at(&_rm.0).unwrap();
        let created = post_item(&cfg, "Typed card", "body");
        let id = created["id"].as_str().unwrap().to_string();

        let status = typed_admin(&cfg, keel_wire::AdminRequest::Status);
        assert_eq!(status.status, 200, "{}", status.body);
        assert!(status.body.contains("counts"), "{}", status.body);

        let list = typed_admin(
            &cfg,
            keel_wire::AdminRequest::List {
                state: Some("inbox".into()),
            },
        );
        assert_eq!(list.status, 200, "{}", list.body);
        assert!(list.body.contains("Typed card"), "{}", list.body);

        let card = typed_admin(&cfg, keel_wire::AdminRequest::Card { id: id.clone() });
        assert_eq!(card.status, 200, "{}", card.body);
        assert!(card.body.contains("Typed card"), "{}", card.body);

        let queue = typed_admin(
            &cfg,
            keel_wire::AdminRequest::Queue {
                name: "plan-review".into(),
            },
        );
        assert_eq!(queue.status, 200, "{}", queue.body);

        let bad = typed_admin(
            &cfg,
            keel_wire::AdminRequest::Card {
                id: "../escape".into(),
            },
        );
        assert_eq!(bad.status, 404);
        drop(running);
    }

    #[test]
    fn calendar_routes_add_list_link_done_and_delete() {
        let _rm = Rm(scratch_dir());
        let (cfg, running) = boot_at(&_rm.0).unwrap();
        let created = post(
            &cfg,
            "/v1/calendar",
            json!({
                "kind": "task",
                "title": "Dentist",
                "body": "",
                "date": "2026-12-18",
                "start_min": 540,
                "end_min": null,
                "done": false,
                "meta": "{}",
            }),
        );
        assert_eq!(created.status, 201);
        let id = serde_json::from_slice::<Value>(&created.body).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        let card = post_item(&cfg, "Linked card", "body");
        let item_id = card["id"].as_str().unwrap().to_string();
        let linked = post(
            &cfg,
            &format!("/v1/calendar/{id}/link"),
            json!({ "item_id": item_id }),
        );
        assert_eq!(linked.status, 200);

        let list = api(&cfg, "GET", "/v1/calendar?from=2026-12-01&to=2026-12-31", None);
        assert_eq!(list.status, 200);
        let entries: Value = serde_json::from_slice(&list.body).unwrap();
        assert_eq!(entries.as_array().unwrap().len(), 1);
        assert_eq!(entries[0]["title"], "Dentist");
        assert_eq!(entries[0]["links"][0]["title"], "Linked card");

        let done = post(&cfg, &format!("/v1/calendar/{id}/done"), json!({ "done": true }));
        assert_eq!(done.status, 200);
        let shown = api(&cfg, "GET", &format!("/v1/calendar/{id}"), None);
        let entry: Value = serde_json::from_slice(&shown.body).unwrap();
        assert_eq!(entry["done"], true);

        let deleted = api(&cfg, "DELETE", &format!("/v1/calendar/{id}"), None);
        assert_eq!(deleted.status, 200);
        let after = api(&cfg, "GET", "/v1/calendar?from=2026-12-01&to=2026-12-31", None);
        let entries: Value = serde_json::from_slice(&after.body).unwrap();
        assert_eq!(entries.as_array().unwrap().len(), 0);
        drop(running);
    }

    /// `netstat` local addresses look like `127.0.0.1.7431`.
    #[cfg(target_os = "macos")]
    fn loopback_only(port: u16) -> bool {
        let output = std::process::Command::new("/usr/sbin/netstat")
            .args(["-an", "-p", "tcp"])
            .output()
            .expect("netstat");
        let text = String::from_utf8_lossy(&output.stdout);
        let port = port.to_string();
        let mut found = false;
        for line in text.lines() {
            if !line.contains("LISTEN") {
                continue;
            }
            let Some(local) = line.split_whitespace().nth(3) else {
                continue;
            };
            let Some((ip, listed)) = local.rsplit_once('.') else {
                continue;
            };
            if listed == port {
                found = true;
                if ip != "127.0.0.1" {
                    return false;
                }
            }
        }
        found
    }
}
