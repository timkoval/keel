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
use crate::state::{self, PrRemote, RawIntake};

mod admin;
mod projects;
use admin::admin_response;
mod artifacts_http;

mod calendar_http;
use calendar_http::{
    act_calendar_add, act_calendar_delete, act_calendar_done, act_calendar_link,
    act_calendar_unlink, act_calendar_update, calendar_add_response, calendar_action_response,
    calendar_delete_response, calendar_frame, calendar_get_response, calendar_list_response,
};

const LOCK_EX: i32 = 2;
const LOCK_NB: i32 = 4;
/// Same cap the state machine enforces. Status only reports it.
const LEASE_CAP: i64 = 4;
/// Fixer launches for one conflict. The last commit can still be reviewed.
/// Abort starts the count over. This is what stops a review loop from spending
/// another Grok session every pass.
const RESOLVE_CAP: i64 = 3;
const MAX_WIRE_CONNS: usize = 16;
const WIRE_IDLE: Duration = Duration::from_secs(90);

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
    "pr_open",
    "remote_merged",
    "pr_closed",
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
    /// When `sweep_pr_remote` last asked GitHub. It asks at most every five minutes.
    pr_remote_at: Mutex<Option<Instant>>,
    /// Intake source names whose triage run has not returned.
    intake_busy: Mutex<std::collections::BTreeSet<String>>,
    /// `repo` + NUL + branch, while that pull-request skill run has not returned.
    pr_busy: Mutex<std::collections::BTreeSet<String>>,
    /// Optional pairing token for the remote TCP/OTA surface.
    remote_token: Option<String>,
    /// Cached APK metadata for OTA replies.
    apk_cache: Mutex<Option<crate::remote::ApkInfo>>,
    /// Open TCP wire connections.
    wire_conns: std::sync::atomic::AtomicUsize,
}

struct WireConnGuard<'a>(&'a std::sync::atomic::AtomicUsize);

impl Drop for WireConnGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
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
    if !config.remote.enabled && config.remote.token.is_some() {
        return Err(Error::Invalid(
            "remote.token is set while remote.enabled is false".into(),
        ));
    }
    let remote_token = if config.remote.enabled {
        Some(crate::remote::load_or_create_token(config)?)
    } else {
        None
    };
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
    let wire = if config.remote.enabled {
        let bind = config
            .remote
            .wire_bind
            .as_deref()
            .unwrap_or("127.0.0.1:7432");
        let listener = match TcpListener::bind(bind) {
            Ok(listener) => listener,
            Err(err) => {
                drop(unix);
                let _ = fs::remove_file(&config.socket_path);
                return Err(Error::Io(std::io::Error::new(
                    err.kind(),
                    format!("bind wire {bind}: {err}"),
                )));
            }
        };
        listener.set_nonblocking(true)?;
        Some(listener)
    } else {
        None
    };
    let artifacts_listener = if config.artifacts.enabled {
        match config.artifacts.bind.as_deref() {
            Some(bind) => {
                let listener = match TcpListener::bind(bind) {
                    Ok(listener) => listener,
                    Err(err) => {
                        drop(unix);
                        let _ = fs::remove_file(&config.socket_path);
                        return Err(Error::Io(std::io::Error::new(
                            err.kind(),
                            format!("bind artifacts {bind}: {err}"),
                        )));
                    }
                };
                listener.set_nonblocking(true)?;
                Some(listener)
            }
            None => None,
        }
    } else {
        None
    };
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
        pr_remote_at: Mutex::new(None),
        intake_busy: Mutex::new(std::collections::BTreeSet::new()),
        pr_busy: Mutex::new(std::collections::BTreeSet::new()),
        remote_token,
        apk_cache: Mutex::new(None),
        wire_conns: std::sync::atomic::AtomicUsize::new(0),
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
    projects::tag_untagged(&shared);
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
        if let Some(wire) = wire.as_ref() {
            match wire.accept() {
                Ok((stream, _)) => {
                    idle = false;
                    if shared.wire_conns.fetch_add(1, Ordering::SeqCst) >= MAX_WIRE_CONNS {
                        shared.wire_conns.fetch_sub(1, Ordering::SeqCst);
                        reject_frame(&shared, "tcp cap");
                        continue;
                    }
                    let shared = Arc::clone(&shared);
                    thread::spawn(move || {
                        let counter = Arc::clone(&shared);
                        let _guard = WireConnGuard(&counter.wire_conns);
                        handle_wire_tcp(stream, shared);
                    });
                }
                Err(err) if is_idle(&err) => {}
                Err(err) => {
                    let _ = fs::remove_file(&config.socket_path);
                    return Err(err.into());
                }
            }
        }
        if let Some(arts) = artifacts_listener.as_ref() {
            match arts.accept() {
                Ok((stream, _)) => {
                    idle = false;
                    let shared = Arc::clone(&shared);
                    thread::spawn(move || handle_artifacts_tcp(stream, shared));
                }
                Err(err) if is_idle(&err) => {}
                Err(err) => {
                    let _ = fs::remove_file(&config.socket_path);
                    return Err(err.into());
                }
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
                sweep_one_click_plans(&shared);
                sweep_auto_prepare(&shared);
                sweep_auto_apply(&shared);
                sweep_dirty_local(&shared);
                sweep_auto_review(&shared);
                sweep_feedback(&shared);
                sweep_auto_merge(&shared);
                sweep_feature_prs(&shared);
                sweep_pr_remote(&shared);
                sweep_pane_wait(&shared);
                sweep_messages(&shared);
                sweep_one_click_send(&shared);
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
    let _ = stream.set_read_timeout(None);
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    frame_session(stream, shared, Some(magic.to_vec()), true);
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

/// One long-lived postcard session. `prefix` is the already-read magic on Unix.
fn frame_session<S: Read + Write>(
    mut stream: S,
    shared: Arc<Shared>,
    mut prefix: Option<Vec<u8>>,
    allow_admin: bool,
) {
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
            if !allow_admin {
                let _ = write_error(&mut stream, header.corr, &keel_wire::ProtoError::UnknownTag(header.tag));
                return;
            }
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

fn write_error<S: Write>(stream: &mut S, corr: u32, err: &keel_wire::ProtoError) -> std::io::Result<()> {
    keel_wire::write_message(stream, keel_wire::TAG_ERROR, corr, err)
}

fn handle_wire_tcp(mut stream: TcpStream, shared: Arc<Shared>) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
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
        reject_frame(&shared, "tcp bad magic");
        return;
    }
    let (header, payload) =
        match keel_wire::read_raw_capped(&mut stream, Some(magic.to_vec()), keel_wire::AUTH_FRAME_MAX)
        {
            Ok(frame) => frame,
            Err(keel_wire::ReadError::UnknownVersion(version)) => {
                let _ = write_error(&mut stream, 0, &keel_wire::ProtoError::UnknownVersion(version));
                return;
            }
            Err(keel_wire::ReadError::TooLarge(len)) => {
                let _ = write_error(&mut stream, 0, &keel_wire::ProtoError::TooLarge(len));
                return;
            }
            Err(_) => return,
        };
    let reject_auth = |stream: &mut TcpStream| {
        thread::sleep(Duration::from_millis(250));
        let _ = write_error(stream, header.corr, &keel_wire::ProtoError::Unauthorized);
    };
    if header.tag != keel_wire::TAG_AUTH {
        reject_auth(&mut stream);
        return;
    }
    let Ok(request) = keel_wire::decode_auth_request(&payload) else {
        reject_auth(&mut stream);
        return;
    };
    let Some(expected) = shared.remote_token.as_deref() else {
        reject_auth(&mut stream);
        return;
    };
    if !crate::remote::ct_eq(expected.as_bytes(), request.token.as_bytes()) {
        reject_auth(&mut stream);
        return;
    }
    let ok = keel_wire::AuthOk {
        daemon_version: env!("CARGO_PKG_VERSION").to_string(),
        wire_version: keel_wire::VERSION,
        profile: shared.config.profile.clone(),
    };
    if keel_wire::write_message(&mut stream, keel_wire::TAG_AUTH_OK, header.corr, &ok).is_err() {
        return;
    }
    let _ = stream.set_read_timeout(Some(WIRE_IDLE));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    frame_session(stream, shared, None, false);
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
        keel_wire::Request::Reopen { id } => {
            require_frame_id(id)?;
            act_reopen(shared, id)
        }
        keel_wire::Request::RetryJob { item_id, job_id } => {
            require_frame_id(item_id)?;
            require_frame_id(job_id)?;
            act_retry_job(shared, item_id, job_id)
        }
        keel_wire::Request::StartPlan { id } => {
            require_frame_id(id)?;
            act_plan(shared, id)
        }
        keel_wire::Request::Waive { id, point_id, reason: _ } => {
            require_frame_id(id)?;
            require_frame_id(point_id)?;
            act_waive(shared, id, point_id)
        }
        keel_wire::Request::SetProject { id, project } => {
            require_frame_id(id)?;
            act_set_project(shared, id, project.as_deref())
        }
        keel_wire::Request::FirmwareManifest { target, layout } => {
            return Ok(keel_wire::Response::FirmwareManifest(
                crate::firmware::manifest(&shared.config, target.as_deref(), layout.as_deref()),
            ));
        }
        keel_wire::Request::FirmwareImage { target, id, offset, max_len } => {
            return crate::firmware::chunk(&shared.config, target, id, *offset, *max_len)
                .map(keel_wire::Response::FirmwareChunk)
                .map_err(proto_fail);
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
        project: item.project.clone().filter(|tag| !tag.is_empty()),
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
    if req.method == "GET" && matches!(req.path.as_str(), "/v1/app/latest" | "/v1/app/apk") {
        let _ = ota_http(&mut stream, &req, &shared);
        return;
    }
    if shared.config.artifacts.enabled
        && (req.method == "GET" || req.method == "HEAD")
        && artifacts_http::is_artifact_path(&req.path)
    {
        artifacts_http::serve(&mut stream, &req, &shared, false);
        return;
    }
    let response = route_tcp(&req, &shared);
    let _ = http::write_response(&mut stream, &response);
}

fn handle_artifacts_tcp(mut stream: TcpStream, shared: Arc<Shared>) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(60)));
    let req = match http::read_request(&mut stream) {
        Ok(req) => req,
        Err(err) if quiet(&err) => return,
        Err(err) => {
            let _ = http::write_response(&mut stream, &http::error_response(400, &err));
            return;
        }
    };
    artifacts_http::serve(&mut stream, &req, &shared, true);
}

fn ota_authorized(req: &Request, shared: &Shared) -> bool {
    if !shared.config.remote.enabled {
        return false;
    }
    let Some(expected) = shared.remote_token.as_deref() else {
        return false;
    };
    let Some(value) = http::header(&req.headers, "Authorization") else {
        return false;
    };
    let Some(token) = value.strip_prefix("Bearer ") else {
        return false;
    };
    crate::remote::ct_eq(expected.as_bytes(), token.trim().as_bytes())
}

fn ota_http(stream: &mut TcpStream, req: &Request, shared: &Arc<Shared>) -> Result<()> {
    if !shared.config.remote.enabled {
        return http::write_response(stream, &Response::json(404, json!({"error": "remote disabled"})));
    }
    if !ota_authorized(req, shared) {
        return http::write_response(stream, &Response::json(401, json!({"error": "unauthorized"})));
    }
    match req.path.as_str() {
        "/v1/app/latest" => {
            let body = match crate::remote::inspect_apk_cached(&shared.apk_cache, &shared.config) {
                Some(info) => json!({
                    "available": true,
                    "versionCode": info.version_code,
                    "versionName": info.version_name,
                    "sha256": info.sha256,
                    "size": info.size,
                }),
                None => json!({"available": false}),
            };
            http::write_response(stream, &Response::json(200, body))
        }
        "/v1/app/apk" => {
            let Some(info) = crate::remote::inspect_apk_cached(&shared.apk_cache, &shared.config) else {
                return http::write_response(stream, &Response::json(404, json!({"error": "no apk"})));
            };
            let _ = stream.set_write_timeout(Some(Duration::from_secs(60)));
            let extra = vec![(
                "Content-Disposition".to_string(),
                "attachment; filename=\"keel.apk\"".to_string(),
            )];
            http::write_file_response(
                stream,
                200,
                "application/vnd.android.package-archive",
                &extra,
                &info.path,
                info.size,
            )
        }
        _ => http::write_response(stream, &Response::json(404, json!({"error": "missing"}))),
    }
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
            | "plan"
            | "pr"
            | "project"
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
        "plan" => item_action(target, action, || start_plan_response(shared, id, surface_cli)),
        "pr" => item_action(target, action, || link_pr_response(shared, id, req, surface_cli)),
        "project" => item_action(target, action, || {
            projects::set_response(shared, id, req, surface_cli)
        }),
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
            include_str!("../../design/manifest.webmanifest"),
        ),
        "/icon-192.png" => Response::bytes(
            200,
            "image/png",
            include_bytes!("../../design/icon-192.png").to_vec(),
        ),
        "/icon-512.png" => Response::bytes(
            200,
            "image/png",
            include_bytes!("../../design/icon-512.png").to_vec(),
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

/// A person starts planning on an inbox card. Auto plan does not start a card
/// again once a plan claim ran; this is the way back from the TUI and chat.
fn act_plan(shared: &Arc<Shared>, id: &str) -> Result<ActDone> {
    {
        let conn = lock_db(&shared.db)?;
        plan_ready(&conn, id)?;
    }
    if ticket_is_busy(shared, Target::Item, id) {
        return Err(Error::Conflict {
            state: "inbox".into(),
            message: "a run is still live on this card".into(),
        });
    }
    try_start_auto(shared, Target::Item, id, state::Role::Plan)?;
    let state_name = {
        let conn = lock_db(&shared.db)?;
        read_item_state(&conn, id)?
    };
    Ok(ActDone {
        id: id.to_string(),
        state: state_name.clone(),
        detail: format!("plan {state_name}"),
    })
}

/// Inbox, unclaimed, and filed. A board card still being filed has no repo yet.
fn plan_ready(conn: &Connection, id: &str) -> Result<()> {
    let (state_name, claimed, filed) = conn
        .query_row(
            "SELECT state, claim_token IS NOT NULL, filed FROM items WHERE id = ?1",
            params![id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?, row.get::<_, i64>(2)?)),
        )
        .optional()?
        .ok_or_else(|| Error::NotFound(id.to_string()))?;
    let refuse = |message: &str| Error::Conflict { state: state_name.clone(), message: message.into() };
    if state_name != "inbox" {
        return Err(refuse("plan starts only from inbox"));
    }
    if claimed {
        return Err(refuse("the card is already claimed"));
    }
    if filed != 1 {
        return Err(refuse("the card is not filed yet; set the repo first"));
    }
    Ok(())
}

/// Attach a pull request opened outside Keel to a merged card, so the sweep
/// tracks it to `remote_merged`. GitHub must say its head is the card's branch.
fn act_link_pr(shared: &Arc<Shared>, id: &str, url: &str) -> Result<ActDone> {
    let (repo, branch, state_name) = {
        let conn = lock_db(&shared.db)?;
        conn.query_row(
            "SELECT repo, target_branch, state FROM items WHERE id = ?1",
            params![id],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()?
        .ok_or_else(|| Error::NotFound(id.to_string()))?
    };
    let refuse = |message: String| Error::Conflict { state: state_name.clone(), message };
    if state_name != "merged" {
        return Err(refuse("a pull request is linked to a merged card".into()));
    }
    let (Some(repo), Some(branch)) = (repo, branch) else {
        return Err(refuse("the card has no repo and branch".into()));
    };
    let head = crate::git::pr_head(Path::new(&repo), url)?;
    if head != branch {
        return Err(refuse(format!("that pull request is from {head}, not {branch}")));
    }
    {
        let mut conn = lock_db(&shared.db)?;
        state::record_pr_url(&mut conn, &repo, &branch, url)?;
    }
    let _ = publish_card(shared, id);
    Ok(ActDone { id: id.to_string(), state: state_name, detail: format!("pr {url}") })
}

fn link_pr_response(shared: &Arc<Shared>, id: &str, req: &Request, surface_cli: bool) -> Response {
    if let Err(err) = require_cli(surface_cli) {
        return fail(err);
    }
    let url = match json_object(&req.body).and_then(|obj| required_string(&obj, "url")) {
        Ok(url) => url,
        Err(err) => return fail(err),
    };
    match act_link_pr(shared, id, &url) {
        Ok(done) => Response::json(
            200,
            json!({"id": done.id, "state": done.state, "detail": done.detail}),
        ),
        Err(err) => fail(err),
    }
}

fn start_plan_response(shared: &Arc<Shared>, id: &str, surface_cli: bool) -> Response {
    if let Err(err) = require_cli(surface_cli) {
        return fail(err);
    }
    match act_plan(shared, id) {
        Ok(done) => Response::json(
            200,
            json!({"id": done.id, "state": done.state, "detail": done.detail}),
        ),
        Err(err) => fail(err),
    }
}

fn act_waive(shared: &Arc<Shared>, id: &str, point_id: &str) -> Result<ActDone> {
    let state_name = {
        let mut conn = lock_db(&shared.db)?;
        state::waive(&mut conn, id, point_id)?;
        read_item_state(&conn, id)?
    };
    Ok(ActDone {
        id: id.to_string(),
        state: state_name.clone(),
        detail: format!("waive {point_id} {state_name}"),
    })
}

fn act_set_project(shared: &Arc<Shared>, id: &str, project: Option<&str>) -> Result<ActDone> {
    let tag = project.unwrap_or("");
    let changed = {
        let mut conn = lock_db(&shared.db)?;
        state::set_project(&mut conn, id, tag, "human", false)?
    };
    let _ = publish_card(shared, id);
    let shown = match state::normalize_project(tag) {
        Ok(Some(name)) => name,
        _ => "cleared".into(),
    };
    let state_name = {
        let conn = lock_db(&shared.db)?;
        read_item_state(&conn, id)?
    };
    Ok(ActDone {
        id: id.to_string(),
        state: state_name,
        detail: if changed {
            format!("project {shown}")
        } else {
            format!("project already {shown}")
        },
    })
}

fn act_reopen(shared: &Arc<Shared>, id: &str) -> Result<ActDone> {
    {
        let mut conn = lock_db(&shared.db)?;
        state::reopen_item(&mut conn, id)?;
    }
    maybe_auto_prepare(shared, id);
    let state_name = {
        let conn = lock_db(&shared.db)?;
        read_item_state(&conn, id)?
    };
    Ok(ActDone {
        id: id.to_string(),
        state: state_name.clone(),
        detail: format!("reopen {state_name}"),
    })
}

fn act_retry_job(shared: &Arc<Shared>, item_id: &str, job_id: &str) -> Result<ActDone> {
    let (job_state, owner) = {
        let mut conn = lock_db(&shared.db)?;
        let owner: Option<String> = conn
            .query_row(
                "SELECT item_id FROM jobs WHERE id = ?1",
                params![job_id],
                |row| row.get(0),
            )
            .optional()?;
        if owner.as_deref() != Some(item_id) {
            return Err(Error::NotFound(job_id.to_string()));
        }
        state::retry_job(&mut conn, job_id)?;
        let (job_state, _, _) = job_view(&conn, job_id)?;
        (job_state, item_id.to_string())
    };
    maybe_auto_implement(shared, job_id);
    Ok(ActDone {
        id: job_id.to_string(),
        state: job_state.clone(),
        detail: format!("retry job {job_state} on {owner}"),
    })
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
        comment_open: render::takes_comments(&card.state),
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
        && !render::finished(&card.state)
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
    let mut raw = state::RawIntake {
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
        project: None,
    };
    raw.project = projects::initial_project(shared, &raw);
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

/// Ops plans whose `env` is in `[ops] one_click_envs` go straight to prepare.
/// Prepare only shows the change; the person approves that dry run once.
fn sweep_one_click_plans(shared: &Arc<Shared>) {
    if shared.config.one_click_envs.is_empty() {
        return;
    }
    let rows = {
        let Ok(conn) = lock_db(&shared.db) else {
            return;
        };
        match state::one_click_candidates(&conn) {
            Ok(rows) => rows,
            Err(err) => {
                eprintln!("keel: one click: {err}");
                return;
            }
        }
    };
    for (id, plan_json) in rows {
        let Some(env) = state::plan_env(&plan_json) else {
            continue;
        };
        if !shared.config.one_click_envs.contains(&env) {
            continue;
        }
        match state::plan_tools(&plan_json) {
            Ok(tools) if !tools.is_empty() => {}
            _ => continue,
        }
        let approved = {
            let Ok(mut conn) = lock_db(&shared.db) else {
                return;
            };
            state::approve_one_click(&mut conn, &id, &env)
        };
        match approved {
            Ok(()) => {
                let _ = publish_card(shared, &id);
                maybe_auto_prepare(shared, &id);
            }
            Err(err) => note_log(&shared.config.data_dir, &id, &format!("one click: {err}")),
        }
    }
}

/// After a verified apply, send the drafts the person approved with the dry run.
/// A send that fails stays a draft with the reason in the item log.
fn sweep_one_click_send(shared: &Shared) {
    if !shared.config.teams.as_ref().is_some_and(|teams| teams.enabled) {
        return;
    }
    let rows = {
        let Ok(conn) = lock_db(&shared.db) else {
            return;
        };
        match state::approved_unsent(&conn) {
            Ok(rows) => rows,
            Err(err) => {
                eprintln!("keel: one click send: {err}");
                return;
            }
        }
    };
    for (message_id, item_id) in rows {
        match perform_send(shared, &message_id, None) {
            Ok(_) => {
                note_log(
                    &shared.config.data_dir,
                    &item_id,
                    &format!("one click: sent {message_id}"),
                );
                let _ = publish_card(shared, &item_id);
            }
            Err(err) => {
                note_log(
                    &shared.config.data_dir,
                    &item_id,
                    &format!("one click: send {message_id}: {err}"),
                );
                let _ = publish_card(shared, &item_id);
            }
        }
    }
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
    // A review claim released within 5 seconds failed to start (a stale
    // checkout, say) and is not a review that ran.
    let claimed_at = open_claim_at(conn, "job_id", id, "review", "in_review", 5)?;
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

const PR_REMOTE_EVERY: Duration = Duration::from_secs(300);

/// Ask GitHub whether each open feature pull request was merged or closed.
/// At most every five minutes, and the first tick after a start. Nothing is sent:
/// a merged card with a reply target gets one more draft.
fn sweep_pr_remote(shared: &Arc<Shared>) {
    {
        let Ok(mut at) = shared.pr_remote_at.lock() else {
            return;
        };
        if at.is_some_and(|last| last.elapsed() < PR_REMOTE_EVERY) {
            return;
        }
        *at = Some(Instant::now());
    }
    let rows = {
        let Ok(conn) = lock_db(&shared.db) else {
            return;
        };
        match state::open_pull_requests(&conn) {
            Ok(rows) => rows,
            Err(err) => {
                eprintln!("keel: pull request state: {err}");
                return;
            }
        }
    };
    let closed = {
        let Ok(conn) = lock_db(&shared.db) else {
            return;
        };
        state::closed_pull_requests(&conn).unwrap_or_else(|err| {
            eprintln!("keel: pull request state: {err}");
            Vec::new()
        })
    };
    let rows = rows
        .into_iter()
        .map(|row| (row, false))
        .chain(closed.into_iter().map(|row| (row, true)));
    for ((url, repo), known_closed) in rows {
        let remote = if known_closed {
            PrRemote::Closed
        } else {
            match crate::git::pr_remote(Path::new(&repo), &url) {
                Ok(remote) => remote,
                Err(err) => {
                    eprintln!("keel: pull request state {url}: {err}");
                    continue;
                }
            }
        };
        // A card can raise a second pull request from the same branch. When the
        // current one is closed, an earlier one that merged still landed the work.
        let (via, remote) = match remote {
            PrRemote::Closed => match earlier_merge(shared, &repo, &url) {
                Some(found) => found,
                None if known_closed => continue,
                None => (url.clone(), PrRemote::Closed),
            },
            other => (url.clone(), other),
        };
        // Release the db before publishing: publish_card locks it again.
        let recorded = {
            let Ok(mut conn) = lock_db(&shared.db) else {
                return;
            };
            state::record_pr_remote_via(&mut conn, &url, &via, &remote)
        };
        match recorded {
            Ok(ids) => {
                for id in ids {
                    note_log(
                        &shared.config.data_dir,
                        &id,
                        &format!("pull request {remote:?} {url}"),
                    );
                    let _ = publish_card(shared, &id);
                }
            }
            Err(err) => eprintln!("keel: pull request state {url}: {err}"),
        }
    }
}

/// The newest earlier pull request of the cards on `url` that GitHub merged.
fn earlier_merge(shared: &Shared, repo: &str, url: &str) -> Option<(String, PrRemote)> {
    let earlier = {
        let conn = lock_db(&shared.db).ok()?;
        state::earlier_pull_requests(&conn, url).ok()?
    };
    earlier.into_iter().find_map(|via| {
        match crate::git::pr_remote(Path::new(repo), &via) {
            Ok(remote @ PrRemote::Merged { .. }) => Some((via, remote)),
            Ok(_) => None,
            Err(err) => {
                eprintln!("keel: pull request state {via}: {err}");
                None
            }
        }
    })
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
    open_claim_at(conn, "item_id", id, detail, restart_from_state(detail), 0)
}

/// Latest claim of this role that was not closed in the same second, and not
/// closed later by a restart of the same step. A restart on another step of
/// the same card does not count: its `from_state` is different, and a claim
/// of any role between the two events keeps the earlier claim.
/// `grace` seconds: a claim released that soon after it was made never ran.
/// 0 keeps only a release in the same second, which a plan needs: a plan
/// refused at once (a trust block) still counts and is not started again.
fn open_claim_at(
    conn: &Connection,
    column: &str,
    id: &str,
    detail: &str,
    from_state: &str,
    grace: u32,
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
             WHERE r.{column} = e.{column} AND r.kind = 'release'
               AND r.at >= e.at
               AND julianday(r.at) - julianday(e.at) <= ?4 / 86400.0 + 0.000001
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
    let at = conn.query_row(&sql, params![id, detail, from_state, grace as f64], |row| {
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
    if let Err(err) = try_start_auto(shared, target, id, role) {
        record_handoff_failure(shared, target, id, role, &err);
    }
}

/// `start_auto` with the failure handed back. A person who asked for the run
/// sees why it did not start.
fn try_start_auto(shared: &Arc<Shared>, target: Target, id: &str, role: state::Role) -> Result<()> {
    let card = {
        let conn = lock_db(&shared.db)?;
        state::worker_adapter(&conn, target == Target::Job, id)?
    };
    let adapter = shared.config.action_adapter(&card, role.as_str()).to_string();
    if adapter == "claude" {
        crate::herdr::ensure_herdr_on_path()?;
        claude::ensure_claude_on_path()?;
    } else {
        grok::ensure_grok_on_path()?;
    }
    let input = claim::ClaimInput {
        role,
        adapter: Some(adapter.clone()),
        worker_id: None,
        pid: None,
    };
    let prepared = claim::claim_and_prepare_at(
        &shared.db,
        target,
        id,
        &input,
        &shared.config.data_dir,
        &shared.config.work_root,
    )?;
    if adapter == "claude" {
        launch_claude(Arc::clone(shared), &prepared);
    } else {
        let cohort = grok_cohort(shared, &prepared);
        launch_grok(Arc::clone(shared), &prepared, cohort);
    }
    Ok(())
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
        let release = state::Release::failed(&failure.error.to_string());
        let _ = claim::release_at(db, target, id, release, data_dir, work_root);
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
        state::Release::failed(&logged),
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
        raw.project = projects::initial_project(shared, &raw);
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
        "SELECT id, title, CASE WHEN state = 'merged' AND pr_state = 'merged' THEN 'remote_merged' WHEN state = 'merged' AND pr_state = 'closed' THEN 'pr_closed' WHEN state = 'merged' AND pr_state = 'open' THEN 'pr_open' ELSE state END, plan_rev, pr_url, prepare_json, apply_json, link, drop_reason,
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
        let needs = ops_needs(&state_name, prepare_json.as_deref(), apply_json.as_deref());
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
    state: &str,
    prepare_json: Option<&str>,
    apply_json: Option<&str>,
) -> Vec<state::NeedsStep> {
    if state != "awaiting_approval" {
        return Vec::new();
    }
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
    let needs = ops_needs(state, prepare_json, apply_json);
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
        // A reviewer who asks for changes can always be sent back, findings or not.
        let changes = verdict.as_deref().is_some_and(|verdict| verdict != "approve");
        let fixable =
            approved || (reviewed && state_name == "feedback_pending" && (risk || changes));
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
    failures.extend(item_failure(conn, item_id)?);
    for row in rows {
        let (id, title) = row?;
        if let Some(reason) = job_failure(conn, &id)? {
            failures.push((title, reason));
        }
    }
    Ok(failures)
}

/// The step and reason of a failed plan, revise, or ops run, until the card is
/// claimed again or moves on.
fn item_failure(conn: &Connection, item_id: &str) -> Result<Option<(String, String)>> {
    let row = conn
        .query_row(
            "SELECT kind, from_state, detail FROM events
             WHERE item_id = ?1 AND job_id IS NULL
               AND (kind IN ('release', 'expire', 'claim') OR from_state <> to_state)
             ORDER BY at DESC, id DESC LIMIT 1",
            params![item_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .optional()?;
    let Some((kind, from_state, detail)) = row else {
        return Ok(None);
    };
    if kind != "release" {
        return Ok(None);
    }
    let step = match from_state.as_deref() {
        Some("planning") => "Plan",
        Some("revising") => "Revise",
        Some("preparing") => "Prepare",
        Some("applying") => "Apply",
        _ => "Run",
    };
    Ok(detail
        .as_deref()
        .and_then(|detail| detail.strip_prefix(state::FAILED_RUN))
        .map(|reason| (step.to_string(), reason.to_string())))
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
    projects::auto_tag(shared, id);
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
    if !shared.config.publish_root.as_os_str().is_empty() {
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
    }
    Ok(())
}

fn load_card(conn: &Connection, id: &str, config: &Config) -> Result<CardView> {
    let row = conn
        .query_row(
            "SELECT id, title, body, source, repo, target_branch, CASE WHEN state = 'merged' AND pr_state = 'merged' THEN 'remote_merged' WHEN state = 'merged' AND pr_state = 'closed' THEN 'pr_closed' WHEN state = 'merged' AND pr_state = 'open' THEN 'pr_open' ELSE state END, summary,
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
                let needs = ops_needs(&state, prepare_json.as_deref(), apply_json.as_deref());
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
    if rev < 1 || rev > current {
        return missing(&format!("{id}/plan r{rev}"));
    }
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
    if !shared.config.publish_root.as_os_str().is_empty() {
        let published = shared
            .config
            .publish_root
            .join("keel")
            .join(item_id)
            .join(format!("review-{job_id}.html"));
        if let Err(err) = write_atomic(&published, html.as_bytes()) {
            eprintln!("keel: publish review {job_id} failed: {err}");
        }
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
    if !shared.config.publish_root.as_os_str().is_empty() {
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
mod tests;
