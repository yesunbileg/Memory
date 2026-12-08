//! Fresh ordinary registration publisher. The visible browser manifest
//! directory is one atomic, no-replace commit. An earlier complete registry
//! is inert until then and can be resumed only on exact owned bytes.

use super::{ordinary_registration, ordinary_stdio};
use rustix::{
    fd::{AsFd, OwnedFd},
    fs::{
        AtFlags, Dir, FileType, Mode, OFlags, RenameFlags, Stat, fchmod, fstat, fsync, mkdirat,
        open, openat, renameat_with, statat, unlinkat,
    },
    io::Errno,
    process::geteuid,
};
use sha2::{Digest, Sha256};
use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io::{Read, Write},
    path::{Component, Path},
};

#[path = "ordinary_repair.rs"]
pub(super) mod ordinary_repair;

const REFUSED: &str = "registration_refused";
pub(super) const COMMITTED_UNCONFIRMED: &str = "registration_commit_unconfirmed";
const HOSTS: &str = "NativeMessagingHosts";
type R<T> = Result<T, &'static str>;
type Stamp = (u64, u64, u32, u32);

fn stamp(stat: &Stat) -> Stamp {
    (
        stat.st_dev as u64,
        stat.st_ino as u64,
        stat.st_uid,
        stat.st_mode,
    )
}

fn directory_flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

fn content_stamp(dir: impl AsFd, name: impl rustix::path::Arg) -> R<Option<Stamp>> {
    match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => Ok(Some(stamp(&stat))),
        Err(Errno::NOENT) => Ok(None),
        _ => Err(REFUSED),
    }
}

fn open_chain(path: &Path, create: bool) -> R<Option<OwnedFd>> {
    if !path.is_absolute() {
        return Err(REFUSED);
    }
    let uid = geteuid().as_raw();
    let mut directory = open("/", directory_flags(), Mode::empty()).map_err(|_| REFUSED)?;
    let mut parts = path.components();
    if parts.next() != Some(Component::RootDir) {
        return Err(REFUSED);
    }
    for part in parts {
        let Component::Normal(name) = part else {
            return Err(REFUSED);
        };
        directory = match openat(&directory, name, directory_flags(), Mode::empty()) {
            Ok(next) => next,
            Err(Errno::NOENT) if !create => return Ok(None),
            Err(Errno::NOENT) => {
                match mkdirat(&directory, name, Mode::from_bits_truncate(0o700)) {
                    Ok(()) => fsync(&directory).map_err(|_| REFUSED)?,
                    Err(Errno::EXIST) => {}
                    Err(_) => return Err(REFUSED),
                }
                openat(&directory, name, directory_flags(), Mode::empty()).map_err(|_| REFUSED)?
            }
            Err(_) => return Err(REFUSED),
        };
        let stat = fstat(&directory).map_err(|_| REFUSED)?;
        if (stat.st_uid != 0 && stat.st_uid != uid)
            || (stat.st_mode & 0o022 != 0 && stat.st_mode & 0o1000 == 0)
        {
            return Err(REFUSED);
        }
    }
    let final_dir = fstat(&directory).map_err(|_| REFUSED)?;
    if final_dir.st_uid != uid || final_dir.st_mode & 0o022 != 0 {
        return Err(REFUSED);
    }
    Ok(Some(directory))
}

fn still_at(path: &Path, expected: &OwnedFd) -> R<()> {
    let current = open_chain(path, false)?.ok_or(REFUSED)?;
    if stamp(&fstat(expected).map_err(|_| REFUSED)?)
        != stamp(&fstat(&current).map_err(|_| REFUSED)?)
    {
        return Err(REFUSED);
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct Artifact<'a> {
    name: &'a str,
    contents: &'a str,
    mode: u32,
}

struct Stage<'a> {
    parent: &'a OwnedFd,
    dir: OwnedFd,
    name: OsString,
    files: Vec<(String, Stamp, String)>,
    armed: bool,
    published: bool,
}

impl<'a> Stage<'a> {
    fn create(parent: &'a OwnedFd, artifacts: &[Artifact<'_>]) -> R<Self> {
        let mut random = [0u8; 16];
        File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(&mut random))
            .map_err(|_| REFUSED)?;
        let nonce: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
        let name: OsString = format!(".memory-native-stage-{nonce}").into();
        mkdirat(parent, &name, Mode::from_bits_truncate(0o700)).map_err(|_| REFUSED)?;
        let dir = openat(parent, &name, directory_flags(), Mode::empty()).map_err(|_| REFUSED)?;
        let mut stage = Self {
            parent,
            dir,
            name,
            files: vec![],
            armed: true,
            published: false,
        };
        fchmod(&stage.dir, Mode::from_bits_truncate(0o700)).map_err(|_| REFUSED)?;
        for artifact in artifacts {
            let flags =
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let fd = openat(
                &stage.dir,
                artifact.name,
                flags,
                Mode::from_bits_truncate(artifact.mode),
            )
            .map_err(|_| REFUSED)?;
            let index = stage.files.len();
            stage.files.push((
                artifact.name.into(),
                stamp(&fstat(&fd).map_err(|_| REFUSED)?),
                artifact.contents.into(),
            ));
            fchmod(&fd, Mode::from_bits_truncate(artifact.mode)).map_err(|_| REFUSED)?;
            stage.files[index].1 = stamp(&fstat(&fd).map_err(|_| REFUSED)?);
            let mut file = File::from(fd);
            file.write_all(artifact.contents.as_bytes())
                .and_then(|()| file.sync_all())
                .map_err(|_| REFUSED)?;
        }
        fsync(&stage.dir).map_err(|_| REFUSED)?;
        Ok(stage)
    }

    fn publish(&mut self, name: &OsStr) -> R<()> {
        if content_stamp(self.parent, &self.name)?
            != Some(stamp(&fstat(&self.dir).map_err(|_| REFUSED)?))
        {
            return Err(REFUSED);
        }
        renameat_with(
            self.parent,
            &self.name,
            self.parent,
            name,
            RenameFlags::NOREPLACE,
        )
        .map_err(|_| REFUSED)?;
        self.name = name.to_owned();
        self.published = true;
        Ok(())
    }
}

impl Drop for Stage<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        // Roll back only our still-identified paths, not substituted
        // directory entries or newly added files.
        let Ok(dir_stat) = fstat(&self.dir) else {
            return;
        };
        if content_stamp(self.parent, &self.name).ok() != Some(Some(stamp(&dir_stat))) {
            return;
        }
        for (name, owned, contents) in &self.files {
            if content_stamp(&self.dir, name).ok() != Some(Some(*owned)) {
                continue;
            }
            if self.published {
                let Ok(fd) = openat(
                    &self.dir,
                    name,
                    OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                ) else {
                    continue;
                };
                let mut body = Vec::new();
                if fstat(&fd).ok().map(|stat| stamp(&stat)) != Some(*owned)
                    || File::from(fd)
                        .take(contents.len() as u64 + 1)
                        .read_to_end(&mut body)
                        .is_err()
                    || body != contents.as_bytes()
                {
                    continue;
                }
            }
            if content_stamp(&self.dir, name).ok() == Some(Some(*owned)) {
                let _ = unlinkat(&self.dir, name, AtFlags::empty());
            }
        }
        let _ = unlinkat(self.parent, &self.name, AtFlags::REMOVEDIR);
        let _ = fsync(self.parent);
    }
}

fn exact_registry(parent: &OwnedFd, name: &OsStr, artifacts: &[Artifact<'_>]) -> R<OwnedFd> {
    let dir = openat(parent, name, directory_flags(), Mode::empty()).map_err(|_| REFUSED)?;
    let stat = fstat(&dir).map_err(|_| REFUSED)?;
    let uid = geteuid().as_raw();
    if stat.st_uid != uid || stat.st_mode & 0o7777 != 0o700 {
        return Err(REFUSED);
    }
    let mut count = 0;
    for entry in Dir::read_from(&dir).map_err(|_| REFUSED)? {
        let entry = entry.map_err(|_| REFUSED)?;
        if matches!(entry.file_name().to_bytes(), b"." | b"..") {
            continue;
        }
        if !artifacts
            .iter()
            .any(|item| item.name.as_bytes() == entry.file_name().to_bytes())
        {
            return Err(REFUSED);
        }
        count += 1;
    }
    if count != artifacts.len() {
        return Err(REFUSED);
    }
    for item in artifacts {
        exact_artifact(&dir, item)?;
    }
    Ok(dir)
}

fn same_artifact(left: &Stat, right: &Stat) -> bool {
    stamp(left) == stamp(right)
        && left.st_size == right.st_size
        && left.st_nlink == right.st_nlink
        && left.st_mtime == right.st_mtime
        && left.st_mtime_nsec == right.st_mtime_nsec
        && left.st_ctime == right.st_ctime
        && left.st_ctime_nsec == right.st_ctime_nsec
}

fn exact_artifact(dir: &OwnedFd, item: &Artifact<'_>) -> R<Stat> {
    let fd = openat(
        dir,
        item.name,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| REFUSED)?;
    let info = fstat(&fd).map_err(|_| REFUSED)?;
    if FileType::from_raw_mode(info.st_mode) != FileType::RegularFile
        || info.st_uid != geteuid().as_raw()
        || info.st_mode & 0o7777 != item.mode
        || info.st_nlink != 1
        || info.st_size as usize != item.contents.len()
    {
        return Err(REFUSED);
    }
    let mut body = Vec::new();
    let mut file = File::from(fd);
    (&mut file)
        .take(item.contents.len() as u64 + 1)
        .read_to_end(&mut body)
        .map_err(|_| REFUSED)?;
    let after = fstat(&file).map_err(|_| REFUSED)?;
    let named = statat(dir, item.name, AtFlags::SYMLINK_NOFOLLOW).map_err(|_| REFUSED)?;
    if body != item.contents.as_bytes()
        || !same_artifact(&info, &after)
        || !same_artifact(&info, &named)
    {
        return Err(REFUSED);
    }
    Ok(info)
}

/// Only an exact existing pairing is a Rust no-op. A partial, stale, or
/// user-edited installation remains under the old registration contract.
fn verified_reconnect(
    profile: &Path,
    registry: &Path,
    registry_artifacts: &[Artifact<'_>],
    profile_artifacts: &[Artifact<'_>],
    archive_fence: impl Fn() -> R<()>,
) -> R<bool> {
    let hosts = profile.join(HOSTS);
    let Some(hosts_dir) = open_chain(&hosts, false)? else {
        return Ok(false);
    };
    let parent_path = registry.parent().ok_or(REFUSED)?;
    let Some(parent) = open_chain(parent_path, false)? else {
        return Ok(false);
    };
    let registry_name = registry.file_name().ok_or(REFUSED)?;
    let Ok(registry_dir) = exact_registry(&parent, registry_name, registry_artifacts) else {
        return Ok(false);
    };
    let snapshot = || {
        registry_artifacts
            .iter()
            .map(|item| exact_artifact(&registry_dir, item))
            .chain(
                profile_artifacts
                    .iter()
                    .map(|item| exact_artifact(&hosts_dir, item)),
            )
            .collect::<R<Vec<_>>>()
    };
    let Ok(before) = snapshot() else {
        return Ok(false);
    };
    // Once selected, unexpected changes refuse rather than handing off.
    still_at(&hosts, &hosts_dir)?;
    still_at(registry, &registry_dir)?;
    archive_fence()?;
    let after = snapshot()?;
    if !before
        .iter()
        .zip(&after)
        .all(|(left, right)| same_artifact(left, right))
    {
        return Err(REFUSED);
    }
    still_at(&hosts, &hosts_dir)?;
    still_at(registry, &registry_dir)?;
    Ok(true)
}

// Bind the pre-existing browser directory without enumerating it. If this
// archive has no registry yet, publish a complete inert registry under its
// final name while holding the same inode lease used by repair and recovery.
fn finish_existing_profile(
    profile: &Path,
    profile_dir: &OwnedFd,
    hosts_mark: Stamp,
    registry_path: &Path,
    registry_artifacts: &[Artifact<'_>],
    profile_artifacts: &[Artifact<'_>],
    permit_existing: bool,
    archive_fence: &impl Fn() -> R<()>,
) -> R<&'static str> {
    let [host, discovery] = profile_artifacts else {
        return Err(REFUSED);
    };
    let hosts_path = profile.join(HOSTS);
    let hosts = open_chain(&hosts_path, false)?.ok_or(REFUSED)?;
    if pair_dir_mark(&hosts)? != hosts_mark {
        return Err(REFUSED);
    }
    still_at(profile, profile_dir)?;
    still_at(&hosts_path, &hosts)?;
    let parent_path = registry_path.parent().ok_or(REFUSED)?;
    let registry_name = registry_path.file_name().ok_or(REFUSED)?;
    let parent = open_chain(parent_path, false)?;
    if let Some(parent) = &parent {
        if content_stamp(parent, registry_name)?.is_some() {
            if !permit_existing {
                return Err(REFUSED);
            }
            let Ok(Some(registry)) = open_chain(registry_path, false) else {
                return Ok("existing_profile");
            };
            rustix::fs::flock(
                &registry,
                rustix::fs::FlockOperation::NonBlockingLockExclusive,
            )
            .map_err(|_| REFUSED)?;
            return finish_locked_profile(
                profile,
                profile_dir,
                &hosts_path,
                &hosts,
                registry_path,
                parent,
                &registry,
                registry_artifacts,
                profile_artifacts,
                None,
                archive_fence,
            );
        }
    }
    let manifests_absent = || -> R<bool> {
        Ok(content_stamp(&hosts, host.name)?.is_none()
            && content_stamp(&hosts, discovery.name)?.is_none())
    };
    if !manifests_absent()? {
        // Preserve the portable pairing/alias handling before any effect.
        return if permit_existing {
            Ok("existing_profile")
        } else {
            Err(REFUSED)
        };
    }
    let fence = || -> R<()> {
        archive_fence()?;
        still_at(profile, profile_dir)?;
        still_at(&hosts_path, &hosts)?;
        if !manifests_absent()? {
            return Err(REFUSED);
        }
        Ok(())
    };
    fence()?;
    let parent = match parent {
        Some(parent) => parent,
        None => open_chain(parent_path, true)?.ok_or(REFUSED)?,
    };
    let no_registry = || -> R<()> {
        still_at(parent_path, &parent)?;
        if content_stamp(&parent, registry_name)?.is_some() {
            return Err(REFUSED);
        }
        Ok(())
    };
    no_registry()?;
    let mut stage = Stage::create(&parent, registry_artifacts)?;
    rustix::fs::flock(
        &stage.dir,
        rustix::fs::FlockOperation::NonBlockingLockExclusive,
    )
    .map_err(|_| REFUSED)?;
    fence()?;
    no_registry()?;
    if content_stamp(&stage.dir, PAIR_ACTIVE)?.is_some() {
        return Err(REFUSED);
    }
    let stage_marks = registry_artifacts
        .iter()
        .map(|artifact| {
            pair_exact(
                &stage.dir,
                artifact.name,
                artifact.mode,
                artifact.contents.as_bytes(),
            )
        })
        .collect::<R<Vec<_>>>()?;
    stage.publish(registry_name)?;
    // The registry is now a recoverable publication, not disposable
    // staging. Keep its original lease through both manifest publishes.
    stage.armed = false;
    fsync(&parent).map_err(|_| COMMITTED_UNCONFIRMED)?;
    match finish_locked_profile(
        profile,
        profile_dir,
        &hosts_path,
        &hosts,
        registry_path,
        &parent,
        &stage.dir,
        registry_artifacts,
        profile_artifacts,
        Some(&stage_marks),
        archive_fence,
    ) {
        Ok("installed") => Ok("installed"),
        _ => Err(COMMITTED_UNCONFIRMED),
    }
}

// Called only with the live registry's exclusive inode lease. Publish the
// primary first so a later exact recovery can finish the discovery alias.
fn finish_locked_profile(
    profile: &Path,
    profile_dir: &OwnedFd,
    hosts_path: &Path,
    hosts: &OwnedFd,
    registry_path: &Path,
    parent: &OwnedFd,
    registry: &OwnedFd,
    registry_artifacts: &[Artifact<'_>],
    profile_artifacts: &[Artifact<'_>],
    fresh_registry: Option<&[PairMark]>,
    archive_fence: &impl Fn() -> R<()>,
) -> R<&'static str> {
    let [host, discovery] = profile_artifacts else {
        return Err(REFUSED);
    };
    let parent_path = registry_path.parent().ok_or(REFUSED)?;
    let registry_name = registry_path.file_name().ok_or(REFUSED)?;
    still_at(registry_path, registry)?;
    if content_stamp(registry, PAIR_ACTIVE)?.is_some() {
        return Err(REFUSED);
    }
    let Ok(exact) = exact_registry(parent, registry_name, registry_artifacts) else {
        // No staging, publication or file replacement has occurred.
        return Ok("existing_profile");
    };
    if pair_dir_mark(&exact)? != pair_dir_mark(registry)? {
        return Err(REFUSED);
    }
    let (host_mark, discovery_mark) = if fresh_registry.is_some() {
        // A target that appears after admission must not be adopted, even
        // if it contains what we would otherwise accept during recovery.
        (None, None)
    } else {
        let manifest_mark = |artifact: &Artifact<'_>| -> R<Option<PairMark>> {
            match pair_read(hosts, artifact.name, artifact.mode)? {
                None => Ok(None),
                Some((mark, bytes)) if bytes == artifact.contents.as_bytes() => Ok(Some(mark)),
                _ => Err(REFUSED),
            }
        };
        let (Ok(host_mark), Ok(discovery_mark)) = (manifest_mark(host), manifest_mark(discovery))
        else {
            // Do not adopt or replace conflicts. Retain portable alias
            // handling (including auto_connect=false) before any write.
            return Ok("existing_profile");
        };
        (host_mark, discovery_mark)
    };
    let registry_marks = registry_artifacts
        .iter()
        .map(|artifact| {
            pair_exact(
                registry,
                artifact.name,
                artifact.mode,
                artifact.contents.as_bytes(),
            )
        })
        .collect::<R<Vec<_>>>()?;
    if fresh_registry.is_some_and(|expected| expected != registry_marks.as_slice()) {
        return Err(REFUSED);
    }
    let check_manifest = |artifact: &Artifact<'_>, expected: Option<&PairMark>| -> R<()> {
        if let Some(expected) = expected {
            if &pair_exact(
                hosts,
                artifact.name,
                artifact.mode,
                artifact.contents.as_bytes(),
            )? != expected
            {
                return Err(REFUSED);
            }
        } else if content_stamp(hosts, artifact.name)?.is_some() {
            return Err(REFUSED);
        }
        Ok(())
    };
    let fence =
        |expected_host: Option<&PairMark>, expected_discovery: Option<&PairMark>| -> R<()> {
            archive_fence()?;
            still_at(profile, profile_dir)?;
            still_at(hosts_path, hosts)?;
            still_at(parent_path, parent)?;
            still_at(registry_path, registry)?;
            if content_stamp(registry, PAIR_ACTIVE)?.is_some() {
                return Err(REFUSED);
            }
            for (artifact, expected) in registry_artifacts.iter().zip(&registry_marks) {
                if &pair_exact(
                    registry,
                    artifact.name,
                    artifact.mode,
                    artifact.contents.as_bytes(),
                )? != expected
                {
                    return Err(REFUSED);
                }
            }
            check_manifest(host, expected_host)?;
            check_manifest(discovery, expected_discovery)
        };
    fence(host_mark.as_ref(), discovery_mark.as_ref())?;
    // Ensure the already-complete launcher/descriptor directory is durable
    // before publishing either browser-visible manifest. These files were synced by
    // their original owner; no file contents are changed by this path.
    fsync(registry)
        .and_then(|()| fsync(parent))
        .and_then(|()| fsync(hosts))
        .and_then(|()| fsync(profile_dir))
        .map_err(|_| REFUSED)?;
    let publish_missing = |artifact: &Artifact<'_>,
                           expected_host: Option<&PairMark>,
                           expected_discovery: Option<&PairMark>|
     -> R<PairMark> {
        // Stage outside NativeMessagingHosts so incomplete files are never
        // browser-visible. NOREPLACE protects any concurrently created entry.
        let stage = Stage::create(profile_dir, &[*artifact])?;
        let mark = pair_exact(
            &stage.dir,
            artifact.name,
            artifact.mode,
            artifact.contents.as_bytes(),
        )?;
        fence(expected_host, expected_discovery)?;
        if content_stamp(profile_dir, &stage.name)? != Some(pair_dir_mark(&stage.dir)?) {
            return Err(REFUSED);
        }
        if pair_exact(
            &stage.dir,
            artifact.name,
            artifact.mode,
            artifact.contents.as_bytes(),
        )? != mark
        {
            return Err(REFUSED);
        }
        renameat_with(
            &stage.dir,
            artifact.name,
            hosts,
            artifact.name,
            RenameFlags::NOREPLACE,
        )
        .map_err(|_| REFUSED)?;
        // Once visible, never remove the manifest on error or return a
        // portable fallback. Ordinary connect can resume from exact bytes.
        fsync(&stage.dir)
            .and_then(|()| fsync(hosts))
            .and_then(|()| fsync(profile_dir))
            .map_err(|_| COMMITTED_UNCONFIRMED)?;
        Ok(mark)
    };
    let primary_published = host_mark.is_none();
    let published_host = match host_mark {
        Some(mark) => mark,
        None => publish_missing(host, None, discovery_mark.as_ref())?,
    };
    let published_discovery = match discovery_mark {
        Some(mark) => mark,
        None => publish_missing(discovery, Some(&published_host), None).map_err(|error| {
            // The primary is already visible. Even a pre-rename refusal of
            // discovery cannot now be represented as a refused installation.
            if primary_published {
                COMMITTED_UNCONFIRMED
            } else {
                error
            }
        })?,
    };
    fsync(hosts)
        .and_then(|()| fsync(profile_dir))
        .map_err(|_| COMMITTED_UNCONFIRMED)?;
    fence(Some(&published_host), Some(&published_discovery)).map_err(|_| COMMITTED_UNCONFIRMED)?;
    Ok("installed")
}

fn publish(
    profile: &Path,
    registry: &Path,
    registry_artifacts: &[Artifact<'_>],
    profile_artifacts: &[Artifact<'_>],
    permit_existing: bool,
    archive_fence: impl Fn() -> R<()>,
) -> R<&'static str> {
    if let Some(profile_dir) = open_chain(profile, false)? {
        if let Some(hosts_mark @ (_, _, uid, mode)) = content_stamp(&profile_dir, HOSTS)? {
            if uid != geteuid().as_raw()
                || FileType::from_raw_mode(mode) != FileType::Directory
                || mode & 0o022 != 0
            {
                return Err(REFUSED);
            }
            return finish_existing_profile(
                profile,
                &profile_dir,
                hosts_mark,
                registry,
                registry_artifacts,
                profile_artifacts,
                permit_existing,
                &archive_fence,
            );
        }
    }
    let parent_path = registry.parent().ok_or(REFUSED)?;
    let registry_name = registry.file_name().ok_or(REFUSED)?;
    archive_fence()?;
    let profile_dir = open_chain(profile, true)?.ok_or(REFUSED)?;
    let parent = open_chain(parent_path, true)?.ok_or(REFUSED)?;
    if content_stamp(&profile_dir, HOSTS)?.is_some() {
        return Err(REFUSED);
    }
    let mut manifests = Stage::create(&profile_dir, profile_artifacts)?;
    let mut ours = None;
    if content_stamp(&parent, registry_name)?.is_none() {
        let mut stage = Stage::create(&parent, registry_artifacts)?;
        let marks = registry_artifacts
            .iter()
            .map(|artifact| {
                pair_exact(
                    &stage.dir,
                    artifact.name,
                    artifact.mode,
                    artifact.contents.as_bytes(),
                )
            })
            .collect::<R<Vec<_>>>()?;
        still_at(parent_path, &parent)?;
        archive_fence()?;
        stage.publish(registry_name)?;
        ours = Some((stage, marks));
    } else if !permit_existing {
        return Err(REFUSED);
    }
    fsync(&parent).map_err(|_| REFUSED)?;
    let registry_dir = exact_registry(&parent, registry_name, registry_artifacts)?;
    let confirm_registry = |ours: Option<&(Stage<'_>, Vec<PairMark>)>| -> R<()> {
        still_at(registry, &registry_dir)?;
        if !permit_existing {
            let (ours, marks) = ours.ok_or(REFUSED)?;
            still_at(registry, &ours.dir)?;
            for (artifact, expected) in registry_artifacts.iter().zip(marks) {
                if &pair_exact(
                    &ours.dir,
                    artifact.name,
                    artifact.mode,
                    artifact.contents.as_bytes(),
                )? != expected
                {
                    return Err(REFUSED);
                }
            }
        }
        Ok(())
    };
    confirm_registry(ours.as_ref())?;
    still_at(profile, &profile_dir)?;
    archive_fence()?;
    confirm_registry(ours.as_ref())?;
    still_at(profile, &profile_dir)?;
    exact_registry(&profile_dir, &manifests.name, profile_artifacts)?;
    // Atomic browser-visible commit. Both manifests appear together.
    manifests.publish(OsStr::new(HOSTS))?;
    manifests.armed = false;
    if let Some((stage, _)) = ours.as_mut() {
        stage.armed = false;
    }
    fsync(&profile_dir).map_err(|_| COMMITTED_UNCONFIRMED)?;
    still_at(profile, &profile_dir).map_err(|_| COMMITTED_UNCONFIRMED)?;
    confirm_registry(ours.as_ref()).map_err(|_| COMMITTED_UNCONFIRMED)?;
    archive_fence().map_err(|_| COMMITTED_UNCONFIRMED)?;
    if !permit_existing {
        still_at(&profile.join(HOSTS), &manifests.dir).map_err(|_| COMMITTED_UNCONFIRMED)?;
        confirm_registry(ours.as_ref()).map_err(|_| COMMITTED_UNCONFIRMED)?;
    }
    Ok("installed")
}

pub(super) fn run(args: &[OsString]) -> R<&'static str> {
    let [.., profile, expected_digest] = args else {
        return Err(REFUSED);
    };
    if args.len() != 9 {
        return Err(REFUSED);
    }
    let plan = ordinary_registration::verified_plan(&args[..7]).ok_or(REFUSED)?;
    let db = Path::new(&args[3]);
    let registry = Path::new(&args[4]);
    let mut workspace = db.file_name().ok_or(REFUSED)?.to_owned();
    workspace.push(".files");
    if db.with_file_name(workspace).join("native").join(&args[5]) != registry {
        return Err(REFUSED);
    }
    let archive = args[6].to_str().ok_or(REFUSED)?;
    let extension = args[5].to_str().ok_or(REFUSED)?;
    let profile = Path::new(profile);
    if !profile.is_absolute()
        || profile.starts_with(registry)
        || registry.starts_with(profile.join(HOSTS))
    {
        return Err(REFUSED);
    }
    let mut digest = Sha256::new_with_prefix(b"memory-ordinary-registration-artifacts-v1\0");
    for body in [
        &plan.host_launcher,
        &plan.discovery_launcher,
        &plan.host_manifest,
        &plan.discovery_manifest,
        &plan.descriptor,
    ] {
        digest.update((body.len() as u64).to_be_bytes());
        digest.update(body.as_bytes());
    }
    if expected_digest.to_str() != Some(format!("{:x}", digest.finalize()).as_str()) {
        return Err(REFUSED);
    }
    let Some(archive_stamp) = ordinary_stdio::registration_identity(db, archive)? else {
        return Ok("legacy_archive");
    };
    publish_plan(
        profile,
        registry,
        db,
        archive,
        extension,
        archive_stamp,
        &plan,
        false,
        || Ok(()),
    )
}

/// Complete the supported fresh-profile registration with one Rust owner.
fn pair_receipt(
    helper: &OsString,
    digest: &OsString,
    python: &OsString,
    db: &Path,
    registry: &Path,
    extension: &OsString,
    archive: &str,
    browser: &str,
    profile: &Path,
) -> R<String> {
    let request = [
        helper.clone(),
        digest.clone(),
        python.clone(),
        db.as_os_str().to_owned(),
        registry.as_os_str().to_owned(),
        extension.clone(),
        archive.into(),
        profile.as_os_str().to_owned(),
    ];
    if repair_pair(&request)? != "pair_repaired" {
        return Err(COMMITTED_UNCONFIRMED);
    }
    Ok(serde_json::json!({
        "connection_file": registry.join("extension-connection.json").to_str().ok_or(REFUSED)?,
        "transport": "native", "browser": browser, "auto_connect": true,
    })
    .to_string())
}

fn bootstrap_names_absent(hosts: &OwnedFd, archive: &str, extension: &str) -> R<bool> {
    Ok(
        content_stamp(hosts, format!("org.ai_memory.archive_{archive}.json"))?.is_none()
            && content_stamp(hosts, format!("org.ai_memory.connect_{extension}.json"))?.is_none(),
    )
}

pub(super) fn run_fresh(args: &[OsString]) -> R<String> {
    let [helper, digest, python, db, extension, browser, profile] = args else {
        return Err(REFUSED);
    };
    let db = Path::new(db);
    let profile = Path::new(profile);
    let browser = browser.to_str().ok_or(REFUSED)?;
    let extension_text = extension.to_str().ok_or(REFUSED)?;
    if !matches!(browser, "brave" | "chrome" | "chromium")
        || extension_text.len() != 32
        || !extension_text
            .bytes()
            .all(|byte| (b'a'..=b'p').contains(&byte))
        || !db.is_absolute()
        || !profile.is_absolute()
    {
        return Err(REFUSED);
    }
    let mut workspace = db.file_name().ok_or(REFUSED)?.to_owned();
    workspace.push(".files");
    let registry = db.with_file_name(workspace).join("native").join(extension);
    if profile.starts_with(&registry) || registry.starts_with(profile.join(HOSTS)) {
        return Err(REFUSED);
    }
    let Some((archive, archive_stamp)) =
        ordinary_stdio::fresh_registration_identity(db).map_err(|_| REFUSED)?
    else {
        return Ok("legacy_archive".to_owned());
    };
    if let Some(directory) = open_chain(&registry, false)? {
        if content_stamp(&directory, PAIR_ACTIVE)?.is_some() {
            let archive = archive.as_deref().ok_or(REFUSED)?;
            return pair_receipt(
                helper, digest, python, db, &registry, extension, archive, browser, profile,
            );
        }
    }
    let render = |archive: &str| {
        ordinary_registration::verified_plan(&[
            helper.clone(),
            digest.clone(),
            python.clone(),
            db.as_os_str().to_owned(),
            registry.as_os_str().to_owned(),
            extension.clone(),
            archive.into(),
        ])
        .ok_or(REFUSED)
    };
    let mut preexisting_hosts = None;
    let (archive, connect_plan, lease) = match archive {
        Some(archive) => {
            let plan = render(&archive)?;
            (archive, plan, None)
        }
        None => {
            // In the bootstrapping case no durable ID may be allocated for an
            // ineligible host/profile/registry or before the pin is verified.
            let proposed = new_pairing_id()?;
            let plan = render(&proposed)?;
            if let Some(dir) = open_chain(profile, false)? {
                if let Some((_, _, uid, mode)) = content_stamp(&dir, HOSTS)? {
                    if uid != geteuid().as_raw()
                        || FileType::from_raw_mode(mode) != FileType::Directory
                        || mode & 0o022 != 0
                    {
                        return Err(REFUSED);
                    }
                    let hosts = open_chain(&profile.join(HOSTS), false)?.ok_or(REFUSED)?;
                    if content_stamp(&dir, HOSTS)?
                        != Some(stamp(&fstat(&hosts).map_err(|_| REFUSED)?))
                    {
                        return Err(REFUSED);
                    }
                    // Alias contention is still a compatibility case, before
                    // allocating a durable UUID. We do not inspect or alter it.
                    if !bootstrap_names_absent(&hosts, &proposed, extension_text)? {
                        return Ok("existing_profile".to_owned());
                    }
                    preexisting_hosts = Some(hosts);
                }
            }
            if open_chain(&registry, false)?.is_some() {
                return Err(REFUSED);
            }
            let check_bootstrap = |id: &str| {
                if let Some(hosts) = &preexisting_hosts {
                    still_at(&profile.join(HOSTS), hosts)?;
                    if !bootstrap_names_absent(hosts, id, extension_text)?
                        || open_chain(&registry, false)?.is_some()
                    {
                        return Err(REFUSED);
                    }
                }
                Ok(())
            };
            let (archive, lease) = ordinary_stdio::provision_registration_identity(
                db,
                archive_stamp,
                &proposed,
                check_bootstrap,
            )
            .map_err(|error| {
                if error == COMMITTED_UNCONFIRMED {
                    error
                } else {
                    REFUSED
                }
            })?;
            let plan = if archive == proposed {
                plan
            } else {
                render(&archive).map_err(|_| COMMITTED_UNCONFIRMED)?
            };
            (archive, plan, Some(lease))
        }
    };
    let descriptor = registry.join("extension-connection.json");
    // Prepare the whole receipt before the browser-visible transaction.
    let output = serde_json::json!({
        "connection_file": descriptor.to_str().ok_or(REFUSED)?,
        "transport": "native",
        "browser": browser,
        "auto_connect": true,
    })
    .to_string();
    let published = publish_plan(
        profile,
        &registry,
        db,
        &archive,
        extension_text,
        archive_stamp,
        &connect_plan,
        lease.is_none(),
        || {
            if let Some(hosts) = &preexisting_hosts {
                still_at(&profile.join(HOSTS), hosts)?;
            }
            lease
                .as_ref()
                .map_or(Ok(()), ordinary_stdio::RegistrationLease::check)
        },
    );
    match published {
        Ok("installed" | "already_installed") => Ok(output),
        _ if lease.is_some() => Err(COMMITTED_UNCONFIRMED),
        Ok(unavailable) => Ok(unavailable.to_owned()),
        Err(error) => Err(error),
    }
}

fn new_pairing_id() -> R<String> {
    let mut bytes = [0; 16];
    File::open("/dev/urandom")
        .and_then(|mut random| random.read_exact(&mut bytes))
        .map_err(|_| REFUSED)?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut hex = String::with_capacity(32);
    use std::fmt::Write as _;
    for byte in bytes {
        write!(hex, "{byte:02x}").map_err(|_| REFUSED)?;
    }
    Ok(hex)
}

fn publish_plan(
    profile: &Path,
    registry: &Path,
    db: &Path,
    archive: &str,
    extension: &str,
    archive_stamp: [Stamp; 2],
    plan: &ordinary_registration::Plan,
    permit_verified_noop: bool,
    extra_fence: impl Fn() -> R<()>,
) -> R<&'static str> {
    let host = format!("org.ai_memory.archive_{archive}.json");
    let discover = format!("org.ai_memory.connect_{extension}.json");
    let registry_artifacts = &[
        Artifact {
            name: "host",
            contents: &plan.host_launcher,
            mode: 0o700,
        },
        Artifact {
            name: "discovery",
            contents: &plan.discovery_launcher,
            mode: 0o700,
        },
        Artifact {
            name: "extension-connection.json",
            contents: &plan.descriptor,
            mode: 0o600,
        },
    ];
    let profile_artifacts = &[
        Artifact {
            name: &host,
            contents: &plan.host_manifest,
            mode: 0o600,
        },
        Artifact {
            name: &discover,
            contents: &plan.discovery_manifest,
            mode: 0o600,
        },
    ];
    let archive_fence = || {
        extra_fence()?;
        if ordinary_stdio::registration_identity(db, archive)? == Some(archive_stamp) {
            extra_fence()
        } else {
            Err(REFUSED)
        }
    };
    if permit_verified_noop
        && verified_reconnect(
            profile,
            registry,
            registry_artifacts,
            profile_artifacts,
            archive_fence,
        )?
    {
        return Ok("already_installed");
    }
    publish(
        profile,
        registry,
        registry_artifacts,
        profile_artifacts,
        permit_verified_noop,
        archive_fence,
    )
}

include!("pair_journal.rs");

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, fs, os::unix::fs::DirBuilderExt, path::PathBuf};

    const REGISTRY: &[Artifact<'static>] = &[
        Artifact {
            name: "host",
            contents: "host executable\n",
            mode: 0o700,
        },
        Artifact {
            name: "discovery",
            contents: "discovery executable\n",
            mode: 0o700,
        },
        Artifact {
            name: "extension-connection.json",
            contents: "descriptor\n",
            mode: 0o600,
        },
    ];
    const MANIFESTS: &[Artifact<'static>] = &[
        Artifact {
            name: "primary.json",
            contents: "primary\n",
            mode: 0o600,
        },
        Artifact {
            name: "discovery.json",
            contents: "discovery\n",
            mode: 0o600,
        },
    ];

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let mut random = [0u8; 16];
            File::open("/dev/urandom")
                .unwrap()
                .read_exact(&mut random)
                .unwrap();
            let nonce: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
            let root = std::env::temp_dir().join(format!("memory-registration-test-{nonce}"));
            fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
            Self(root.canonicalize().unwrap())
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn collision_just_before_manifest_commit_rolls_back_only_our_registry() {
        if geteuid().is_root() {
            return;
        }
        let root = Fixture::new();
        let profile = root.0.join("profile");
        let registry = root.0.join("native/extension");
        let calls = Cell::new(0);
        let result = publish(&profile, &registry, REGISTRY, MANIFESTS, true, || {
            calls.set(calls.get() + 1);
            if calls.get() == 3 {
                assert!(registry.join("host").is_file());
                fs::create_dir(profile.join(HOSTS)).unwrap();
                fs::write(
                    profile.join(HOSTS).join("foreign.json"),
                    b"independent profile",
                )
                .unwrap();
            }
            Ok(())
        });
        assert_eq!(result, Err(REFUSED));
        assert!(!registry.exists());
        assert!(!profile.join(HOSTS).join("primary.json").exists());
        assert_eq!(
            fs::read(profile.join(HOSTS).join("foreign.json")).unwrap(),
            b"independent profile"
        );
        assert_eq!(fs::read_dir(&profile).unwrap().count(), 1);
        fs::write(profile.join(HOSTS).join("primary.json"), b"foreign primary").unwrap();
        assert_eq!(
            publish(&profile, &registry, REGISTRY, MANIFESTS, true, || {
                panic!("a conflicting primary must predecline before entering publication")
            }),
            Ok("existing_profile")
        );
    }

    #[test]
    fn existing_hosts_first_install_holds_registry_lease_and_resumes_exactly() {
        if geteuid().is_root() {
            return;
        }
        let root = Fixture::new();
        let profile = root.0.join("profile");
        let hosts = profile.join(HOSTS);
        fs::create_dir_all(&hosts).unwrap();
        std::os::unix::fs::symlink("/unrelated/never-open", hosts.join("unrelated.json")).unwrap();
        let registry = root.0.join("native/extension");
        let result = publish(&profile, &registry, REGISTRY, MANIFESTS, true, || {
            if hosts.join("primary.json").is_file() {
                let fd = open_chain(&registry, false)?.ok_or(REFUSED)?;
                assert_eq!(
                    rustix::fs::flock(&fd, rustix::fs::FlockOperation::NonBlockingLockExclusive),
                    Err(Errno::WOULDBLOCK)
                );
                return Err(REFUSED);
            }
            Ok(())
        });
        assert_eq!(result, Err(COMMITTED_UNCONFIRMED));
        let parent = open_chain(registry.parent().unwrap(), false)
            .unwrap()
            .unwrap();
        let registry_fd = exact_registry(&parent, registry.file_name().unwrap(), REGISTRY).unwrap();
        let registry_mark = pair_dir_mark(&registry_fd).unwrap();
        let hosts_fd = open_chain(&hosts, false).unwrap().unwrap();
        let primary_mark = pair_exact(&hosts_fd, "primary.json", 0o600, b"primary\n").unwrap();
        assert!(!hosts.join("discovery.json").exists());
        assert_eq!(
            publish(&profile, &registry, REGISTRY, MANIFESTS, true, || Ok(())),
            Ok("installed")
        );
        let current_registry = open_chain(&registry, false).unwrap().unwrap();
        assert_eq!(pair_dir_mark(&current_registry).unwrap(), registry_mark);
        assert_eq!(
            pair_exact(&hosts_fd, "primary.json", 0o600, b"primary\n").unwrap(),
            primary_mark
        );
        assert!(pair_exact(&hosts_fd, "discovery.json", 0o600, b"discovery\n").is_ok());
        assert_eq!(
            fs::read_link(hosts.join("unrelated.json")).unwrap(),
            PathBuf::from("/unrelated/never-open")
        );
    }

    #[test]
    fn existing_hosts_first_install_never_adopts_racing_manifest() {
        if geteuid().is_root() {
            return;
        }
        let root = Fixture::new();
        let profile = root.0.join("profile");
        let hosts = profile.join(HOSTS);
        fs::create_dir_all(&hosts).unwrap();
        let registry = root.0.join("native/extension");
        let result = publish(&profile, &registry, REGISTRY, MANIFESTS, true, || {
            if registry.is_dir() && !hosts.join("primary.json").exists() {
                let mut file = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(hosts.join("primary.json"))
                    .unwrap();
                fchmod(&file, Mode::from_bits_truncate(0o600)).unwrap();
                file.write_all(b"primary\n").unwrap();
            }
            Ok(())
        });
        assert_eq!(result, Err(COMMITTED_UNCONFIRMED));
        assert_eq!(fs::read(hosts.join("primary.json")).unwrap(), b"primary\n");
        assert!(!hosts.join("discovery.json").exists());
        assert!(registry.join("host").is_file());
    }

    #[test]
    fn bootstrap_never_adopts_exact_registry_or_manifest() {
        if geteuid().is_root() {
            return;
        }
        for with_hosts in [false, true] {
            let root = Fixture::new();
            let parent = root.0.join("native");
            let registry = parent.join("extension");
            let profile = root.0.join("profile");
            let hosts = profile.join(HOSTS);
            if with_hosts {
                fs::create_dir_all(&hosts).unwrap();
                let mut exact_alias = File::create(hosts.join("discovery.json")).unwrap();
                fchmod(&exact_alias, Mode::from_bits_truncate(0o600)).unwrap();
                exact_alias.write_all(b"discovery\n").unwrap();
                assert_eq!(
                    publish(&profile, &registry, REGISTRY, MANIFESTS, false, || Ok(())),
                    Err(REFUSED)
                );
                assert!(!registry.exists());
                assert!(!hosts.join("primary.json").exists());
                assert_eq!(
                    fs::read(hosts.join("discovery.json")).unwrap(),
                    b"discovery\n"
                );
            }
            let parent_fd = open_chain(&parent, true).unwrap().unwrap();
            let mut injected = Stage::create(&parent_fd, REGISTRY).unwrap();
            injected.publish(OsStr::new("extension")).unwrap();
            injected.armed = false;
            let initial = content_stamp(&parent_fd, "extension").unwrap();
            assert_eq!(
                publish(&profile, &registry, REGISTRY, MANIFESTS, false, || Ok(())),
                Err(REFUSED)
            );
            assert_eq!(content_stamp(&parent_fd, "extension").unwrap(), initial);
            assert!(!hosts.join("primary.json").exists());
        }
    }

    #[test]
    fn interrupted_complete_registry_can_resume_but_edited_registry_cannot() {
        if geteuid().is_root() {
            return;
        }
        let root = Fixture::new();
        let profile = root.0.join("profile");
        let parent = root.0.join("native");
        let registry = parent.join("extension");
        let dir = open_chain(&parent, true).unwrap().unwrap();
        let mut fixture = Stage::create(&dir, REGISTRY).unwrap();
        fixture.publish(OsStr::new("extension")).unwrap();
        fixture.armed = false;
        drop(fixture);
        assert!(!profile.join(HOSTS).exists());
        fs::write(registry.join("host"), b"edited; never replace").unwrap();
        assert_eq!(
            publish(&profile, &registry, REGISTRY, MANIFESTS, true, || Ok(())),
            Err(REFUSED)
        );
        assert_eq!(
            fs::read(registry.join("host")).unwrap(),
            b"edited; never replace"
        );
        assert!(!profile.join(HOSTS).exists());

        fs::write(registry.join("host"), REGISTRY[0].contents).unwrap();
        let old = content_stamp(&dir, "extension").unwrap();
        assert_eq!(
            publish(&profile, &registry, REGISTRY, MANIFESTS, true, || Ok(())),
            Ok("installed")
        );
        assert_eq!(content_stamp(&dir, "extension").unwrap(), old);
        assert_eq!(fs::read_dir(profile.join(HOSTS)).unwrap().count(), 2);
    }

    #[test]
    fn changed_archive_path_guard_never_publishes_profile_entries() {
        if geteuid().is_root() {
            return;
        }
        let root = Fixture::new();
        let profile = root.0.join("profile");
        let registry = root.0.join("native/extension");
        let calls = Cell::new(0);
        let result = publish(&profile, &registry, REGISTRY, MANIFESTS, true, || {
            calls.set(calls.get() + 1);
            if calls.get() == 3 {
                Err("archive_changed")
            } else {
                Ok(())
            }
        });
        assert_eq!(result, Err("archive_changed"));
        assert!(!registry.exists());
        assert!(!profile.join(HOSTS).exists());
        assert_eq!(fs::read_dir(profile).unwrap().count(), 0);
    }
    #[test]
    fn profile_substitution_is_refused_without_writing_the_replacement() {
        if geteuid().is_root() {
            return;
        }
        let root = Fixture::new();
        let profile = root.0.join("profile");
        let displaced = root.0.join("displaced");
        let registry = root.0.join("native/extension");
        let calls = Cell::new(0);
        let result = publish(&profile, &registry, REGISTRY, MANIFESTS, true, || {
            calls.set(calls.get() + 1);
            if calls.get() == 3 {
                fs::rename(&profile, &displaced).unwrap();
                fs::create_dir(&profile).unwrap();
                fs::write(profile.join("external"), b"preserved").unwrap();
            }
            Ok(())
        });
        assert_eq!(result, Err(REFUSED));
        assert!(!registry.exists());
        assert!(!profile.join(HOSTS).exists());
        assert!(!displaced.join(HOSTS).exists());
        assert_eq!(fs::read(profile.join("external")).unwrap(), b"preserved");
        assert_eq!(fs::read_dir(displaced).unwrap().count(), 0);
    }

    #[test]
    fn unconfirmed_completion_does_not_remove_the_committed_pair() {
        if geteuid().is_root() {
            return;
        }
        let root = Fixture::new();
        let profile = root.0.join("profile");
        let registry = root.0.join("native/extension");
        let calls = Cell::new(0);
        let result = publish(&profile, &registry, REGISTRY, MANIFESTS, true, || {
            calls.set(calls.get() + 1);
            if calls.get() == 4 {
                Err("archive_changed")
            } else {
                Ok(())
            }
        });
        assert_eq!(result, Err(COMMITTED_UNCONFIRMED));
        assert_eq!(fs::read_dir(profile.join(HOSTS)).unwrap().count(), 2);
        assert_eq!(fs::read_dir(registry).unwrap().count(), 3);
    }
}
