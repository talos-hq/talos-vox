//! `voxtype mcp`: a Model Context Protocol server over stdio.
//!
//! The server runs in the CLI process, never in the daemon, and reads
//! newline-delimited JSON-RPC 2.0 from stdin and writes replies to stdout.
//! Nothing listens on a socket or port. Logs must go to stderr, because
//! stdout carries the protocol.
//!
//! The tools are thin peers of existing CLI commands, so they cannot drift
//! from them:
//! - `status`: the `voxtype status --format json --extended` payload.
//! - `transcribe_file`: `voxtype transcribe <file>`, returning the text.
//! - `dictate_start` / `dictate_stop`: a live dictation through the running
//!   daemon, returned to the caller instead of typed. Built on the
//!   `record start --file` / `record stop --wait --json` contract
//!   (docs/INTEGRATIONS.md), so the daemon needs no new verb.
//! - `history_list`: recent dictations from the opt-in history
//!   (`voxtype history list --json`).
//!
//! The protocol layer lives here; the binary supplies the tool bodies
//! through [`ToolHost`], so this file stays testable without a model.

use std::collections::BTreeMap;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// MCP revision this server implements. A client asking for another
/// revision gets this one back, and decides whether to continue (per the
/// spec's version negotiation).
pub const PROTOCOL_VERSION: &str = "2025-06-18";

/// The result of a `transcribe_file` call.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Transcript {
    /// Processed text, or empty when VAD found no speech.
    pub text: String,
    /// Engine that produced it, as named in config (`whisper`, `parakeet`, ...).
    pub engine: String,
    /// Audio length in milliseconds, after resampling to 16 kHz.
    pub duration_ms: u64,
    /// False when VAD skipped transcription because the file had no speech.
    pub speech: bool,
}

/// Tool implementations, supplied by the binary.
pub trait ToolHost {
    /// The `status --format json --extended` line, exactly as the CLI
    /// prints it (without the newline).
    fn status(&self) -> Result<String, String>;
    /// Transcribe a WAV file, optionally with another engine.
    fn transcribe_file(&self, path: &Path, engine: Option<&str>) -> Result<Transcript, String>;
    /// Start recording on the daemon, capturing the text for `dictate_stop`.
    /// Returns a short human-readable confirmation.
    fn dictate_start(&self) -> Result<String, String>;
    /// Stop the recording `dictate_start` began and wait up to
    /// `timeout_secs` for its transcript.
    fn dictate_stop(&self, timeout_secs: u64) -> Result<Dictation, String>;
    /// Up to `limit` history entries, newest first, as the
    /// `voxtype history list --json` array. `enabled` reports whether new
    /// dictations are being recorded.
    fn history_list(&self, limit: usize) -> Result<HistoryPage, String>;
}

/// The result of `history_list`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HistoryPage {
    /// Whether `[history] enabled` is on, i.e. new dictations are recorded.
    pub enabled: bool,
    /// Entries, newest first (`voxtype history list --json` objects).
    pub entries: Value,
}

/// Default and upper bound for `history_list`'s `limit`.
pub const HISTORY_LIST_MAX: u64 = 500;

/// The result of `dictate_stop`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Dictation {
    /// `ok`, `empty` (no speech, or too short), `timeout` or `error`, as
    /// reported by `voxtype record stop --wait --json`.
    pub status: String,
    /// Processed transcript; empty unless `status` is `ok`.
    pub text: String,
    /// Daemon-side failure detail for `error`.
    pub message: Option<String>,
    pub engine: String,
    pub model: String,
    /// Configured language code, or `None` for auto-detect.
    pub language: Option<String>,
    /// Wall time from `dictate_start` to `dictate_stop`.
    pub duration_ms: u64,
}

/// Default and upper bound for `dictate_stop`'s wait, in seconds.
pub const DICTATE_STOP_TIMEOUT_SECS: u64 = 120;

// === Typed MCP JSON-RPC 2.0 wire types ===

#[derive(Deserialize)]
struct JsonRpcRequest {
    #[serde(default)]
    id: Option<Value>,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    params: Option<Value>,
}

#[derive(Serialize)]
struct JsonRpcSuccess<T: Serialize> {
    jsonrpc: &'static str,
    id: Value,
    result: T,
}

#[derive(Serialize)]
struct JsonRpcErrorBody {
    code: i64,
    message: String,
}

#[derive(Serialize)]
struct JsonRpcErrorResponse {
    jsonrpc: &'static str,
    id: Value,
    error: JsonRpcErrorBody,
}

#[derive(Serialize)]
struct EmptyObject {}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ToolsCapability {
    list_changed: bool,
}

#[derive(Serialize)]
struct ServerCapabilities {
    tools: ToolsCapability,
}

#[derive(Serialize)]
struct ServerInfo {
    name: &'static str,
    title: &'static str,
    version: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InitializeResult {
    protocol_version: &'static str,
    capabilities: ServerCapabilities,
    server_info: ServerInfo,
    instructions: &'static str,
}

#[derive(Serialize)]
#[serde(untagged)]
enum SchemaType {
    Single(&'static str),
    Union(&'static [&'static str]),
}

#[derive(Serialize)]
struct SchemaProperty {
    #[serde(rename = "type")]
    kind: SchemaType,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    minimum: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    maximum: Option<u64>,
    #[serde(rename = "enum", skip_serializing_if = "Option::is_none")]
    enum_values: Option<&'static [&'static str]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    items: Option<Box<ObjectSchema>>,
}

impl SchemaProperty {
    const fn simple(kind: &'static str) -> Self {
        Self {
            kind: SchemaType::Single(kind),
            description: None,
            minimum: None,
            maximum: None,
            enum_values: None,
            items: None,
        }
    }

    const fn nullable(kind: &'static str) -> Self {
        let union: &'static [&'static str] = match kind.as_bytes() {
            b"string" => &["string", "null"],
            _ => &["string", "null"],
        };
        Self {
            kind: SchemaType::Union(union),
            description: None,
            minimum: None,
            maximum: None,
            enum_values: None,
            items: None,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ObjectSchema {
    #[serde(rename = "type")]
    kind: &'static str,
    properties: BTreeMap<&'static str, SchemaProperty>,
    #[serde(skip_serializing_if = "Option::is_none")]
    required: Option<&'static [&'static str]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    additional_properties: Option<bool>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ToolAnnotations {
    read_only_hint: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    destructive_hint: Option<bool>,
    open_world_hint: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ToolDefinition {
    name: &'static str,
    title: &'static str,
    description: &'static str,
    input_schema: ObjectSchema,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_schema: Option<ObjectSchema>,
    annotations: ToolAnnotations,
}

#[derive(Serialize)]
struct ToolsListResult {
    tools: Vec<ToolDefinition>,
}

#[derive(Serialize)]
struct TextContent {
    #[serde(rename = "type")]
    kind: &'static str,
    text: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ToolCallResult<S: Serialize> {
    content: [TextContent; 1],
    #[serde(skip_serializing_if = "Option::is_none")]
    structured_content: Option<S>,
    is_error: bool,
}

#[derive(Serialize)]
struct DictateStartStructured {
    message: String,
}

#[derive(Deserialize)]
struct ToolCallParams {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<Value>,
}

fn tool_list() -> Vec<ToolDefinition> {
    let empty_input = || ObjectSchema {
        kind: "object",
        properties: BTreeMap::new(),
        required: None,
        additional_properties: Some(false),
    };

    let transcribe_input = ObjectSchema {
        kind: "object",
        properties: BTreeMap::from([
            (
                "path",
                SchemaProperty {
                    description: Some(
                        "Path to a WAV file. Relative paths resolve against the server's working directory.",
                    ),
                    ..SchemaProperty::simple("string")
                },
            ),
            (
                "engine",
                SchemaProperty {
                    description: Some(
                        "Override the configured engine for this call (e.g. whisper, parakeet).",
                    ),
                    ..SchemaProperty::simple("string")
                },
            ),
        ]),
        required: Some(&["path"]),
        additional_properties: Some(false),
    };
    let transcribe_output = ObjectSchema {
        kind: "object",
        properties: BTreeMap::from([
            ("text", SchemaProperty::simple("string")),
            ("engine", SchemaProperty::simple("string")),
            ("duration_ms", SchemaProperty::simple("integer")),
            ("speech", SchemaProperty::simple("boolean")),
        ]),
        required: Some(&["text", "engine", "duration_ms", "speech"]),
        additional_properties: None,
    };

    let dictate_stop_input = ObjectSchema {
        kind: "object",
        properties: BTreeMap::from([(
            "timeout_secs",
            SchemaProperty {
                description: Some("How long to wait for the transcript (default 120)."),
                minimum: Some(1),
                maximum: Some(DICTATE_STOP_TIMEOUT_SECS),
                ..SchemaProperty::simple("integer")
            },
        )]),
        required: None,
        additional_properties: Some(false),
    };
    let dictate_stop_output = ObjectSchema {
        kind: "object",
        properties: BTreeMap::from([
            (
                "status",
                SchemaProperty {
                    enum_values: Some(&["ok", "empty", "timeout", "error"]),
                    ..SchemaProperty::simple("string")
                },
            ),
            ("text", SchemaProperty::simple("string")),
            ("message", SchemaProperty::nullable("string")),
            ("engine", SchemaProperty::simple("string")),
            ("model", SchemaProperty::simple("string")),
            ("language", SchemaProperty::nullable("string")),
            ("duration_ms", SchemaProperty::simple("integer")),
        ]),
        required: Some(&[
            "status",
            "text",
            "engine",
            "model",
            "language",
            "duration_ms",
        ]),
        additional_properties: None,
    };

    let history_input = ObjectSchema {
        kind: "object",
        properties: BTreeMap::from([(
            "limit",
            SchemaProperty {
                description: Some("How many entries (default 20)."),
                minimum: Some(1),
                maximum: Some(HISTORY_LIST_MAX),
                ..SchemaProperty::simple("integer")
            },
        )]),
        required: None,
        additional_properties: Some(false),
    };
    let history_item = ObjectSchema {
        kind: "object",
        properties: BTreeMap::from([
            ("id", SchemaProperty::simple("integer")),
            ("created_at_ms", SchemaProperty::simple("integer")),
            ("text", SchemaProperty::simple("string")),
            ("engine", SchemaProperty::simple("string")),
            ("model", SchemaProperty::simple("string")),
        ]),
        required: None,
        additional_properties: None,
    };
    let history_output = ObjectSchema {
        kind: "object",
        properties: BTreeMap::from([
            ("enabled", SchemaProperty::simple("boolean")),
            (
                "entries",
                SchemaProperty {
                    items: Some(Box::new(history_item)),
                    ..SchemaProperty::simple("array")
                },
            ),
        ]),
        required: Some(&["enabled", "entries"]),
        additional_properties: None,
    };

    vec![
        ToolDefinition {
            name: "status",
            title: "Voxtype daemon status",
            description: "Current voxtype daemon state (idle, recording, transcribing, stopped, ...) \
                          with model, device and backend. Same object as `voxtype status --format json --extended`.",
            input_schema: empty_input(),
            output_schema: None,
            annotations: ToolAnnotations {
                read_only_hint: true,
                destructive_hint: None,
                open_world_hint: false,
            },
        },
        ToolDefinition {
            name: "transcribe_file",
            title: "Transcribe an audio file",
            description: "Transcribe a WAV file with the configured engine and text pipeline \
                          (replacements, spoken punctuation). Same as `voxtype transcribe <file>`. \
                          Runs in this process; the daemon is not involved and need not be running.",
            input_schema: transcribe_input,
            output_schema: Some(transcribe_output),
            annotations: ToolAnnotations {
                read_only_hint: true,
                destructive_hint: None,
                open_world_hint: false,
            },
        },
        ToolDefinition {
            name: "dictate_start",
            title: "Start dictation",
            description: "Start recording from the microphone through the running voxtype daemon. \
                          The transcript is held for dictate_stop instead of being typed into the focused window. \
                          Fails if the daemon is not running.",
            input_schema: empty_input(),
            output_schema: None,
            annotations: ToolAnnotations {
                read_only_hint: false,
                destructive_hint: Some(false),
                open_world_hint: false,
            },
        },
        ToolDefinition {
            name: "dictate_stop",
            title: "Stop dictation and return the text",
            description: "Stop the recording started by dictate_start and wait for its transcript. \
                          status is ok (text holds the transcript), empty (no speech or too short), timeout or error.",
            input_schema: dictate_stop_input,
            output_schema: Some(dictate_stop_output),
            annotations: ToolAnnotations {
                read_only_hint: false,
                destructive_hint: Some(false),
                open_world_hint: false,
            },
        },
        ToolDefinition {
            name: "history_list",
            title: "Recent dictations",
            description: "Recent dictations from voxtype's opt-in local history, newest first. \
                          Empty unless the user enabled [history] in config.toml.",
            input_schema: history_input,
            output_schema: Some(history_output),
            annotations: ToolAnnotations {
                read_only_hint: true,
                destructive_hint: None,
                open_world_hint: false,
            },
        },
    ]
}

fn serialize_tool_result<S: Serialize>(
    text: String,
    structured: Option<S>,
    is_error: bool,
) -> Value {
    serde_json::to_value(ToolCallResult {
        content: [TextContent { kind: "text", text }],
        structured_content: structured,
        is_error,
    })
    .expect("ToolCallResult serialization cannot fail")
}

fn tool_ok<S: Serialize>(text: String, structured: S) -> Value {
    serialize_tool_result(text, Some(structured), false)
}

/// A tool that ran and failed. MCP reports these as a successful JSON-RPC
/// result with `isError`, so the model sees the reason.
fn tool_err(message: String) -> Value {
    serialize_tool_result::<EmptyObject>(message, None, true)
}

fn call_tool(host: &dyn ToolHost, params: Option<Value>) -> Result<Value, (i64, String)> {
    let parsed: ToolCallParams = match params {
        Some(v) => serde_json::from_value(v)
            .map_err(|_| (-32602, "tools/call needs a string \"name\"".to_string()))?,
        None => ToolCallParams {
            name: None,
            arguments: None,
        },
    };
    let name = parsed
        .name
        .as_deref()
        .ok_or((-32602, "tools/call needs a string \"name\"".to_string()))?;
    let args = parsed
        .arguments
        .unwrap_or_else(|| Value::Object(Default::default()));
    match name {
        "status" => Ok(match host.status() {
            // The text block is the CLI's exact bytes; structuredContent is
            // the same object parsed, for clients that want fields.
            Ok(line) => match serde_json::from_str::<Value>(&line) {
                Ok(object) => tool_ok(line, object),
                Err(e) => tool_err(format!("status JSON did not parse: {e}")),
            },
            Err(e) => tool_err(e),
        }),
        "transcribe_file" => {
            let path = args.get("path").and_then(Value::as_str).ok_or((
                -32602,
                "transcribe_file needs a string \"path\"".to_string(),
            ))?;
            let engine = args.get("engine").and_then(Value::as_str);
            Ok(match host.transcribe_file(&PathBuf::from(path), engine) {
                Ok(t) => tool_ok(t.text.clone(), t),
                Err(e) => tool_err(e),
            })
        }
        "dictate_start" => Ok(match host.dictate_start() {
            Ok(message) => tool_ok(message.clone(), DictateStartStructured { message }),
            Err(e) => tool_err(e),
        }),
        "dictate_stop" => {
            let timeout = match args.get("timeout_secs") {
                None | Some(Value::Null) => DICTATE_STOP_TIMEOUT_SECS,
                Some(v) => v
                    .as_u64()
                    .filter(|t| (1..=DICTATE_STOP_TIMEOUT_SECS).contains(t))
                    .ok_or((
                        -32602,
                        format!(
                            "timeout_secs must be an integer from 1 to {DICTATE_STOP_TIMEOUT_SECS}"
                        ),
                    ))?,
            };
            Ok(match host.dictate_stop(timeout) {
                Ok(d) => {
                    let text = match d.status.as_str() {
                        "ok" => d.text.clone(),
                        other => format!(
                            "{other}{}",
                            d.message
                                .as_deref()
                                .map(|m| format!(": {m}"))
                                .unwrap_or_default()
                        ),
                    };
                    // Only a real failure is an error; `empty` is a normal
                    // outcome (the user said nothing).
                    let is_error = matches!(d.status.as_str(), "error" | "timeout");
                    serialize_tool_result(text, Some(d), is_error)
                }
                Err(e) => tool_err(e),
            })
        }
        "history_list" => {
            let limit = match args.get("limit") {
                None | Some(Value::Null) => 20,
                Some(v) => v
                    .as_u64()
                    .filter(|l| (1..=HISTORY_LIST_MAX).contains(l))
                    .ok_or((
                        -32602,
                        format!("limit must be an integer from 1 to {HISTORY_LIST_MAX}"),
                    ))?,
            };
            Ok(match host.history_list(limit as usize) {
                Ok(page) => tool_ok(page.entries.to_string(), page),
                Err(e) => tool_err(e),
            })
        }
        other => Err((-32602, format!("unknown tool: {other}"))),
    }
}

fn success_reply<T: Serialize>(id: Value, result: T) -> Value {
    serde_json::to_value(JsonRpcSuccess {
        jsonrpc: "2.0",
        id,
        result,
    })
    .expect("JsonRpcSuccess serialization cannot fail")
}

fn dispatch_request(host: &dyn ToolHost, req: JsonRpcRequest) -> Option<Value> {
    // A message with no id is a notification (or a stray response): never reply.
    let id = req.id?;
    let Some(method) = req.method else {
        return Some(error_reply(id, -32600, "request has no method".into()));
    };
    match method.as_str() {
        "initialize" => Some(success_reply(
            id,
            InitializeResult {
                protocol_version: PROTOCOL_VERSION,
                capabilities: ServerCapabilities {
                    tools: ToolsCapability {
                        list_changed: false,
                    },
                },
                server_info: ServerInfo {
                    name: "voxtype",
                    title: "Voxtype",
                    version: env!("CARGO_PKG_VERSION"),
                },
                instructions: "Voice-to-text. `status` reports the dictation daemon; `transcribe_file` transcribes a WAV file locally.",
            },
        )),
        "ping" => Some(success_reply(id, EmptyObject {})),
        "tools/list" => Some(success_reply(
            id,
            ToolsListResult { tools: tool_list() },
        )),
        "tools/call" => Some(match call_tool(host, req.params) {
            Ok(result) => success_reply(id, result),
            Err((code, msg)) => error_reply(id, code, msg),
        }),
        other => Some(error_reply(id, -32601, format!("method not found: {other}"))),
    }
}

/// Answer one JSON-RPC message. Returns `None` for notifications, which
/// get no reply.
pub fn handle_message(host: &dyn ToolHost, message: &Value) -> Option<Value> {
    let req: JsonRpcRequest = serde_json::from_value(message.clone()).ok()?;
    dispatch_request(host, req)
}

fn error_reply(id: Value, code: i64, message: String) -> Value {
    serde_json::to_value(JsonRpcErrorResponse {
        jsonrpc: "2.0",
        id,
        error: JsonRpcErrorBody { code, message },
    })
    .expect("JsonRpcErrorResponse serialization cannot fail")
}

/// Serve MCP until `input` reaches EOF. Each line is one JSON-RPC message;
/// each reply is written as one line and flushed.
pub fn serve(host: &dyn ToolHost, input: impl BufRead, mut output: impl Write) -> io::Result<()> {
    for line in input.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<JsonRpcRequest>(&line) {
            Ok(req) => dispatch_request(host, req),
            Err(e) => Some(error_reply(
                Value::Null,
                -32700,
                format!("parse error: {e}"),
            )),
        };
        if let Some(reply) = reply {
            writeln!(output, "{reply}")?;
            output.flush()?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Fake;

    impl ToolHost for Fake {
        fn status(&self) -> Result<String, String> {
            Ok(r#"{"text": "idle", "class": "idle"}"#.to_string())
        }
        fn transcribe_file(&self, path: &Path, engine: Option<&str>) -> Result<Transcript, String> {
            if path.exists() {
                Ok(Transcript {
                    text: "hello".into(),
                    engine: engine.unwrap_or("whisper").into(),
                    duration_ms: 1500,
                    speech: true,
                })
            } else {
                Err(format!("cannot open {}", path.display()))
            }
        }
        fn dictate_start(&self) -> Result<String, String> {
            Ok("recording".into())
        }
        fn history_list(&self, limit: usize) -> Result<HistoryPage, String> {
            let all = [
                json!({"id":2,"text":"newer"}),
                json!({"id":1,"text":"older"}),
            ];
            Ok(HistoryPage {
                enabled: true,
                entries: Value::Array(all.into_iter().take(limit).collect()),
            })
        }
        fn dictate_stop(&self, timeout_secs: u64) -> Result<Dictation, String> {
            Ok(Dictation {
                status: if timeout_secs == 1 { "timeout" } else { "ok" }.into(),
                text: "dictated".into(),
                message: None,
                engine: "whisper".into(),
                model: "base.en".into(),
                language: Some("en".into()),
                duration_ms: 2000,
            })
        }
    }

    fn run(lines: &[Value]) -> Vec<Value> {
        let input: String = lines.iter().map(|l| format!("{l}\n")).collect();
        let mut out = Vec::new();
        serve(&Fake, input.as_bytes(), &mut out).unwrap();
        String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    #[test]
    fn handshake_list_and_calls() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let replies = run(&[
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":PROTOCOL_VERSION,"capabilities":{},"clientInfo":{"name":"t","version":"0"}}}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"status","arguments":{}}}),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"transcribe_file","arguments":{"path":file.path(),"engine":"parakeet"}}}),
        ]);
        // The notification gets no reply.
        assert_eq!(replies.len(), 4);
        assert_eq!(replies[0]["result"]["protocolVersion"], PROTOCOL_VERSION);
        let names: Vec<_> = replies[1]["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            names,
            [
                "status",
                "transcribe_file",
                "dictate_start",
                "dictate_stop",
                "history_list"
            ]
        );
        assert_eq!(replies[2]["result"]["structuredContent"]["text"], "idle");
        assert_eq!(replies[2]["result"]["isError"], false);
        let t = &replies[3]["result"];
        assert_eq!(t["content"][0]["text"], "hello");
        assert_eq!(t["structuredContent"]["engine"], "parakeet");
        assert_eq!(t["structuredContent"]["duration_ms"], 1500);
    }

    #[test]
    fn errors_are_reported_not_fatal() {
        let replies = run(&[
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"transcribe_file","arguments":{"path":"/nonexistent/x.wav"}}}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"nope"}}),
            json!({"jsonrpc":"2.0","id":3,"method":"bogus"}),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"transcribe_file","arguments":{}}}),
            json!({"jsonrpc":"2.0","id":5,"method":"ping"}),
        ]);
        assert_eq!(replies[0]["result"]["isError"], true);
        assert_eq!(replies[1]["error"]["code"], -32602);
        assert_eq!(replies[2]["error"]["code"], -32601);
        assert_eq!(replies[3]["error"]["code"], -32602);
        assert_eq!(replies[4]["result"], json!({}));
    }

    #[test]
    fn malformed_line_gets_a_parse_error_and_serving_continues() {
        let mut out = Vec::new();
        serve(
            &Fake,
            "{not json\n{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"ping\"}\n".as_bytes(),
            &mut out,
        )
        .unwrap();
        let out = String::from_utf8(out).unwrap();
        let lines: Vec<Value> = out
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines[0]["error"]["code"], -32700);
        assert_eq!(lines[1]["id"], 7);
    }

    #[test]
    fn dictation_round_trip_and_timeout_bounds() {
        let replies = run(&[
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"dictate_start"}}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"dictate_stop","arguments":{}}}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"dictate_stop","arguments":{"timeout_secs":1}}}),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"dictate_stop","arguments":{"timeout_secs":0}}}),
            json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"dictate_stop","arguments":{"timeout_secs":"9"}}}),
        ]);
        assert_eq!(replies[0]["result"]["isError"], false);
        let ok = &replies[1]["result"];
        assert_eq!(ok["content"][0]["text"], "dictated");
        assert_eq!(
            ok["structuredContent"],
            json!({"status":"ok","text":"dictated","message":null,"engine":"whisper","model":"base.en","language":"en","duration_ms":2000})
        );
        assert_eq!(ok["isError"], false);
        assert_eq!(replies[2]["result"]["isError"], true);
        assert_eq!(replies[3]["error"]["code"], -32602);
        assert_eq!(replies[4]["error"]["code"], -32602);
    }

    #[test]
    fn history_list_limits() {
        let replies = run(&[
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"history_list"}}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"history_list","arguments":{"limit":1}}}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"history_list","arguments":{"limit":0}}}),
        ]);
        let all = &replies[0]["result"]["structuredContent"];
        assert_eq!(all["enabled"], true);
        assert_eq!(all["entries"].as_array().unwrap().len(), 2);
        let one = &replies[1]["result"]["structuredContent"]["entries"];
        assert_eq!(one, &json!([{"id":2,"text":"newer"}]));
        assert_eq!(replies[2]["error"]["code"], -32602);
    }
}
