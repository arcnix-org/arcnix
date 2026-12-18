//! OUP frames: JSON-RPC 2.0 messages, one per line.
//!
//! Only the fields Arcnix uses are typed. Every other field is ignored, as the OUP spec allows.
use std::fmt;

use serde_json::{Map, Value, json};

/// The longest line Arcnix reads from the runtime. A longer line ends the connection.
pub const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;

/// Method names Arcnix sends or reads.
pub mod method {
    pub const HYDRATE: &str = "session/hydrate";
    pub const PROJECTION_ENVELOPE: &str = "projection/envelope";
    pub const STEER_DROPPED: &str = "turn/steer_dropped";
    pub const TOOL_LIST_GET: &str = "session/tool_list/get";
    pub const TOOL_LIST_SET: &str = "session/tool_list/set";
    pub const TURN_START: &str = "turn/start";
    pub const TURN_STEER: &str = "turn/steer";
}

/// An error answer to a request.
#[derive(Clone, Debug, PartialEq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}
impl fmt::Display for RpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.message, self.code)
    }
}

/// One line read from the runtime.
#[derive(Clone, Debug, PartialEq)]
pub enum Frame {
    /// The answer to one of Arcnix's requests.
    Response {
        id: String,
        outcome: Result<Value, RpcError>,
    },
    /// A notification, or a request the runtime makes of Arcnix.
    Inbound {
        method: String,
        params: Value,
        id: Option<Value>,
    },
}

/// Why a line is not a frame. Any of these ends the connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameError {
    NotJson,
    NotAnObject,
    NeitherMessageNorAnswer,
}
impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotJson => "the runtime wrote a line that is not JSON",
            Self::NotAnObject => "the runtime wrote a line that is not a JSON object",
            Self::NeitherMessageNorAnswer => {
                "the runtime wrote a line that is neither a message nor an answer"
            }
        })
    }
}

/// Parses one line, without its newline.
pub fn parse_frame(line: &[u8]) -> Result<Frame, FrameError> {
    let value: Value = serde_json::from_slice(line).map_err(|_| FrameError::NotJson)?;
    let Value::Object(mut object) = value else {
        return Err(FrameError::NotAnObject);
    };
    if let Some(Value::String(method)) = object.remove("method") {
        let params = object.remove("params").unwrap_or(Value::Null);
        return Ok(Frame::Inbound {
            method,
            params,
            id: object.remove("id"),
        });
    }
    let id = match object.remove("id") {
        Some(Value::String(id)) => id,
        Some(other) => other.to_string(),
        None => return Err(FrameError::NeitherMessageNorAnswer),
    };
    if let Some(error) = object.remove("error") {
        return Ok(Frame::Response {
            id,
            outcome: Err(rpc_error(error)),
        });
    }
    match object.remove("result") {
        Some(result) => Ok(Frame::Response {
            id,
            outcome: Ok(result),
        }),
        None => Err(FrameError::NeitherMessageNorAnswer),
    }
}
fn rpc_error(error: Value) -> RpcError {
    let mut object = match error {
        Value::Object(object) => object,
        other => Map::from_iter([("message".to_owned(), other)]),
    };
    RpcError {
        code: object.get("code").and_then(Value::as_i64).unwrap_or(0),
        message: match object.remove("message") {
            Some(Value::String(message)) => message,
            Some(other) => other.to_string(),
            None => String::new(),
        },
        data: object.remove("data"),
    }
}

/// A request line, newline included.
pub fn request_line(id: &str, method: &str, params: Value) -> Vec<u8> {
    let mut line = serde_json::to_vec(
        &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
    )
    .expect("a JSON value always serializes");
    line.push(b'\n');
    line
}

/// A `turn/steer_dropped` notification: steers the runtime accepted and did not use before the turn
/// ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SteerDropped {
    pub session_id: String,
    pub turn_id: String,
    /// One string per returned steer, in order. Never empty.
    pub inputs: Vec<String>,
    pub reason: Option<String>,
}
impl SteerDropped {
    /// The notification's parameters, or `None` when they are not in the pinned shape.
    pub fn parse(params: &Value) -> Option<Self> {
        let inputs = params.get("inputs")?.as_array()?;
        if inputs.is_empty() {
            return None;
        }
        Some(Self {
            session_id: params.get("session_id")?.as_str()?.to_owned(),
            turn_id: params.get("turn_id")?.as_str()?.to_owned(),
            inputs: inputs
                .iter()
                .map(|input| input.as_str().map(str::to_owned))
                .collect::<Option<_>>()?,
            reason: params
                .get("reason")
                .and_then(Value::as_str)
                .map(str::to_owned),
        })
    }
}

/// The end of a turn, read from a `projection/envelope` notification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnTerminal {
    pub session_id: String,
    pub turn_id: String,
    pub outcome: Option<String>,
}
impl TurnTerminal {
    /// The envelope's terminal, or `None` for any other envelope.
    pub fn from_envelope(params: &Value) -> Option<Self> {
        let payload = params.get("payload")?;
        if payload.get("type")?.as_str()? != "turn_terminal" {
            return None;
        }
        Some(Self {
            session_id: params.get("session_id")?.as_str()?.to_owned(),
            turn_id: params.get("turn_id")?.as_str()?.to_owned(),
            outcome: payload
                .pointer("/data/outcome")
                .and_then(Value::as_str)
                .map(str::to_owned),
        })
    }
}

/// One user row of a `session/hydrate` transcript, as far as drafts need it.
///
/// The pinned runtime gives each row the turn it belongs to as `thread_id`, and its decoded text as
/// `content`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserRow {
    /// `None` when the row's content is not text.
    pub content: Option<String>,
    /// `None` when the row has no turn.
    pub thread_id: Option<String>,
}

/// The user rows of a `session/hydrate` answer, in order. An answer without a `messages` array,
/// or with a row whose role cannot be read, is an error, not an empty transcript: a steer is then
/// left unresolved rather than judged against nothing (slice 1 review, finding 4). A valid empty
/// array is an empty transcript.
pub fn user_rows(hydrate: &Value) -> Result<Vec<UserRow>, String> {
    let messages = match hydrate.get("messages") {
        Some(Value::Array(messages)) => messages,
        Some(_) => return Err("its messages are not a list".into()),
        None => return Err("it has no messages".into()),
    };
    let mut rows = Vec::new();
    for row in messages {
        match row.get("role").and_then(Value::as_str) {
            Some("user") => rows.push(UserRow {
                content: row
                    .get("content")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                thread_id: row
                    .get("thread_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            }),
            Some(_) => {}
            None => return Err("a message has no role".into()),
        }
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_answers_errors_and_messages() {
        assert_eq!(
            parse_frame(br#"{"jsonrpc":"2.0","id":"r1","result":{"ok":true}}"#),
            Ok(Frame::Response {
                id: "r1".into(),
                outcome: Ok(json!({"ok": true}))
            })
        );
        assert_eq!(
            parse_frame(br#"{"jsonrpc":"2.0","id":"r2","error":{"code":-32600,"message":"bad","data":[1]}}"#),
            Ok(Frame::Response {
                id: "r2".into(),
                outcome: Err(RpcError { code: -32600, message: "bad".into(), data: Some(json!([1])) })
            })
        );
        assert_eq!(
            parse_frame(
                br#"{"jsonrpc":"2.0","method":"turn/steer_dropped","params":{"a":1},"extra":true}"#
            ),
            Ok(Frame::Inbound {
                method: "turn/steer_dropped".into(),
                params: json!({"a": 1}),
                id: None
            })
        );
        assert_eq!(parse_frame(b"not json"), Err(FrameError::NotJson));
        assert_eq!(parse_frame(b"[1]"), Err(FrameError::NotAnObject));
        assert_eq!(
            parse_frame(br#"{"id":"r3"}"#),
            Err(FrameError::NeitherMessageNorAnswer)
        );
        assert_eq!(
            parse_frame(br#"{"result":1}"#),
            Err(FrameError::NeitherMessageNorAnswer)
        );
    }

    #[test]
    fn request_lines_end_with_one_newline() {
        let line = request_line("r9", method::TURN_START, json!({"session_id": "s"}));
        assert_eq!(line.iter().filter(|byte| **byte == b'\n').count(), 1);
        assert_eq!(line.last(), Some(&b'\n'));
        let value: Value = serde_json::from_slice(&line).unwrap();
        assert_eq!(value["id"], "r9");
        assert_eq!(value["method"], "turn/start");
    }

    #[test]
    fn steer_drops_are_read_only_in_the_pinned_shape() {
        let good = json!({"session_id": "s", "turn_id": "t", "inputs": ["a", "b\nc"], "reason": "turn_ended"});
        assert_eq!(
            SteerDropped::parse(&good),
            Some(SteerDropped {
                session_id: "s".into(),
                turn_id: "t".into(),
                inputs: vec!["a".into(), "b\nc".into()],
                reason: Some("turn_ended".into())
            })
        );
        for bad in [
            json!({"session_id": "s", "turn_id": "t", "inputs": []}),
            json!({"session_id": "s", "turn_id": "t", "inputs": [{"kind": "text", "text": "a"}]}),
            json!({"session_id": "s", "turn_id": "t", "inputs": "a"}),
            json!({"session_id": 1, "turn_id": "t", "inputs": ["a"]}),
            json!({"session_id": "s", "inputs": ["a"]}),
        ] {
            assert_eq!(SteerDropped::parse(&bad), None, "{bad}");
        }
    }

    #[test]
    fn terminals_come_only_from_terminal_envelopes() {
        let terminal = json!({"session_id": "s", "turn_id": "t", "seq": 4,
            "payload": {"type": "turn_terminal", "data": {"outcome": "completed"}}});
        assert_eq!(
            TurnTerminal::from_envelope(&terminal),
            Some(TurnTerminal {
                session_id: "s".into(),
                turn_id: "t".into(),
                outcome: Some("completed".into())
            })
        );
        let delta =
            json!({"session_id": "s", "turn_id": "t", "payload": {"type": "message_delta"}});
        assert_eq!(TurnTerminal::from_envelope(&delta), None);
    }

    #[test]
    fn user_rows_keep_turn_and_text() {
        let hydrate = json!({"messages": [
            {"role": "user", "content": "hi", "thread_id": "t1"},
            {"role": "assistant", "content": "hello", "thread_id": "t1"},
            {"role": "user", "content": [{"type": "image"}], "thread_id": "t2"},
            {"role": "user", "content": "no turn"},
        ]});
        assert_eq!(
            user_rows(&hydrate).unwrap(),
            vec![
                UserRow {
                    content: Some("hi".into()),
                    thread_id: Some("t1".into())
                },
                UserRow {
                    content: None,
                    thread_id: Some("t2".into())
                },
                UserRow {
                    content: Some("no turn".into()),
                    thread_id: None
                },
            ]
        );
        assert_eq!(user_rows(&json!({"messages": []})), Ok(Vec::new()));
        for malformed in [
            json!({}),
            json!({"messages": null}),
            json!({"messages": {"role": "user"}}),
            json!({"messages": [{"content": "no role"}]}),
            json!({"messages": ["text"]}),
        ] {
            assert!(user_rows(&malformed).is_err(), "{malformed}");
        }
    }
}
