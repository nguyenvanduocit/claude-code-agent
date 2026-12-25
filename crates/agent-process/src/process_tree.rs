//! The processes a CLI started, so a session can end them all.
//!
//! The CLI starts hooks and Bash tools in process groups of their own
//! (Node `detached: true`), so signalling the CLI's group misses them.
//! While the CLI runs they are its descendants: `descendant_groups` walks
//! the parent links of a process-table snapshot. A per-launch marker also
//! identifies orphans that retain their inherited environment.
#![cfg(unix)]

use std::collections::{HashMap, HashSet};

/// One row of the process table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Proc {
    pub(crate) pid: i32,
    pub(crate) ppid: i32,
    pub(crate) pgid: i32,
    /// Start time in seconds since the Unix epoch; 0 when not known.
    pub(crate) start: u64,
}

/// Process groups of `root`'s descendants, without `root`'s own group,
/// `exclude` (the host's group) or the system groups 0 and 1.
pub(crate) fn descendant_groups(table: &[Proc], root: i32, exclude: i32) -> Vec<i32> {
    let mut groups = vec![];
    let mut seen = HashSet::from([root]);
    let mut frontier = vec![root];
    // One pass over the table, not one per descendant.
    let mut children = HashMap::<i32, Vec<&Proc>>::new();
    for p in table {
        children.entry(p.ppid).or_default().push(p);
    }
    while let Some(parent) = frontier.pop() {
        for p in children.remove(&parent).unwrap_or_default() {
            if !seen.insert(p.pid) {
                continue;
            }
            frontier.push(p.pid);
            if p.pgid > 1 && p.pgid != root && p.pgid != exclude && !groups.contains(&p.pgid) {
                groups.push(p.pgid);
            }
        }
    }
    groups
}

/// Rows of `ps -A -o pid=,ppid=,pgid=` output; malformed lines are skipped.
pub(crate) fn parse_ps(out: &str) -> Vec<Proc> {
    out.lines()
        .filter_map(|line| {
            let mut n = line.split_whitespace().map(str::parse::<i32>);
            match (n.next(), n.next(), n.next()) {
                (Some(Ok(pid)), Some(Ok(ppid)), Some(Ok(pgid))) => Some(Proc { pid, ppid, pgid, start: 0 }),
                _ => None,
            }
        })
        .collect()
}

/// The row of a Linux `/proc/<pid>/stat` line; `comm` may hold spaces and
/// parentheses, so fields are counted from the last `)`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn parse_proc_stat(stat: &str) -> Option<Proc> {
    let pid = stat.split_whitespace().next()?.parse().ok()?;
    let mut rest = stat.get(stat.rfind(')')? + 1..)?.split_whitespace();
    let _state = rest.next()?;
    let ppid = rest.next()?.parse().ok()?;
    let pgid = rest.next()?.parse().ok()?;
    Some(Proc { pid, ppid, pgid, start: 0 })
}

/// The process table of this machine; empty when it cannot be read.
/// Blocking: Linux reads `/proc`; elsewhere the table comes from the OS
/// through `sysinfo`, and from `ps` only when that yields nothing.
pub(crate) fn snapshot() -> Vec<Proc> {
    #[cfg(target_os = "linux")]
    if let Ok(entries) = std::fs::read_dir("/proc") {
        return entries
            .flatten()
            .filter_map(|e| std::fs::read_to_string(e.path().join("stat")).ok())
            .filter_map(|stat| parse_proc_stat(&stat))
            .collect();
    }
    #[cfg(not(target_os = "linux"))]
    {
        let table = snapshot_from_os();
        if !table.is_empty() {
            return table;
        }
    }
    let ps = std::process::Command::new("ps")
        .args(["-A", "-o", "pid=,ppid=,pgid="])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output();
    match ps {
        Ok(out) if out.status.success() => parse_ps(&String::from_utf8_lossy(&out.stdout)),
        other => {
            tracing::debug!(?other, "could not read the process table");
            vec![]
        }
    }
}

/// Parent links from `sysinfo`, group ids from `getpgid`: no `ps` process to
/// start. A process whose group cannot be read gets group 0, which
/// `descendant_groups` never signals.
#[cfg(not(target_os = "linux"))]
fn snapshot_from_os() -> Vec<Proc> {
    use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System};
    let mut system = System::new();
    system.refresh_processes_specifics(ProcessesToUpdate::All, true, ProcessRefreshKind::nothing().without_tasks());
    system
        .processes()
        .iter()
        .filter_map(|(pid, process)| {
            let pid = i32::try_from(pid.as_u32()).ok()?;
            let ppid = process.parent().and_then(|p| i32::try_from(p.as_u32()).ok())?;
            let pgid = nix::unistd::getpgid(Some(nix::unistd::Pid::from_raw(pid))).map_or(0, nix::unistd::Pid::as_raw);
            Some(Proc { pid, ppid, pgid, start: process.start_time() })
        })
        .collect()
}

/// The environment variable launchd sets to the name of the job a process runs in; `0` outside any job.
const LAUNCHD_JOB: &str = "XPC_SERVICE_NAME";

/// Whether launchd started the process as a job of its own: its job is neither `0` nor the CLI's. An app `open`
/// launches is one (LaunchServices gives it the job `application.<bundle id>.…`), and it carries the marker too,
/// because LaunchServices copies the caller's environment; the CLI never started it, so it is no orphan of the session.
fn own_launchd_job(environ: &[std::ffi::OsString], cli_job: Option<&std::ffi::OsStr>) -> bool {
    let prefix = format!("{LAUNCHD_JOB}=");
    environ.iter().filter_map(|kv| kv.to_str()?.strip_prefix(prefix.as_str())).any(|job| {
        job != "0" && cli_job.is_none_or(|cli| cli != job)
    })
}

/// An inherited nonce keeps reparented children identifiable without guessing
/// from process names. Never log the marker or a process's environment.
pub(crate) struct SessionMarker {
    #[cfg(target_os = "macos")]
    shell: Option<ShellMarker>,
    entry: std::ffi::OsString,
    /// The launchd job the CLI runs in (`XPC_SERVICE_NAME`), as it was started.
    cli_job: Option<std::ffi::OsString>,
    started: u64,
}

impl SessionMarker {
    pub(crate) fn install(
        cmd: &mut tokio::process::Command,
        key: &str,
        env_cleared: bool,
        shell: Option<&crate::ShellMarkerEnv>,
        nonce: Option<&str>,
    ) -> std::io::Result<Self> {
        #[cfg(not(target_os = "macos"))]
        let _ = shell;
        // A fresh one unless the caller chose it; never one already on the command, which may be a parent launch's.
        let nonce = nonce.map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_owned);
        cmd.env(key, &nonce);
        // What the CLI gets: an explicit value (or removal), else the host's own unless the environment is cleared.
        let cli_job = match cmd.as_std().get_envs().find(|(key, _)| *key == LAUNCHD_JOB) {
            Some((_, value)) => value.map(std::ffi::OsStr::to_os_string),
            None if env_cleared => None,
            None => std::env::var_os(LAUNCHD_JOB),
        };
        Ok(Self {
            #[cfg(target_os = "macos")]
            shell: match shell {
                Some(names) => Some(ShellMarker::install(cmd, env_cleared, names)?),
                None => None,
            },
            entry: format!("{key}={nonce}").into(),
            cli_job,
            started: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs()
                .saturating_sub(1),
        })
    }

    /// Only inspect recently orphaned candidates of our uid, then recheck
    /// the nonce on each signal. Never signal an orphan's whole process group.
    pub(crate) fn signal_orphans(&self, signal: nix::sys::signal::Signal) -> bool {
        self.signal_orphans_in(&snapshot(), signal)
    }

    /// `signal_orphans` on a process table the caller already read.
    pub(crate) fn signal_orphans_in(&self, table: &[Proc], signal: nix::sys::signal::Signal) -> bool {
        let found = self.signal_by_environment(table, signal);
        #[cfg(target_os = "macos")]
        let found = found | self.shell.as_ref().is_some_and(|shell| shell.signal(signal));
        found
    }

    fn signal_by_environment(&self, table: &[Proc], signal: nix::sys::signal::Signal) -> bool {
        use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
        let mut sys = System::new();
        let basic = ProcessRefreshKind::nothing().without_tasks();
        let orphans: Vec<_> =
            // A table that knows start times rules out the processes older
            // than this session without reading anything more about them.
            table
                .iter()
                .filter(|p| p.ppid == 1 && p.pid > 1 && (p.start == 0 || p.start >= self.started))
                .map(|p| Pid::from_u32(p.pid as u32))
                .collect();
        if orphans.is_empty() {
            return false;
        }
        sys.refresh_processes_specifics(ProcessesToUpdate::Some(&orphans), true, basic.with_user(UpdateKind::Always));
        let uid = nix::unistd::geteuid().as_raw();
        let candidates: Vec<_> = sys
            .processes()
            .iter()
            .filter_map(|(pid, process)| {
                (process.start_time() >= self.started && process.user_id().is_some_and(|id| **id == uid))
                    .then_some(*pid)
            })
            .collect();
        if candidates.is_empty() {
            return false;
        }
        sys.refresh_processes_specifics(
            ProcessesToUpdate::Some(&candidates),
            true,
            basic.with_environ(UpdateKind::Always),
        );
        let mut found = false;
        for pid in candidates {
            if let Some(process) = sys.process(pid)
                && process.environ().contains(&self.entry)
                && !own_launchd_job(process.environ(), self.cli_job.as_deref())
                && let Ok(raw) = i32::try_from(pid.as_u32())
            {
                found |= nix::sys::signal::kill(nix::unistd::Pid::from_raw(raw), signal).is_ok();
            }
        }
        found
    }
}

// macOS can hide system binaries' environment. Ask the CLI to pass a
// read-only handle to its shell commands, including detached hooks.
#[cfg(target_os = "macos")]
struct ShellMarker {
    path: std::path::PathBuf,
    file: std::fs::File,
}

#[cfg(target_os = "macos")]
impl ShellMarker {
    fn install(
        cmd: &mut tokio::process::Command,
        env_cleared: bool,
        names: &crate::ShellMarkerEnv,
    ) -> std::io::Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        let crate::ShellMarkerEnv { prefix_env, path_env, file_prefix } = *names;
        let set_on_command = cmd.as_std().get_envs().any(|(key, value)| key == prefix_env && value.is_some());
        if set_on_command || (!env_cleared && std::env::var_os(prefix_env).is_some()) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("track_shell_children requires an unused {prefix_env}"),
            ));
        }
        let path = std::env::temp_dir().canonicalize()?.join(format!("{file_prefix}{}", uuid::Uuid::new_v4()));
        let file = std::fs::OpenOptions::new().create_new(true).write(true).mode(0o400).open(&path)?;
        // The CLI shell-quotes the command as the final argument. Keep
        // the path in the environment so it cannot change the command.
        cmd.env(path_env, &path).env(prefix_env, format!(r#"/bin/sh -c 9<"${path_env}""#));
        Ok(Self { path, file })
    }

    fn intact(&self) -> bool {
        use std::os::unix::fs::MetadataExt;
        let (Ok(file), Ok(path)) = (self.file.metadata(), self.path.symlink_metadata()) else { return false };
        file.dev() == path.dev() && file.ino() == path.ino()
    }

    fn signal(&self, signal: nix::sys::signal::Signal) -> bool {
        if !self.intact() {
            return false;
        }
        let Ok(output) = std::process::Command::new("/usr/sbin/lsof")
            .args(["-nP", "-a", "-d", "9", "-u", &nix::unistd::geteuid().to_string(), "-t"])
            .arg(&self.path)
            .output()
        else {
            return false;
        };
        let mut found = false;
        for pid in String::from_utf8_lossy(&output.stdout).lines().filter_map(|line| line.parse::<i32>().ok()) {
            if pid > 1 && pid as u32 != std::process::id() {
                found |= nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), signal).is_ok();
            }
        }
        found
    }
}

#[cfg(target_os = "macos")]
impl Drop for ShellMarker {
    fn drop(&mut self) {
        if self.intact() {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The Linux path cannot run on the macOS dev machine; CI runs it.
    #[test]
    fn reads_proc_stat_with_odd_comm() {
        let row = parse_proc_stat("123 (a) b (c)) S 45 67 67 0 -1");
        assert_eq!(row, Some(Proc { pid: 123, ppid: 45, pgid: 67, start: 0 }));
    }
}
