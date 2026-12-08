// One Rust owner of the existing Node/Playwright worker's local transport.
// Authorization, browser state, and provider I/O stay in the browser adapter.
use std::{
    ffi::OsString,
    fs::File,
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::process::CommandExt,
    path::Path,
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
    thread,
    time::{Duration, Instant},
};

use serde::Deserialize;
use serde_json::value::RawValue;

use rustix::process::{
    Pid, Signal, WaitId, WaitIdOptions, getpid, getppid, kill_process_group,
    set_parent_process_death_signal, waitid,
};

const START: Duration = Duration::from_secs(20);
const OPERATION: Duration = Duration::from_secs(75);
const POLL: Duration = Duration::from_millis(20);
const CLOSE: Duration = Duration::from_secs(4);
const RESPONSE_LIMIT: usize = 64 * 1024;
const PATH_LIMIT: usize = 4096;
const CHILD_PATH_LIMIT: usize = 4096; // Keep the full framed request within Linux PIPE_BUF.
const RESULT: &[u8] = b"AI_MEMORY_DOCS_RESULT=";

enum Event {
    Parent(Option<Vec<u8>>),
    Worker(Option<Vec<u8>>),
}

fn read_frame(read: &mut impl BufRead, cap: usize) -> io::Result<Option<Vec<u8>>> {
    let mut frame = Vec::new();
    loop {
        let part = read.fill_buf()?;
        if part.is_empty() {
            return Ok(None); // EOF or incomplete frame is never a reply.
        }
        let end = part.iter().position(|byte| *byte == b'\n');
        let length = end.map_or(part.len(), |index| index + 1);
        if frame.len() + length > cap {
            return Err(io::ErrorKind::InvalidData.into());
        }
        frame.extend_from_slice(&part[..length]);
        read.consume(length);
        if end.is_some() {
            return Ok(Some(frame));
        }
    }
}

fn pump(
    mut reader: impl BufRead,
    cap: usize,
    wrap: fn(Option<Vec<u8>>) -> Event,
    out: SyncSender<Event>,
) {
    loop {
        let next = read_frame(&mut reader, cap).ok().flatten();
        let eof = next.is_none();
        if out.send(wrap(next)).is_err() || eof {
            break;
        }
    }
}

fn output(out: &mut impl Write, frame: &[u8]) -> Option<()> {
    out.write_all(frame).ok()?;
    out.flush().ok()
}

struct Worker {
    child: Child,
    stdin: Option<ChildStdin>,
}

impl Worker {
    fn group(&self) -> Option<Pid> {
        Pid::from_raw(self.child.id().try_into().ok()?)
    }

    fn exit_pending(&self) -> rustix::io::Result<bool> {
        let group = self.group().ok_or(rustix::io::Errno::CHILD)?;
        loop {
            match waitid(
                WaitId::Pid(group),
                WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
            ) {
                Ok(status) => return Ok(status.is_some()),
                Err(rustix::io::Errno::INTR) => {}
                Err(error) => return Err(error),
            }
        }
    }

    fn event(
        &self,
        rx: &Receiver<Event>,
        timeout: Option<Duration>,
    ) -> Result<Event, RecvTimeoutError> {
        let end = timeout.map(|duration| Instant::now() + duration);
        loop {
            let tick = end.map_or(POLL, |end| {
                POLL.min(end.saturating_duration_since(Instant::now()))
            });
            match rx.recv_timeout(tick) {
                Err(RecvTimeoutError::Timeout) => {
                    if self
                        .exit_pending()
                        .map_err(|_| RecvTimeoutError::Disconnected)?
                    {
                        // A descendant can keep the pipe open after its leader
                        // exits. Check the leader even without a stdout EOF.
                        return rx.try_recv().or(Ok(Event::Worker(None)));
                    }
                    if end.is_some_and(|end| Instant::now() >= end) {
                        return Err(RecvTimeoutError::Timeout);
                    }
                }
                event => return event,
            }
        }
    }

    fn wait_for_exit(&self, cap: Duration) -> rustix::io::Result<bool> {
        let end = Instant::now() + cap;
        loop {
            if self.exit_pending()? {
                return Ok(true);
            }
            if Instant::now() >= end {
                return Ok(false);
            }
            thread::sleep(POLL);
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let Some(group) = self.group() else { return };
        match self.wait_for_exit(CLOSE) {
            Ok(true) => {}
            Ok(false) => {
                let _ = kill_process_group(group, Signal::TERM);
                if self.wait_for_exit(CLOSE).is_err() {
                    return;
                }
            }
            Err(_) => return, // Never signal if child ownership cannot be established.
        }
        // WNOWAIT and the default (not auto-reaping) SIGCHLD disposition
        // reserve the direct child's PID until wait below. The process group
        // may still contain helpers even after its Node leader has exited.
        let _ = kill_process_group(group, Signal::KILL);
        let _ = self.child.wait();
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Response<'a> {
    id: &'a str,
    #[serde(borrow)]
    result: &'a RawValue,
}

fn reply(frame: &[u8], id: &str) -> Option<Vec<u8>> {
    let response: Response<'_> = serde_json::from_slice(frame).ok()?;
    let json = response.result.get();
    if response.id != id || !json.starts_with('{') || json.as_bytes().contains(&b'\n') {
        return None;
    }
    let mut out = RESULT.to_vec();
    out.extend_from_slice(json.as_bytes());
    out.push(b'\n');
    Some(out)
}

pub(super) fn run(node: &OsString, args: &[OsString], mut out: impl Write) -> Option<()> {
    if args.len() != 4
        || !Path::new(node).is_absolute()
        || args.iter().any(|arg| !Path::new(arg).is_absolute())
    {
        return output(&mut out, b"unavailable\n");
    }

    let mut channel = [0; 16];
    File::open("/dev/urandom")
        .ok()?
        .read_exact(&mut channel)
        .ok()?;
    let channel = u128::from_ne_bytes(channel);
    let mut sequence = 0_u64;
    // This dedicated executable mode has not started any threads or children.
    // Preserve zombies until wait(2), even if the launcher ignored SIGCHLD.
    // No handler runs or calls into Rust, and this signal state is process-local.
    unsafe {
        rustix::runtime::kernel_sigaction(Signal::CHILD, Some(Default::default())).ok()?;
    }
    let owner = getpid();
    let mut command = Command::new(node);
    command
        .args(args)
        .arg("--correlated-v1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0);
    // Linux prctl + getppid only: no allocation or lock in this post-fork callback.
    // Child cannot survive a supervisor killed before explicit cleanup.
    unsafe {
        command.pre_exec(move || {
            set_parent_process_death_signal(Some(Signal::KILL))?;
            if getppid() != Some(owner) {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            Ok(())
        });
    }
    let Ok(mut child) = command.spawn() else {
        return output(&mut out, b"unavailable\n");
    };
    let read_child = child.stdout.take();
    let mut worker = Worker {
        stdin: child.stdin.take(),
        child,
    };
    let (tx, rx) = mpsc::sync_channel(2);
    let tx_child = tx.clone();
    thread::Builder::new()
        .spawn(move || {
            if let Some(read_child) = read_child {
                pump(
                    BufReader::new(read_child),
                    RESPONSE_LIMIT,
                    Event::Worker,
                    tx_child,
                );
            }
        })
        .ok()?;
    thread::Builder::new()
        .spawn(move || {
            pump(io::stdin().lock(), PATH_LIMIT, Event::Parent, tx);
        })
        .ok()?;

    match worker.event(&rx, Some(START)) {
        Ok(Event::Worker(Some(frame))) if frame == b"ready-correlated-v1\n" => {
            output(&mut out, b"ready\n")?;
        }
        Ok(Event::Worker(Some(frame))) if frame == b"auth_required\n" => {
            return output(&mut out, &frame);
        }
        Ok(Event::Parent(None)) => return Some(()),
        _ => return output(&mut out, b"unavailable\n"),
    }

    loop {
        let frame = match worker.event(&rx, None).ok()? {
            Event::Parent(Some(frame)) => frame,
            Event::Parent(None) | Event::Worker(None) => return Some(()),
            Event::Worker(Some(_)) => return output(&mut out, b"channel_fault\n"),
        };
        // One absolute script path, never a path with embedded CR/NUL or a
        // command line. The browser driver still owns loading its script.
        if frame.first() != Some(&b'/') || frame.contains(&b'\r') || frame.contains(&0) {
            return output(&mut out, b"channel_fault\n");
        }
        let Some(path) = frame
            .strip_suffix(b"\n")
            .and_then(|path| std::str::from_utf8(path).ok())
        else {
            return output(&mut out, b"channel_fault\n");
        };
        let id = format!("{channel:032x}{sequence:016x}");
        sequence = sequence.checked_add(1)?;
        let mut request = serde_json::to_vec(&serde_json::json!({"id": id, "path": path})).ok()?;
        request.push(b'\n');
        if request.len() > CHILD_PATH_LIMIT {
            return output(&mut out, b"channel_fault\n");
        }
        let stdin = worker.stdin.as_mut()?;
        if stdin
            .write_all(&request)
            .and_then(|_| stdin.flush())
            .is_err()
        {
            return output(&mut out, b"channel_fault\n");
        }
        match worker.event(&rx, Some(OPERATION)) {
            Ok(Event::Worker(Some(line))) => match reply(&line, &id) {
                Some(result) => output(&mut out, &result)?,
                None => return output(&mut out, b"channel_fault\n"),
            },
            Ok(Event::Parent(None)) => return Some(()),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                return output(&mut out, b"channel_timeout\n");
            }
            _ => return output(&mut out, b"channel_fault\n"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{read_frame, reply};
    use std::io::{BufReader, Cursor};

    #[test]
    fn frames_are_bounded_and_must_be_complete() {
        let mut input = BufReader::with_capacity(2, Cursor::new(b"abc\n123456789\n"));
        assert_eq!(read_frame(&mut input, 4).unwrap(), Some(b"abc\n".to_vec()));
        assert!(read_frame(&mut input, 4).is_err());
        assert!(
            read_frame(&mut Cursor::new(b"partial"), 10)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            reply(br#"{"id":"a","result":{"status":"ready"}}"#, "a"),
            Some(b"AI_MEMORY_DOCS_RESULT={\"status\":\"ready\"}\n".to_vec())
        );
        assert!(reply(br#"{"id":"a","result":{"status":"ready"}}"#, "b").is_none());
        assert!(reply(br#"{"id":"a","result":[]}"#, "a").is_none());
        assert!(reply(b"private diagnostic\n", "a").is_none());
    }
}
