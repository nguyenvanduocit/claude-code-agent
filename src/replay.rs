//! Deterministic record/replay — run the SDK without a CLI process or API cost.
//!
//! Record: `SessionOptions::record = Some(path)` writes live CLI frames to a JSONL
//! file, annotating matching prompt echoes with host timestamps.
//! Replay: `replay::replay(path, opts)` returns a `Session` backed by an
//! in-memory fake CLI that answers `initialize` with the recorded response and
//! plays back one recorded turn per user message.
//!
//! By default the control requests the CLI made during recording (hooks,
//! `can_use_tool`, `mcp_message`) are not replayed: their answers came from
//! host code, which such a replay does not re-run. [`replay_with`] and
//! [`ReplayOptions::controls`] send them to the host again, in the recorded
//! order, so the hooks, permission handler and in-process tools of the
//! replaying session run against the recorded inputs.
//! [`ReplayOptions::verify_prompts`] fails a turn whose prompt is not the
//! recorded one, so a test notices when the host no longer follows the
//! recording.
use std::collections::{HashSet, VecDeque};
use std::path::Path;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::protocol::Initialize;
use crate::session::{Result, Session, SessionError, SessionOptions, Transport};

/// A recording split into the initialize response and per-turn frames.
#[derive(Debug, Clone, PartialEq)]
pub struct Recording {
    /// Payload of the CLI's answer to `initialize`.
    pub initialize_response: Value,
    /// Frames of each prompted turn, ending with its `result` line. Turns the
    /// CLI started itself are kept in front of the following prompted turn.
    pub turns: Vec<Vec<String>>,
}

/// How [`replay_with`] plays a recording.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReplayOptions {
    /// Send the recorded control requests (hook callbacks, `can_use_tool`,
    /// `mcp_message`, elicitations, dialogs) to the host again and wait for
    /// each answer before the next frame, so the session's handlers run in
    /// the recorded order. A request the recording shows withdrawn
    /// (`control_cancel_request`) is not waited for.
    ///
    /// Hook callbacks are matched by registration order: register the same
    /// hooks, in the same order, as the recorded session. Handlers run for
    /// real, so their side effects happen again.
    pub controls: bool,
    /// Compare each prompt's content with the recorded prompt of its turn.
    /// A different prompt ends with an `error_during_execution` result
    /// naming both, and the recorded turn stays for the next prompt.
    pub verify_prompts: bool,
}

impl Recording {
    /// Parse a JSONL recording.
    pub fn parse(jsonl: &str) -> Result<Self> {
        Self::parse_lines(jsonl, false)
    }

    /// Parse a JSONL recording, keeping the CLI's control requests inside
    /// the turn they were made in, for [`ReplayOptions::controls`].
    pub fn parse_with_controls(jsonl: &str) -> Result<Self> {
        Self::parse_lines(jsonl, true)
    }

    fn parse_lines(jsonl: &str, controls: bool) -> Result<Self> {
        let mut builder = Builder { controls, ..Builder::default() };
        for (n, line) in jsonl.lines().enumerate() {
            builder.push(n + 1, line.to_string())?;
        }
        builder.finish()
    }

    /// Read and parse a JSONL recording file, line by line: the file is
    /// never held as a whole beside the parsed recording.
    pub async fn load(path: impl AsRef<Path>) -> Result<Self> {
        Self::load_lines(path.as_ref(), false).await
    }

    /// [`Recording::load`], keeping the CLI's control requests as
    /// [`Recording::parse_with_controls`] does.
    pub async fn load_with_controls(path: impl AsRef<Path>) -> Result<Self> {
        Self::load_lines(path.as_ref(), true).await
    }

    async fn load_lines(path: &Path, controls: bool) -> Result<Self> {
        let mut lines = BufReader::new(tokio::fs::File::open(path).await?).lines();
        let mut builder = Builder { controls, ..Builder::default() };
        let mut n = 0;
        while let Some(line) = lines.next_line().await? {
            n += 1;
            builder.push(n, line)?;
        }
        builder.finish()
    }
}

/// The fields of a frame that decide where it goes in a recording.
#[derive(serde::Deserialize)]
struct Head {
    #[serde(default, rename = "type")]
    kind: Value,
    #[serde(default)]
    origin: Value,
}

#[derive(Default)]
struct Builder {
    initialize_response: Option<Value>,
    turns: Vec<Vec<String>>,
    current: Vec<String>,
    /// Keep the CLI's control requests in their turn.
    controls: bool,
}

impl Builder {
    fn push(&mut self, number: usize, line: String) -> Result<()> {
        if line.trim().is_empty() {
            return Ok(());
        }
        let invalid = |e: serde_json::Error| SessionError::InvalidRecording(format!("line {number}: {e}"));
        // Only the two deciding fields are decoded; a frame is not built
        // as a JSON tree just to be sorted.
        let head = match serde_json::from_str::<Head>(&line) {
            Ok(head) => head,
            // Valid JSON that is not an object is kept like any other frame.
            Err(_) => {
                serde_json::from_str::<serde::de::IgnoredAny>(&line).map_err(invalid)?;
                Head { kind: Value::Null, origin: Value::Null }
            }
        };
        match head.kind.as_str() {
            Some("control_response") => {
                if self.initialize_response.is_none() {
                    let frame: Value = serde_json::from_str(&line).map_err(invalid)?;
                    self.initialize_response = Some(frame["response"].get("response").cloned().unwrap_or(Value::Null));
                }
            }
            Some("control_request") if !self.controls => {}
            // A result with `origin` ends a turn the CLI started itself;
            // it is replayed in front of the next prompted turn. Same
            // rule as the live session: `origin: null` is no origin.
            Some("result") if head.origin.is_null() => {
                self.current.push(line);
                self.turns.push(std::mem::take(&mut self.current));
            }
            _ => self.current.push(line),
        }
        Ok(())
    }

    fn finish(mut self) -> Result<Recording> {
        // Frames after the last prompted result (a turn the CLI started
        // itself, late system frames) play after that result.
        if let Some(last) = self.turns.last_mut() {
            last.append(&mut self.current);
        }
        let initialize_response = self
            .initialize_response
            .ok_or_else(|| SessionError::InvalidRecording("no initialize response".into()))?;
        Ok(Recording { initialize_response, turns: self.turns })
    }
}

/// A Session that replays `path` instead of running the CLI.
/// Use the same `include_partial` as the recording.
pub async fn replay(path: impl AsRef<Path>, opts: SessionOptions) -> Result<Session> {
    let recording = Recording::load(path).await?;
    connect_recording(recording, opts).await
}

/// [`replay`] with the checks and control requests `how` selects.
pub async fn replay_with(path: impl AsRef<Path>, opts: SessionOptions, how: ReplayOptions) -> Result<Session> {
    let recording = if how.controls {
        Recording::load_with_controls(path).await?
    } else {
        Recording::load(path).await?
    };
    connect_recording_with(recording, opts, how).await
}

pub(crate) async fn connect_recording(recording: Recording, opts: SessionOptions) -> Result<Session> {
    connect_recording_with(recording, opts, ReplayOptions::default()).await
}

async fn connect_recording_with(recording: Recording, opts: SessionOptions, how: ReplayOptions) -> Result<Session> {
    let record = crate::session::open_record(&opts).await?;
    let (host, cli) = tokio::io::duplex(1 << 16);
    let (host_out, host_in) = tokio::io::split(host);
    let fake = tokio::spawn(fake_cli(cli, recording, how));
    let abort = fake.abort_handle();
    let exit = Box::pin(async move { fake.await.ok().map(|()| 0) });
    let stderr_tail = Box::pin(async { String::new() });
    let transport =
        Transport {
            stdin: Box::new(host_in),
            stdout: Box::new(host_out),
            exit,
            stderr_tail,
            pgid: None,
            task: Some(abort),
            #[cfg(unix)]
            marker: None,
            #[cfg(unix)]
            fds: None,
            #[cfg(windows)]
            job: None,
            #[cfg(windows)]
            handles: None,
        };
    Session::connect(transport, opts, Initialize::default(), record, None).await
}

async fn fake_cli(io: tokio::io::DuplexStream, recording: Recording, how: ReplayOptions) {
    let (read, mut write) = tokio::io::split(io);
    let mut lines = BufReader::new(read).lines();
    let mut turns = recording.turns.into_iter().enumerate().peekable();
    // Prompts that arrived while a control request waited for its answer.
    let mut queued = VecDeque::new();
    loop {
        let msg = match queued.pop_front() {
            Some(msg) => msg,
            None => match next_frame(&mut lines).await {
                Some(msg) => msg,
                None => return,
            },
        };
        match msg.get("type").and_then(Value::as_str) {
            Some("control_request") => {
                if !send(&mut write, &control_answer(&msg, &recording.initialize_response)).await {
                    return;
                }
            }
            Some("user") => {
                let failure = |error: String| {
                    vec![
                        json!({ "type": "user", "isReplay": true, "uuid": msg["uuid"], "message": msg["message"] })
                            .to_string(),
                        json!({
                            "type": "result",
                            "subtype": "error_during_execution",
                            "is_error": true,
                            "errors": [error],
                            "user_message_uuids": [msg["uuid"]],
                        })
                        .to_string(),
                    ]
                };
                let diverged = match turns.peek() {
                    Some((index, frames)) if how.verify_prompts => divergence(*index, frames, &msg),
                    _ => None,
                };
                let frames = match diverged {
                    Some(error) => failure(error),
                    None => match turns.next() {
                        Some((_, frames)) => for_prompt(frames, &msg["uuid"]),
                        None => failure("replay exhausted: no recorded turn left".into()),
                    },
                };
                let withdrawn = withdrawn_requests(&frames);
                for frame in frames {
                    let asked = control_request_id(&frame);
                    if !send(&mut write, &frame).await {
                        return;
                    }
                    let Some(id) = asked.filter(|id| !withdrawn.contains(id)) else { continue };
                    // The host's handler runs now; go on once it answered.
                    loop {
                        let Some(reply) = next_frame(&mut lines).await else { return };
                        match reply.get("type").and_then(Value::as_str) {
                            Some("control_response") if reply["response"]["request_id"] == id.as_str() => break,
                            Some("control_request") => {
                                if !send(&mut write, &control_answer(&reply, &recording.initialize_response)).await {
                                    return;
                                }
                            }
                            Some("user") => queued.push_back(reply),
                            _ => {}
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

/// The next JSON line the host wrote; `None` once it closed its end.
async fn next_frame(
    lines: &mut tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
) -> Option<Value> {
    loop {
        let line = lines.next_line().await.ok()??;
        if let Ok(frame) = serde_json::from_str(&line) {
            return Some(frame);
        }
    }
}

async fn send(write: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>, frame: &str) -> bool {
    write.write_all(frame.as_bytes()).await.is_ok() && write.write_all(b"\n").await.is_ok()
}

/// The answer to a host control request: the recorded payload for
/// `initialize`, an empty success for anything else.
fn control_answer(request: &Value, initialize_response: &Value) -> String {
    let is_init = request["request"]["subtype"] == "initialize";
    let payload = if is_init { initialize_response.clone() } else { json!({}) };
    json!({
        "type": "control_response",
        "response": { "subtype": "success", "request_id": request["request_id"], "response": payload },
    })
    .to_string()
}

/// The `request_id` of a recorded CLI control request.
fn control_request_id(line: &str) -> Option<String> {
    if !line.contains("\"control_request\"") {
        return None;
    }
    let frame: Value = serde_json::from_str(line).ok()?;
    (frame["type"] == "control_request").then(|| frame["request_id"].as_str().map(str::to_owned)).flatten()
}

/// Requests the CLI took back in this turn: the recorded session never
/// answered them, so the replay does not wait for an answer either.
fn withdrawn_requests(frames: &[String]) -> HashSet<String> {
    frames
        .iter()
        .filter(|line| line.contains("\"control_cancel_request\""))
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|frame| frame["type"] == "control_cancel_request")
        .filter_map(|frame| frame["request_id"].as_str().map(str::to_owned))
        .collect()
}

/// Why `prompt` is not the prompt recorded for this turn, if it is not. A
/// turn without an echo (refused before it ran) is not compared.
fn divergence(index: usize, frames: &[String], prompt: &Value) -> Option<String> {
    let recorded = frames
        .iter()
        .filter(|line| line.contains("\"isReplay\""))
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|frame| frame["type"] == "user" && frame["isReplay"] == true)?;
    let (expected, got) = (content(&recorded["message"]["content"]), content(&prompt["message"]["content"]));
    (expected != got).then(|| format!("replay diverged at turn {index}: recorded prompt {expected}, got {got}"))
}

/// Prompt content in one form: a single text block and a plain string are
/// the same prompt.
fn content(content: &Value) -> Value {
    match content.as_array().map(Vec::as_slice) {
        Some([block]) if block["type"] == "text" => block["text"].clone(),
        _ => content.clone(),
    }
}

/// Point the recorded turn at the prompt being replayed: its echo, and the
/// prompts its `result` answered. A prompt the CLI refused before running
/// it has no echo; only the `result` names it.
fn for_prompt(frames: Vec<String>, uuid: &Value) -> Vec<String> {
    frames
        .into_iter()
        // Only a prompt echo or a result is rewritten; the other frames
        // (the bulk of a turn) pass through without being parsed here.
        .map(|line| if !(line.contains("\"isReplay\"") || line.contains("\"result\"")) { line } else { match serde_json::from_str::<Value>(&line) {
            Ok(mut f) if f["type"] == "user" && f["isReplay"] == true => {
                f["uuid"] = uuid.clone();
                f.to_string()
            }
            Ok(mut f) if f["type"] == "result" && f.get("origin").is_none_or(Value::is_null) => {
                f["user_message_uuids"] = json!([uuid]);
                f.to_string()
            }
            _ => line,
        }})
        .collect()
}
