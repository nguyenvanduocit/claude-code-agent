//! The Windows calls a CLI hand-over needs that std does not offer: the
//! crate's only `unsafe` code. Each function takes or returns owned handles,
//! so its callers stay safe.
#![allow(unsafe_code)]

use std::io;
use std::os::windows::io::{AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle, RawHandle};

use windows_sys::Win32::Foundation::{ERROR_BROKEN_PIPE, GetLastError, HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Pipes::PeekNamedPipe;
use windows_sys::Win32::System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject};

/// A handle of its own to the process `child` runs.
pub(crate) fn process_handle(child: &tokio::process::Child) -> io::Result<OwnedHandle> {
    let raw: RawHandle =
        child.raw_handle().ok_or_else(|| io::Error::other("the CLI process has already been waited for"))?;
    // SAFETY: `child` is borrowed for this call and has not been reaped
    // (`raw_handle` is `Some`), so its process handle is open.
    unsafe { BorrowedHandle::borrow_raw(raw) }.try_clone_to_owned()
}

/// Takes the job's handle over; closing it ends the job's processes as
/// dropping the `Job` would (kill on close).
pub(crate) fn own_job(job: win32job::Job) -> OwnedHandle {
    // SAFETY: `into_handle` gives up the job's open handle without closing it;
    // nothing else owns it.
    unsafe { OwnedHandle::from_raw_handle(job.into_handle() as RawHandle) }
}

/// Bytes waiting in the pipe `pipe` reads from, without reading them;
/// `None` once its write end is closed and nothing is left.
pub(crate) fn available(pipe: &impl AsRawHandle) -> io::Result<Option<u32>> {
    let mut avail: u32 = 0;
    // SAFETY: `pipe` is borrowed, so its handle stays open for the call; the
    // buffer is null with size 0, and only `avail` is written.
    let ok = unsafe {
        PeekNamedPipe(
            pipe.as_raw_handle() as HANDLE,
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            &mut avail,
            std::ptr::null_mut(),
        )
    };
    if ok != 0 {
        return Ok(Some(avail));
    }
    // SAFETY: no other call ran on this thread since the one that failed.
    if unsafe { GetLastError() } == ERROR_BROKEN_PIPE {
        return Ok(None);
    }
    Err(io::Error::last_os_error())
}

/// Blocks until `process` exits; its exit code, `None` when unknown.
pub(crate) fn wait_exit(process: &OwnedHandle) -> Option<i32> {
    let handle = process.as_raw_handle() as HANDLE;
    // SAFETY: `process` is borrowed, so the handle stays open while waiting.
    if unsafe { WaitForSingleObject(handle, INFINITE) } != WAIT_OBJECT_0 {
        return None;
    }
    let mut code: u32 = 0;
    // SAFETY: as above; only `code` is written.
    if unsafe { GetExitCodeProcess(handle, &mut code) } == 0 {
        return None;
    }
    Some(code.cast_signed())
}
