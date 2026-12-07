//! Wheel-installed enrollment/forget. The receipt is interoperable with the
//! portable launcher. Never change permissions or bytes of the backup.
use super::{requested_archive, state_base};
use rustix::{
    fd::OwnedFd,
    fs::{
        AtFlags, Mode, OFlags, fchmod, fstat, fsync, mkdirat, open, openat, renameat, statat,
        unlinkat,
    },
    io::Errno,
    process::geteuid,
};
use sha2::{Digest, Sha256};
use std::{
    ffi::OsString,
    fs::{self, File},
    io::{Read, Write},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Component, Path},
    process::{Command, ExitCode, Stdio},
    thread::sleep,
    time::{Duration, Instant},
};

const CATEGORY: &str = "native-archive-enrollment";
const STATE: &str = "Native enrollment state is unavailable.";
const SAVE: &str = "Native archive enrollment could not be saved or verified.";
const ARCHIVE: &str = "Native enrollment requires an isolated read-only backup.";
const SCOPE: &str =
    "Native enrollment requires a small isolated read-only backup without a provider binding.";

type Result<T> = std::result::Result<T, &'static str>;

fn state_directory(path: &Path, create: bool) -> Result<Option<OwnedFd>> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut parts = path.components();
    if parts.next() != Some(Component::RootDir) {
        return Err(STATE);
    }
    let uid = geteuid().as_raw();
    let mut dir = open("/", flags, Mode::empty()).map_err(|_| STATE)?;
    for part in parts {
        let Component::Normal(name) = part else {
            return Err(STATE);
        };
        dir = match openat(&dir, name, flags, Mode::empty()) {
            Ok(next) => next,
            Err(Errno::NOENT) if !create => return Ok(None),
            Err(Errno::NOENT) => {
                match mkdirat(&dir, name, Mode::from_bits_truncate(0o700)) {
                    Ok(()) => fsync(&dir).map_err(|_| STATE)?,
                    Err(Errno::EXIST) => (),
                    Err(_) => return Err(STATE),
                }
                openat(&dir, name, flags, Mode::empty()).map_err(|_| STATE)?
            }
            Err(_) => return Err(STATE),
        };
        let stat = fstat(&dir).map_err(|_| STATE)?;
        if (stat.st_uid != uid && stat.st_uid != 0)
            || (stat.st_mode & 0o022 != 0 && stat.st_mode & 0o1000 == 0)
        {
            return Err(STATE);
        }
    }
    let stat = fstat(&dir).map_err(|_| STATE)?;
    if stat.st_uid != uid || stat.st_mode & 0o077 != 0 {
        return Err(STATE);
    }
    Ok(Some(dir))
}

fn same_directory(path: &Path, expected: &OwnedFd) -> Result<()> {
    let actual = state_directory(path, false)?.ok_or(STATE)?;
    let a = fstat(&actual).map_err(|_| STATE)?;
    let e = fstat(expected).map_err(|_| STATE)?;
    if (a.st_dev, a.st_ino) != (e.st_dev, e.st_ino) {
        return Err(STATE);
    }
    Ok(())
}

fn archive_stamp(path: &Path) -> Result<String> {
    let file = fs::symlink_metadata(path).map_err(|_| ARCHIVE)?;
    if !file.is_file()
        || file.uid() != geteuid().as_raw()
        || file.nlink() != 1
        || file.mode() & 0o277 != 0
        || path.canonicalize().ok().as_deref() != Some(path)
    {
        return Err(ARCHIVE);
    }
    Ok(format!(
        "{}:{}:{}:{}:{}",
        file.dev(),
        file.ino(),
        file.size(),
        i128::from(file.mtime()) * 1_000_000_000 + i128::from(file.mtime_nsec()),
        i128::from(file.ctime()) * 1_000_000_000 + i128::from(file.ctime_nsec()),
    ))
}

fn probe(path: &Path, stamp: &str) -> Result<()> {
    // Preserve the old Python wrapper's deadline without starting a Python
    // process. The running installed ELF is reopened independently of PATH.
    let mut child = Command::new("/proc/self/exe")
        .args([
            std::ffi::OsStr::new("--enrolled-snapshot-probe"),
            path.as_os_str(),
            stamp.as_ref(),
        ])
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| SCOPE)?;
    let deadline = Instant::now() + Duration::from_millis(800);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return if status.success() { Ok(()) } else { Err(SCOPE) },
            Ok(None) if Instant::now() < deadline => sleep(Duration::from_millis(5)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(SCOPE);
            }
        }
    }
}

fn enrollment(path: &Path, enable: bool) -> Result<()> {
    let stamp = if enable {
        let stamp = archive_stamp(path)?;
        probe(path, &stamp)?;
        if archive_stamp(path)? != stamp {
            return Err(SAVE);
        }
        Some(stamp)
    } else {
        None
    };
    let base = state_base().map_err(|_| STATE)?.ok_or(STATE)?;
    let state = base.join("ai-memory").join(CATEGORY);
    let Some(dir) = state_directory(&state, enable)? else {
        return Ok(());
    };
    let name = format!("{:x}.json", Sha256::digest(path.as_os_str().as_bytes()));
    if let Some(stamp) = stamp {
        let mut random = [0u8; 16];
        File::open("/dev/urandom")
            .and_then(|mut file| file.read_exact(&mut random))
            .map_err(|_| SAVE)?;
        let nonce: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
        let temporary = format!(".{nonce}.tmp");
        let descriptor = openat(
            &dir,
            temporary.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_bits_truncate(0o600),
        )
        .map_err(|_| SAVE)?;
        let result = (|| {
            fchmod(&descriptor, Mode::from_bits_truncate(0o600)).map_err(|_| SAVE)?;
            let mut file = File::from(descriptor);
            // Exactly the portable receipt spelling, including int and fields.
            write!(file, "{{\"version\": 1, \"stamp\": \"{stamp}\"}}").map_err(|_| SAVE)?;
            file.sync_all().map_err(|_| SAVE)?;
            let opened = file.metadata().map_err(|_| SAVE)?;
            let item =
                statat(&dir, temporary.as_str(), AtFlags::SYMLINK_NOFOLLOW).map_err(|_| SAVE)?;
            if (opened.dev(), opened.ino()) != (item.st_dev, item.st_ino)
                || archive_stamp(path)? != stamp
            {
                return Err(SAVE);
            }
            same_directory(&state, &dir)?;
            renameat(&dir, temporary.as_str(), &dir, name.as_str()).map_err(|_| SAVE)?;
            fsync(&dir).map_err(|_| SAVE)?;
            same_directory(&state, &dir)
        })();
        if result.is_err() {
            let _ = unlinkat(&dir, temporary.as_str(), AtFlags::empty());
        }
        result
    } else {
        same_directory(&state, &dir)?;
        match unlinkat(&dir, name.as_str(), AtFlags::empty()) {
            Ok(()) => fsync(&dir).map_err(|_| SAVE)?,
            Err(Errno::NOENT) => (),
            Err(_) => return Err(SAVE),
        }
        same_directory(&state, &dir)
    }
}

pub(super) fn dispatch(args: &[OsString]) -> Option<ExitCode> {
    let mut enable = None;
    let mut archive_args = Vec::new();
    for arg in args {
        if arg == "--enroll-native-archive" || arg == "--forget-native-archive" {
            if enable.replace(arg == "--enroll-native-archive").is_some() {
                return None;
            }
        } else {
            archive_args.push(arg.clone());
        }
    }
    let enable = enable?;
    let path = requested_archive(&archive_args)?;
    Some(match enrollment(&path, enable) {
        Ok(()) => {
            if enable {
                println!(
                    "Enrolled: ordinary mem --db opens the Rust read-only browser. Use --textual to bypass."
                );
            } else {
                println!("Native archive enrollment removed.");
            }
            ExitCode::SUCCESS
        }
        Err(reason) => {
            eprintln!("mem: {reason}");
            ExitCode::FAILURE
        }
    })
}
