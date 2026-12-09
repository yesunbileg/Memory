//! Ordinary connect and bounded explicit repair in paired candidate wheels.
//! Unsupported inputs decline before dispatch; unknown completion never retries.

use std::{
    env,
    ffi::OsString,
    fs,
    io::Read,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
};

use serde::Deserialize;
use sha2::{Digest, Sha256};

pub(super) struct Args {
    archive: Option<PathBuf>,
    profile: Option<PathBuf>,
    browser: String,
    extension: String,
    repair: bool,
}

pub(super) fn parse(args: &[OsString]) -> Option<Args> {
    let (archive, rest) = match args {
        [db, path, verb, rest @ ..] if db == "--db" && verb == "connect" => {
            let path = path.to_str()?;
            if path.is_empty() || path.starts_with(['~', '-']) {
                return None;
            }
            (Some(PathBuf::from(path)), rest)
        }
        [verb, rest @ ..] if verb == "connect" => (None, rest),
        _ => return None,
    };
    let (mut extension, mut browser, mut profile) = (None, None, None);
    let mut repair = false;
    let mut opts = rest.iter();
    while let Some(option) = opts.next() {
        let key = option.to_str()?;
        if key == "--repair-native" {
            if repair {
                return None;
            }
            repair = true;
            continue;
        }
        let value = opts.next()?.to_str()?;
        match key {
            "--extension-id"
                if extension.is_none()
                    && value.len() == 32
                    && value.bytes().all(|b| (b'a'..=b'p').contains(&b)) =>
            {
                extension = Some(value.to_owned());
            }
            "--browser"
                if browser.is_none() && matches!(value, "brave" | "chrome" | "chromium") =>
            {
                browser = Some(value.to_owned());
            }
            "--browser-user-data-dir"
                if profile.is_none() && !value.is_empty() && !value.starts_with(['~', '-']) =>
            {
                profile = Some(PathBuf::from(value));
            }
            _ => return None,
        }
    }
    Some(Args {
        archive,
        profile,
        browser: browser.unwrap_or_else(|| "brave".to_owned()),
        extension: extension?,
        repair,
    })
}

fn protected_parent(path: &Path, uid: u32) -> Option<()> {
    let parent = path.parent()?;
    if !path.is_absolute() || parent.canonicalize().ok()? != parent {
        return None;
    }
    for dir in parent.ancestors() {
        let info = fs::symlink_metadata(dir).ok()?;
        if !info.is_dir()
            || (info.uid() != uid && info.uid() != 0)
            || (info.mode() & 0o022 != 0 && info.mode() & 0o1000 == 0)
        {
            return None;
        }
    }
    Some(())
}

pub(super) fn wheel_python(shim: &Path, uid: u32) -> Option<PathBuf> {
    protected_parent(shim, uid)?;
    let mut script = fs::File::open(shim).ok()?.take(4096);
    let mut contents = Vec::new();
    script.read_to_end(&mut contents).ok()?;
    let newline = contents.iter().position(|v| *v == b'\n')?;
    let first = contents[..newline].strip_prefix(b"#!")?;
    // A wheel in a path with spaces may use a shell trampoline. That and
    // arbitrary env launchers retain the existing Python path.
    if first.is_empty()
        || first
            .iter()
            .any(|v| v.is_ascii_whitespace() || v.is_ascii_control())
    {
        return None;
    }
    let py = Path::new(std::str::from_utf8(first).ok()?);
    if py.parent() != shim.parent() {
        return None;
    }
    let interpreter = py.canonicalize().ok()?;
    protected_parent(&interpreter, uid)?;
    super::trusted_script(&interpreter, uid).then(|| py.to_owned())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    connection_file: PathBuf,
    transport: String,
    browser: String,
    auto_connect: bool,
}

enum Outcome {
    Decline,
    Installed,
    Refused,
    Unknown,
}

#[derive(Clone, Copy)]
enum Operation {
    Fresh,
    RepairOne,
    RepairPaired,
}
impl Operation {
    fn wire(self) -> &'static str {
        match self {
            Self::Fresh => "--ordinary-connect-fresh",
            Self::RepairOne => "--ordinary-repair-one-launcher",
            Self::RepairPaired => "--ordinary-repair-paired",
        }
    }
}

fn verify_reply(stdout: &[u8], descriptor: &Path, browser: &str, operation: Operation) -> Outcome {
    let repair = !matches!(operation, Operation::Fresh);
    match stdout {
        b"existing_profile\n" | b"legacy_archive\n" if !repair => return Outcome::Decline,
        b"repair_unsupported\n" if repair => return Outcome::Decline,
        b"registration_refused\n" | b"repair_refused\n" => return Outcome::Refused,
        _ => {}
    }
    if stdout.len() < 8192
        && serde_json::from_slice::<Receipt>(stdout).is_ok_and(|receipt| {
            receipt.connection_file == descriptor
                && receipt.transport == "native"
                && receipt.browser == browser
                // A scoped repair can preserve our discovery alias or leave
                // an absent/foreign alias untouched. Fresh setup must own it.
                && match operation {
                    Operation::Fresh => receipt.auto_connect,
                    Operation::RepairOne => !receipt.auto_connect,
                    Operation::RepairPaired => true,
                }
        })
    {
        Outcome::Installed
    } else {
        Outcome::Unknown
    }
}

pub(super) fn try_run(argv: &[OsString], helper: &Path, uid: u32) -> Option<ExitCode> {
    let Args {
        archive,
        profile,
        browser,
        extension,
        repair,
    } = parse(argv)?;
    protected_parent(helper, uid)?;
    let info = fs::symlink_metadata(helper).ok()?;
    if !super::trusted_script(helper, uid)
        || info.nlink() != 1
        || info.len() > 128 * 1024 * 1024
        || !fs::metadata("/usr/bin/sha256sum").is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0)
    {
        return None;
    }
    // Old registration wire slot is inert, including on launcher refusal.
    let inert = Path::new("/usr/bin/false");
    if !super::trusted_mcp_elf(inert, uid) {
        return None;
    }
    let archive = archive
        .unwrap_or_else(|| {
            env::var_os("AI_MEMORY_DB")
                .map_or_else(|| PathBuf::from("data/conversations.sqlite"), PathBuf::from)
        })
        .canonicalize()
        .ok()?;
    let profile = match profile {
        Some(reported) => reported.canonicalize().ok()?,
        None => {
            let config = env::var_os("XDG_CONFIG_HOME")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
                .or_else(|| Some(PathBuf::from(env::var_os("HOME")?).join(".config")))?;
            let folder = match browser.as_str() {
                "brave" => "BraveSoftware/Brave-Browser",
                "chrome" => "google-chrome",
                "chromium" => "chromium",
                _ => return None,
            };
            config.join(folder)
        }
    };
    if !profile.is_absolute() {
        return None;
    }
    archive.to_str()?;
    profile.to_str()?;
    let mut parent = archive.file_name()?.to_owned();
    parent.push(".files");
    let descriptor = archive
        .with_file_name(parent)
        .join("native")
        .join(&extension)
        .join("extension-connection.json");
    let mut file = fs::File::open(helper).ok()?.take(info.len() + 1);
    let mut hasher = Sha256::new();
    let mut buf = [0; 8192];
    let mut size = 0;
    loop {
        let len = file.read(&mut buf).ok()?;
        if len == 0 {
            break;
        }
        size += len as u64;
        hasher.update(&buf[..len]);
    }
    if size != info.len() {
        return None;
    }
    let digest = format!("{:x}", hasher.finalize());

    fn report_unconfirmed() -> Option<ExitCode> {
        eprintln!(
            "ai-memory: Native registration could not confirm completion. Inspect the pairing before retrying."
        );
        Some(ExitCode::FAILURE)
    }
    // Repair may be tested on a wheel whose older trusted helper only
    // supports fresh connect. Capability discovery cannot mutate a pairing.
    let probe = |option: &str, protocol: &[u8]| {
        Command::new(helper)
            .arg(option)
            .env_clear()
            .stdin(Stdio::null())
            .output()
            .is_ok_and(|reply| {
                reply.status.success() && reply.stderr.is_empty() && reply.stdout == protocol
            })
    };
    let operation = if !repair {
        Operation::Fresh
    } else if probe(
        "--ordinary-repair-paired-protocol",
        b"memory-rust-ordinary-repair-paired-v1\n",
    ) {
        Operation::RepairPaired
    } else if probe(
        "--ordinary-repair-one-launcher-protocol",
        b"memory-rust-ordinary-repair-one-launcher-v1\n",
    ) {
        Operation::RepairOne
    } else {
        return None;
    };
    let result = Command::new(helper)
        .arg(operation.wire())
        .arg(helper)
        .arg(digest)
        .arg(inert)
        .arg(archive)
        .arg(&extension)
        .arg(&browser)
        .arg(profile)
        .env_clear()
        .stdin(Stdio::null())
        .output();
    let Ok(result) = result else {
        return report_unconfirmed();
    };
    if !result.status.success() || !result.stderr.is_empty() {
        return report_unconfirmed();
    }
    match verify_reply(&result.stdout, &descriptor, &browser, operation) {
        Outcome::Decline => None,
        Outcome::Installed => Some(super::output(&result.stdout, ExitCode::SUCCESS)),
        Outcome::Refused => {
            eprintln!(
                "ai-memory: Native registration refused conflicting or unverified profile files."
            );
            Some(ExitCode::FAILURE)
        }
        Outcome::Unknown => report_unconfirmed(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repair_does_not_retry_unconfirmed_or_other_commands_declines() {
        let path = Path::new("/descriptor");
        assert!(matches!(
            verify_reply(b"repair_unsupported\n", path, "brave", Operation::RepairOne),
            Outcome::Decline
        ));
        assert!(matches!(
            verify_reply(b"repair_unsupported\n", path, "brave", Operation::Fresh),
            Outcome::Unknown
        ));
        for reply in [
            b"legacy_archive\n".as_slice(),
            b"repair_commit_unconfirmed\n",
        ] {
            assert!(matches!(
                verify_reply(reply, path, "brave", Operation::RepairOne),
                Outcome::Unknown
            ));
        }
        let paired = b"{\"connection_file\":\"/descriptor\",\"transport\":\"native\",\"browser\":\"brave\",\"auto_connect\":false}";
        assert!(matches!(
            verify_reply(paired, path, "brave", Operation::RepairOne),
            Outcome::Installed
        ));
        assert!(matches!(
            verify_reply(paired, path, "brave", Operation::Fresh),
            Outcome::Unknown
        ));
    }

    #[test]
    fn repair_accepts_owned_auto_discovery_receipt_without_relaxing_scope() {
        let path = Path::new("/descriptor");
        let paired_only = br#"{"connection_file":"/descriptor","transport":"native","browser":"brave","auto_connect":false}"#;
        assert!(matches!(
            verify_reply(paired_only, path, "brave", Operation::RepairPaired),
            Outcome::Installed
        ));
        assert!(matches!(
            verify_reply(
                b"repair_unsupported\n",
                path,
                "brave",
                Operation::RepairPaired
            ),
            Outcome::Decline
        ));
        assert!(matches!(
            verify_reply(
                b"registration_commit_unconfirmed\n",
                path,
                "brave",
                Operation::RepairPaired
            ),
            Outcome::Unknown
        ));
        let receipt = br#"{"connection_file":"/descriptor","transport":"native","browser":"brave","auto_connect":true}"#;
        assert!(matches!(
            verify_reply(receipt, path, "brave", Operation::RepairOne),
            Outcome::Unknown
        ));
        assert!(matches!(
            verify_reply(receipt, path, "brave", Operation::RepairPaired),
            Outcome::Installed
        ));
        assert!(matches!(
            verify_reply(receipt, path, "brave", Operation::Fresh),
            Outcome::Installed
        ));
        assert!(matches!(
            verify_reply(receipt, path, "chrome", Operation::RepairPaired),
            Outcome::Unknown
        ));
        assert!(matches!(
            verify_reply(
                receipt,
                Path::new("/other"),
                "brave",
                Operation::RepairPaired
            ),
            Outcome::Unknown
        ));
    }

    #[test]
    fn only_explicit_prewrite_declines_may_fall_back() {
        for reply in [b"existing_profile\n".as_slice(), b"legacy_archive\n"] {
            assert!(matches!(
                verify_reply(reply, Path::new("/unused"), "brave", Operation::Fresh),
                Outcome::Decline
            ));
        }
        for reply in [
            b"existing_profile".as_slice(),
            b"registration_commit_unconfirmed\n",
            b"{}\n",
        ] {
            assert!(matches!(
                verify_reply(reply, Path::new("/unused"), "brave", Operation::Fresh),
                Outcome::Unknown
            ));
        }
    }
}
