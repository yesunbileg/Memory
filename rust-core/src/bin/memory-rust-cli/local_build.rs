//! Private Markdown export of an already built, clean archive.
//! Membership assignment and unsupported refreshes keep their existing owner.
use super::{
    ABSENT, live_show, output,
    protected_backup::{Stage, directory, same_directory, suffix},
};
use memory_rust_catalog::local_archive_build::{PrivateProjection as Projection, project_private};
use rustix::fs::{self as rx, AtFlags, Mode, OFlags, RenameFlags};
use std::{
    env,
    ffi::{OsStr, OsString},
    fs::File,
    io::ErrorKind,
    io::Write as _,
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
    process::ExitCode,
    time::{SystemTime, UNIX_EPOCH},
};

const ERROR: &str = "native_build_unavailable";

#[path = "local_build_refresh.rs"]
mod refresh;

#[derive(serde::Serialize)]
struct Receipt<'a> {
    segments: Vec<&'a str>,
    output: &'a str,
}

struct Cleanup<'a>(&'a Stage<'a>, Vec<String>);
impl Drop for Cleanup<'_> {
    fn drop(&mut self) {
        if let Some(fd) = &self.0.fd {
            for file in &self.1 {
                let _ = rx::unlinkat(fd, file.as_str(), AtFlags::empty());
            }
        }
    }
}

fn publish(
    parent: &File,
    path: &Path,
    target: &OsStr,
    exact_db: impl Fn() -> bool,
    files: Projection,
) -> Result<Vec<u8>, &'static str> {
    let destination = path.join(target);
    let mut receipt = serde_json::to_vec_pretty(&Receipt {
        segments: files.iter().map(|(id, _)| id.as_str()).collect(),
        output: destination.to_str().ok_or(ERROR)?,
    })
    .map_err(|_| ERROR)?;
    receipt.push(b'\n');
    let stage = Stage::create(parent, "export").map_err(|_| ERROR)?;
    let mut cleanup = Cleanup(&stage, Vec::new());
    let fd = stage.fd.as_ref().ok_or(ERROR)?;
    rx::fchmod(fd, Mode::RUSR | Mode::WUSR | Mode::XUSR).map_err(|_| ERROR)?;
    for (id, markdown) in files {
        let filename = format!("{id}.md");
        let fd = rx::openat(
            fd,
            filename.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(|_| ERROR)?;
        cleanup.1.push(filename);
        rx::fchmod(&fd, Mode::RUSR | Mode::WUSR).map_err(|_| ERROR)?;
        let mut file = File::from(fd);
        file.write_all(markdown.as_bytes()).map_err(|_| ERROR)?;
        file.sync_all().map_err(|_| ERROR)?;
    }
    rx::fsync(fd).map_err(|_| ERROR)?;
    let staged =
        rx::statat(parent, stage.name.as_str(), AtFlags::SYMLINK_NOFOLLOW).map_err(|_| ERROR)?;
    let handle = rx::fstat(fd).map_err(|_| ERROR)?;
    if staged.st_dev != handle.st_dev
        || staged.st_ino != handle.st_ino
        || !same_directory(parent, path)
        || !exact_db()
    {
        return Err(ERROR);
    }
    rx::renameat_with(
        parent,
        stage.name.as_str(),
        parent,
        target,
        RenameFlags::NOREPLACE,
    )
    .map_err(|_| ERROR)?;
    // Publication happened: do not delete the export if the final sync fails.
    cleanup.1.clear();
    rx::fsync(parent).map_err(|_| "native_build_unconfirmed")?;
    if !same_directory(parent, path) {
        return Err("native_build_unconfirmed");
    }
    Ok(receipt)
}

fn open_or_create(parent: &File, path: &Path, uid: u32) -> Result<File, &'static str> {
    let parent_path = path.parent().ok_or(ERROR)?;
    if !same_directory(parent, parent_path) {
        return Err(ERROR);
    }
    let name = path.file_name().ok_or(ERROR)?;
    let made = match rx::mkdirat(parent, name, Mode::RUSR | Mode::WUSR | Mode::XUSR) {
        Ok(()) => true,
        Err(rustix::io::Errno::EXIST) => false,
        Err(_) => return Err(ERROR),
    };
    let opened = directory(path, uid).ok_or(ERROR)?;
    if !same_directory(parent, parent_path) {
        return Err(ERROR);
    }
    if made {
        rx::fsync(parent).map_err(|_| ERROR)?;
    }
    Ok(opened)
}

struct ExplicitTarget {
    destination: PathBuf,
    ancestor: PathBuf,
    directory: File,
    missing: Vec<OsString>,
}

impl ExplicitTarget {
    // Do not adopt a name that appeared after admission. Once the first
    // mkdir succeeds this route remains the sole owner even on failure.
    fn prepare(self, uid: u32) -> Result<(PathBuf, File), &'static str> {
        let Self {
            destination,
            ancestor,
            mut directory,
            missing,
        } = self;
        let mut parent = ancestor;
        for part in missing {
            if !same_directory(&directory, &parent) {
                return Err(ERROR);
            }
            let mode = Mode::RUSR | Mode::WUSR | Mode::XUSR;
            rx::mkdirat(&directory, &part, mode).map_err(|_| ERROR)?;
            let named =
                rx::statat(&directory, &part, AtFlags::SYMLINK_NOFOLLOW).map_err(|_| ERROR)?;
            let opened = File::from(
                rx::openat(
                    &directory,
                    &part,
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                )
                .map_err(|_| ERROR)?,
            );
            let identity = opened.metadata().map_err(|_| ERROR)?;
            let next = parent.join(&part);
            if identity.dev() != named.st_dev
                || identity.ino() != named.st_ino
                || identity.uid() != uid
                || identity.mode() & 0o7777 != 0o700
                || !same_directory(&directory, &parent)
                || !same_directory(&opened, &next)
            {
                return Err(ERROR);
            }
            rx::fsync(&opened).map_err(|_| ERROR)?;
            rx::fsync(&directory).map_err(|_| ERROR)?;
            directory = opened;
            parent = next;
        }
        Ok((destination, directory))
    }
}

// Admit only absent destinations, anchored at the closest owned private
// ancestor. Existing empty targets keep their portable replacement semantics.
fn explicit_target(path: &Path, uid: u32) -> Option<ExplicitTarget> {
    let absolute = if path.is_absolute() {
        path.to_owned()
    } else {
        env::current_dir().ok()?.join(path)
    };
    if absolute
        .components()
        .any(|part| matches!(part, Component::ParentDir))
    {
        return None;
    }
    let destination: PathBuf = absolute.components().collect();
    destination.to_str()?;
    let target = destination.file_name()?;
    let mut ancestor = destination.parent()?;
    let mut missing = Vec::new();
    loop {
        match ancestor.symlink_metadata() {
            Ok(_) => break,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                missing.push(ancestor.file_name()?.to_owned());
                ancestor = ancestor.parent()?;
            }
            Err(_) => return None,
        }
    }
    let fd = directory(ancestor, uid)?;
    if fd.metadata().ok()?.mode() & 0o7777 != 0o700
        || !matches!(
            rx::statat(
                &fd,
                missing.last().map_or(target, OsString::as_os_str),
                AtFlags::SYMLINK_NOFOLLOW
            ),
            Err(rustix::io::Errno::NOENT)
        )
    {
        return None;
    }
    missing.reverse();
    let ancestor = ancestor.to_owned();
    Some(ExplicitTarget {
        destination,
        ancestor,
        directory: fd,
        missing,
    })
}

pub(super) fn run(path: &Path, destination: Option<&Path>) -> Option<ExitCode> {
    let before = match path.symlink_metadata() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Some(output(ABSENT.as_bytes(), ExitCode::FAILURE));
        }
        Ok(meta) => meta,
        Err(_) => return None,
    };
    let uid = rustix::process::geteuid().as_raw();
    if uid == 0
        || !before.is_file()
        || before.uid() != uid
        || before.mode() & 0o7777 != 0o600
        || before.nlink() != 1
    {
        return None;
    }
    let identity = (before.dev(), before.ino());
    let same_owner = || {
        path.symlink_metadata().is_ok_and(|m| {
            (m.dev(), m.ino(), m.uid(), m.mode(), m.nlink())
                == (
                    before.dev(),
                    before.ino(),
                    before.uid(),
                    before.mode(),
                    before.nlink(),
                )
        })
    };
    let work = path.with_file_name(suffix(path.file_name()?, ".files"));
    let exports = work.join("exports");
    let root = directory(path.parent()?, uid)?;
    // Establish explicit destination admission before a refresh can mutate the
    // archive. Once admitted, publish() must still check the held parent and
    // archive identities and atomically refuse a target created in the interim.
    let explicit = match destination {
        Some(path) => Some(explicit_target(path, uid)?),
        None => None,
    };
    let allowed = |parent: &File| {
        parent
            .metadata()
            .ok()
            .is_some_and(|m| m.mode() & 0o7777 == 0o700)
    };
    let existing = match explicit.is_none().then(|| exports.symlink_metadata()) {
        Some(Ok(_)) => {
            let dir = directory(&exports, uid)?;
            if !allowed(&dir) {
                return None;
            }
            Some(dir)
        }
        Some(Err(error)) if error.kind() == ErrorKind::NotFound => None,
        Some(Err(_)) => return None,
        None => None,
    };
    if explicit.is_none() {
        exports.to_str()?;
    }
    let files = match live_show::inspect_cli_owner_at(path, identity, |tx| project_private(tx)) {
        Some(Ok(Some(files))) if same_owner() => files,
        Some(Ok(None)) if same_owner() => match refresh::run(path, identity) {
            Ok(Some(files)) => files,
            Ok(None) if same_owner() => return None,
            Ok(None) => return Some(output(b"{\"error\":{\"code\":\"native_build_unavailable\"}}\n", ExitCode::FAILURE)),
            Err(code) => return Some(output(format!("{{\"error\":{{\"code\":\"{code}\",\"message\":\"Local refresh could not be confirmed; inspect the archive before retrying.\"}}}}\n").as_bytes(), ExitCode::FAILURE)),
        },
        None if same_owner() => return None,
        _ => return Some(output(
            b"{\"error\":{\"code\":\"native_build_unavailable\",\"message\":\"Local export not published; archive retained.\"}}\n",
            ExitCode::FAILURE,
        )),
    };
    let result = (|| {
        if let Some(target) = explicit {
            let (destination, parent) = target.prepare(uid)?;
            return publish(
                &parent,
                destination.parent().ok_or(ERROR)?,
                destination.file_name().ok_or(ERROR)?,
                same_owner,
                files,
            );
        }
        let parent = match existing {
            Some(dir) => dir,
            None => {
                let workspace = open_or_create(&root, &work, uid)?;
                open_or_create(&workspace, &exports, uid)?
            }
        };
        if !allowed(&parent) {
            return Err(ERROR);
        }
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| ERROR)?
            .as_nanos();
        let target = format!("export-{stamp}-{}", std::process::id());
        publish(&parent, &exports, OsStr::new(&target), same_owner, files)
    })();
    Some(match result {
        Ok(receipt) => output(&receipt, ExitCode::SUCCESS),
        Err(code) => output(format!("{{\"error\":{{\"code\":\"{code}\",\"message\":\"Local export not confirmed; inspect the export directory before retrying.\"}}}}\n").as_bytes(), ExitCode::FAILURE),
    })
}
