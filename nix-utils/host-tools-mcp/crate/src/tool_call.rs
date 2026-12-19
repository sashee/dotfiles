//! The laptop-side half of a tool call, run by the broker: validate the caller's
//! arguments, turn the runner's raw output into progress updates, and build the
//! final result. The runner (`mcp-register`) only executes and reports raw facts
//! (see [`crate::RunnerToBroker`]), so none of this ships in the remote binary.

use std::num::NonZeroU16;

use rmcp::model::{CallToolResult, ContentBlock};
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::{progress_message, OutputStream, ProgressUpdate, RegisteredCommand};

/// Rows and columns of the virtual screen PTY output is rendered on.
const PTY_SCREEN_SIZE: NonZeroU16 = NonZeroU16::new(200).unwrap();

/// A validated call: what the broker asks the runner to do.
#[derive(Debug, Clone, PartialEq)]
pub struct RunParams {
    pub args: Vec<String>,
    pub timeout_ms: Option<u64>,
    pub vt: bool,
}

/// Validate a call's arguments against the registered command's schema. An
/// invalid call is answered with the returned error result, without running.
pub fn parse_arguments(
    command: &RegisteredCommand,
    arguments: &Map<String, Value>,
) -> Result<RunParams, CallToolResult> {
    let invalid = |kind: &str, error: serde_json::Error| {
        CallToolResult::error(vec![ContentBlock::text(format!(
            "Invalid args for {kind} tool: {error}"
        ))])
    };
    match command {
        RegisteredCommand::Shell { .. } => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct ShellArgs {
                #[serde(rename = "timeoutMs")]
                timeout_ms: Option<u64>,
                #[serde(default)]
                vt: bool,
            }
            let parsed = serde_json::from_value::<ShellArgs>(Value::Object(arguments.clone()))
                .map_err(|error| invalid("shell", error))?;
            Ok(RunParams {
                args: Vec::new(),
                timeout_ms: parsed.timeout_ms,
                vt: parsed.vt,
            })
        }
        RegisteredCommand::ArgvPrefix { .. } => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct PrefixArgs {
                #[serde(default)]
                args: Vec<String>,
                #[serde(rename = "timeoutMs")]
                timeout_ms: Option<u64>,
                #[serde(default)]
                vt: bool,
            }
            let parsed = serde_json::from_value::<PrefixArgs>(Value::Object(arguments.clone()))
                .map_err(|error| invalid("prefix", error))?;
            Ok(RunParams {
                args: parsed.args,
                timeout_ms: parsed.timeout_ms,
                vt: parsed.vt,
            })
        }
    }
}

/// How a call's process ended, as the runner reported it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Exit {
    pub code: Option<i32>,
    pub signal: Option<i32>,
    pub timed_out: bool,
}

/// The output of one in-flight call, accumulated until the runner reports how
/// it ended.
pub struct CallOutput {
    timeout_ms: Option<u64>,
    stdout_lines: Vec<String>,
    stderr_lines: Vec<String>,
    progress_count: usize,
    /// Present for VT calls: their raw PTY bytes are rendered here.
    pty: Option<PtyRenderer>,
}

impl CallOutput {
    pub fn new(params: &RunParams) -> Self {
        Self {
            timeout_ms: params.timeout_ms,
            stdout_lines: Vec::new(),
            stderr_lines: Vec::new(),
            progress_count: 0,
            pty: params.vt.then(PtyRenderer::new),
        }
    }

    /// One line of a plain call's output; returns the progress update for it.
    pub fn line(&mut self, stream: OutputStream, line: String) -> ProgressUpdate {
        let update = self.progress(stream, &line);
        match stream {
            OutputStream::Stdout => self.stdout_lines.push(line),
            OutputStream::Stderr => self.stderr_lines.push(line),
        }
        update
    }

    /// Raw bytes of a VT call; returns one progress update per changed line of
    /// the rendered screen. Ignored for a plain call.
    pub fn pty_bytes(&mut self, bytes: &[u8]) -> Vec<ProgressUpdate> {
        let changed = match self.pty.as_mut() {
            Some(pty) => pty.feed(bytes),
            None => return Vec::new(),
        };
        self.screen_lines(changed)
    }

    /// The runner reported the exit: returns any last progress updates, then
    /// the result.
    pub fn finish(mut self, exit: Exit) -> (Vec<ProgressUpdate>, CallToolResult) {
        let (updates, stdout, stderr) = match self.pty.as_mut().map(|pty| pty.feed(&[])) {
            Some(changed) => {
                let updates = self.screen_lines(changed);
                let snapshot = self.pty.as_ref().map(PtyRenderer::snapshot).unwrap_or_default();
                // The final screen; the changed lines only if it ended up blank.
                let stdout = if snapshot.is_empty() {
                    self.stdout_lines.join("\n")
                } else {
                    snapshot
                };
                (updates, stdout, String::new())
            }
            None => (
                Vec::new(),
                self.stdout_lines.join("\n"),
                self.stderr_lines.join("\n"),
            ),
        };
        (updates, build_result(exit, stdout, stderr, self.timeout_ms))
    }

    fn screen_lines(&mut self, changed: Vec<String>) -> Vec<ProgressUpdate> {
        changed
            .into_iter()
            .map(|line| self.line(OutputStream::Stdout, line))
            .collect()
    }

    fn progress(&mut self, stream: OutputStream, line: &str) -> ProgressUpdate {
        self.progress_count += 1;
        progress_message(self.progress_count, stream.label(), line)
    }
}

/// The result for a call the runner could not start.
pub fn failed_result(message: String) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(message)])
}

fn build_result(
    exit: Exit,
    stdout: String,
    stderr: String,
    timeout_ms: Option<u64>,
) -> CallToolResult {
    let mut structured = Map::new();
    structured.insert(
        "exitCode".to_string(),
        if exit.timed_out {
            Value::Null
        } else {
            exit.code.map_or(Value::Null, Value::from)
        },
    );
    if let Some(signal) = exit.signal {
        structured.insert("signal".to_string(), Value::from(signal));
    }
    if exit.timed_out {
        structured.insert("timedOut".to_string(), Value::Bool(true));
        if let Some(timeout_ms) = timeout_ms {
            structured.insert("timedOutMs".to_string(), Value::from(timeout_ms));
        }
    }
    structured.insert("stdout".to_string(), Value::from(stdout.clone()));
    structured.insert("stderr".to_string(), Value::from(stderr.clone()));

    let text_parts = [
        (!stdout.is_empty()).then_some(stdout),
        (!stderr.is_empty()).then(|| format_stderr_text(&stderr)),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>();
    let content = if text_parts.is_empty() {
        Vec::new()
    } else {
        vec![ContentBlock::text(text_parts.join("\n"))]
    };

    let mut result = if exit.timed_out || exit.code == Some(0) {
        CallToolResult::structured(Value::Object(structured))
    } else {
        CallToolResult::structured_error(Value::Object(structured))
    };
    result.content = content;
    result
}

fn format_stderr_text(stderr: &str) -> String {
    stderr
        .lines()
        .map(|line| format!("stderr: {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Renders a PTY byte stream on a virtual screen and reports which lines changed.
struct PtyRenderer {
    parser: vt100::Parser,
    last_lines: Vec<String>,
}

impl PtyRenderer {
    fn new() -> Self {
        Self {
            parser: vt100::Parser::new(PTY_SCREEN_SIZE, PTY_SCREEN_SIZE, 5000),
            last_lines: Vec::new(),
        }
    }

    /// Feed bytes (possibly none) and return the non-empty lines that changed.
    fn feed(&mut self, bytes: &[u8]) -> Vec<String> {
        self.parser.process(bytes);
        let next_lines = rendered_screen_lines(self.parser.screen());
        let changed = diff_rendered_lines(&self.last_lines, &next_lines);
        self.last_lines = next_lines;
        changed
    }

    fn snapshot(&self) -> String {
        self.last_lines.join("\n")
    }
}

fn rendered_screen_lines(screen: &vt100::Screen) -> Vec<String> {
    let (rows, cols) = screen.size();
    let mut lines = screen
        .rows(0, cols.get())
        .take(usize::from(rows.get()))
        .map(|line| line.trim_end().to_string())
        .collect::<Vec<_>>();
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    lines
}

fn diff_rendered_lines(previous: &[String], next: &[String]) -> Vec<String> {
    (0..previous.len().max(next.len()))
        .filter(|&index| previous.get(index) != next.get(index))
        .filter_map(|index| next.get(index))
        .filter(|line| !line.is_empty())
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn plain() -> RunParams {
        RunParams { args: Vec::new(), timeout_ms: None, vt: false }
    }

    fn exited(code: i32) -> Exit {
        Exit { code: Some(code), signal: None, timed_out: false }
    }

    fn to_json(result: &CallToolResult) -> Value {
        serde_json::to_value(result).expect("result serializes")
    }

    #[test]
    fn plain_output_becomes_progress_and_a_structured_result() {
        let mut output = CallOutput::new(&plain());
        let first = output.line(OutputStream::Stdout, "out".into());
        let second = output.line(OutputStream::Stderr, "err".into());
        assert_eq!((first.progress, first.message.as_deref()), (1.0, Some("stdout: out")));
        assert_eq!((second.progress, second.message.as_deref()), (2.0, Some("stderr: err")));

        let (updates, result) = output.finish(exited(0));
        assert!(updates.is_empty());
        let result = to_json(&result);
        assert_eq!(result["content"][0]["text"], json!("out\nstderr: err"));
        assert_eq!(
            result["structuredContent"],
            json!({ "exitCode": 0, "stdout": "out", "stderr": "err" })
        );
        assert_ne!(result["isError"], json!(true));
    }

    #[test]
    fn non_zero_exit_is_an_error_but_a_timeout_is_not() {
        let (_, failed) = CallOutput::new(&plain()).finish(exited(3));
        assert_eq!(to_json(&failed)["isError"], json!(true));

        let params = RunParams { timeout_ms: Some(50), ..plain() };
        let killed = Exit { code: None, signal: Some(15), timed_out: true };
        let (_, timed_out) = CallOutput::new(&params).finish(killed);
        let timed_out = to_json(&timed_out);
        assert_ne!(timed_out["isError"], json!(true));
        assert_eq!(
            timed_out["structuredContent"],
            json!({ "exitCode": null, "signal": 15, "timedOut": true, "timedOutMs": 50,
                    "stdout": "", "stderr": "" })
        );
    }

    #[test]
    fn vt_output_is_rendered_and_the_final_screen_returned() {
        let mut output = CallOutput::new(&RunParams { vt: true, ..plain() });
        let updates = output.pty_bytes(b"hello\r\nworld\x1b[1Gw0rld");
        let messages = updates.iter().filter_map(|u| u.message.clone()).collect::<Vec<_>>();
        assert_eq!(messages, ["stdout: hello", "stdout: w0rld"]);

        let (updates, result) = output.finish(exited(0));
        assert!(updates.is_empty(), "nothing changed since the last bytes");
        assert_eq!(to_json(&result)["structuredContent"]["stdout"], json!("hello\nw0rld"));
    }

    #[test]
    fn arguments_are_validated_against_the_mode() {
        let shell = RegisteredCommand::shell("true".into()).unwrap();
        let prefix = RegisteredCommand::argv_prefix(vec!["echo".into()]).unwrap();
        let args = |value: Value| value.as_object().cloned().unwrap();

        assert!(parse_arguments(&shell, &args(json!({ "args": ["x"] }))).is_err());
        assert_eq!(
            parse_arguments(&prefix, &args(json!({ "args": ["x"], "timeoutMs": 5, "vt": true })))
                .unwrap(),
            RunParams { args: vec!["x".into()], timeout_ms: Some(5), vt: true }
        );
        let rejected = parse_arguments(&prefix, &args(json!({ "nope": 1 }))).unwrap_err();
        let text = to_json(&rejected)["content"][0]["text"].clone();
        assert!(text.as_str().unwrap().starts_with("Invalid args for prefix tool:"), "{text}");
    }
}
