//! Claude Code launcher with an optional long-lived JSONL filter.
use claude_code_agent::Proxy;
use claude_code_agent::proxy::{Action, Direction};
use serde::Serialize;
use serde_json::Value;
use std::{ffi::OsStr, io, process::Stdio, sync::Arc};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::Mutex,
};

fn main() {
    let proxy = Proxy::default();
    let Some(path) = std::env::var_os("CLAUDE_PROXY_PLUGIN") else {
        proxy.main()
    };

    // Start only on the first frame, never for --version or an interactive CLI.
    let path = Arc::new(path);
    let plugin = Arc::new(Mutex::new(None));
    proxy
        .intercept_ref(move |direction, frame| {
            let plugin = plugin.clone();
            let path = path.clone();
            Box::pin(async move {
                let mut state = plugin.lock().await;
                let filter = match state.as_mut() {
                    Some(filter) => filter,
                    None => state.insert(Plugin::start(&path)?),
                };
                filter.decide(direction, frame).await
            })
        })
        .main()
}

struct Plugin {
    _child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    buffer: Vec<u8>,
}

#[derive(Serialize)]
struct Request<'a> {
    direction: Direction,
    frame: &'a Value,
}

impl Plugin {
    fn start(path: &OsStr) -> io::Result<Self> {
        let mut child = Command::new(path)
            .env_remove("CLAUDE_PROXY_PLUGIN")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| io::Error::new(e.kind(), format!("starting plugin: {e}")))?;
        let input = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("missing plugin stdin"))?;
        let output = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("missing plugin stdout"))?;
        Ok(Self {
            _child: child,
            input,
            output: BufReader::new(output),
            buffer: Vec::new(),
        })
    }

    async fn decide(&mut self, direction: Direction, frame: &Value) -> io::Result<Action> {
        self.buffer.clear();
        serde_json::to_writer(&mut self.buffer, &Request { direction, frame })?;
        self.buffer.push(b'\n');
        self.input.write_all(&self.buffer).await?;
        self.input.flush().await?;
        self.buffer.clear();
        if self.output.read_until(b'\n', &mut self.buffer).await? == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "plugin exited without a decision",
            ));
        }
        serde_json::from_slice(&self.buffer).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "invalid proxy plugin decision")
        })
    }
}
