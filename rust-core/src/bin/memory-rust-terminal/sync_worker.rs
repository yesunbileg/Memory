//! Detached lifecycle increment for one explicit, already admitted manual sync.
//! The provider adapter and existing monitor own transport and rendering.
use std::{
    io,
    process::ExitStatus,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Binding {
    pub generation: u64,
    pub device: u64,
    pub inode: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Ticket {
    serial: u64,
    binding: Binding,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Admission {
    Reserved(Ticket),
    Rejoined(Ticket),
    Busy,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum State {
    Idle,
    Reserved,
    Running,
    Stopping,
}

// Implementations must own the exact spawned process, continuously drain its
// bounded output even while hidden, and signal its isolated process group.
// try_reap/force_reap must not report completion before cleanup is complete.
pub(super) trait Worker {
    fn request_stop(&mut self) -> io::Result<()>;
    fn force_stop(&mut self) -> io::Result<()>;
    fn try_reap(&mut self) -> io::Result<Option<ExitStatus>>;
    fn force_reap(&mut self);
}

struct Active<W> {
    ticket: Ticket,
    worker: Option<W>,
    visible: bool,
    stopping: Option<Instant>,
    escalated: bool,
}

#[derive(Debug)]
pub(super) struct Finished {
    pub ticket: Ticket,
    pub cancelled: bool,
    pub status: ExitStatus,
}

pub(super) struct Lifecycle<W: Worker> {
    next: u64,
    active: Option<Active<W>>,
    grace: Duration,
}

impl<W: Worker> Lifecycle<W> {
    pub fn new(grace: Duration) -> Self {
        Self {
            next: 0,
            active: None,
            grace,
        }
    }

    // A repeated /sync only rejoins, never starts a second provider.
    pub fn reserve(&mut self, binding: Binding) -> Admission {
        if let Some(active) = self.active.as_mut() {
            return if active.ticket.binding == binding {
                active.visible = true;
                Admission::Rejoined(active.ticket)
            } else {
                Admission::Busy
            };
        }
        let Some(serial) = self.next.checked_add(1) else {
            return Admission::Busy;
        };
        self.next = serial;
        let ticket = Ticket { serial, binding };
        self.active = Some(Active {
            ticket,
            worker: None,
            visible: true,
            stopping: None,
            escalated: false,
        });
        Admission::Reserved(ticket)
    }

    pub fn state(&self) -> State {
        match self.active.as_ref() {
            None => State::Idle,
            Some(a) if a.worker.is_none() => State::Reserved,
            Some(a) if a.stopping.is_some() => State::Stopping,
            Some(_) => State::Running,
        }
    }

    pub fn visible(&self) -> bool {
        self.active.as_ref().is_some_and(|a| a.visible)
    }

    pub fn ticket(&self) -> Option<Ticket> {
        self.active.as_ref().map(|a| a.ticket)
    }

    pub fn worker(&self) -> Option<&W> {
        self.active.as_ref().and_then(|a| a.worker.as_ref())
    }

    // `spawn` may return Err only when it proves no worker was created. An
    // ambiguous handoff must retain ownership and must never be retried here.
    pub fn start(
        &mut self,
        ticket: Ticket,
        current: Binding,
        spawn: impl FnOnce() -> io::Result<W>,
    ) -> io::Result<bool> {
        let Some(a) = self.active.as_mut() else {
            return Ok(false);
        };
        if a.ticket != ticket || ticket.binding != current || a.worker.is_some() {
            return Ok(false);
        }
        match spawn() {
            Ok(worker) => {
                a.worker = Some(worker);
                Ok(true)
            }
            Err(error) => {
                self.active = None;
                Err(error)
            }
        }
    }

    pub fn hide(&mut self, ticket: Ticket) -> bool {
        let Some(a) = self.active.as_mut() else {
            return false;
        };
        if a.ticket != ticket {
            return false;
        }
        a.visible = false;
        true
    }

    pub fn cancel(&mut self, ticket: Ticket, current: Binding, now: Instant) -> io::Result<bool> {
        let Some(a) = self.active.as_mut() else {
            return Ok(false);
        };
        if a.ticket != ticket || current != ticket.binding || a.stopping.is_some() {
            return Ok(false);
        }
        let Some(worker) = a.worker.as_mut() else {
            self.active = None; // reserved but never started
            return Ok(true);
        };
        // Fence before signalling. Even a signal error retains ownership.
        a.stopping = Some(now);
        worker.request_stop()?;
        Ok(true)
    }

    // Call on every event-loop tick, even when hidden. No automatic retry.
    pub fn tick(&mut self, now: Instant) -> io::Result<Option<Finished>> {
        let Some(a) = self.active.as_mut() else {
            return Ok(None);
        };
        let Some(worker) = a.worker.as_mut() else {
            return Ok(None);
        };
        if let Some(status) = worker.try_reap()? {
            let finished = Finished {
                ticket: a.ticket,
                cancelled: a.stopping.is_some(),
                status,
            };
            self.active = None;
            return Ok(Some(finished));
        }
        if a.stopping
            .is_some_and(|t| now.saturating_duration_since(t) >= self.grace)
            && !a.escalated
        {
            worker.force_stop()?;
            a.escalated = true;
        }
        Ok(None)
    }
}

impl<W: Worker> Drop for Lifecycle<W> {
    fn drop(&mut self) {
        if let Some(worker) = self.active.as_mut().and_then(|a| a.worker.as_mut()) {
            worker.force_reap();
        }
    }
}
