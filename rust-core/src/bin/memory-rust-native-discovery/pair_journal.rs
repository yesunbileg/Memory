// Included by ordinary_install.rs; reuses its no-follow directory owner.
// A durable intent precedes all launcher mutations. No existing destination
// is ever overwritten; a displaced old inode remains in the journal.
const PAIR_ACTIVE: &str = ".memory-native-pair-v1";
const PAIR_INTENT: &str = "intent.json";
const PAIR_NAMES: [(&str, &str, &str); 2] = [
    ("host", "new-host", "old-host"),
    ("discovery", "new-discovery", "old-discovery"),
];

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PairMark {
    stamp: Stamp,
    sha256: String,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PairIntent {
    version: u32,
    registry: Stamp,
    retirement_parent: Stamp,
    manifests: Stamp,
    archive: [Stamp; 2],
    identity: [PairMark; 3],
    stage: Stamp,
    intent: Stamp,
    retired: String,
    old: [PairMark; 2],
    new: [PairMark; 2],
}

fn pair_dir_mark(dir: &OwnedFd) -> R<Stamp> {
    Ok(stamp(&fstat(dir).map_err(|_| REFUSED)?))
}

fn pair_read(dir: &OwnedFd, name: &str, mode: u32) -> R<Option<(PairMark, Vec<u8>)>> {
    let fd = match openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(None),
        Err(_) => return Err(REFUSED),
    };
    let file = File::from(fd);
    let before = file.metadata().map_err(|_| REFUSED)?;
    use std::os::unix::fs::MetadataExt as _;
    if !before.is_file()
        || before.uid() != geteuid().as_raw()
        || before.mode() & 0o7777 != mode
        || before.nlink() != 1
        || before.len() > 65_536
    {
        return Err(REFUSED);
    }
    let mark = stamp(&fstat(&file).map_err(|_| REFUSED)?);
    let mut bytes = Vec::new();
    (&file)
        .take(65_537)
        .read_to_end(&mut bytes)
        .map_err(|_| REFUSED)?;
    let after = file.metadata().map_err(|_| REFUSED)?;
    if bytes.len() as u64 != before.len()
        || before.len() != after.len()
        || before.mtime() != after.mtime()
        || before.mtime_nsec() != after.mtime_nsec()
        || before.ctime() != after.ctime()
        || before.ctime_nsec() != after.ctime_nsec()
        || after.nlink() != 1
        || after.mode() != before.mode()
        || after.uid() != before.uid()
        || content_stamp(dir, name)? != Some(mark)
    {
        return Err(REFUSED);
    }
    Ok(Some((
        PairMark {
            stamp: mark,
            sha256: format!("{:x}", Sha256::digest(&bytes)),
        },
        bytes,
    )))
}

fn pair_exact(dir: &OwnedFd, name: &str, mode: u32, bytes: &[u8]) -> R<PairMark> {
    let (mark, actual) = pair_read(dir, name, mode)?.ok_or(REFUSED)?;
    if actual != bytes {
        return Err(REFUSED);
    }
    Ok(mark)
}

fn pair_sync(registry: &OwnedFd, stage: &OwnedFd) -> R<()> {
    // Both directories participate in each rename. Do not advance until both
    // directory entries are durable, including when resuming a visible gap.
    fsync(stage)
        .and_then(|()| fsync(registry))
        .map_err(|_| COMMITTED_UNCONFIRMED)
}

fn pair_state(registry: &OwnedFd, stage: &OwnedFd, j: &PairIntent, index: usize) -> R<u8> {
    let (live, new, old) = PAIR_NAMES[index];
    let read = |dir: &OwnedFd, name: &str| -> R<Option<PairMark>> {
        Ok(pair_read(dir, name, 0o700)?.map(|(mark, _)| mark))
    };
    let l = read(registry, live)?;
    let n = read(stage, new)?;
    let o = read(stage, old)?;
    // Version 2 pins the already-current mate in place, with no staged
    // replacement or backup for that slot. It is part of every state fence.
    if j.version == 2 && j.old[index] == j.new[index] {
        return if l.as_ref() == Some(&j.old[index]) && n.is_none() && o.is_none() {
            Ok(2)
        } else {
            Err(REFUSED)
        };
    }
    if l.as_ref() == Some(&j.old[index]) && n.as_ref() == Some(&j.new[index]) && o.is_none() {
        Ok(0)
    } else if l.is_none() && n.as_ref() == Some(&j.new[index]) && o.as_ref() == Some(&j.old[index])
    {
        Ok(1)
    } else if l.as_ref() == Some(&j.new[index]) && n.is_none() && o.as_ref() == Some(&j.old[index])
    {
        Ok(2)
    } else {
        Err(REFUSED)
    }
}

fn pair_states(registry: &OwnedFd, stage: &OwnedFd, j: &PairIntent) -> R<[u8; 2]> {
    let states = [
        pair_state(registry, stage, j, 0)?,
        pair_state(registry, stage, j, 1)?,
    ];
    if j.old[1] != j.new[1] && states[1] != 0 && states[0] != 2 {
        return Err(REFUSED);
    }
    Ok(states)
}

fn pair_members(stage: &OwnedFd) -> R<()> {
    // An extra or substituted journal entry is not ours to delete/adopt.
    for entry in Dir::read_from(stage).map_err(|_| REFUSED)? {
        let entry = entry.map_err(|_| REFUSED)?;
        if !matches!(
            entry.file_name().to_bytes(),
            b"." | b".."
                | b"intent.json"
                | b"new-host"
                | b"new-discovery"
                | b"old-host"
                | b"old-discovery"
        ) {
            return Err(REFUSED);
        }
    }
    Ok(())
}

fn pair_recover(
    registry: &OwnedFd,
    stage: &OwnedFd,
    retirement_parent: &OwnedFd,
    j: &PairIntent,
    fence: impl Fn() -> R<()>,
) -> R<()> {
    // After publication all errors are terminal to this invocation: leave
    // the intent and evidence intact, never fall back to legacy repair.
    for index in 0..2 {
        loop {
            pair_sync(registry, stage)?;
            fence()?;
            pair_members(stage)?;
            let states = pair_states(registry, stage, j)?;
            let (live, new, old) = PAIR_NAMES[index];
            match states[index] {
                0 => renameat_with(registry, live, stage, old, RenameFlags::NOREPLACE),
                1 => renameat_with(stage, new, registry, live, RenameFlags::NOREPLACE),
                2 => break,
                _ => return Err(REFUSED),
            }
            .map_err(|_| COMMITTED_UNCONFIRMED)?;
            pair_sync(registry, stage)?;
        }
    }
    pair_sync(registry, stage)?;
    fence()?;
    pair_members(stage)?;
    if pair_states(registry, stage, j)? != [2, 2] {
        return Err(REFUSED);
    }
    // Commit is retiring the intent, NOT deleting its contents one by one.
    // Retain completed evidence in the private workspace parent, not inside
    // the exact three-file registry required by fresh profile enrollment.
    renameat_with(
        registry,
        PAIR_ACTIVE,
        retirement_parent,
        j.retired.as_str(),
        RenameFlags::NOREPLACE,
    )
    .map_err(|_| COMMITTED_UNCONFIRMED)?;
    fsync(retirement_parent)
        .and_then(|()| fsync(registry))
        .map_err(|_| COMMITTED_UNCONFIRMED)?;
    Ok(())
}

pub(super) fn repair_pair(args: &[OsString]) -> R<&'static str> {
    repair_owned_pair(args, false)
}

pub(super) fn repair_single(args: &[OsString]) -> R<&'static str> {
    repair_owned_pair(args, true)
}

fn repair_owned_pair(args: &[OsString], single: bool) -> R<&'static str> {
    let [.., profile] = args else {
        return Err(REFUSED);
    };
    if args.len() != 8 || geteuid().is_root() {
        return Err(REFUSED);
    }
    let plan = ordinary_registration::verified_plan(&args[..7]).ok_or(REFUSED)?;
    let db = Path::new(&args[3]);
    let registry_path = Path::new(&args[4]);
    let extension = args[5].to_str().ok_or(REFUSED)?;
    let archive = args[6].to_str().ok_or(REFUSED)?;
    let mut workspace = db.file_name().ok_or(REFUSED)?.to_owned();
    workspace.push(".files");
    if db.with_file_name(workspace).join("native").join(extension) != registry_path {
        return Err(REFUSED);
    }
    let profile = Path::new(profile);
    let manifests_path = profile.join(HOSTS);
    if !profile.is_absolute()
        || profile.starts_with(registry_path)
        || registry_path.starts_with(&manifests_path)
    {
        return Err(REFUSED);
    }
    let registry_parent_path = registry_path.parent().ok_or(REFUSED)?;
    let retirement_parent = open_chain(registry_parent_path, false)?.ok_or(REFUSED)?;
    let registry = open_chain(registry_path, false)?.ok_or(REFUSED)?;
    let manifests = open_chain(&manifests_path, false)?.ok_or(REFUSED)?;
    if fstat(&registry).map_err(|_| REFUSED)?.st_mode & 0o7777 != 0o700 {
        return Err(REFUSED);
    }
    // Shared with compatibility setup/repair. No lockfile lifecycle or stale
    // lock deletion; process death releases this open directory's flock.
    rustix::fs::flock(
        &registry,
        rustix::fs::FlockOperation::NonBlockingLockExclusive,
    )
    .map_err(|_| REFUSED)?;
    let host = format!("org.ai_memory.archive_{archive}.json");
    let discovery = format!("org.ai_memory.connect_{extension}.json");
    let identity = || -> R<[PairMark; 3]> {
        still_at(registry_path, &registry)?;
        still_at(&manifests_path, &manifests)?;
        Ok([
            pair_exact(
                &registry,
                "extension-connection.json",
                0o600,
                plan.descriptor.as_bytes(),
            )?,
            pair_exact(&manifests, &host, 0o600, plan.host_manifest.as_bytes())?,
            pair_exact(
                &manifests,
                &discovery,
                0o600,
                plan.discovery_manifest.as_bytes(),
            )?,
        ])
    };
    let expected_identity = identity()?;
    let active = content_stamp(&registry, PAIR_ACTIVE)?.is_some();
    let archive_stamp = match ordinary_stdio::registration_identity(db, archive)? {
        Some(stamp) => stamp,
        // Only a fresh single-stale request can decline before any write.
        // Never send a pending journal or dual repair to a second owner.
        None if single && !active => return Ok("legacy_layout"),
        None => return Err(REFUSED),
    };
    let base_fence = || -> R<()> {
        still_at(registry_parent_path, &retirement_parent)?;
        if identity()? != expected_identity
            || ordinary_stdio::registration_identity(db, archive)? != Some(archive_stamp)
        {
            return Err(REFUSED);
        }
        Ok(())
    };
    let replacement = [&plan.host_launcher, &plan.discovery_launcher];
    if !active {
        let (host_old, host_bytes) = pair_read(&registry, "host", 0o700)?.ok_or(REFUSED)?;
        let (discovery_old, discovery_bytes) =
            pair_read(&registry, "discovery", 0o700)?.ok_or(REFUSED)?;
        let stale = [
            host_bytes != replacement[0].as_bytes(),
            discovery_bytes != replacement[1].as_bytes(),
        ];
        let count = stale.iter().filter(|&&changed| changed).count();
        if count == 0 {
            // Also covers retry after intent retirement but before its ACK.
            base_fence()?;
            fsync(&retirement_parent)
                .and_then(|()| fsync(&registry))
                .map_err(|_| COMMITTED_UNCONFIRMED)?;
            base_fence()?;
            if pair_exact(&registry, "host", 0o700, replacement[0].as_bytes())? != host_old
                || pair_exact(&registry, "discovery", 0o700, replacement[1].as_bytes())?
                    != discovery_old
            {
                return Err(REFUSED);
            }
            return Ok("pair_repaired");
        }
        // The fresh entry modes cannot silently change ownership scope.
        if count != (if single { 1 } else { 2 })
            || !ordinary_registration::prior_launcher(&args[..7], false, &host_bytes)
            || !ordinary_registration::prior_launcher(&args[..7], true, &discovery_bytes)
        {
            return Err(REFUSED);
        }
        let old = [host_old, discovery_old];
        let artifacts: Vec<_> = (0..2)
            .filter(|&i| stale[i])
            .map(|i| Artifact {
                name: PAIR_NAMES[i].1,
                contents: replacement[i].as_str(),
                mode: 0o700,
            })
            .collect();
        let mut stage = Stage::create(&retirement_parent, &artifacts)?;
        let mut new = old.clone();
        for index in 0..2 {
            if stale[index] {
                new[index] = pair_exact(
                    &stage.dir,
                    PAIR_NAMES[index].1,
                    0o700,
                    replacement[index].as_bytes(),
                )?;
            }
        }
        let fd = openat(
            &stage.dir,
            PAIR_INTENT,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_bits_truncate(0o600),
        )
        .map_err(|_| REFUSED)?;
        fchmod(&fd, Mode::from_bits_truncate(0o600)).map_err(|_| REFUSED)?;
        let intent_stamp = stamp(&fstat(&fd).map_err(|_| REFUSED)?);
        let nonce = stage
            .name
            .to_str()
            .and_then(|n| n.strip_prefix(".memory-native-stage-"))
            .ok_or(REFUSED)?;
        let j = PairIntent {
            version: if single { 2 } else { 1 },
            registry: pair_dir_mark(&registry)?,
            retirement_parent: pair_dir_mark(&retirement_parent)?,
            manifests: pair_dir_mark(&manifests)?,
            archive: archive_stamp,
            identity: expected_identity.clone(),
            stage: pair_dir_mark(&stage.dir)?,
            intent: intent_stamp,
            retired: format!(".memory-native-pair-done-{nonce}"),
            old,
            new,
        };
        let body = serde_json::to_string(&j).map_err(|_| REFUSED)?;
        stage
            .files
            .push((PAIR_INTENT.into(), intent_stamp, body.clone()));
        let mut file = File::from(fd);
        file.write_all(body.as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(|_| REFUSED)?;
        base_fence()?;
        pair_members(&stage.dir)?;
        let initial = stale.map(|changed| if changed { 0 } else { 2 });
        if pair_states(&registry, &stage.dir, &j)? != initial {
            return Err(REFUSED);
        }
        fsync(&stage.dir).map_err(|_| REFUSED)?;
        if content_stamp(&retirement_parent, &stage.name)? != Some(j.stage) {
            return Err(REFUSED);
        }
        renameat_with(
            &retirement_parent,
            &stage.name,
            &registry,
            PAIR_ACTIVE,
            RenameFlags::NOREPLACE,
        )
        .map_err(|_| REFUSED)?;
        stage.armed = false; // Never roll back an already visible intent.
        fsync(&retirement_parent)
            .and_then(|()| fsync(&registry))
            .map_err(|_| COMMITTED_UNCONFIRMED)?;
    }
    let stage =
        openat(&registry, PAIR_ACTIVE, directory_flags(), Mode::empty()).map_err(|_| REFUSED)?;
    let stage_info = fstat(&stage).map_err(|_| REFUSED)?;
    if stage_info.st_uid != geteuid().as_raw() || stage_info.st_mode & 0o7777 != 0o700 {
        return Err(REFUSED);
    }
    let (intent_mark, body) = pair_read(&stage, PAIR_INTENT, 0o600)?.ok_or(REFUSED)?;
    let j: PairIntent = serde_json::from_slice(&body).map_err(|_| REFUSED)?;
    let nonce = j
        .retired
        .strip_prefix(".memory-native-pair-done-")
        .ok_or(REFUSED)?;
    let changed = (0..2).filter(|&i| j.old[i] != j.new[i]).count();
    if !matches!((j.version, changed), (1, 2) | (2, 1))
        || nonce.len() != 32
        || !nonce
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        || j.registry != pair_dir_mark(&registry)?
        || j.retirement_parent != pair_dir_mark(&retirement_parent)?
        || j.manifests != pair_dir_mark(&manifests)?
        || j.archive != archive_stamp
        || j.identity != expected_identity
        || j.stage != stamp(&stage_info)
        || j.intent != intent_mark.stamp
        || (0..2).any(|i| j.old[i] != j.new[i] && j.old[i].sha256 == j.new[i].sha256)
    {
        return Err(REFUSED);
    }
    for index in 0..2 {
        if j.new[index].sha256 != format!("{:x}", Sha256::digest(replacement[index].as_bytes())) {
            return Err(REFUSED);
        }
    }
    // Revalidate the old generated launcher even when it has already moved.
    // The durable record is a crash receipt, not authority to adopt a script.
    let states = pair_states(&registry, &stage, &j)?;
    for index in 0..2 {
        let (live, _, old) = PAIR_NAMES[index];
        let (dir, name) = if states[index] == 0 || j.old[index] == j.new[index] {
            (&registry, live)
        } else {
            (&stage, old)
        };
        let (mark, bytes) = pair_read(dir, name, 0o700)?.ok_or(REFUSED)?;
        if mark != j.old[index]
            || !ordinary_registration::prior_launcher(&args[..7], index == 1, &bytes)
        {
            return Err(REFUSED);
        }
    }
    let fence = || -> R<()> {
        base_fence()?;
        if content_stamp(&registry, PAIR_ACTIVE)? != Some(j.stage)
            || pair_read(&stage, PAIR_INTENT, 0o600)?.map(|(m, _)| m) != Some(intent_mark.clone())
        {
            return Err(REFUSED);
        }
        Ok(())
    };
    pair_recover(&registry, &stage, &retirement_parent, &j, fence)
        .map_err(|_| COMMITTED_UNCONFIRMED)?;
    Ok("pair_repaired")
}

#[cfg(test)]
mod pair_tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{DirBuilderExt, PermissionsExt},
        path::PathBuf,
    };

    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Self {
            let mut bytes = [0u8; 16];
            File::open("/dev/urandom")
                .unwrap()
                .read_exact(&mut bytes)
                .unwrap();
            let name: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
            let path = std::env::temp_dir().join(format!("memory-pair-test-{name}"));
            fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn fixture(root: &Temp) -> (OwnedFd, OwnedFd, OwnedFd, PairIntent) {
        let parent = open_chain(&root.0, false).unwrap().unwrap();
        let registry_path = root.0.join("registry");
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&registry_path)
            .unwrap();
        let registry = open_chain(&registry_path, false).unwrap().unwrap();
        for (name, body) in [
            ("host", b"old host".as_slice()),
            ("discovery", b"old discovery".as_slice()),
        ] {
            fs::write(registry_path.join(name), body).unwrap();
            fs::set_permissions(registry_path.join(name), fs::Permissions::from_mode(0o700))
                .unwrap();
        }
        let mut stage = Stage::create(
            &registry,
            &[
                Artifact {
                    name: "new-host",
                    contents: "new host",
                    mode: 0o700,
                },
                Artifact {
                    name: "new-discovery",
                    contents: "new discovery",
                    mode: 0o700,
                },
            ],
        )
        .unwrap();
        let old = [
            pair_read(&registry, "host", 0o700).unwrap().unwrap().0,
            pair_read(&registry, "discovery", 0o700).unwrap().unwrap().0,
        ];
        let new = [
            pair_read(&stage.dir, "new-host", 0o700).unwrap().unwrap().0,
            pair_read(&stage.dir, "new-discovery", 0o700)
                .unwrap()
                .unwrap()
                .0,
        ];
        let j = PairIntent {
            version: 1,
            registry: pair_dir_mark(&registry).unwrap(),
            retirement_parent: pair_dir_mark(&parent).unwrap(),
            manifests: (0, 0, 0, 0),
            archive: [(0, 0, 0, 0); 2],
            identity: [old[0].clone(), old[0].clone(), old[0].clone()],
            stage: pair_dir_mark(&stage.dir).unwrap(),
            intent: (0, 0, 0, 0),
            retired: ".memory-native-pair-done-test".into(),
            old,
            new,
        };
        stage.publish(OsStr::new(PAIR_ACTIVE)).unwrap();
        stage.armed = false;
        let dir = openat(&registry, PAIR_ACTIVE, directory_flags(), Mode::empty()).unwrap();
        drop(stage);
        (registry, dir, parent, j)
    }

    fn transition(registry: &OwnedFd, stage: &OwnedFd, step: usize) {
        let (live, new, old) = PAIR_NAMES[step / 2];
        if step % 2 == 0 {
            renameat_with(registry, live, stage, old, RenameFlags::NOREPLACE).unwrap();
        } else {
            renameat_with(stage, new, registry, live, RenameFlags::NOREPLACE).unwrap();
        }
        pair_sync(registry, stage).unwrap();
    }

    #[test]
    fn resumes_every_durable_prefix_without_replacing_backups() {
        for prefix in 0..=4 {
            let root = Temp::new();
            let (registry, stage, parent, j) = fixture(&root);
            for step in 0..prefix {
                transition(&registry, &stage, step);
            }
            // Reopen both directory handles to model a restart.
            drop(stage);
            drop(registry);
            let registry = open_chain(&root.0.join("registry"), false)
                .unwrap()
                .unwrap();
            let stage = openat(&registry, PAIR_ACTIVE, directory_flags(), Mode::empty()).unwrap();
            pair_recover(&registry, &stage, &parent, &j, || Ok(())).unwrap();
            assert_eq!(
                fs::read(root.0.join("registry").join("host")).unwrap(),
                b"new host"
            );
            assert_eq!(
                fs::read(root.0.join("registry").join("discovery")).unwrap(),
                b"new discovery"
            );
            assert!(!root.0.join("registry").join(PAIR_ACTIVE).exists());
            assert_eq!(pair_states(&registry, &stage, &j).unwrap(), [2, 2]);
            assert_eq!(
                fs::read(root.0.join(&j.retired).join("old-host")).unwrap(),
                b"old host"
            );
        }
    }

    #[test]
    fn gap_collision_and_same_byte_substitution_are_not_adopted() {
        for same_bytes in [false, true] {
            let root = Temp::new();
            let (registry, stage, parent, j) = fixture(&root);
            transition(&registry, &stage, 0);
            let content = if same_bytes {
                b"new host".as_slice()
            } else {
                b"foreign".as_slice()
            };
            fs::write(root.0.join("registry").join("host"), content).unwrap();
            fs::set_permissions(
                root.0.join("registry").join("host"),
                fs::Permissions::from_mode(0o700),
            )
            .unwrap();
            assert!(pair_recover(&registry, &stage, &parent, &j, || Ok(())).is_err());
            assert_eq!(
                fs::read(root.0.join("registry").join("host")).unwrap(),
                content
            );
            assert_eq!(
                fs::read(root.0.join("registry").join("discovery")).unwrap(),
                b"old discovery"
            );
            assert!(root.0.join("registry").join(PAIR_ACTIVE).exists());
        }
    }

    #[test]
    fn changed_identity_fence_leaves_the_intent_and_unmodified_mate() {
        let root = Temp::new();
        let (registry, stage, parent, j) = fixture(&root);
        transition(&registry, &stage, 0);
        transition(&registry, &stage, 1);
        assert!(pair_recover(&registry, &stage, &parent, &j, || Err(REFUSED)).is_err());
        assert_eq!(
            fs::read(root.0.join("registry").join("host")).unwrap(),
            b"new host"
        );
        assert_eq!(
            fs::read(root.0.join("registry").join("discovery")).unwrap(),
            b"old discovery"
        );
        assert!(root.0.join("registry").join(PAIR_ACTIVE).exists());
    }
}
