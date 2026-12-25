//! Every frame in both directions, one JSON object per line.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt, BufWriter};
use tokio::sync::{mpsc, oneshot};

enum Entry {
    Line(String),
    Flush(oneshot::Sender<()>),
}

#[derive(Clone)]
pub(crate) struct Recorder(mpsc::UnboundedSender<Entry>);

impl Recorder {
    /// Append to `path`, which only its owner can read: it holds prompts and command output.
    pub(crate) async fn open(path: &Path) -> std::io::Result<Self> {
        let mut options = tokio::fs::OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        options.mode(0o600);
        let file = options.open(path).await?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600)).await?;
        }
        let (tx, mut rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut out = BufWriter::new(file);
            let mut failed = false;
            while let Some(entry) = rx.recv().await {
                let result = match entry {
                    Entry::Line(line) if !failed => {
                        let written = out.write_all(line.as_bytes()).await;
                        match written {
                            Ok(()) if rx.is_empty() => out.flush().await,
                            other => other,
                        }
                    }
                    Entry::Line(_) => Ok(()),
                    Entry::Flush(done) => {
                        let flushed = out.flush().await;
                        // `tokio::fs::File` hands writes to a thread; this waits for them.
                        let flushed = match flushed {
                            Ok(()) => out.get_mut().flush().await,
                            error => error,
                        };
                        let _ = done.send(());
                        flushed
                    }
                };
                if let Err(error) = result
                    && !failed
                {
                    failed = true;
                    tracing::warn!(%error, "recording stopped");
                }
            }
        });
        Ok(Self(tx))
    }

    /// `frame` is the message, or the raw line when it is not JSON.
    pub(crate) fn record(&self, direction: &'static str, frame: &Value) {
        let at = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis();
        let at = u64::try_from(at).unwrap_or(u64::MAX);
        let line = json!({ "tsMs": at, "dir": direction, "frame": frame });
        let _ = self.0.send(Entry::Line(format!("{line}\n")));
    }

    pub(crate) async fn flush(&self) {
        let (tx, rx) = oneshot::channel();
        if self.0.send(Entry::Flush(tx)).is_ok() {
            let _ = rx.await;
        }
    }
}
