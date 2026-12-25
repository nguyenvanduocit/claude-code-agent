//! JSON lines in and out of a process.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::sync::{mpsc, oneshot, watch};

use crate::{ExitInfo, lock};

/// After the process's exit is recorded, how long stdout may stay silent before
/// the reader stops: a process it started can hold the pipe open.
const STDOUT_LINGER: Duration = Duration::from_millis(100);

/// Bytes that may wait in a stdin queue. The queue also holds at most 256
/// frames, but frames differ in size by orders of magnitude.
const STDIN_QUEUE_BYTES: usize = 64 << 20;

/// Why a frame was not queued.
#[derive(Debug, thiserror::Error)]
pub enum SendError {
    /// Stdin is closed.
    #[error("closed")]
    Closed,
    /// The frame could not be serialized.
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
}

/// A frame queued for stdin, with its share of the byte budget.
pub(crate) struct Outbound {
    pub(crate) bytes: Vec<u8>,
    pub(crate) _budget: tokio::sync::OwnedSemaphorePermit,
}

/// Counts the bytes of a serialization without keeping them.
struct ByteCount(usize);
impl std::io::Write for ByteCount {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Queue `msg` for stdin. The frame is measured first and serialized only
/// once the queue has room for it, both in bytes and in frames: senders
/// waiting on a stalled process hold no copy of their frame. A frame larger
/// than the whole budget waits for an empty queue.
async fn enqueue<T: serde::Serialize>(
    tx: &mpsc::Sender<Outbound>, budget: &Arc<tokio::sync::Semaphore>, msg: &T,
) -> Result<(), SendError> {
    let mut size = ByteCount(0);
    serde_json::to_writer(&mut size, msg)?;
    let share = u32::try_from(size.0.min(STDIN_QUEUE_BYTES)).unwrap_or(u32::MAX);
    let _budget = budget.clone().acquire_many_owned(share).await.map_err(|_| SendError::Closed)?;
    let slot = tx.reserve().await.map_err(|_| SendError::Closed)?;
    let mut bytes = Vec::with_capacity(size.0);
    serde_json::to_writer(&mut bytes, msg)?;
    slot.send(Outbound { bytes, _budget });
    Ok(())
}

/// The writing side of a process's stdin. Dropping it closes stdin once what
/// is queued has been written.
pub struct LineWriter {
    tx: Mutex<Option<mpsc::Sender<Outbound>>>,
    budget: Arc<tokio::sync::Semaphore>,
}

impl LineWriter {
    pub(crate) fn new(tx: mpsc::Sender<Outbound>) -> Self {
        Self { tx: Mutex::new(Some(tx)), budget: Arc::new(tokio::sync::Semaphore::new(STDIN_QUEUE_BYTES)) }
    }

    pub(crate) fn close(&self) {
        lock(&self.tx).take();
    }

    /// Queue `msg` as one line.
    pub async fn send<T: serde::Serialize>(&self, msg: &T) -> Result<(), SendError> {
        let tx = lock(&self.tx).clone().ok_or(SendError::Closed)?;
        enqueue(&tx, &self.budget, msg).await
    }

    /// A handle that does not keep stdin open.
    pub fn downgrade(&self) -> WeakLineWriter {
        WeakLineWriter { tx: lock(&self.tx).as_ref().map(mpsc::Sender::downgrade), budget: self.budget.clone() }
    }
}

/// A [`LineWriter`] handle that does not keep stdin open.
pub struct WeakLineWriter {
    tx: Option<mpsc::WeakSender<Outbound>>,
    budget: Arc<tokio::sync::Semaphore>,
}

impl WeakLineWriter {
    /// Queue `msg` as one line; `None` when the writer is gone or closed.
    pub async fn send<T: serde::Serialize>(&self, msg: &T) -> Option<Result<(), SendError>> {
        let tx = self.tx.as_ref()?.upgrade()?;
        Some(enqueue(&tx, &self.budget, msg).await)
    }
}

/// What [`LineReader::next`] found.
pub enum Next {
    /// One line, without its newline.
    Line(String),
    /// The output ended.
    Eof,
    /// The supervisor stopped the reader, to hand the process over or because it is gone.
    Detached,
}

/// The reading side of a process's stdout.
pub struct LineReader {
    lines: LossyLines<Box<dyn AsyncRead + Unpin + Send>>,
    /// The recorded exit, after which stdout is read only while data keeps coming.
    exit: watch::Receiver<Option<ExitInfo>>,
    exited: bool,
    /// Set, or dropped, to stop between lines and hand back what is unread.
    stop: watch::Receiver<bool>,
    unread: Option<oneshot::Sender<Vec<u8>>>,
    stopped: bool,
}

impl LineReader {
    pub(crate) fn new(
        stdout: Box<dyn AsyncRead + Unpin + Send>,
        max_line: Option<usize>,
        exit: watch::Receiver<Option<ExitInfo>>,
        stop: watch::Receiver<bool>,
        unread: oneshot::Sender<Vec<u8>>,
    ) -> Self {
        let lines = LossyLines::new(stdout, max_line, false);
        Self { lines, exit, exited: false, stop, unread: Some(unread), stopped: false }
    }

    /// The next line. A line over the size limit is an `InvalidData` error.
    pub async fn next(&mut self) -> std::io::Result<Next> {
        loop {
            if self.stopped {
                return Ok(Next::Detached);
            }
            // `next_line` is cancel safe: a partly read line stays buffered.
            let next = if self.exited {
                match tokio::time::timeout(STDOUT_LINGER, self.lines.next_line()).await {
                    Ok(next) => next,
                    Err(_) => {
                        tracing::debug!("process exited but stdout is held open; stopping the reader");
                        return Ok(Next::Eof);
                    }
                }
            } else {
                tokio::select! {
                    next = self.lines.next_line() => next,
                    _ = self.exit.wait_for(Option::is_some) => {
                        self.exited = true;
                        continue;
                    }
                    _ = self.stop.wait_for(|d| *d) => {
                        self.stopped = true;
                        if let Some(tx) = self.unread.take() {
                            let _ = tx.send(self.lines.take_unread());
                        }
                        continue;
                    }
                }
            };
            return Ok(match next? {
                Some(line) => Next::Line(line),
                None => Next::Eof,
            });
        }
    }

    /// Whether no read bytes are waiting in the buffer.
    pub fn is_drained(&self) -> bool {
        self.lines.buffered_is_empty()
    }
}

/// Lines of a byte stream. Unlike `Lines`, a line that is not UTF-8 is
/// decoded lossily instead of ending the stream: a tool the CLI started can
/// write any bytes to an inherited stderr.
pub(crate) struct LossyLines<R> {
    inner: BufReader<R>,
    /// The line read so far; kept across a cancelled `next_line`.
    line: Vec<u8>,
    /// Longest line kept, in bytes.
    limit: Option<usize>,
    /// What a longer line does: `true` keeps its start and discards the
    /// rest, `false` fails the read.
    truncate: bool,
    /// The rest of an over-long line is being discarded.
    skipping: bool,
}

impl<R: AsyncRead + Unpin> LossyLines<R> {
    pub(crate) fn new(inner: R, limit: Option<usize>, truncate: bool) -> Self {
        Self { inner: BufReader::new(inner), line: vec![], limit, truncate, skipping: false }
    }

    /// The next line without its `\n` / `\r\n`; `None` at EOF. Cancel safe:
    /// bytes of a partly read line stay in `self.line`.
    pub(crate) async fn next_line(&mut self) -> std::io::Result<Option<String>> {
        use tokio::io::AsyncReadExt;
        let mut eof = false;
        while !self.skipping {
            // One byte past the limit tells a line of exactly `limit` bytes
            // plus its newline from a longer one.
            let room = self.limit.map_or(u64::MAX, |limit| (limit + 1).saturating_sub(self.line.len()) as u64);
            let n = (&mut self.inner).take(room).read_until(b'\n', &mut self.line).await?;
            if self.line.last() == Some(&b'\n') {
                break;
            }
            if n == 0 && room > 0 {
                eof = true;
                break;
            }
            if self.limit.is_some_and(|limit| self.line.len() > limit) {
                if !self.truncate {
                    return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "line exceeds the size limit"));
                }
                self.line.pop();
                self.skipping = true;
            }
        }
        while self.skipping {
            let buffered = self.inner.fill_buf().await?;
            if buffered.is_empty() {
                eof = true;
                break;
            }
            let (used, found) = match buffered.iter().position(|&b| b == b'\n') {
                Some(at) => (at + 1, true),
                None => (buffered.len(), false),
            };
            self.inner.consume(used);
            if found {
                break;
            }
        }
        if eof && self.line.is_empty() && !self.skipping {
            return Ok(None);
        }
        self.skipping = false;
        let mut line = std::mem::take(&mut self.line);
        if line.last() == Some(&b'\n') {
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
        }
        Ok(Some(String::from_utf8(line).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())))
    }

    /// Whether no read bytes are waiting in the buffer.
    fn buffered_is_empty(&self) -> bool {
        self.inner.buffer().is_empty()
    }

    /// The bytes read from the stream and not yet returned as a line: the
    /// start of a partly read line, then what is buffered after it.
    fn take_unread(&mut self) -> Vec<u8> {
        let mut bytes = std::mem::take(&mut self.line);
        let buffered = self.inner.buffer().len();
        bytes.extend_from_slice(self.inner.buffer());
        self.inner.consume(buffered);
        bytes
    }
}

#[cfg(test)]
mod line_tests {
    use super::LossyLines;

    #[tokio::test]
    async fn long_lines_are_cut_or_refused() -> std::io::Result<()> {
        let input = b"ok\n0123456789abcdef\nexact678\nlast";
        let mut cut = LossyLines::new(&input[..], Some(8), true);
        let mut lines = vec![];
        while let Some(line) = cut.next_line().await? {
            lines.push(line);
        }
        assert_eq!(lines, ["ok", "01234567", "exact678", "last"]);

        let mut strict = LossyLines::new(&input[..], Some(8), false);
        assert_eq!(strict.next_line().await?.as_deref(), Some("ok"));
        let refused = strict.next_line().await.err().map(|e| e.kind());
        assert_eq!(refused, Some(std::io::ErrorKind::InvalidData));

        let mut unlimited = LossyLines::new(&b"a\r\n\nb"[..], None, false);
        for expected in [Some("a"), Some(""), Some("b"), None] {
            assert_eq!(unlimited.next_line().await?.as_deref(), expected);
        }
        Ok(())
    }
}
