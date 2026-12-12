//! One JSON-RPC message answered on its own, the way `prestissimo-mcp` answers it over stdio.
//!
//! The relay (claude.ai through the user's Worker) has no session: each message arrives in its
//! own envelope and is answered alone, in any order, by whichever request comes. So each message
//! is fed, as one line, to a fresh rmcp service over an in-memory pipe, the same
//! [`AmServer`] handler and the same line codec the stdio server uses, served without the
//! `initialize` handshake (`initialize` itself is answered like any request). Tools, schemas,
//! results, errors and protocol version negotiation are therefore exactly those of stdio.
//!
//! Notifications and responses get no answer (nothing is sent for them over stdio either), so
//! they never reach a service at all.

use crate::server::AmServer;
use serde_json::Value;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

/// How long one message may take. The Worker gives up after 15 s; a tool still running after
/// this is left to finish on its own and its answer is dropped.
pub const ANSWER_LIMIT: Duration = Duration::from_secs(30);

/// The in-memory pipe's buffer each way (an answer longer than this streams through it).
const PIPE_BUFFER: usize = 64 * 1024;

/// What a JSON-RPC message is, as far as answering it goes.
#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    /// A request: it gets exactly one answer.
    Request(Value),
    /// A notification (a method, no id): no answer.
    Notification,
    /// A response or an error from the other side: no answer.
    Response,
    /// Not a JSON-RPC message (an array, a string, an object without a method): answered with
    /// an "Invalid Request" error, as over stdio.
    Invalid,
}

/// Sorts a message: JSON-RPC 2.0 says a request has an `id` (a string, a number or null) and a
/// `method`, a notification a `method` and no `id`, a response an `id` and a `result` or an
/// `error`.
pub fn kind(message: &Value) -> Kind {
    let Some(object) = message.as_object() else { return Kind::Invalid };
    let has_method = object.get("method").is_some_and(Value::is_string);
    match (object.get("id"), has_method) {
        (Some(id), true) => Kind::Request(id.clone()),
        (None, true) => Kind::Notification,
        (Some(_), false) if object.contains_key("result") || object.contains_key("error") => Kind::Response,
        _ => Kind::Invalid,
    }
}

/// The answer the stdio server gives `message`, or None when it gives none (a notification, a
/// response, or no answer within [`ANSWER_LIMIT`]).
pub async fn answer(server: &AmServer, message: &Value) -> Option<Value> {
    answer_within(server, message, ANSWER_LIMIT).await
}

/// [`answer`] with any time limit (tests).
pub async fn answer_within(server: &AmServer, message: &Value, limit: Duration) -> Option<Value> {
    let id = match kind(message) {
        Kind::Notification | Kind::Response => return None,
        Kind::Request(id) => Some(id),
        Kind::Invalid => None,
    };
    let mut line = serde_json::to_string(message).ok()?;
    line.push('\n');

    let (ours, theirs) = tokio::io::duplex(PIPE_BUFFER);
    let (their_read, their_write) = tokio::io::split(theirs);
    // Served directly: no handshake, so any request may come first. Dropped (and so cancelled)
    // when this returns, which is only after its one answer has been read.
    let _service = rmcp::service::serve_directly(server.clone(), (their_read, their_write), None);
    let (our_read, mut our_write) = tokio::io::split(ours);
    let exchange = async move {
        our_write.write_all(line.as_bytes()).await.ok()?;
        our_write.flush().await.ok()?;
        let mut lines = BufReader::new(our_read).lines();
        // Our input stays open until the answer is read: a service whose input ends stops
        // waiting for the tools it runs after a few seconds.
        while let Ok(Some(text)) = lines.next_line().await {
            let Ok(reply) = serde_json::from_str::<Value>(&text) else { continue };
            if is_answer_to(&reply, id.as_ref()) {
                return Some(reply);
            }
        }
        None
    };
    tokio::time::timeout(limit, exchange).await.ok().flatten()
}

/// Whether `reply` answers the request with `id` (None: a message without an id, which rmcp
/// answers with an error whose id is null).
fn is_answer_to(reply: &Value, id: Option<&Value>) -> bool {
    let Some(object) = reply.as_object() else { return false };
    if !object.contains_key("result") && !object.contains_key("error") {
        return false;
    }
    match (object.get("id"), id) {
        (Some(got), Some(want)) => got == want || got.is_null(),
        (got, None) => got.is_none_or(Value::is_null),
        (None, Some(_)) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn messages_are_sorted_as_json_rpc_says() {
        assert_eq!(kind(&json!({"jsonrpc": "2.0", "id": 1, "method": "ping"})), Kind::Request(json!(1)));
        assert_eq!(kind(&json!({"jsonrpc": "2.0", "id": "a", "method": "tools/list"})), Kind::Request(json!("a")));
        assert_eq!(kind(&json!({"jsonrpc": "2.0", "id": null, "method": "ping"})), Kind::Request(Value::Null));
        assert_eq!(kind(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"})), Kind::Notification);
        assert_eq!(kind(&json!({"jsonrpc": "2.0", "id": 4, "result": {}})), Kind::Response);
        assert_eq!(kind(&json!({"jsonrpc": "2.0", "id": 4, "error": {"code": 1, "message": "x"}})), Kind::Response);
        assert_eq!(kind(&json!([{"jsonrpc": "2.0", "id": 1, "method": "ping"}])), Kind::Invalid);
        assert_eq!(kind(&json!("ping")), Kind::Invalid);
        assert_eq!(kind(&json!({"jsonrpc": "2.0", "id": 1, "method": 7})), Kind::Invalid);
        assert_eq!(kind(&json!({"jsonrpc": "2.0", "id": 1})), Kind::Invalid);
    }

    #[test]
    fn an_answer_is_matched_by_id_or_by_a_null_id() {
        assert!(is_answer_to(&json!({"id": 3, "result": {}}), Some(&json!(3))));
        assert!(!is_answer_to(&json!({"id": 4, "result": {}}), Some(&json!(3))));
        assert!(is_answer_to(&json!({"id": null, "error": {}}), Some(&json!(3))));
        assert!(is_answer_to(&json!({"error": {}}), None));
        assert!(!is_answer_to(&json!({"id": 3, "method": "x"}), Some(&json!(3))));
    }
}
