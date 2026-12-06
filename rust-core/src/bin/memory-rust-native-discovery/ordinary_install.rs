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

const REFUSED: &str = "registration_refused";
const COMMITTED_UNCONFIRMED: &str = "registration_commit_unconfirmed";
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
        let fd = openat(
            &dir,
            item.name,
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|_| REFUSED)?;
        let info = fstat(&fd).map_err(|_| REFUSED)?;
        if FileType::from_raw_mode(info.st_mode) != FileType::RegularFile
            || info.st_uid != uid
            || info.st_mode & 0o7777 != item.mode
            || info.st_nlink != 1
            || info.st_size as usize != item.contents.len()
        {
            return Err(REFUSED);
        }
        let mut body = Vec::new();
        File::from(fd)
            .take(item.contents.len() as u64 + 1)
            .read_to_end(&mut body)
            .map_err(|_| REFUSED)?;
        if body != item.contents.as_bytes() || content_stamp(&dir, item.name)? != Some(stamp(&info))
        {
            return Err(REFUSED);
        }
    }
    Ok(dir)
}

fn publish(
    profile: &Path,
    registry: &Path,
    registry_artifacts: &[Artifact<'_>],
    profile_artifacts: &[Artifact<'_>],
    archive_fence: impl Fn() -> R<()>,
) -> R<&'static str> {
    // Prior registrations/aliases are genuinely outside the atomic
    // fresh-directory scope. Never inspect or replace their contents.
    if let Some(profile_dir) = open_chain(profile, false)? {
        if let Some((_, _, uid, mode)) = content_stamp(&profile_dir, HOSTS)? {
            return if uid == geteuid().as_raw()
                && FileType::from_raw_mode(mode) == FileType::Directory
                && mode & 0o022 == 0
            {
                Ok("existing_profile")
            } else {
                Err(REFUSED)
            };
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
        still_at(parent_path, &parent)?;
        archive_fence()?;
        stage.publish(registry_name)?;
        ours = Some(stage);
    }
    fsync(&parent).map_err(|_| REFUSED)?;
    let registry_dir = exact_registry(&parent, registry_name, registry_artifacts)?;
    still_at(registry, &registry_dir)?;
    still_at(profile, &profile_dir)?;
    archive_fence()?;
    still_at(registry, &registry_dir)?;
    still_at(profile, &profile_dir)?;
    exact_registry(&profile_dir, &manifests.name, profile_artifacts)?;
    // Atomic browser-visible commit. Both manifests appear together.
    manifests.publish(OsStr::new(HOSTS))?;
    manifests.armed = false;
    if let Some(stage) = ours.as_mut() {
        stage.armed = false;
    }
    fsync(&profile_dir).map_err(|_| COMMITTED_UNCONFIRMED)?;
    still_at(profile, &profile_dir).map_err(|_| COMMITTED_UNCONFIRMED)?;
    still_at(registry, &registry_dir).map_err(|_| COMMITTED_UNCONFIRMED)?;
    archive_fence().map_err(|_| COMMITTED_UNCONFIRMED)?;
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
    let host = format!("org.ai_memory.archive_{archive}.json");
    let discover = format!("org.ai_memory.connect_{extension}.json");
    publish(
        profile,
        registry,
        &[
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
        ],
        &[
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
        ],
        || {
            if ordinary_stdio::registration_identity(db, archive)? == Some(archive_stamp) {
                Ok(())
            } else {
                Err(REFUSED)
            }
        },
    )
}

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
        let result = publish(&profile, &registry, REGISTRY, MANIFESTS, || {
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
        assert_eq!(
            publish(&profile, &registry, REGISTRY, MANIFESTS, || {
                panic!("an existing profile must predecline before entering publication")
            }),
            Ok("existing_profile")
        );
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
            publish(&profile, &registry, REGISTRY, MANIFESTS, || Ok(())),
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
            publish(&profile, &registry, REGISTRY, MANIFESTS, || Ok(())),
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
        let result = publish(&profile, &registry, REGISTRY, MANIFESTS, || {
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
        let result = publish(&profile, &registry, REGISTRY, MANIFESTS, || {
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
        let result = publish(&profile, &registry, REGISTRY, MANIFESTS, || {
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
