//! Read-only observer of the Linux publisher's existing local activity record.
use memory_rust_catalog::tui_progress::render_progress;
use rustix::{
    fs::{Mode, OFlags, major, minor, open},
    termios::tcgetwinsize,
};
use serde_json::Value;
use std::{
    ffi::OsString,
    fs::{self, File},
    io::{self, IsTerminal, Read, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::mpsc::{RecvTimeoutError, sync_channel},
    thread,
    time::Duration,
};

const MAX_RECORD: u64 = 4096;
const MAX_PROCESS_FILES: usize = 256;
const METRIC_LIMIT: u64 = 1 << 53;
const NO_SYNC: &str = "No verified active sync.";

fn companion(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path);
    name.push(suffix);
    PathBuf::from(name)
}

fn open_regular(path: &Path) -> Option<File> {
    let file = File::from(
        open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .ok()?,
    );
    file.metadata().ok()?.is_file().then_some(file)
}

fn file_identity(file: &File) -> Option<(u64, u64)> {
    let metadata = file.metadata().ok()?;
    Some((metadata.dev(), metadata.ino()))
}

fn matches_archive(path: &Path, expected: (u64, u64)) -> bool {
    open_regular(path).and_then(|file| file_identity(&file)) == Some(expected)
}

fn read_small(file: File) -> Option<String> {
    let mut bytes = Vec::new();
    file.take(MAX_RECORD + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_RECORD {
        return None;
    }
    String::from_utf8(bytes).ok()
}

fn process_start(pid: u32) -> Option<String> {
    let stat = read_small(File::open(format!("/proc/{pid}/stat")).ok()?)?;
    let (_, fields) = stat.rsplit_once(')')?;
    let mut fields = fields.split_whitespace();
    if matches!(fields.next()?, "Z" | "X") {
        return None;
    }
    Some(fields.nth(18)?.to_owned())
}

fn owns_lock(pid: u32, lock: &File) -> Option<()> {
    let meta = lock.metadata().ok()?;
    let (dev, inode) = (meta.dev(), meta.ino());
    // Unlike mere lock contention, this ties the lock to the reported process
    // and to the actual archive lock inode. Unreadable process data fails closed.
    for entry in fs::read_dir(format!("/proc/{pid}/fdinfo"))
        .ok()?
        .take(MAX_PROCESS_FILES)
        .flatten()
    {
        let Some(info) = File::open(entry.path()).ok().and_then(read_small) else {
            continue;
        };
        if info.lines().any(|line| {
            let fields: Vec<_> = line.split_whitespace().collect();
            let [
                "lock:",
                _,
                "FLOCK",
                "ADVISORY",
                "WRITE",
                owner,
                device,
                "0",
                "EOF",
            ] = fields[..]
            else {
                return false;
            };
            let mut fields = device.split(':');
            let Some((device_major, device_minor, device_inode)) = fields
                .next()
                .zip(fields.next())
                .zip(fields.next())
                .map(|((a, b), c)| (a, b, c))
            else {
                return false;
            };
            owner.parse::<u32>().ok() == Some(pid)
                && u32::from_str_radix(device_major, 16).ok() == Some(major(dev))
                && u32::from_str_radix(device_minor, 16).ok() == Some(minor(dev))
                && device_inode.parse::<u64>().ok() == Some(inode)
        }) {
            return Some(());
        }
    }
    None
}

// Mirror the publisher/Python observer's progress_fields contract. A valid
// archive and process do not establish that every optional metric is valid.
fn filter_progress_fields(data: &mut serde_json::Map<String, Value>) {
    let bounded = |key: &str| {
        data.get(key)?
            .as_u64()
            .filter(|&value| value < METRIC_LIMIT)
    };
    let batch = bounded("batch_id");
    let processed = bounded("tasks_processed");
    let total = bounded("tasks_total");
    let completed = bounded("tasks_completed");
    let batch_valid = matches!(
        (batch, processed, total),
        (Some(batch), Some(processed), Some(total)) if batch > 0 && total > 0 && processed <= total
    );
    if !batch_valid {
        for key in ["batch_id", "tasks_processed", "tasks_total"] {
            data.remove(key);
        }
    }
    if !batch_valid || !matches!((completed, processed), (Some(c), Some(p)) if c <= p) {
        data.remove("tasks_completed");
    }
    for (amount, seconds) in [
        ("upload_bytes_acknowledged", "upload_seconds"),
        ("docs_write_bytes_acknowledged", "docs_write_seconds"),
    ] {
        let size_ok = data
            .get(amount)
            .and_then(Value::as_u64)
            .is_some_and(|value| (1..METRIC_LIMIT).contains(&value));
        let duration_ok = data
            .get(seconds)
            .and_then(Value::as_f64)
            .is_some_and(|value| (0.0..METRIC_LIMIT as f64).contains(&value));
        if !size_ok || !duration_ok {
            data.remove(amount);
            data.remove(seconds);
        }
    }
}

pub(super) fn is_live_child(pid: u32, worker: u32) -> bool {
    let Some(stat) = File::open(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(read_small)
    else {
        return false;
    };
    let Some((_, fields)) = stat.rsplit_once(')') else {
        return false;
    };
    let mut fields = fields.split_ascii_whitespace();
    !matches!(fields.next(), None | Some("Z" | "X"))
        && fields.next().and_then(|field| field.parse().ok()) == Some(worker)
}

pub(super) fn worker_owns(path: &Path, archive: (u64, u64), pid: u32) -> Option<()> {
    let start = process_start(pid)?;
    let lock_path = companion(path, ".sync.lock");
    let lock = open_regular(&lock_path)?;
    let lock_identity = file_identity(&lock)?;
    owns_lock(pid, &lock)?;
    (matches_archive(path, archive)
        && matches_archive(&lock_path, lock_identity)
        && process_start(pid).as_deref() == Some(start.as_str()))
    .then_some(())
}

pub(super) fn activity(path: &Path, archive: (u64, u64)) -> Option<Value> {
    if !matches_archive(path, archive) {
        return None;
    }
    let lock_path = companion(path, ".sync.lock");
    let lock = open_regular(&lock_path)?;
    let lock_identity = file_identity(&lock)?;
    let text = read_small(open_regular(&companion(path, ".sync-progress.json"))?)?;
    let mut data: Value = serde_json::from_str(&text).ok()?;
    if (
        data["archive_device"].as_u64()?,
        data["archive_inode"].as_u64()?,
    ) != archive
    {
        return None;
    }
    let pid = u32::try_from(data["pid"].as_u64()?).ok()?;
    let start = data["process_start"].as_str()?;
    if !matches!(
        data["phase"].as_str()?,
        "prepare" | "reconcile" | "upload" | "readiness" | "cleanup"
    ) || !data["started_at"].as_f64()?.is_finite()
        || data["updated_at"].as_f64()? < data["started_at"].as_f64()?
        || process_start(pid).as_deref() != Some(start)
    {
        return None;
    }
    owns_lock(pid, &lock)?;
    // Do not show the old worker's telemetry after either name is rebound.
    // The prompt still owns that process and can cancel it independently.
    if process_start(pid).as_deref() != Some(start)
        || !matches_archive(path, archive)
        || !matches_archive(&lock_path, lock_identity)
    {
        return None;
    }
    filter_progress_fields(data.as_object_mut()?);
    Some(data)
}

fn display(path: &Path, archive: (u64, u64), width: usize) -> Vec<String> {
    let Some(data) = activity(path, archive) else {
        return vec![NO_SYNC.into()];
    };
    let view = render_progress(&data, width < 72, true);
    std::iter::once(view.phase_label)
        .chain(view.metrics)
        .collect()
}

fn show_line(out: &mut impl Write, line: &str, width: usize) -> io::Result<()> {
    // Output is made only of fixed phrases, digits, separators and Cyrillic.
    // Do not rely on the terminal to wrap long 64-bit metrics.
    let mut col = 0;
    for word in line.split_whitespace() {
        let len = word.chars().count();
        if col > 0 {
            if col + 1 + len > width {
                writeln!(out)?;
                col = 0;
            } else {
                write!(out, " ")?;
                col += 1;
            }
        }
        write!(out, "{word}")?;
        col += len;
    }
    writeln!(out)
}

fn width(out: impl std::os::fd::AsFd) -> usize {
    tcgetwinsize(out)
        .map(|size| usize::from(size.ws_col))
        .ok()
        .filter(|value| *value > 0)
        .unwrap_or(80)
        .clamp(32, 120)
}

pub fn watch(path: &Path) -> Result<(), &'static str> {
    let path = fs::canonicalize(path).map_err(|_| "archive_unavailable")?;
    // Holding the original file descriptor prevents inode reuse while this
    // monitor is open. It neither opens SQLite nor acquires the sync lock.
    let archive = open_regular(&path).ok_or("archive_unavailable")?;
    let expected = file_identity(&archive).ok_or("archive_unavailable")?;
    let stdin = io::stdin();
    let stdout = io::stdout();
    if !stdin.is_terminal() || !stdout.is_terminal() {
        return Err("terminal_required");
    }

    let (send, receive) = sync_channel(2);
    thread::spawn(move || {
        let mut stdin = stdin.lock();
        let mut command = None;
        let mut bytes = [0; 64];
        while let Ok(n @ 1..) = stdin.read(&mut bytes) {
            for &byte in &bytes[..n] {
                if byte == b'\n' {
                    if let Some(b'r' | b'q') = command {
                        let command = command.take().unwrap_or_default();
                        if send.send(command).is_err() || command == b'q' {
                            return;
                        }
                    }
                    command = None;
                } else {
                    command = Some(if command.is_none() { byte } else { 0 });
                }
            }
        }
    });

    let mut out = stdout.lock();
    let mut previous = None;
    let mut refresh = true;
    writeln!(out, "Memory | sync monitor").map_err(|_| "output_unavailable")?;
    let initial_width = width(&out);
    show_line(
        &mut out,
        "r + Enter: refresh; q + Enter: close",
        initial_width,
    )
    .map_err(|_| "output_unavailable")?;
    loop {
        let width = width(&out);
        let current = matches_archive(&path, expected).then(|| display(&path, expected, width));
        let Some(current) = current.filter(|_| matches_archive(&path, expected)) else {
            show_line(&mut out, "Archive changed. Sync was not stopped.", width)
                .and_then(|_| out.flush())
                .map_err(|_| "output_unavailable")?;
            return Ok(());
        };
        if refresh || previous.as_ref().map(|(w, lines)| (*w, lines)) != Some((width, &current)) {
            writeln!(out).map_err(|_| "output_unavailable")?;
            for line in &current {
                show_line(&mut out, line, width).map_err(|_| "output_unavailable")?;
            }
            out.flush().map_err(|_| "output_unavailable")?;
            previous = Some((width, current));
        }
        match receive.recv_timeout(Duration::from_millis(750)) {
            Ok(b'q') | Err(RecvTimeoutError::Disconnected) => {
                show_line(&mut out, "Monitor closed. Sync was not stopped.", width)
                    .map_err(|_| "output_unavailable")?;
                return Ok(());
            }
            Ok(b'r') => refresh = true,
            _ => refresh = false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::fs::{FlockOperation, flock};
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn monitor_withholds_living_workers_sidecar_after_same_name_archive_replacement() {
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let folder = std::env::temp_dir().join(format!(
            "memory-monitor-test-{}-{suffix}",
            std::process::id()
        ));
        fs::create_dir(&folder).unwrap();
        let path = folder.join("synthetic.sqlite");
        fs::write(&path, b"synthetic").unwrap();
        let archive = open_regular(&path).and_then(|f| file_identity(&f)).unwrap();
        let lock = File::create(companion(&path, ".sync.lock")).unwrap();
        flock(&lock, FlockOperation::NonBlockingLockExclusive).unwrap();
        let pid = std::process::id();
        fs::write(
            companion(&path, ".sync-progress.json"),
            serde_json::json!({
                "archive_device": archive.0,
                "archive_inode": archive.1,
                "pid": pid,
                "process_start": process_start(pid).unwrap(),
                "phase": "upload",
                "started_at": 1.0,
                "updated_at": 2.0
            })
            .to_string(),
        )
        .unwrap();
        let before = activity(&path, archive);
        fs::rename(&path, folder.join("original.sqlite")).unwrap();
        fs::write(&path, b"replacement").unwrap();
        let after = activity(&path, archive);
        drop(lock);
        fs::remove_dir_all(folder).unwrap();
        assert!(before.is_some(), "the original worker owns the named lock");
        assert!(
            after.is_none(),
            "the original worker no longer owns this archive name"
        );
    }
}
