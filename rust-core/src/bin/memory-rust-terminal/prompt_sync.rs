//! Adapter from the existing explicit Rust prompt to the existing sync engine.
use crate::{
    chat_session::LocalOwner,
    installed_mem::trusted_shim,
    sync_monitor,
    sync_worker::{Admission, Binding, Lifecycle, State, Worker},
};
use memory_rust_catalog::{
    prompt_sync_binding::{
        CLEANUP_COMPLETED_EXIT, CLEANUP_LAUNCHER_PROTOCOL, PUBLICATION_CLEANUP_PENDING_EXIT,
        PUBLICATION_COMPLETED_EXIT, PUBLICATION_UNCONFIRMED_EXIT,
    },
    tui_progress::render_progress,
};
use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid};
use std::{
    cell::RefCell,
    env, fs,
    io::{self, Read, Write},
    os::unix::fs::MetadataExt,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, ChildStdout, Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

#[path = "prompt_sync_empty.rs"]
mod empty;
#[path = "prompt_sync_telemetry.rs"]
mod telemetry;

const GRACE: Duration = Duration::from_secs(5);

fn cleanup_worker_capability(worker: &Path) -> bool {
    // The longstanding launcher protocol is a no-effect operation even on
    // older wheels. No packet, archive, output paths or environment here.
    let Ok(mut probe) = Command::new(worker)
        .arg("--native-launcher-protocol")
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        match probe.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) => return false,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(4)),
            _ => {
                let _ = probe.kill();
                let _ = probe.wait();
                return false;
            }
        }
    }
    let Some(stdout) = probe.stdout.take() else {
        return false;
    };
    // An unknown executable might have left descendants holding its pipe.
    // Never block after its own process has exited or read an unbounded reply.
    let Ok(flags) = rustix::fs::fcntl_getfl(&stdout) else {
        return false;
    };
    if rustix::fs::fcntl_setfl(&stdout, flags | rustix::fs::OFlags::NONBLOCK).is_err() {
        return false;
    }
    let mut reply = Vec::new();
    stdout.take(64).read_to_end(&mut reply).is_ok() && reply == CLEANUP_LAUNCHER_PROTOCOL
}

fn paired_cleanup_worker() -> Option<PathBuf> {
    let launcher = env::current_exe().ok()?;
    if launcher.file_name()? != "mem" {
        return None;
    }
    let worker = launcher.with_file_name("ai-memory");
    let uid = rustix::process::geteuid().as_raw();
    if !trusted_shim(&worker)
        || worker.parent()?.ancestors().any(|path| {
            !path.symlink_metadata().is_ok_and(|m| {
                m.is_dir()
                    && (m.uid() == 0 || m.uid() == uid)
                    && (m.mode() & 0o022 == 0 || m.mode() & 0o1000 != 0)
            })
        })
    {
        return None;
    }
    let mut file = fs::File::open(&worker).ok()?;
    let meta = file.metadata().ok()?;
    let expected = worker.symlink_metadata().ok()?;
    let mut header = [0; 4];
    if meta.nlink() != 1
        || meta.dev() != expected.dev()
        || meta.ino() != expected.ino()
        || file.read_exact(&mut header).is_err()
        || header != *b"\x7fELF"
        || !cleanup_worker_capability(&worker)
        || !trusted_shim(&worker)
    {
        return None;
    }
    let after = worker.symlink_metadata().ok()?;
    let stamp = |m: &fs::Metadata| {
        (
            m.dev(),
            m.ino(),
            m.len(),
            m.mtime(),
            m.mtime_nsec(),
            m.ctime(),
            m.ctime_nsec(),
        )
    };
    (stamp(&meta) == stamp(&after)).then_some(worker)
}

struct EngineWorker {
    child: Child,
    pid: Pid,
    handoff_failed: bool,
    paired_worker: bool,
    progress_pipe: Option<RefCell<(ChildStdout, telemetry::Frames)>>,
}

impl EngineWorker {
    fn native_progress(&self, owner: &LocalOwner) -> Option<serde_json::Value> {
        let mut inner = self.progress_pipe.as_ref()?.borrow_mut();
        let (pipe, frames) = &mut *inner;
        frames.drain(pipe);
        let (pid, frame) = frames.current(owner.identity)?;
        let worker = self.child.id();
        (sync_monitor::is_live_child(pid, worker)
            && sync_monitor::worker_owns(&owner.path, owner.identity, worker).is_some()
            && owner.check().is_ok())
        .then_some(frame)
    }

    fn signal(&self, signal: Signal) -> io::Result<()> {
        match kill_process_group(self.pid, signal) {
            Ok(()) | Err(rustix::io::Errno::SRCH) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    // Keep the leader unreaped while examining/signalling its group. This
    // prevents a recycled leader PID from becoming a different job's PGID.
    // Ignore zombies: they cannot perform publication or hold archive locks.
    fn group_drained(&self) -> io::Result<bool> {
        let group = self.child.id().to_string();
        for entry in fs::read_dir("/proc")? {
            let entry = entry?;
            let name = entry.file_name();
            if !name.to_string_lossy().bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let stat = match fs::read_to_string(entry.path().join("stat")) {
                Ok(stat) => stat,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                    ) =>
                {
                    continue;
                }
                Err(e) => return Err(e),
            };
            let Some((_, tail)) = stat.rsplit_once(") ") else {
                continue;
            };
            let mut fields = tail.split_whitespace();
            let state = fields.next();
            let _ppid = fields.next();
            if fields.next() == Some(group.as_str()) && !matches!(state, Some("Z" | "X")) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn spawn(owner: &LocalOwner) -> io::Result<Self> {
        owner.check().map_err(io::Error::other)?;
        let candidate = paired_cleanup_worker()
            .ok_or_else(|| io::Error::other("trusted native sync worker unavailable"))?;
        let payload = serde_json::to_vec(&serde_json::json!({
            "version": 1, "path": owner.path.to_str().ok_or_else(|| io::Error::other("non-UTF8 archive"))?,
            "dev": owner.identity.0, "ino": owner.identity.1, "instance": owner.instance,
            "binding": owner.sync_binding.as_deref().ok_or_else(|| io::Error::other("sync binding missing"))?,
        })).map_err(io::Error::other)?;
        if payload.len() > 4096 {
            return Err(io::Error::other("invalid sync packet"));
        }
        let mut child = Command::new(&candidate)
            .arg("--native-prompt-sync-worker")
            .env_remove("PYTHONPATH")
            .env_remove("PYTHONHOME")
            .env("PYTHONSAFEPATH", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()?;
        // Linux child PIDs are positive i32 values. No fallible handoff may
        // return Err after spawn: it must retain ownership until reap.
        let pid = Pid::from_raw(child.id() as i32).expect("positive Linux child PID");
        let handoff_failed = child
            .stdin
            .take()
            .is_none_or(|mut pipe| pipe.write_all(&payload).is_err());
        let progress_pipe = child.stdout.take().and_then(|pipe| {
            let flags = rustix::fs::fcntl_getfl(&pipe).ok()?;
            rustix::fs::fcntl_setfl(&pipe, flags | rustix::fs::OFlags::NONBLOCK).ok()?;
            Some(RefCell::new((pipe, telemetry::Frames::default())))
        });
        let worker = Self {
            child,
            pid,
            handoff_failed,
            paired_worker: true,
            progress_pipe,
        };
        if handoff_failed {
            let _ = worker.signal(Signal::KILL);
        }
        Ok(worker)
    }
}

impl Worker for EngineWorker {
    fn request_stop(&mut self) -> io::Result<()> {
        self.signal(Signal::INT)
    }
    fn force_stop(&mut self) -> io::Result<()> {
        self.signal(Signal::KILL)
    }
    fn try_reap(&mut self) -> io::Result<Option<ExitStatus>> {
        let observed = waitid(
            WaitId::Pid(self.pid),
            WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
        )?;
        if observed.is_none() {
            return Ok(None);
        }
        // The CLI has finished. Dispose of any remaining in-group children
        // before returning its actual exit status to the lifecycle.
        self.signal(Signal::KILL)?;
        if !self.group_drained()? {
            return Ok(None);
        }
        self.child.wait().map(Some)
    }
    fn force_reap(&mut self) {
        let _ = self.request_stop();
        let started = Instant::now();
        loop {
            if matches!(self.try_reap(), Ok(Some(_))) {
                return;
            }
            if started.elapsed() >= GRACE {
                let _ = self.force_stop();
                if started.elapsed() >= GRACE * 2 {
                    return;
                }
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

pub(super) struct PromptSync {
    lifecycle: Lifecycle<EngineWorker>,
    // One immutable owner per prompt. No rebind path exists in this prompt.
    binding: Option<Binding>,
    deadline: Option<Instant>,
    stopping_due_to_error: bool,
    paired_worker: bool,
}

impl PromptSync {
    pub fn new() -> Self {
        Self {
            lifecycle: Lifecycle::new(GRACE),
            binding: None,
            deadline: None,
            stopping_due_to_error: false,
            paired_worker: false,
        }
    }
    pub fn visible(&self) -> bool {
        self.lifecycle.visible()
    }
    pub fn active(&self) -> bool {
        self.lifecycle.state() != State::Idle
    }
    fn current(owner: &LocalOwner) -> Result<Binding, &'static str> {
        if owner.sync_binding.is_none() {
            return Err("Manual sync not admitted.");
        }
        owner.check()?;
        Ok(Binding {
            generation: 1,
            device: owner.identity.0,
            inode: owner.identity.1,
        })
    }
    pub fn start(&mut self, owner: &LocalOwner) -> Result<String, &'static str> {
        let Ok(binding) = Self::current(owner) else {
            return Err("sync_archive_changed_or_unavailable");
        };
        Ok(match self.lifecycle.reserve(binding) {
            Admission::Busy => "Another sync owns the prompt.".into(),
            Admission::Rejoined(_) => "Rejoined existing sync.".into(),
            Admission::Reserved(ticket) => {
                self.binding = Some(binding);
                self.stopping_due_to_error = false;
                match empty::complete(owner) {
                    empty::Outcome::Compatible => (),
                    outcome => {
                        // This ticket never had a child, including when the
                        // native transaction could not confirm its commit.
                        let _ = self.lifecycle.cancel(ticket, binding, Instant::now());
                        self.binding = None;
                        self.deadline = None;
                        return Ok(outcome.banner().into());
                    }
                }
                match self
                    .lifecycle
                    .start(ticket, binding, || EngineWorker::spawn(owner))
                {
                    Ok(true) => {
                        self.paired_worker = self
                            .lifecycle
                            .worker()
                            .is_some_and(|worker| worker.paired_worker);
                        // Bound the manual worker independently of visibility.
                        self.deadline = Some(Instant::now() + Duration::from_secs(1800));
                        if self.lifecycle.worker().is_some_and(|w| w.handoff_failed) {
                            self.stopping_due_to_error = true;
                            let _ = self.lifecycle.cancel(ticket, binding, Instant::now());
                            "Sync handoff unconfirmed; stopping owned worker.".into()
                        } else {
                            "Sync started.".into()
                        }
                    }
                    Ok(false) => return Err("native_sync_worker_reservation_lost"),
                    Err(_) => {
                        self.binding = None;
                        self.deadline = None;
                        return Err("native_sync_worker_unavailable; no worker was started");
                    }
                }
            }
        })
    }
    pub fn hide(&mut self) {
        if let Some(ticket) = self.lifecycle.ticket() {
            self.lifecycle.hide(ticket);
        }
    }
    pub fn stop(&mut self) -> String {
        let Some(ticket) = self.lifecycle.ticket() else {
            return "No owned sync.".into();
        };
        // Stopping this owned process must remain possible after a rebind.
        let Some(binding) = self.binding else {
            return "No owned sync.".into();
        };
        match self.lifecycle.cancel(ticket, binding, Instant::now()) {
            Ok(true) => "Stopping sync; waiting for worker cleanup.".into(),
            Ok(false) => "Sync already stopping or binding changed.".into(),
            Err(_) => "Stop signal failed; worker remains owned.".into(),
        }
    }
    pub fn tick(&mut self) -> Option<String> {
        let now = Instant::now();
        if self.deadline.is_some_and(|d| now >= d) && self.lifecycle.state() == State::Running {
            if let (Some(ticket), Some(binding)) = (self.lifecycle.ticket(), self.binding) {
                self.stopping_due_to_error = true;
                let _ = self.lifecycle.cancel(ticket, binding, now);
            }
        }
        let expected = self.lifecycle.ticket();
        match self.lifecycle.tick(now) {
            Ok(Some(done)) => {
                self.binding = None;
                self.deadline = None;
                Some(
                    if Some(done.ticket) != expected || self.stopping_due_to_error {
                        "Sync timed out or handoff was unconfirmed; check archive before retry."
                    } else if done.cancelled {
                        "Sync stopped; check archive for committed work."
                    } else if self.paired_worker
                        && done.status.code() == Some(i32::from(CLEANUP_COMPLETED_EXIT))
                    {
                        "Sync completed · 1 cleanup job."
                    } else if self.paired_worker
                        && done.status.code() == Some(i32::from(PUBLICATION_COMPLETED_EXIT))
                    {
                        "Sync completed · 1 published and indexed job."
                    } else if self.paired_worker
                        && done.status.code() == Some(i32::from(PUBLICATION_UNCONFIRMED_EXIT))
                    {
                        "Sync publication not confirmed; check archive before retry."
                    } else if self.paired_worker
                        && done.status.code() == Some(i32::from(PUBLICATION_CLEANUP_PENDING_EXIT))
                    {
                        "Sync paused · new source indexed; old source cleanup pending."
                    } else if done.status.success() {
                        "Sync run ended; check queued and indexing status."
                    } else {
                        "Sync engine failed or has pending work; check ordinary mem."
                    }
                    .into(),
                )
            }
            Ok(None) => None,
            Err(_) => Some("Sync worker status unavailable; ownership retained.".into()),
        }
    }
    pub fn paint(
        &self,
        owner: &LocalOwner,
        out: &mut impl Write,
        width: usize,
        height: usize,
    ) -> io::Result<()> {
        out.write_all(b"\x1b[H\x1b[2J\x1b[?25l")?;
        write!(out, "Memory | manual sync\r\n")?;
        // The worker and its lock are authoritative; never display another
        // publisher's sidecar, or carry telemetry over a missing observation.
        let data = self.lifecycle.worker().and_then(|worker| {
            sync_monitor::activity(&owner.path, owner.identity)
                .filter(|d| d["pid"].as_u64() == Some(u64::from(worker.child.id())))
                .or_else(|| worker.native_progress(owner))
        });
        for line in progress_rows(self.lifecycle.state(), data.as_ref(), width)
            .iter()
            .flat_map(|s| crate::local_flow::wrap(s, width))
            .take(height.saturating_sub(2))
        {
            write!(out, "{line}\r\n")?;
        }
        write!(out, "\x1b[{height};1Hq/Esc hide; Ctrl-X stop")?;
        out.flush()
    }
}

// The observer has already checked the lock, PID and archive and filtered
// optional metrics. Keep lifecycle, task counts, ACK payload, and remote
// readiness separate; an ACK is not a completed job or a live speed sample.
fn progress_rows(state: State, data: Option<&serde_json::Value>, width: usize) -> Vec<String> {
    let mut rows = vec![match state {
        State::Stopping => "Stopping · cleanup not yet confirmed".into(),
        State::Running => "Running".into(),
        State::Reserved => "Starting · worker not yet confirmed".into(),
        State::Idle => "No owned sync".into(),
    }];
    let Some(data) = data else {
        rows.push("Баталгаажсан явц одоогоор алга".into());
        return rows;
    };
    let view = render_progress(data, width < 72, false);
    rows.push(if data["phase"] == "readiness" {
        format!("NotebookLM · {}", view.phase_label)
    } else {
        view.phase_label
    });
    match (
        data["tasks_processed"].as_u64(),
        data["tasks_total"].as_u64(),
    ) {
        (Some(processed), Some(total)) if total > 0 && processed <= total => {
            let completed = data["tasks_completed"].as_u64().filter(|&n| n <= processed);
            rows.push(match completed {
                Some(n) => format!("Дууссан ажил · {n}/{total}"),
                None => "Дууссан ажил · тодорхойгүй".into(),
            });
            rows.push(format!("Боловсруулсан ажил · {processed}/{total}"));
        }
        _ => rows.push("Ажлын тоо · тодорхойгүй".into()),
    }
    // render_progress's payload-only mode uses acknowledged byte/time pairs.
    // Its average is historical, not an instantaneous network rate. In
    // readiness and stopping phases these are still only past ACKs.
    if view.metrics.is_empty() {
        rows.push("ACK хэмжээ/хурд · тодорхойгүй".into());
    } else {
        rows.extend(view.metrics.into_iter().map(|line| format!("ACK · {line}")));
        if data["grant_ack_elapsed"] == true {
            rows.push("Дундаж: илгээх зөвшөөрлөөс ACK хүртэл".into());
        }
    }
    if data["phase"] == "readiness" {
        rows.push("Индекс баталгаажих хүртэл ажил дуусаагүй".into());
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn readiness_separates_completed_processed_and_acknowledged() {
        let data = json!({"phase":"readiness", "tasks_total":5,
            "tasks_processed":2, "tasks_completed":1,
            "upload_bytes_acknowledged":2048, "upload_seconds":2});
        for width in [54, 100] {
            let rows = progress_rows(State::Running, Some(&data), width);
            assert!(rows.contains(&"Дууссан ажил · 1/5".into()));
            assert!(rows.contains(&"Боловсруулсан ажил · 2/5".into()));
            assert!(rows.iter().any(|r| r.starts_with("ACK · Markdown")
                && r.contains("2.0 KiB")
                && r.contains("1.0 KiB/с")));
            assert!(rows.contains(&"Индекс баталгаажих хүртэл ажил дуусаагүй".into()));
            assert!(!rows.iter().any(|r| r.contains('%')));
        }
    }

    #[test]
    fn missing_or_invalid_metrics_do_not_become_zero_or_complete() {
        let data = json!({"phase":"upload", "tasks_total":5,
            "tasks_processed":9, "tasks_completed":8,
            "upload_bytes_acknowledged":0, "upload_seconds":2});
        let rows = progress_rows(State::Stopping, Some(&data), 54);
        assert_eq!(rows[0], "Stopping · cleanup not yet confirmed");
        assert!(rows.contains(&"Ажлын тоо · тодорхойгүй".into()));
        assert!(rows.contains(&"ACK хэмжээ/хурд · тодорхойгүй".into()));
        let rows = progress_rows(State::Running, None, 54);
        assert_eq!(rows, ["Running", "Баталгаажсан явц одоогоор алга"]);
    }
}
