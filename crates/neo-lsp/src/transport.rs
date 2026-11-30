use std::any::Any;
use std::collections::VecDeque;
use std::io::{self, BufRead, Write};
use std::panic::AssertUnwindSafe;
use std::sync::mpsc;
use std::time::Duration;

use lsp_server::{ErrorCode, Message, RequestId};
use lsp_types::notification::{
    Cancel, DidChangeTextDocument, DidCloseTextDocument, DidOpenTextDocument, DidSaveTextDocument,
    Exit, Notification as LspNotification,
};
use lsp_types::request::{Request as LspRequest, Shutdown};
use serde_json::{Value, json};

use crate::server::LspServer;

/// Maximum permitted LSP JSON-RPC payload size (64 MiB).
pub const MAX_LSP_MESSAGE_BYTES: usize = 64 * 1024 * 1024;

pub(crate) enum IncomingMessage {
    Message(Message),
    ParseError(String),
    IoError(io::Error),
}

/// Runs the JSON-RPC 2.0 Neo LSP server over `reader` and `writer`.
pub fn run_lsp_io<R: BufRead + Send, W: Write>(reader: R, writer: W) -> io::Result<()> {
    run_lsp_io_with_exit_code(reader, writer).map(|_| ())
}

/// Runs the JSON-RPC 2.0 Neo LSP server over `reader` and `writer`, returning the LSP exit code
/// (`0` if `shutdown` preceded `exit`, `1` otherwise).
pub fn run_lsp_io_with_exit_code<R: BufRead + Send, W: Write>(
    mut reader: R,
    writer: W,
) -> io::Result<i32> {
    let mut server = LspServer::new(writer);

    std::thread::scope(|scope| {
        let (tx, rx) = mpsc::channel::<IncomingMessage>();

        scope.spawn(move || {
            loop {
                match read_lsp_payload(&mut reader) {
                    Ok(Some(body)) => match serde_json::from_slice::<Message>(&body) {
                        Ok(msg) => {
                            let is_exit =
                                matches!(&msg, Message::Notification(n) if n.method == Exit::METHOD);
                            if tx.send(IncomingMessage::Message(msg)).is_err() || is_exit {
                                break;
                            }
                        }
                        Err(err) => {
                            if tx.send(IncomingMessage::ParseError(err.to_string())).is_err() {
                                break;
                            }
                        }
                    },
                    Ok(None) => break,
                    Err(err) => {
                        let _ = tx.send(IncomingMessage::IoError(err));
                        break;
                    }
                }
            }
        });

        let mut queue: VecDeque<IncomingMessage> = VecDeque::new();

        while !server.should_exit {
            server.drain_completed_checks()?;

            if queue.is_empty() {
                if server.has_pending_checks() {
                    match rx.recv_timeout(Duration::from_millis(2)) {
                        Ok(first) => queue.push_back(first),
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            server.drain_all_pending_checks()?;
                            break;
                        }
                    }
                } else {
                    match rx.recv() {
                        Ok(first) => queue.push_back(first),
                        Err(_) => break,
                    }
                }
            }
            while let Ok(next) = rx.try_recv() {
                queue.push_back(next);
            }

            let Some(item) = queue.pop_front() else {
                continue;
            };

            match item {
                IncomingMessage::IoError(err) => return Err(err),
                IncomingMessage::ParseError(err) => {
                    write_parse_error(&mut server.writer, err)?;
                }
                IncomingMessage::Message(msg) => {
                    if let Message::Request(ref req) = msg
                        && consume_pending_cancel(&mut queue, &req.id)
                    {
                        server.send_error(
                            req.id.clone(),
                            ErrorCode::RequestCanceled,
                            "request cancelled",
                        )?;
                        continue;
                    }

                    if is_superseded_did_change(&msg, &queue) {
                        continue;
                    }

                    if !server.prepare_for_message(&msg, &rx, &mut queue)? {
                        if let Message::Request(req) = msg {
                            server.send_error(
                                req.id,
                                ErrorCode::RequestCanceled,
                                "request cancelled",
                            )?;
                        }
                        continue;
                    }

                    let (req_id_for_err, method_for_log) = match &msg {
                        Message::Request(r) => (Some(r.id.clone()), r.method.clone()),
                        Message::Notification(n) => (None, n.method.clone()),
                        Message::Response(_) => (None, "<response>".to_string()),
                    };

                    match std::panic::catch_unwind(AssertUnwindSafe(|| server.handle_message(msg)))
                    {
                        Ok(Ok(())) => {}
                        Ok(Err(err)) => return Err(err),
                        Err(payload) => {
                            let panic_msg = extract_panic_message(payload);
                            eprintln!(
                                "neo lsp: internal panic while handling `{method_for_log}`: {panic_msg}"
                            );
                            if let Some(req_id) = req_id_for_err {
                                server.send_error(
                                    req_id,
                                    ErrorCode::InternalError,
                                    format!("internal error: {panic_msg}"),
                                )?;
                            }
                        }
                    }
                }
            }
        }

        Ok(if server.shutdown_requested { 0 } else { 1 })
    })
}

pub(crate) fn consume_pending_cancel(
    queue: &mut VecDeque<IncomingMessage>,
    req_id: &RequestId,
) -> bool {
    let cancel_idx = queue.iter().position(|item| {
        if let IncomingMessage::Message(Message::Notification(n)) = item
            && n.method == Cancel::METHOD
            && let Some(id_val) = n.params.get("id")
            && serde_json::from_value::<RequestId>(id_val.clone()).ok().as_ref() == Some(req_id)
        {
            return true;
        }
        false
    });
    cancel_idx.is_some_and(|idx| {
        queue.remove(idx);
        true
    })
}

fn is_superseded_did_change(msg: &Message, queue: &VecDeque<IncomingMessage>) -> bool {
    let Message::Notification(notif) = msg else {
        return false;
    };
    if notif.method != DidChangeTextDocument::METHOD {
        return false;
    }
    let Some(uri) = notif
        .params
        .pointer("/textDocument/uri")
        .and_then(Value::as_str)
    else {
        return false;
    };

    for item in queue {
        let IncomingMessage::Message(later) = item else {
            break;
        };
        match later {
            Message::Notification(n) if n.method == DidChangeTextDocument::METHOD => {
                if n.params
                    .pointer("/textDocument/uri")
                    .and_then(Value::as_str)
                    == Some(uri)
                {
                    return true;
                }
            }
            Message::Request(_) => break,
            Message::Notification(n)
                if matches!(
                    n.method.as_str(),
                    DidCloseTextDocument::METHOD
                        | DidOpenTextDocument::METHOD
                        | DidSaveTextDocument::METHOD
                        | Shutdown::METHOD
                        | Exit::METHOD
                ) =>
            {
                break;
            }
            _ => {}
        }
    }

    false
}

/// Reads a single `Content-Length`-framed JSON-RPC payload with [`MAX_LSP_MESSAGE_BYTES`] guard.
pub(crate) fn read_lsp_payload<R: BufRead>(reader: &mut R) -> io::Result<Option<Vec<u8>>> {
    let mut content_length: Option<usize> = None;
    let mut saw_header = false;
    let mut line = String::new();

    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            return if saw_header {
                Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "unexpected EOF while reading LSP headers",
                ))
            } else {
                Ok(None)
            };
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            if saw_header {
                break;
            }
            continue;
        }
        saw_header = true;
        if let Some((name, value)) = trimmed.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            let len = value.trim().parse::<usize>().map_err(|err| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid Content-Length header: {err}"),
                )
            })?;
            content_length = Some(len);
        }
    }

    let len = content_length.ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "missing Content-Length header")
    })?;
    if len > MAX_LSP_MESSAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "Content-Length {len} exceeds maximum allowed size ({MAX_LSP_MESSAGE_BYTES} bytes)"
            ),
        ));
    }
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body)?;
    Ok(Some(body))
}

fn write_parse_error<W: Write>(writer: &mut W, err: String) -> io::Result<()> {
    let body = serde_json::to_string(&json!({
        "jsonrpc": "2.0",
        "id": null,
        "error": {
            "code": ErrorCode::ParseError as i32,
            "message": format!("parse error: {err}"),
        },
    }))
    .map_err(io::Error::other)?;
    write!(writer, "Content-Length: {}\r\n\r\n{}", body.len(), body)?;
    writer.flush()
}

pub(crate) fn extract_panic_message(payload: Box<dyn Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown internal panic".to_string()
    }
}
