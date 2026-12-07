//! Adapter from the existing explicit Rust prompt to the existing sync engine.
use crate::{
    chat_session::LocalOwner, installed_mem::trusted_shim, sync_monitor,
    sync_worker::{Admission, Binding, Lifecycle, State, Worker},
};
use memory_rust_catalog::tui_progress::render_progress;
use rustix::process::{kill_process_group, waitid, Pid, Signal, WaitId, WaitIdOptions};
use std::{
    fs,
    io::{self, Write},
    os::unix::process::CommandExt,
    process::{Child, Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

const GRACE: Duration = Duration::from_secs(5);

struct EngineWorker {
    child: Child,
    pid: Pid,
    handoff_failed: bool,
}

impl EngineWorker {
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
            if !name.to_string_lossy().bytes().all(|b| b.is_ascii_digit()) { continue; }
            let stat = match fs::read_to_string(entry.path().join("stat")) {
                Ok(stat) => stat,
                Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied) => continue,
                Err(e) => return Err(e),
            };
            let Some((_, tail)) = stat.rsplit_once(") ") else { continue; };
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
        let shim = owner.shim.as_deref().filter(|p| trusted_shim(p))
            .ok_or_else(|| io::Error::other("trusted sync worker unavailable"))?;
        let payload = serde_json::to_vec(&serde_json::json!({
            "version": 1, "path": owner.path.to_str().ok_or_else(|| io::Error::other("non-UTF8 archive"))?,
            "dev": owner.identity.0, "ino": owner.identity.1, "instance": owner.instance,
            "binding": owner.sync_binding.as_deref().ok_or_else(|| io::Error::other("sync binding missing"))?,
        })).map_err(io::Error::other)?;
        if payload.len() > 4096 { return Err(io::Error::other("invalid sync packet")); }
        let mut child = Command::new(shim)
            .arg("--native-prompt-sync-worker")
            .env_remove("PYTHONPATH").env_remove("PYTHONHOME").env("PYTHONSAFEPATH", "1")
            .stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null())
            .process_group(0).spawn()?;
        // Linux child PIDs are positive i32 values. No fallible handoff may
        // return Err after spawn: it must retain ownership until reap.
        let pid = Pid::from_raw(child.id() as i32).expect("positive Linux child PID");
        let handoff_failed = child.stdin.take().is_none_or(|mut pipe| pipe.write_all(&payload).is_err());
        let worker = Self { child, pid, handoff_failed };
        if handoff_failed { let _ = worker.signal(Signal::KILL); }
        Ok(worker)
    }
}

impl Worker for EngineWorker {
    fn request_stop(&mut self) -> io::Result<()> { self.signal(Signal::INT) }
    fn force_stop(&mut self) -> io::Result<()> { self.signal(Signal::KILL) }
    fn try_reap(&mut self) -> io::Result<Option<ExitStatus>> {
        let observed = waitid(WaitId::Pid(self.pid),
            WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT)?;
        if observed.is_none() { return Ok(None); }
        // The CLI has finished. Dispose of any remaining in-group children
        // before returning its actual exit status to the lifecycle.
        self.signal(Signal::KILL)?;
        if !self.group_drained()? { return Ok(None); }
        self.child.wait().map(Some)
    }
    fn force_reap(&mut self) {
        let _ = self.request_stop();
        let started = Instant::now();
        loop {
            if matches!(self.try_reap(), Ok(Some(_))) { return; }
            if started.elapsed() >= GRACE {
                let _ = self.force_stop();
                if started.elapsed() >= GRACE * 2 { return; }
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
}

impl PromptSync {
    pub fn new() -> Self {
        Self { lifecycle: Lifecycle::new(GRACE), binding: None, deadline: None, stopping_due_to_error: false }
    }
    pub fn visible(&self) -> bool { self.lifecycle.visible() }
    pub fn active(&self) -> bool { self.lifecycle.state() != State::Idle }
    fn current(owner: &LocalOwner) -> Result<Binding, &'static str> {
        if owner.sync_binding.is_none() { return Err("Manual sync not admitted."); }
        owner.check()?;
        Ok(Binding { generation: 1, device: owner.identity.0, inode: owner.identity.1 })
    }
    pub fn start(&mut self, owner: &LocalOwner) -> String {
        let Ok(binding) = Self::current(owner) else { return "Sync archive changed or unavailable.".into(); };
        match self.lifecycle.reserve(binding) {
            Admission::Busy => "Another sync owns the prompt.".into(),
            Admission::Rejoined(_) => "Rejoined existing sync.".into(),
            Admission::Reserved(ticket) => {
                self.binding = Some(binding);
                self.stopping_due_to_error = false;
                match self.lifecycle.start(ticket, binding, || EngineWorker::spawn(owner)) {
                    Ok(true) => {
                        // Bound the manual worker independently of visibility.
                        self.deadline = Some(Instant::now() + Duration::from_secs(1800));
                        if self.lifecycle.worker().is_some_and(|w| w.handoff_failed) {
                            self.stopping_due_to_error = true;
                            let _ = self.lifecycle.cancel(ticket, binding, Instant::now());
                            "Sync handoff unconfirmed; stopping owned worker.".into()
                        } else { "Sync started.".into() }
                    }
                    _ => "Sync worker was not started.".into(),
                }
            }
        }
    }
    pub fn hide(&mut self) {
        if let Some(ticket) = self.lifecycle.ticket() { self.lifecycle.hide(ticket); }
    }
    pub fn stop(&mut self) -> String {
        let Some(ticket) = self.lifecycle.ticket() else { return "No owned sync.".into(); };
        // Stopping this owned process must remain possible after a rebind.
        let Some(binding) = self.binding else { return "No owned sync.".into(); };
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
                Some(if Some(done.ticket) != expected || self.stopping_due_to_error {
                    "Sync timed out or handoff was unconfirmed; check archive before retry."
                }
                else if done.cancelled { "Sync stopped; check archive for committed work." }
                else if done.status.success() { "Sync run ended; check queued and indexing status." }
                else { "Sync engine failed or has pending work; check ordinary mem." }.into())
            }
            Ok(None) => None,
            Err(_) => Some("Sync worker status unavailable; ownership retained.".into()),
        }
    }
    pub fn paint(&self, owner: &LocalOwner, out: &mut impl Write, width: usize, height: usize) -> io::Result<()> {
        out.write_all(b"\x1b[H\x1b[2J\x1b[?25l")?;
        write!(out, "Memory | manual sync\r\n")?;
        let state = match self.lifecycle.state() { State::Stopping => "Stopping", _ => "Running" };
        write!(out, "{state}\r\n")?;
        if let Some(worker) = self.lifecycle.worker() {
            if let Some(data) = sync_monitor::activity(&owner.path, owner.identity)
                .filter(|d| d["pid"].as_u64() == Some(u64::from(worker.child.id()))) {
                let view = render_progress(&data, width < 72, true);
                for line in std::iter::once(view.phase_label).chain(view.metrics)
                    .flat_map(|s| crate::local_flow::wrap(&s, width))
                    .take(height.saturating_sub(4)) {
                    write!(out, "{line}\r\n")?;
                }
            }
        }
        write!(out, "\x1b[{height};1Hq/Esc hide; Ctrl-X stop")?;
        out.flush()
    }
}
