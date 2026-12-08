//! Bounded, provider-free lifecycle for the native local MCP adapter.
//!
//! The adapter owns JSON-RPC decoding, initialization, and stdout. It passes
//! only admitted local tool calls here; control messages never enter this queue.
//! A single reader orders admission/cancellation, a single result writer claims
//! deliveries, and a fixed number of workers call `run_worker`. The adapter's
//! existing exact request-ID type is the key; this module never parses an ID.

use std::{
    collections::{HashMap, VecDeque},
    hash::Hash,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
};

#[derive(Clone, Debug)]
pub(crate) struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    fn new() -> Self {
        Self(Arc::new(AtomicBool::new(false)))
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Admission {
    Accepted,
    Duplicate,
    Full,
    Closed,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Cancellation {
    Queued,
    Running,
    Ready,
    Ignored,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct WorkerPanic;

pub(crate) struct Delivery<K, R> {
    pub(crate) id: K,
    pub(crate) result: Result<R, WorkerPanic>,
}

struct Work<K, J> {
    id: K,
    job: J,
    token: CancelToken,
}

enum Entry<R> {
    Queued,
    Running(CancelToken),
    Ready(Result<R, WorkerPanic>),
    // Once claimed, cancellation cannot retract a committed delivery. Keep the
    // ID reserved until stdout has flushed, not merely until computation ends.
    Delivering,
}

struct State<K, J, R> {
    accepting: bool,
    aborted: bool,
    running: usize,
    entries: HashMap<K, Entry<R>>,
    queued: VecDeque<(K, J)>,
    ready: VecDeque<K>,
}

pub(crate) struct LocalScheduler<K, J, R> {
    worker_limit: usize,
    capacity: usize,
    state: Mutex<State<K, J, R>>,
    changed: Condvar,
}

impl<K: Clone + Eq + Hash, J, R> LocalScheduler<K, J, R> {
    pub(crate) fn new(worker_limit: usize, capacity: usize) -> Self {
        assert!(worker_limit > 0 && capacity >= worker_limit);
        Self {
            worker_limit,
            capacity,
            state: Mutex::new(State {
                accepting: true,
                aborted: false,
                running: 0,
                entries: HashMap::new(),
                queued: VecDeque::new(),
                ready: VecDeque::new(),
            }),
            changed: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State<K, J, R>> {
        self.state.lock().expect("local MCP scheduler poisoned")
    }

    fn wait<'a>(&self, state: MutexGuard<'a, State<K, J, R>>) -> MutexGuard<'a, State<K, J, R>> {
        self.changed
            .wait(state)
            .expect("local MCP scheduler poisoned")
    }

    /// The capacity includes queued, running (even when cancelled), ready,
    /// and claimed-but-not-flushed calls. No unbounded completion channel.
    /// Saturation never blocks the reader from processing ping/cancel/EOF.
    pub(crate) fn admit(&self, id: K, job: J) -> Admission {
        let mut state = self.lock();
        if !state.accepting {
            return Admission::Closed;
        }
        if state.entries.contains_key(&id) {
            return Admission::Duplicate;
        }
        if state.entries.len() == self.capacity {
            return Admission::Full;
        }
        state.entries.insert(id.clone(), Entry::Queued);
        state.queued.push_back((id, job));
        self.changed.notify_all();
        Admission::Accepted
    }

    /// Also check IDs of immediate/control requests against outstanding calls.
    pub(crate) fn contains(&self, id: &K) -> bool {
        self.lock().entries.contains_key(id)
    }

    /// A cancellation is never itself a response. Queued/ready work is removed;
    /// running work is signalled and its result discarded. Its slot and ID stay
    /// reserved until it actually returns, preventing unbounded zombie work.
    pub(crate) fn cancel(&self, id: &K) -> Cancellation {
        let mut state = self.lock();
        let outcome = match state.entries.get(id) {
            Some(Entry::Queued) => Cancellation::Queued,
            Some(Entry::Running(token)) if !token.is_cancelled() => {
                token.cancel();
                Cancellation::Running
            }
            Some(Entry::Ready(_)) => Cancellation::Ready,
            _ => Cancellation::Ignored,
        };
        match outcome {
            Cancellation::Queued => {
                state.queued.retain(|(key, _)| key != id);
                state.entries.remove(id);
            }
            Cancellation::Ready => {
                state.ready.retain(|key| key != id);
                state.entries.remove(id);
            }
            _ => {}
        }
        self.changed.notify_all();
        outcome
    }

    fn take_job(&self) -> Option<Work<K, J>> {
        let mut state = self.lock();
        loop {
            if state.aborted || (!state.accepting && state.queued.is_empty()) {
                return None;
            }
            if state.running < self.worker_limit {
                if let Some((id, job)) = state.queued.pop_front() {
                    let token = CancelToken::new();
                    *state.entries.get_mut(&id).expect("queued entry") =
                        Entry::Running(token.clone());
                    state.running += 1;
                    return Some(Work { id, job, token });
                }
            }
            state = self.wait(state);
        }
    }

    fn complete(&self, id: K, token: CancelToken, result: Option<Result<R, WorkerPanic>>) {
        let mut state = self.lock();
        // Work is private, consumed once, and never releases its reservation
        // before completion. Check the exact token as an additional fence.
        assert!(
            matches!(state.entries.get(&id), Some(Entry::Running(current))
            if Arc::ptr_eq(&current.0, &token.0))
        );
        state.running -= 1;
        if state.aborted || token.is_cancelled() {
            state.entries.remove(&id);
        } else {
            *state.entries.get_mut(&id).expect("running entry") =
                Entry::Ready(result.expect("uncancelled work must return"));
            state.ready.push_back(id);
        }
        self.changed.notify_all();
    }

    /// Invoke from a fixed-size pool. No archive access or callback runs under
    /// the scheduler lock. Cancellation is cooperative, not thread termination.
    /// A synchronous local read may finish later; it can never emit a result
    /// after cancellation wins. Panic recovery is only for unwind builds.
    pub(crate) fn run_worker(&self, mut execute: impl FnMut(J, &CancelToken) -> R) {
        while let Some(Work { id, job, token }) = self.take_job() {
            let result = if token.is_cancelled() {
                None
            } else {
                Some(
                    catch_unwind(AssertUnwindSafe(|| execute(job, &token)))
                        .map_err(|_| WorkerPanic),
                )
            };
            self.complete(id, token, result);
        }
    }

    fn claim(state: &mut State<K, J, R>) -> Option<Delivery<K, R>> {
        if state.aborted {
            return None;
        }
        let id = state.ready.pop_front()?;
        let entry = state.entries.get_mut(&id).expect("ready entry");
        let Entry::Ready(result) = std::mem::replace(entry, Entry::Delivering) else {
            unreachable!("ready queue and entries diverged");
        };
        Some(Delivery { id, result })
    }

    /// Call only from the result writer. Claim is the linearization point for
    /// cancellation versus delivery. Serialize/flush outside the scheduler lock.
    pub(crate) fn wait_ready(&self) -> Option<Delivery<K, R>> {
        let mut state = self.lock();
        loop {
            if let Some(delivery) = Self::claim(&mut state) {
                return Some(delivery);
            }
            if state.aborted || (!state.accepting && state.entries.is_empty()) {
                return None;
            }
            state = self.wait(state);
        }
    }

    /// Ack only after successful flush; on writer error call abort instead.
    /// The single writer must ack each claimed delivery before claiming another.
    pub(crate) fn finish_delivery(&self, id: &K) -> bool {
        let mut state = self.lock();
        if !matches!(state.entries.get(id), Some(Entry::Delivering)) {
            return false;
        }
        state.entries.remove(id);
        self.changed.notify_all();
        true
    }

    /// Clean EOF: stop admission, drain already accepted calls, then let all
    /// workers and the result writer exit. The transport owner joins them.
    pub(crate) fn finish_input(&self) {
        self.lock().accepting = false;
        self.changed.notify_all();
    }

    /// Fatal framing/transport failure: discard undelivered work, signal running
    /// calls, and wake all waiters. A delivery already claimed cannot be revoked.
    pub(crate) fn abort(&self) {
        let mut state = self.lock();
        state.accepting = false;
        state.aborted = true;
        state.queued.clear();
        state.ready.clear();
        state.entries.retain(|_, entry| match entry {
            Entry::Running(token) => {
                token.cancel();
                true
            }
            _ => false,
        });
        self.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, thread, time::Duration};

    type Scheduler = LocalScheduler<&'static str, u32, u32>;

    fn claim(s: &Scheduler) -> Option<Delivery<&'static str, u32>> {
        LocalScheduler::claim(&mut s.lock())
    }

    fn complete(s: &Scheduler, w: Work<&'static str, u32>) {
        s.complete(w.id, w.token, Some(Ok(w.job)));
    }

    #[test]
    fn capacity_includes_running_ready_and_claimed_until_flush() {
        let s = Scheduler::new(1, 2);
        assert_eq!(s.admit("a", 1), Admission::Accepted);
        let a = s.take_job().unwrap();
        assert_eq!(s.admit("b", 2), Admission::Accepted);
        assert_eq!(s.admit("c", 3), Admission::Full);
        assert_eq!(s.admit("a", 9), Admission::Duplicate);
        complete(&s, a);
        assert_eq!(s.admit("c", 3), Admission::Full);
        let d = claim(&s).unwrap();
        assert_eq!((d.id, d.result), ("a", Ok(1)));
        assert!(s.contains(&"a"));
        assert_eq!(s.admit("c", 3), Admission::Full);
        assert_eq!(s.cancel(&"a"), Cancellation::Ignored);
        assert!(s.finish_delivery(&"a"));
        assert!(!s.finish_delivery(&"a"));
        assert_eq!(s.admit("c", 3), Admission::Accepted);
    }

    #[test]
    fn queued_cancel_frees_slot_and_never_dispatches() {
        let s = Scheduler::new(1, 2);
        assert_eq!(s.admit("cancel", 1), Admission::Accepted);
        assert_eq!(s.admit("keep", 2), Admission::Accepted);
        assert_eq!(s.cancel(&"cancel"), Cancellation::Queued);
        assert_eq!(s.cancel(&"cancel"), Cancellation::Ignored);
        assert_eq!(s.admit("new", 3), Admission::Accepted);
        let w = s.take_job().unwrap();
        assert_eq!(w.id, "keep");
        complete(&s, w);
        assert_eq!(claim(&s).unwrap().id, "keep");
        assert!(s.finish_delivery(&"keep"));
        let w = s.take_job().unwrap();
        assert_eq!(w.id, "new");
        complete(&s, w);
        assert_eq!(claim(&s).unwrap().id, "new");
        assert!(s.finish_delivery(&"new"));
        assert!(claim(&s).is_none());
    }

    #[test]
    fn running_cancel_retains_reservation_and_suppresses_late_completion() {
        let s = Scheduler::new(1, 1);
        assert_eq!(s.admit("a", 1), Admission::Accepted);
        let w = s.take_job().unwrap();
        assert!(!w.token.is_cancelled());
        assert_eq!(s.cancel(&"a"), Cancellation::Running);
        assert!(w.token.is_cancelled());
        assert_eq!(s.cancel(&"a"), Cancellation::Ignored);
        assert_eq!(s.admit("a", 2), Admission::Duplicate);
        assert_eq!(s.admit("b", 2), Admission::Full);
        complete(&s, w);
        assert!(claim(&s).is_none());
        assert!(!s.contains(&"a"));
        assert_eq!(s.admit("a", 2), Admission::Accepted);
        complete(&s, s.take_job().unwrap());
        let d = claim(&s).unwrap();
        assert_eq!((d.id, d.result), ("a", Ok(2)));
        assert!(s.finish_delivery(&"a"));
        assert!(claim(&s).is_none());
    }

    #[test]
    fn ready_cancel_wins_before_writer_claim() {
        let s = Scheduler::new(1, 1);
        assert_eq!(s.admit("a", 1), Admission::Accepted);
        complete(&s, s.take_job().unwrap());
        assert_eq!(s.cancel(&"a"), Cancellation::Ready);
        assert!(claim(&s).is_none());
        assert_eq!(s.admit("b", 2), Admission::Accepted);
    }

    #[test]
    fn keys_remain_typed_and_exact_without_numeric_conversion() {
        #[derive(Clone, Debug, Eq, PartialEq, Hash)]
        enum Id {
            Integer(&'static str),
            Text(&'static str),
        }
        let keys = [
            Id::Integer("184467440737095516170000000000001"),
            Id::Integer("184467440737095516170000000000002"),
            Id::Text("184467440737095516170000000000001"),
            Id::Text("Монгол🙂"),
        ];
        let s = LocalScheduler::new(1, keys.len());
        for (i, id) in keys.iter().enumerate() {
            assert_eq!(s.admit(id.clone(), i), Admission::Accepted);
        }
        assert_eq!(s.cancel(&keys[0]), Cancellation::Queued);
        s.finish_input();
        s.run_worker(|i, _| i);
        for (i, id) in keys.iter().enumerate().skip(1) {
            let d = s.wait_ready().unwrap();
            assert_eq!(&d.id, id);
            assert_eq!(d.result, Ok(i));
            assert!(s.finish_delivery(id));
        }
        assert!(s.wait_ready().is_none());
    }

    #[test]
    fn clean_eof_drains_and_closes_admission() {
        let s = Scheduler::new(1, 2);
        assert_eq!(s.admit("a", 1), Admission::Accepted);
        assert_eq!(s.admit("b", 2), Admission::Accepted);
        s.finish_input();
        assert_eq!(s.admit("c", 3), Admission::Closed);
        s.run_worker(|n, _| n * 2);
        for (id, n) in [("a", 2), ("b", 4)] {
            let d = s.wait_ready().unwrap();
            assert_eq!((d.id, d.result), (id, Ok(n)));
            assert!(s.finish_delivery(&id));
        }
        assert!(s.wait_ready().is_none());
        assert!(s.take_job().is_none());
    }

    #[test]
    fn abort_drops_ready_and_queued_signals_running_and_ignores_late_result() {
        let s = Scheduler::new(1, 3);
        assert_eq!(s.admit("ready", 1), Admission::Accepted);
        complete(&s, s.take_job().unwrap());
        assert_eq!(s.admit("running", 2), Admission::Accepted);
        let w = s.take_job().unwrap();
        assert_eq!(s.admit("queued", 3), Admission::Accepted);
        s.abort();
        assert!(w.token.is_cancelled());
        assert!(!s.contains(&"ready"));
        assert!(!s.contains(&"queued"));
        assert!(s.contains(&"running"));
        assert_eq!(s.admit("new", 4), Admission::Closed);
        assert!(s.wait_ready().is_none());
        assert!(s.take_job().is_none());
        complete(&s, w);
        assert!(!s.contains(&"running"));
    }

    #[test]
    fn worker_panic_does_not_leak_slot_or_stop_pool() {
        let s = Scheduler::new(1, 2);
        assert_eq!(s.admit("a", 1), Admission::Accepted);
        assert_eq!(s.admit("b", 2), Admission::Accepted);
        s.finish_input();
        s.run_worker(|n, _| if n == 1 { panic!("synthetic") } else { n });
        let a = s.wait_ready().unwrap();
        assert_eq!((a.id, a.result), ("a", Err(WorkerPanic)));
        assert!(s.finish_delivery(&"a"));
        let b = s.wait_ready().unwrap();
        assert_eq!((b.id, b.result), ("b", Ok(2)));
        assert!(s.finish_delivery(&"b"));
        assert!(s.wait_ready().is_none());
    }

    #[test]
    fn two_workers_overlap_and_cancelled_worker_cannot_be_replaced_early() {
        let s = Arc::new(LocalScheduler::new(2, 3));
        let (started_tx, started_rx) = mpsc::channel();
        let mut handles = Vec::new();
        // Intentionally provide a third caller: the scheduler itself enforces
        // the execution limit independently of the transport's pool size.
        for _ in 0..3 {
            let s = Arc::clone(&s);
            let started = started_tx.clone();
            handles.push(thread::spawn(move || {
                s.run_worker(|(id, release): (&'static str, mpsc::Receiver<()>), token| {
                    started.send(id).unwrap();
                    release.recv_timeout(Duration::from_secs(5)).unwrap();
                    (id, token.is_cancelled())
                });
            }));
        }
        let (a, ar) = mpsc::channel();
        let (b, br) = mpsc::channel();
        let (c, cr) = mpsc::channel();
        assert_eq!(s.admit("a", ("a", ar)), Admission::Accepted);
        assert_eq!(s.admit("b", ("b", br)), Admission::Accepted);
        let mut first = [
            started_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            started_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        ];
        first.sort_unstable();
        assert_eq!(first, ["a", "b"]);
        assert_eq!(s.admit("c", ("c", cr)), Admission::Accepted);
        assert_eq!(s.cancel(&"a"), Cancellation::Running);
        // Both workers are held by test gates, so no third call can start.
        assert_eq!(s.lock().running, 2);
        assert!(started_rx.try_recv().is_err());
        b.send(()).unwrap();
        assert_eq!(
            started_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            "c"
        );
        let d = s.wait_ready().unwrap();
        assert_eq!((d.id, d.result), ("b", Ok(("b", false))));
        assert!(s.finish_delivery(&"b"));
        c.send(()).unwrap();
        a.send(()).unwrap();
        s.finish_input();
        let d = s.wait_ready().unwrap();
        assert_eq!((d.id, d.result), ("c", Ok(("c", false))));
        assert!(s.finish_delivery(&"c"));
        assert!(s.wait_ready().is_none());
        for handle in handles {
            handle.join().unwrap();
        }
    }
}
