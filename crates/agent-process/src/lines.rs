//! JSON lines, or binary frames, in and out of a process.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};
use tokio::sync::{mpsc, oneshot, watch};

use crate::{ExitInfo, lock};

/// After the process's exit is recorded, how long stdout may stay silent before
/// the reader stops: a process it started can hold the pipe open.
const STDOUT_LINGER: Duration = Duration::from_millis(100);

/// Bytes that may wait in a stdin queue. The queue also holds at most 256
/// frames, but frames differ in size by orders of magnitude.
const STDIN_QUEUE_BYTES: usize = 64 << 20;

/// The length before a binary frame: a little-endian `u32`.
const FRAME_LENGTH: usize = 4;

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

/// What is queued for stdin, as it is written there, with its share of the
/// byte budget.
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
    let mut bytes = Vec::with_capacity(size.0.saturating_add(1));
    serde_json::to_writer(&mut bytes, msg)?;
    bytes.push(b'\n');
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

    /// Queue `frame` as it is, behind its length. A closed stdin is a
    /// `BrokenPipe` error, a frame longer than its length can say an
    /// `InvalidInput`.
    pub async fn send_frame(&self, frame: &[u8]) -> std::io::Result<()> {
        use std::io::{Error, ErrorKind};
        let closed = || Error::from(ErrorKind::BrokenPipe);
        let tx = lock(&self.tx).clone().ok_or_else(closed)?;
        let length = u32::try_from(frame.len()).map_err(|e| Error::new(ErrorKind::InvalidInput, e))?;
        let share = u32::try_from(frame.len().min(STDIN_QUEUE_BYTES)).unwrap_or(u32::MAX);
        let _budget = self.budget.clone().acquire_many_owned(share).await.map_err(|_| closed())?;
        let slot = tx.reserve().await.map_err(|_| closed())?;
        slot.send(Outbound { bytes: [&length.to_le_bytes()[..], frame].concat(), _budget });
        Ok(())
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

/// What [`LineReader::next`] or [`LineReader::next_frame`] found.
pub enum Next<T = String> {
    /// One line without its newline, or one frame without its length.
    Item(T),
    /// The output ended.
    Eof,
    /// The supervisor stopped the reader, to hand the process over or because it is gone.
    Detached,
}

type Stdout = Box<dyn AsyncRead + Unpin + Send>;

/// What stdout is taken apart into.
trait Item: Sized {
    /// The next one; `None` at EOF. Cancel safe: what was read of it stays in `lines`.
    fn next(lines: &mut LossyLines<Stdout>) -> impl Future<Output = std::io::Result<Option<Self>>> + Send;
}

impl Item for String {
    fn next(lines: &mut LossyLines<Stdout>) -> impl Future<Output = std::io::Result<Option<Self>>> + Send {
        lines.next_line()
    }
}

impl Item for Vec<u8> {
    fn next(lines: &mut LossyLines<Stdout>) -> impl Future<Output = std::io::Result<Option<Self>>> + Send {
        lines.next_frame()
    }
}

/// The reading side of a process's stdout.
pub struct LineReader {
    lines: LossyLines<Stdout>,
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
        stdout: Stdout,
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
        self.read().await
    }

    /// The next binary frame, as [`LineWriter::send_frame`] writes them: the
    /// process writes the same. One over the size limit is an `InvalidData`
    /// error, and an output that ends inside one an `UnexpectedEof`.
    pub async fn next_frame(&mut self) -> std::io::Result<Next<Vec<u8>>> {
        self.read().await
    }

    async fn read<T: Item>(&mut self) -> std::io::Result<Next<T>> {
        loop {
            if self.stopped {
                return Ok(Next::Detached);
            }
            let next = if self.exited {
                match tokio::time::timeout(STDOUT_LINGER, T::next(&mut self.lines)).await {
                    Ok(next) => next,
                    Err(_) => {
                        tracing::debug!("process exited but stdout is held open; stopping the reader");
                        return Ok(Next::Eof);
                    }
                }
            } else {
                tokio::select! {
                    next = T::next(&mut self.lines) => next,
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
                Some(item) => Next::Item(item),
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

    /// The next binary frame without its length; `None` at EOF. Cancel safe:
    /// a partly read frame stays in `self.line`, its length included.
    async fn next_frame(&mut self) -> std::io::Result<Option<Vec<u8>>> {
        use std::io::{Error, ErrorKind};
        loop {
            let whole = match self.line.first_chunk::<FRAME_LENGTH>() {
                Some(length) => {
                    let length = usize::try_from(u32::from_le_bytes(*length)).unwrap_or(usize::MAX);
                    if self.limit.is_some_and(|limit| length > limit) {
                        return Err(Error::new(ErrorKind::InvalidData, "frame exceeds the size limit"));
                    }
                    let whole = length.saturating_add(FRAME_LENGTH);
                    if self.line.len() >= whole {
                        return Ok(Some(std::mem::take(&mut self.line).split_off(FRAME_LENGTH)));
                    }
                    whole
                }
                None => FRAME_LENGTH,
            };
            // Never past this frame, so `line` holds one at most.
            let missing = whole - self.line.len();
            self.line.reserve(missing.min(64 << 10));
            if (&mut self.inner).take(missing as u64).read_buf(&mut self.line).await? == 0 {
                return if self.line.is_empty() { Ok(None) } else { Err(ErrorKind::UnexpectedEof.into()) };
            }
        }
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

    /// Every place where a frame can be cut between two reads, or two hosts.
    #[tokio::test]
    async fn a_frame_is_whole_wherever_it_was_cut() -> std::io::Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let frame = |body: &[u8]| [&u32::try_from(body.len()).unwrap_or(0).to_le_bytes()[..], body].concat();
        let bodies = [&b"a\nb"[..], b"", b"last"];
        let sent = bodies.map(frame).concat();
        for cut in 0..=sent.len() {
            let (first, rest) = sent.split_at(cut);
            let (mut to, from) = tokio::io::duplex(64);
            to.write_all(first).await?;
            let mut before = LossyLines::new(from, None, false);
            let mut got = vec![];
            while let Ok(next) =
                tokio::time::timeout(std::time::Duration::from_millis(1), before.next_frame()).await
            {
                got.extend(next?);
            }
            let unread = before.take_unread();
            let mut after = LossyLines::new(std::io::Cursor::new(unread).chain(rest), None, false);
            while let Some(next) = after.next_frame().await? {
                got.push(next);
            }
            assert_eq!(got, bodies, "cut at {cut}");
        }
        let mut short = LossyLines::new(&sent[..5], None, false);
        assert_eq!(short.next_frame().await.err().map(|e| e.kind()), Some(std::io::ErrorKind::UnexpectedEof));
        let mut long = LossyLines::new(&sent[..], Some(2), false);
        assert_eq!(long.next_frame().await.err().map(|e| e.kind()), Some(std::io::ErrorKind::InvalidData));
        Ok(())
    }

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
