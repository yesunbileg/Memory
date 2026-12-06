//! Ordinary automatic invocation exits in Rust only if no action is due.

use memory_rust_catalog::archive_clock;
use rustix::{
    fs::{self as rx, AtFlags, FlockOperation, Mode, OFlags},
    io::Errno,
};
use std::{
    ffi::OsStr,
    fs::File,
    os::unix::fs::MetadataExt,
    path::Path,
    process::ExitCode,
    time::{SystemTime, UNIX_EPOCH},
};

use super::{
    live_show, output,
    protected_backup::{directory, same_directory, suffix},
};

const CURRENT_POLICY: i64 = 3;

enum Decision {
    Compat,
    Idle(File),
    Busy(File),
}

fn lock_named(parent: &File, leaf: &OsStr, opened: &File) -> bool {
    opened.metadata().is_ok_and(|meta| {
        meta.is_file()
            && meta.uid() == rustix::process::geteuid().as_raw()
            && meta.mode() & 0o7777 == 0o600
            && meta.nlink() == 1
            && rx::statat(parent, leaf, AtFlags::SYMLINK_NOFOLLOW).is_ok_and(|stat| {
                (stat.st_dev, stat.st_ino) == (meta.dev(), meta.ino())
                    && (stat.st_uid, stat.st_mode, stat.st_nlink)
                        == (meta.uid(), meta.mode(), meta.nlink())
            })
    })
}

pub(super) fn run(path: &Path) -> Option<ExitCode> {
    // A nonexistent requested path is normally a silent automatic no-op.
    if path
        .symlink_metadata()
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    {
        return Some(ExitCode::SUCCESS);
    }
    let parent_path = path.parent()?;
    let parent = directory(parent_path, rustix::process::geteuid().as_raw())?;
    let lock_name = suffix(path.file_name()?, ".sync.lock");
    let want = live_show::inspect_cli_owner(path, true, |tx| {
        // The snapshot was pinned before acquiring the existing cooperative
        // lock. The inspector's final data_version check rejects any commit
        // between the pin and lock acquisition. No SQL writes are selected.
        if !same_directory(&parent, parent_path) {
            return Err("live_show_archive_changed");
        }
        let flags = OFlags::RDWR | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let fd = match rx::openat(&parent, &lock_name, flags, Mode::empty()) {
            Ok(opened) => opened,
            Err(Errno::NOENT) => match rx::openat(
                &parent,
                &lock_name,
                flags | OFlags::CREATE | OFlags::EXCL,
                Mode::RUSR | Mode::WUSR,
            ) {
                Ok(created) => {
                    if rx::fchmod(&created, Mode::RUSR | Mode::WUSR).is_err() {
                        return Ok(Decision::Compat);
                    }
                    created
                }
                Err(Errno::EXIST) => match rx::openat(&parent, &lock_name, flags, Mode::empty()) {
                    Ok(opened) => opened,
                    Err(_) => return Ok(Decision::Compat),
                },
                Err(_) => return Ok(Decision::Compat),
            },
            Err(_) => return Ok(Decision::Compat),
        };
        let lock = File::from(fd);
        if !lock_named(&parent, &lock_name, &lock) {
            return Ok(Decision::Compat);
        }
        match rx::flock(&lock, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => (),
            Err(err) if err == Errno::WOULDBLOCK => return Ok(Decision::Busy(lock)),
            Err(_) => return Ok(Decision::Compat),
        }
        // Ask the same clock and SQL policy used by the worker. Invalid types,
        // active hybrid preparation or work due now retain the full coordinator.
        let decision = match archive_clock::deadline(tx, CURRENT_POLICY) {
            Some(None) => Decision::Idle(lock),
            Some(Some(due))
                if SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .is_ok_and(|now| due.is_finite() && due > now.as_secs_f64()) =>
            {
                Decision::Idle(lock)
            }
            _ => Decision::Compat,
        };
        Ok(decision)
    })?;
    match want {
        Ok(Decision::Compat) => None,
        Ok(Decision::Idle(lock) | Decision::Busy(lock))
            if same_directory(&parent, parent_path) && lock_named(&parent, &lock_name, &lock) =>
        {
            Some(ExitCode::SUCCESS)
        }
        Ok(_) | Err("live_show_archive_changed") => Some(output(
            b"{\n  \"automatic\": \"stopped\"\n}\n", ExitCode::SUCCESS,
        )),
        Err(_) => Some(output(
            b"{\"error\": {\"code\": \"operation_failed\", \"message\": \"Operation failed; archive retained. Check configuration and retry.\"}}\n",
            ExitCode::FAILURE,
        )),
    }
}
