//! The CLI's stdout on Windows, read so that a detach never loses a byte.
//!
//! Tokio reads a child's pipe on a blocking thread, and a read in progress
//! cannot be called back: after [`crate::Supervisor::detach`] it would take the
//! next bytes the CLI writes, meant for the adopting process. This reader
//! reads only bytes already in the pipe, so nothing is in progress once its
//! caller stops polling.
use std::future::Future;
use std::io::{self, Read};
use std::os::windows::io::OwnedHandle;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, ReadBuf};

/// The first wait for data on an empty pipe; it doubles up to [`MAX_WAIT`].
const MIN_WAIT: Duration = Duration::from_millis(1);
/// The longest wait for data on an idle pipe.
const MAX_WAIT: Duration = Duration::from_millis(16);

pub(crate) struct PipeReader {
    file: std::fs::File,
    wait: Duration,
    sleep: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl PipeReader {
    pub(crate) fn new(pipe: OwnedHandle) -> Self {
        Self { file: std::fs::File::from(pipe), wait: MIN_WAIT, sleep: None }
    }
}

impl AsyncRead for PipeReader {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        loop {
            if let Some(sleep) = self.sleep.as_mut() {
                if sleep.as_mut().poll(cx).is_pending() {
                    return Poll::Pending;
                }
                self.sleep = None;
            }
            match crate::win_handles::available(&self.file)? {
                None => return Poll::Ready(Ok(())),
                Some(0) => {
                    let wait = self.wait;
                    self.wait = (wait * 2).min(MAX_WAIT);
                    self.sleep = Some(Box::pin(tokio::time::sleep(wait)));
                }
                Some(n) => {
                    self.wait = MIN_WAIT;
                    let want = buf.remaining().min(usize::try_from(n).unwrap_or(usize::MAX));
                    // Returns at once: `want` bytes are already in the pipe.
                    let read = (&self.file).read(buf.initialize_unfilled_to(want))?;
                    buf.advance(read);
                    return Poll::Ready(Ok(()));
                }
            }
        }
    }
}
