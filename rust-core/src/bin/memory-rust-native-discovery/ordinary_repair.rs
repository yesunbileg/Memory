//! Explicit repair with an atomic single-launcher replacement.
use super::*;
use rustix::fs::RenameFlags;

const UNSUPPORTED: &str = "repair_unsupported";

fn owned_launcher(dir: &OwnedFd, name: &str) -> R<(String, Stat)> {
    let fd = openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| REFUSED)?;
    let stat = fstat(&fd).map_err(|_| REFUSED)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
        || stat.st_uid != geteuid().as_raw()
        || stat.st_mode & 0o7777 != 0o700
        || stat.st_nlink != 1
        || stat.st_size > 65536
    {
        return Err(REFUSED);
    }
    let mut contents = String::new();
    File::from(fd)
        .take(65_537)
        .read_to_string(&mut contents)
        .map_err(|_| REFUSED)?;
    let after = exact_artifact(
        dir,
        &Artifact {
            name,
            contents: &contents,
            mode: 0o700,
        },
    )?;
    if !same_artifact(&stat, &after) {
        return Err(REFUSED);
    }
    Ok((contents, after))
}

// Single-launcher repair must apply the same byte-exact prior-launcher
// admission as paired repair, including the original Python launcher.
// Never execute a prior launcher or fall back on unrecognized file bytes.
fn check_generated(old: &str, discover: bool, registration: &[OsString]) -> R<()> {
    if ordinary_registration::prior_launcher(registration, discover, old.as_bytes()) {
        Ok(())
    } else {
        Err(REFUSED)
    }
}

fn alias_state(dir: &OwnedFd, name: &str) -> R<Option<Stat>> {
    match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => Ok(Some(stat)),
        Err(Errno::NOENT) => Ok(None),
        Err(_) => Err(REFUSED),
    }
}

fn same_alias(dir: &OwnedFd, name: &str, before: &Option<Stat>) -> R<()> {
    match (before, alias_state(dir, name)?) {
        (None, None) => Ok(()),
        (Some(left), Some(right)) if same_artifact(left, &right) => Ok(()),
        _ => Err(REFUSED),
    }
}

fn same_owned(dir: &OwnedFd, item: &Artifact<'_>, before: &Stat) -> R<()> {
    if same_artifact(&exact_artifact(dir, item)?, before) {
        Ok(())
    } else {
        Err(REFUSED)
    }
}

pub(in super::super) fn run(args: &[OsString], permit_owned_alias: bool) -> R<String> {
    let [helper, digest, python, db, extension, browser, profile] = args else {
        return Err(REFUSED);
    };
    let db = Path::new(db);
    let profile = Path::new(profile);
    let browser = browser.to_str().ok_or(REFUSED)?;
    let extension_text = extension.to_str().ok_or(REFUSED)?;
    if !matches!(browser, "brave" | "chrome" | "chromium")
        || extension_text.len() != 32
        || !extension_text.bytes().all(|b| (b'a'..=b'p').contains(&b))
        || !db.is_absolute()
        || !profile.is_absolute()
    {
        return Err(REFUSED);
    }
    let Some((Some(archive), archive_stamp)) =
        ordinary_stdio::fresh_registration_identity(db).map_err(|_| REFUSED)?
    else {
        return Ok(UNSUPPORTED.to_owned());
    };
    let mut workspace = db.file_name().ok_or(REFUSED)?.to_owned();
    workspace.push(".files");
    let registry = db.with_file_name(workspace).join("native").join(extension);
    if profile.starts_with(&registry) || registry.starts_with(profile.join(HOSTS)) {
        return Err(REFUSED);
    }
    let registration = [
        helper.clone(),
        digest.clone(),
        python.clone(),
        db.as_os_str().to_owned(),
        registry.as_os_str().to_owned(),
        extension.clone(),
        archive.as_str().into(),
    ];
    let plan = ordinary_registration::verified_plan(&registration).ok_or(REFUSED)?;
    let hosts = profile.join(HOSTS);
    let registry_dir = open_chain(&registry, false)?.ok_or(REFUSED)?;
    let hosts_dir = open_chain(&hosts, false)?.ok_or(REFUSED)?;
    if fstat(&registry_dir).map_err(|_| REFUSED)?.st_mode & 0o7777 != 0o700 {
        return Err(REFUSED);
    }

    let descriptor = Artifact {
        name: "extension-connection.json",
        contents: &plan.descriptor,
        mode: 0o600,
    };
    let host_name = format!("org.ai_memory.archive_{archive}.json");
    let host_manifest = Artifact {
        name: &host_name,
        contents: &plan.host_manifest,
        mode: 0o600,
    };
    let descriptor_stamp = exact_artifact(&registry_dir, &descriptor)?;
    let manifest_stamp = exact_artifact(&hosts_dir, &host_manifest)?;
    let alias_name = format!("org.ai_memory.connect_{extension_text}.json");
    let alias = Artifact {
        name: &alias_name,
        contents: &plan.discovery_manifest,
        mode: 0o600,
    };
    let original_alias = alias_state(&hosts_dir, &alias_name)?;
    let owned_alias = exact_artifact(&hosts_dir, &alias).ok();
    if content_stamp(&registry_dir, PAIR_ACTIVE)?.is_some() {
        if !permit_owned_alias || owned_alias.is_none() {
            return Err(REFUSED);
        }
        return pair_receipt(
            helper, digest, python, db, &registry, extension, &archive, browser, profile,
        );
    }
    if owned_alias.is_some() && !permit_owned_alias {
        return Ok(UNSUPPORTED.to_owned());
    }
    let host = Artifact {
        name: "host",
        contents: &plan.host_launcher,
        mode: 0o700,
    };
    let discovery = Artifact {
        name: "discovery",
        contents: &plan.discovery_launcher,
        mode: 0o700,
    };
    let (old_host, host_stamp) = owned_launcher(&registry_dir, host.name)?;
    let (old, old_stamp, new, mate) = if owned_alias.is_some() {
        let (old_discovery, discovery_stamp) = owned_launcher(&registry_dir, discovery.name)?;
        let host_stale = old_host != host.contents;
        let discovery_stale = old_discovery != discovery.contents;
        if host_stale && discovery_stale {
            return pair_receipt(
                helper, digest, python, db, &registry, extension, &archive, browser, profile,
            );
        }
        if discovery_stale {
            (
                old_discovery,
                discovery_stamp,
                discovery,
                Some((host, host_stamp)),
            )
        } else {
            (
                old_host,
                host_stamp,
                host,
                Some((discovery, discovery_stamp)),
            )
        }
    } else {
        (old_host, host_stamp, host, None)
    };
    rustix::fs::flock(
        &registry_dir,
        rustix::fs::FlockOperation::NonBlockingLockExclusive,
    )
    .map_err(|_| REFUSED)?;
    if content_stamp(&registry_dir, PAIR_ACTIVE)?.is_some() {
        return Err(REFUSED);
    }
    if old != new.contents {
        check_generated(&old, new.name == "discovery", &registration)?;
    }
    let output = serde_json::json!({
        "connection_file": registry.join(descriptor.name).to_str().ok_or(REFUSED)?,
        "transport": "native", "browser": browser, "auto_connect": owned_alias.is_some(),
    })
    .to_string();

    let fence = || -> R<()> {
        still_at(&registry, &registry_dir)?;
        still_at(&hosts, &hosts_dir)?;
        same_owned(&registry_dir, &descriptor, &descriptor_stamp)?;
        same_owned(&hosts_dir, &host_manifest, &manifest_stamp)?;
        same_alias(&hosts_dir, &alias_name, &original_alias)?;
        if let Some(alias_stamp) = &owned_alias {
            same_owned(&hosts_dir, &alias, alias_stamp)?;
        }
        if let Some((artifact, stat)) = &mate {
            same_owned(&registry_dir, artifact, stat)?;
        }
        if ordinary_stdio::registration_identity(db, &archive)? != Some(archive_stamp) {
            return Err(REFUSED);
        }
        still_at(&registry, &registry_dir)?;
        still_at(&hosts, &hosts_dir)
    };
    fence()?;
    let old_artifact = Artifact {
        contents: &old,
        ..new
    };
    same_owned(&registry_dir, &old_artifact, &old_stamp)?;
    if old == new.contents {
        return Ok(output);
    }
    let mut staged = Stage::create(&registry_dir, &[new])?;
    // Repair cleanup always validates the exact bytes as well as the inode,
    // including after rollback or a before-exchange refusal.
    staged.published = true;
    let new_stamp = exact_artifact(&staged.dir, &new)?;
    fence()?;
    same_owned(&registry_dir, &old_artifact, &old_stamp)?;
    same_owned(&staged.dir, &new, &new_stamp)?;
    if content_stamp(&registry_dir, &staged.name)?
        != Some(stamp(&fstat(&staged.dir).map_err(|_| REFUSED)?))
    {
        return Err(REFUSED);
    }

    let exchange = || {
        renameat_with(
            &registry_dir,
            new.name,
            &staged.dir,
            new.name,
            RenameFlags::EXCHANGE,
        )
    };
    exchange().map_err(|_| COMMITTED_UNCONFIRMED)?;
    let displaced = statat(&staged.dir, new.name, AtFlags::SYMLINK_NOFOLLOW).ok();
    // Linux rename may advance ctime. Verify the exact owned inode and bytes.
    let swapped = || -> R<()> {
        if stamp(&exact_artifact(&registry_dir, &new)?) != stamp(&new_stamp)
            || stamp(&exact_artifact(&staged.dir, &old_artifact)?) != stamp(&old_stamp)
            || content_stamp(&registry_dir, &staged.name)?
                != Some(stamp(&fstat(&staged.dir).map_err(|_| REFUSED)?))
        {
            return Err(REFUSED);
        }
        Ok(())
    };
    let verified = swapped()
        .and_then(|()| fsync(&staged.dir).map_err(|_| REFUSED))
        .and_then(|()| fsync(&registry_dir).map_err(|_| REFUSED))
        .and_then(|()| fence())
        .and_then(|()| swapped());
    if verified.is_err() {
        // If an entry changed just before the exchange, put that
        // displaced entry back untouched, not the preflight snapshot.
        // Never swap over an active or displaced entry that changed again.
        let can_restore = || -> R<()> {
            still_at(&registry, &registry_dir)?;
            if stamp(&exact_artifact(&registry_dir, &new)?) != stamp(&new_stamp)
                || content_stamp(&registry_dir, &staged.name)?
                    != Some(stamp(&fstat(&staged.dir).map_err(|_| REFUSED)?))
            {
                return Err(REFUSED);
            }
            same_alias(&staged.dir, new.name, &displaced)
        };
        if displaced.is_none() || can_restore().is_err() || exchange().is_err() {
            staged.armed = false;
        } else {
            let _ = fsync(&staged.dir);
            let _ = fsync(&registry_dir);
        }
        return Err(COMMITTED_UNCONFIRMED);
    }
    staged.files[0].1 = stamp(&old_stamp);
    staged.files[0].2 = old;
    Ok(output)
}

#[cfg(test)]
mod admission_tests {
    use super::*;

    #[test]
    fn single_repair_admits_exact_legacy_launcher_only_for_its_bound_role() {
        let archive = "b".repeat(32);
        let extension = "a".repeat(32);
        let origin = format!("chrome-extension://{extension}/");
        let registration: Vec<OsString> = [
            "/new/helper",
            &"c".repeat(64),
            "/new/python",
            "/private/archive.sqlite",
            "/private/registry",
            &extension,
            &archive,
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        for discover in [false, true] {
            let flag = if discover { "--discover " } else { "" };
            let old = format!(
                "#!/bin/sh\nexec '/old install/python' -m ai_memory.native {flag}/private/archive.sqlite {archive} {origin} \"$@\"\n"
            );
            assert_eq!(check_generated(&old, discover, &registration), Ok(()));
            assert_eq!(
                check_generated(&old, !discover, &registration),
                Err(REFUSED)
            );
            for edited in [
                format!("{old}# edited\n"),
                old.replace("/private/archive.sqlite", "/foreign/archive.sqlite"),
                old.replace(
                    &origin,
                    "chrome-extension://pppppppppppppppppppppppppppppppp/",
                ),
                old.replace(&archive, &"d".repeat(32)),
                old.replace("'/old install/python'", "'relative python'"),
            ] {
                assert_eq!(
                    check_generated(&edited, discover, &registration),
                    Err(REFUSED)
                );
            }
        }
    }
}
