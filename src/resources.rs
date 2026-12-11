//! Opt-in resource sampling for the CLI and its visible descendants.
use std::collections::HashMap;
use std::io;
use std::time::{Duration, Instant};

use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
use tokio::sync::watch;

use crate::Session;
use crate::lifecycle::{ChildProcess, SessionState, descendants};

/// Select the counters collected by a monitor. Default enables CPU, memory and disk I/O.
#[derive(Debug, Clone, Copy)]
pub struct ResourceOptions {
    /// Accumulated CPU time and utilization between samples.
    pub cpu: bool,
    /// Resident memory in bytes.
    pub memory: bool,
    /// Disk bytes read/written (all process I/O on Windows).
    pub disk: bool,
    /// Network counters where per-process attribution is available.
    pub network: bool,
}

impl Default for ResourceOptions {
    fn default() -> Self {
        Self {
            cpu: true,
            memory: true,
            disk: true,
            network: false,
        }
    }
}

/// Cumulative byte counts reported by the process I/O backend.
#[derive(Debug, Clone, Copy)]
pub struct IoBytes {
    /// Bytes read.
    pub read: u64,
    /// Bytes written.
    pub written: u64,
}

/// Origin of the per-PID network measurement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetworkScope {
    /// TCP and UDP bytes reported in a macOS nettop per-process summary.
    ProcessSockets,
    /// Linux TCP counters summed over currently visible, uniquely owned sockets.
    /// Totals may decrease when connections close.
    ActiveTcpSockets,
}

/// Per-process network bytes. A missing measurement is represented by None.
#[derive(Debug, Clone, Copy)]
pub struct NetworkBytes {
    /// Received bytes.
    pub received: u64,
    /// Sent bytes.
    pub sent: u64,
    /// Which sockets were counted.
    pub scope: NetworkScope,
}

/// One row of a resource snapshot.
#[derive(Debug, Clone)]
pub struct ProcessResources {
    /// Process identity and ancestry.
    pub process: ChildProcess,
    /// Total CPU milliseconds consumed since process start.
    pub cpu_time_ms: Option<u64>,
    /// Percentage of one core since the previous sample of this identity. May exceed 100.
    pub cpu_percent: Option<f64>,
    /// Resident memory bytes.
    pub memory_bytes: Option<u64>,
    /// Process I/O counters.
    pub disk: Option<IoBytes>,
    /// Per-process network bytes when the backend has a row for this PID.
    pub network: Option<NetworkBytes>,
}

/// One sample including the CLI and its descendants.
#[derive(Debug, Clone)]
pub struct ResourceSnapshot {
    /// Monotonic time of the process measurement.
    pub sampled_at: Instant,
    /// Rows sampled from the process tree, including the root.
    pub processes: Vec<ProcessResources>,
    /// Diagnostic if the requested network backend failed or is unsupported.
    pub network_error: Option<String>,
}

type CpuTimes = HashMap<(u32, u64), u64>;

/// Independent sampler. It holds no Session handle and starts no background task.
pub struct ProcessMonitor {
    pid: Option<u32>,
    state: watch::Receiver<SessionState>,
    options: ResourceOptions,
    previous: Option<(Instant, CpuTimes)>,
}

impl Session {
    /// Create a sampler. Call sample for one snapshot or at intervals for CPU utilization.
    pub fn process_monitor(&self, options: ResourceOptions) -> ProcessMonitor {
        ProcessMonitor {
            pid: self.pid(),
            state: self.watch_state(),
            options,
            previous: None,
        }
    }
}

fn snapshot(pid: u32, opts: ResourceOptions) -> Option<ResourceSnapshot> {
    let root = Pid::from_u32(pid);
    let mut system = System::new();
    let minimal = ProcessRefreshKind::nothing().without_tasks();
    system.refresh_processes_specifics(ProcessesToUpdate::All, true, minimal);
    let mut tree = descendants(&system, root)?;
    let process = system.process(root)?;
    tree.insert(
        (pid, process.start_time()),
        ChildProcess {
            pid,
            status: process.status(),
            start_time: process.start_time(),
            name: process.name().to_string_lossy().into_owned(),
            parent_pid: process.parent().map_or(0, |p| p.as_u32()),
        },
    );
    let pids: Vec<_> = tree.values().map(|p| Pid::from_u32(p.pid)).collect();
    let mut kind = minimal;
    if opts.cpu {
        kind = kind.with_cpu();
    }
    if opts.memory {
        kind = kind.with_memory();
    }
    if opts.disk {
        kind = kind.with_disk_usage();
    }
    system.refresh_processes_specifics(ProcessesToUpdate::Some(&pids), true, kind);
    let processes = tree
        .into_values()
        .filter_map(|identity| {
            let p = system.process(Pid::from_u32(identity.pid))?;
            if p.start_time() != identity.start_time {
                return None;
            }
            Some(ProcessResources {
                process: identity,
                cpu_time_ms: opts.cpu.then(|| p.accumulated_cpu_time()),
                cpu_percent: None,
                memory_bytes: opts.memory.then(|| p.memory()),
                disk: opts.disk.then(|| {
                    let io = p.disk_usage();
                    IoBytes {
                        read: io.total_read_bytes,
                        written: io.total_written_bytes,
                    }
                }),
                network: None,
            })
        })
        .collect();
    Some(ResourceSnapshot {
        sampled_at: Instant::now(),
        processes,
        network_error: None,
    })
}

impl ProcessMonitor {
    /// Sample now. None marks replay or CLI exit. Short-lived or inaccessible children can be missed.
    /// CPU utilization requires two samples at least sysinfo::MINIMUM_CPU_UPDATE_INTERVAL apart.
    pub async fn sample(&mut self) -> io::Result<Option<ResourceSnapshot>> {
        let Some(pid) = self.pid else { return Ok(None) };
        if matches!(*self.state.borrow(), SessionState::Exited { .. }) {
            return Ok(None);
        }
        let options = self.options;
        let sample = tokio::task::spawn_blocking(move || snapshot(pid, options)).await?;
        if matches!(*self.state.borrow(), SessionState::Exited { .. }) {
            return Ok(None);
        }
        let mut sample =
            sample.ok_or_else(|| io::Error::other("CLI missing from process table"))?;
        if options.network {
            match network_counters().await {
                Ok(by_pid) => {
                    for row in &mut sample.processes {
                        row.network = by_pid.get(&row.process.pid).copied();
                    }
                }
                Err(e) => sample.network_error = Some(e.to_string()),
            }
        }
        if matches!(*self.state.borrow(), SessionState::Exited { .. }) {
            return Ok(None);
        }
        if options.cpu {
            let mut times = HashMap::new();
            for row in &mut sample.processes {
                let key = (row.process.pid, row.process.start_time);
                let Some(cpu) = row.cpu_time_ms else { continue };
                if let Some((before, prev)) = &self.previous {
                    let elapsed = sample.sampled_at.duration_since(*before);
                    if elapsed >= sysinfo::MINIMUM_CPU_UPDATE_INTERVAL
                        && let Some(delta) = prev.get(&key).and_then(|v| cpu.checked_sub(*v))
                    {
                        row.cpu_percent = Some(delta as f64 / (10.0 * elapsed.as_secs_f64()));
                    }
                }
                times.insert(key, cpu);
            }
            self.previous = Some((sample.sampled_at, times));
        }
        Ok(Some(sample))
    }

    /// Sample immediately, then at the given interval until exit or the consumer drops the stream.
    pub fn track(
        mut self,
        interval: Duration,
    ) -> io::Result<impl tokio_stream::Stream<Item = io::Result<ResourceSnapshot>>> {
        if interval.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "sampling interval must be positive",
            ));
        }
        Ok(async_stream::stream! {
            let mut ticks = tokio::time::interval(interval);
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut state = self.state.clone();
            loop {
                if matches!(*state.borrow_and_update(), SessionState::Exited { .. }) { break; }
                tokio::select! {
                    changed = state.changed() => {
                        if changed.is_err() { break; }
                        continue;
                    }
                    _ = ticks.tick() => {}
                }
                match self.sample().await {
                    Ok(Some(sample)) => yield Ok(sample),
                    Ok(None) => break,
                    Err(e) => yield Err(e),
                }
            }
        })
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
async fn network_counters() -> io::Result<HashMap<u32, NetworkBytes>> {
    #[cfg(target_os = "macos")]
    let (program, args) = (
        "/usr/bin/nettop",
        &["-n", "-P", "-L", "1", "-x", "-J", "bytes_in,bytes_out"][..],
    );
    #[cfg(target_os = "linux")]
    let (program, args) = (
        if std::path::Path::new("/usr/bin/ss").is_file() {
            "/usr/bin/ss"
        } else {
            "/usr/sbin/ss"
        },
        &["-Hntip"][..],
    );
    let mut command = tokio::process::Command::new(program);
    command.args(args).env("LC_ALL", "C").kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(3), command.output()).await??;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "{program} exited with {}",
            output.status
        )));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    #[cfg(target_os = "macos")]
    return parse_nettop(&text);
    #[cfg(target_os = "linux")]
    Ok(parse_ss(&text))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
async fn network_counters() -> io::Result<HashMap<u32, NetworkBytes>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "per-PID network counters unavailable on this platform",
    ))
}

#[cfg(any(target_os = "macos", test))]
fn parse_nettop(text: &str) -> io::Result<HashMap<u32, NetworkBytes>> {
    let mut rows = text.lines();
    let columns: Vec<_> = rows.next().unwrap_or_default().split(',').collect();
    let index = |name| {
        columns
            .iter()
            .position(|&column| column == name)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "missing nettop byte columns")
            })
    };
    let (rx, tx) = (index("bytes_in")?, index("bytes_out")?);
    Ok(rows
        .filter_map(|line| {
            let cells: Vec<_> = line.split(',').collect();
            let pid = cells.first()?.rsplit_once('.')?.1.parse().ok()?;
            Some((
                pid,
                NetworkBytes {
                    received: cells.get(rx)?.parse().ok()?,
                    sent: cells.get(tx)?.parse().ok()?,
                    scope: NetworkScope::ProcessSockets,
                },
            ))
        })
        .collect())
}

#[cfg(any(target_os = "linux", test))]
fn parse_ss(text: &str) -> HashMap<u32, NetworkBytes> {
    let mut by_pid = HashMap::new();
    let mut pid = None;
    for line in text.lines() {
        if !line.starts_with(char::is_whitespace) {
            let mut owners = line
                .split("pid=")
                .skip(1)
                .filter_map(|s| s.split_once(',')?.0.parse::<u32>().ok());
            pid = owners
                .next()
                .filter(|first| owners.all(|other| other == *first));
        } else if let Some(owner) = pid.take() {
            let mut received = None;
            let mut sent = None;
            for field in line.split_whitespace() {
                if let Some(v) = field.strip_prefix("bytes_received:") {
                    received = v.parse::<u64>().ok();
                }
                if let Some(v) = field.strip_prefix("bytes_sent:") {
                    sent = v.parse::<u64>().ok();
                }
            }
            if received.is_some() || sent.is_some() {
                let total = by_pid.entry(owner).or_insert(NetworkBytes {
                    received: 0,
                    sent: 0,
                    scope: NetworkScope::ActiveTcpSockets,
                });
                total.received = total.received.saturating_add(received.unwrap_or(0));
                total.sent = total.sent.saturating_add(sent.unwrap_or(0));
            }
        }
    }
    by_pid
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_rows_are_attributed_to_the_reported_process() -> io::Result<()> {
        let mac = parse_nettop(",bytes_out,bytes_in,\nmy.app.17,45,123,\n")?;
        assert_eq!((mac[&17].received, mac[&17].sent), (123, 45));
        assert!(parse_nettop(",other,\n").is_err());
        let linux = parse_ss(concat!(
            "ESTAB 0 0 a b users:((\"worker\",pid=17,fd=3))\n\t bytes_received:123 bytes_sent:45\n",
            "ESTAB 0 0 a c users:((\"worker\",pid=17,fd=4))\n\t bytes_sent:15\n",
            "ESTAB 0 0 b c users:((\"a\",pid=18,fd=3),(\"b\",pid=19,fd=4))\n\t bytes_sent:1000\n"
        ));
        assert_eq!(linux.len(), 1);
        assert_eq!((linux[&17].received, linux[&17].sent), (123, 60));
        Ok(())
    }
}
