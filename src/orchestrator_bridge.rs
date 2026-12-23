//! Tiny Unix-socket bridge between the orchestrator MCP process and the TUI.
//! The MCP process proposes; the TUI decides and, on acceptance, emits the
//! normal keel wire effect.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::db::{Error, Result};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct BridgeRequest {
    pub tool: String,
    #[serde(default)]
    pub args: Value,
    #[serde(default)]
    pub card: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct BridgeReply {
    pub accepted: bool,
    pub detail: String,
}

pub(crate) struct PendingBridge {
    pub(crate) request: BridgeRequest,
    pub(crate) reply: Sender<BridgeReply>,
}

/// Accept one proposal at a time. A connection waits until the operator
/// confirms or declines in the TUI, then receives the decision.
pub(crate) fn serve(
    listener: UnixListener,
    pending: Sender<PendingBridge>,
    shutdown: Arc<AtomicBool>,
) {
    let _ = listener.set_nonblocking(true);
    while !shutdown.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => handle(stream, &pending, &shutdown),
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(50));
            }
            Err(_) => break,
        }
    }
}

fn handle(mut stream: UnixStream, pending: &Sender<PendingBridge>, shutdown: &AtomicBool) {
    // On macOS an accepted socket inherits O_NONBLOCK from the listener, and a
    // read before the request line arrives fails with WouldBlock. The caller
    // then sees a broken pipe. Block, so the timeouts below apply.
    if stream.set_nonblocking(false).is_err() {
        return;
    }
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let Ok(mut reader) = stream.try_clone().map(BufReader::new) else {
        return;
    };
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
        return;
    }
    let request: BridgeRequest = match serde_json::from_str(&line) {
        Ok(request) => request,
        Err(err) => {
            let _ = write_reply(
                &mut stream,
                &BridgeReply {
                    accepted: false,
                    detail: format!("bad bridge request: {err}"),
                },
            );
            return;
        }
    };
    let (reply_tx, reply_rx) = mpsc::channel();
    if pending
        .send(PendingBridge {
            request,
            reply: reply_tx,
        })
        .is_err()
    {
        let _ = write_reply(
            &mut stream,
            &BridgeReply {
                accepted: false,
                detail: "TUI chat is not running".into(),
            },
        );
        return;
    }
    let reply = loop {
        if shutdown.load(Ordering::Relaxed) {
            break BridgeReply {
                accepted: false,
                detail: "TUI chat closed before a decision".into(),
            };
        }
        match reply_rx.recv_timeout(Duration::from_millis(100)) {
            Ok(reply) => break reply,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                break BridgeReply {
                    accepted: false,
                    detail: "TUI chat closed before a decision".into(),
                };
            }
        }
    };
    let _ = write_reply(&mut stream, &reply);
}

fn write_reply(stream: &mut UnixStream, reply: &BridgeReply) -> Result<()> {
    let mut line =
        serde_json::to_vec(reply).map_err(|err| Error::Invalid(format!("json: {err}")))?;
    line.push(b'\n');
    stream.write_all(&line)?;
    stream.flush()?;
    Ok(())
}

/// Called by the orchestrator MCP process to ask the TUI for a decision.
pub(crate) fn call(socket: &Path, tool: &str, args: &Value) -> Result<Value> {
    let mut stream = UnixStream::connect(socket)
        .map_err(|err| Error::Invalid(format!("chat bridge: {err}")))?;
    stream.set_read_timeout(Some(Duration::from_secs(600)))?;
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;
    let request = BridgeRequest {
        tool: tool.to_string(),
        args: args.clone(),
        card: None,
    };
    let mut line =
        serde_json::to_vec(&request).map_err(|err| Error::Invalid(format!("json: {err}")))?;
    line.push(b'\n');
    stream.write_all(&line)?;
    stream.flush()?;
    let mut reader = BufReader::new(stream);
    let mut reply = String::new();
    reader.read_line(&mut reply)?;
    let reply: BridgeReply = serde_json::from_str(&reply)
        .map_err(|err| Error::Invalid(format!("chat bridge reply: {err}")))?;
    if !reply.accepted {
        return Err(Error::Invalid(reply.detail));
    }
    Ok(serde_json::json!({
        "accepted": true,
        "status": reply.detail,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::thread;

    #[test]
    fn a_proposal_round_trips_through_the_tui_decision() {
        let root = std::env::temp_dir().join(format!(
            "keel-bridge-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let socket = root.join("chat.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let (pending_tx, pending_rx) = mpsc::channel();
        let shutdown = Arc::new(AtomicBool::new(false));
        let serve_shutdown = shutdown.clone();
        let server = thread::spawn(move || serve(listener, pending_tx, serve_shutdown));
        let caller = {
            let socket = socket.clone();
            thread::spawn(move || call(&socket, "propose_inbox", &serde_json::json!({"text": "x"})))
        };
        let pending = pending_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(pending.request.tool, "propose_inbox");
        pending
            .reply
            .send(BridgeReply {
                accepted: true,
                detail: "accepted".into(),
            })
            .unwrap();
        let reply = caller.join().unwrap().unwrap();
        assert_eq!(reply["accepted"], true);
        shutdown.store(true, Ordering::Relaxed);
        let _ = std::fs::remove_file(&socket);
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_request_that_arrives_after_the_accept_is_still_read() {
        let root = std::env::temp_dir().join(format!("keel-bridge-late-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let socket = root.join("chat.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let (pending_tx, pending_rx) = mpsc::channel();
        let shutdown = Arc::new(AtomicBool::new(false));
        let serve_shutdown = shutdown.clone();
        let server = thread::spawn(move || serve(listener, pending_tx, serve_shutdown));
        let caller = {
            let socket = socket.clone();
            thread::spawn(move || {
                let mut stream = UnixStream::connect(&socket).unwrap();
                // Let the server accept and start reading before the line is sent.
                thread::sleep(Duration::from_millis(300));
                stream
                    .write_all(b"{\"tool\":\"propose_drop\",\"args\":{}}\n")
                    .unwrap();
                let mut reply = String::new();
                BufReader::new(stream).read_line(&mut reply).unwrap();
                reply
            })
        };
        let pending = pending_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(pending.request.tool, "propose_drop");
        pending
            .reply
            .send(BridgeReply {
                accepted: true,
                detail: "dropped".into(),
            })
            .unwrap();
        let reply = caller.join().unwrap();
        assert!(reply.contains("\"accepted\":true"), "{reply}");
        shutdown.store(true, Ordering::Relaxed);
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&root);
    }
}
