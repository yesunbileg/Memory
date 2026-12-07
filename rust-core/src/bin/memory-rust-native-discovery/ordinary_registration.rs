//! Byte-exact ordinary registration renderer. It never opens an archive,
//! browser profile or destination file. The installer retains authority.

use super::isolated_stdio;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{env, ffi::OsString, fmt::Write as _, io::Read, path::Path};

#[derive(Serialize)]
struct Manifest<'a> {
    name: &'a str,
    description: &'a str,
    path: &'a str,
    #[serde(rename = "type")]
    kind: &'a str,
    allowed_origins: [&'a str; 1],
}

#[derive(Serialize)]
struct Descriptor<'a> {
    schema: u8,
    application: &'a str,
    transport: &'a str,
    native_host: &'a str,
    archive_instance_id: &'a str,
}

#[derive(Serialize)]
pub(super) struct Plan {
    pub(super) host_launcher: String,
    pub(super) discovery_launcher: String,
    pub(super) host_manifest: String,
    pub(super) discovery_manifest: String,
    pub(super) descriptor: String,
}

fn artifact(value: &impl Serialize) -> Option<String> {
    let pretty = serde_json::to_string_pretty(value).ok()?;
    // Python json.dumps(indent=2) uses ensure_ascii=True, even for
    // supplementary characters and ASCII DEL.
    let mut output = String::new();
    for unit in pretty.encode_utf16() {
        if unit <= 0x7e {
            output.push(char::from(unit as u8));
        } else {
            write!(output, "\\u{unit:04x}").ok()?;
        }
    }
    output.push('\n');
    Some(output)
}

fn quote(argument: &str) -> String {
    // The ASCII safe word set is Python shlex.quote's, not Unicode \w.
    if !argument.is_empty()
        && argument
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&b))
    {
        return argument.to_owned();
    }
    format!("'{}'", argument.replace('\'', "'\"'\"'"))
}

fn join(args: &[&str]) -> String {
    args.iter()
        .map(|arg| quote(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

pub(super) fn launcher(
    binary: &str,
    mode: &str,
    digest: &str,
    python: &str,
    path: &str,
    archive: &str,
    origin: &str,
) -> String {
    let executable = quote(binary);
    let fail_only = join(&[
        python,
        "-m",
        "ai_memory.native",
        "--ordinary-unavailable",
        mode,
        path,
        archive,
        origin,
    ]);
    let selected = join(&[
        binary,
        "--ordinary-native-stdio",
        mode,
        digest,
        python,
        path,
        archive,
        origin,
    ]);
    format!(
        "#!/bin/sh\nif ! [ -x {executable} ] || ! [ \"$(/usr/bin/sha256sum < {executable} 2>/dev/null)\" = '{digest}  -' ]; then\n  exec {fail_only} \"$@\"\nfi\nexec {selected} \"$@\"\n"
    )
}

fn render(
    binary: &str,
    digest: &str,
    python: &str,
    path: &str,
    directory: &str,
    extension: &str,
    archive: &str,
) -> Option<Plan> {
    if extension.len() != 32
        || !extension.bytes().all(|byte| (b'a'..=b'p').contains(&byte))
        || archive.len() != 32
        || !lower_hex(archive)
        || digest.len() != 64
        || !lower_hex(digest)
        || [binary, python, path, directory]
            .iter()
            .any(|path| !Path::new(path).is_absolute() || path.len() > 4096)
    {
        return None;
    }
    let directory = Path::new(directory);
    let host_path = directory.join("host");
    let discovery_path = directory.join("discovery");
    let host_name = format!("org.ai_memory.archive_{archive}");
    let discovery_name = format!("org.ai_memory.connect_{extension}");
    let origin = format!("chrome-extension://{extension}/");
    Some(Plan {
        host_launcher: launcher(binary, "paired", digest, python, path, archive, &origin),
        discovery_launcher: launcher(binary, "discover", digest, python, path, archive, &origin),
        host_manifest: artifact(&Manifest {
            name: &host_name,
            description: "AI Memory local archive",
            path: host_path.to_str()?,
            kind: "stdio",
            allowed_origins: [&origin],
        })?,
        discovery_manifest: artifact(&Manifest {
            name: &discovery_name,
            description: "AI Memory local archive discovery",
            path: discovery_path.to_str()?,
            kind: "stdio",
            allowed_origins: [&origin],
        })?,
        descriptor: artifact(&Descriptor {
            schema: 2,
            application: "ai-memory",
            transport: "native",
            native_host: &host_name,
            archive_instance_id: archive,
        })?,
    })
}

fn lower_hex(value: &str) -> bool {
    value
        .bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(super) fn verified_plan(args: &[OsString]) -> Option<Plan> {
    let [binary, digest, python, path, directory, extension, archive] = args else {
        return None;
    };
    let digest = digest.to_str()?;
    if env::current_exe().ok()?.as_os_str() != binary
        || !lower_hex(digest)
        || digest.len() != 64
        || isolated_stdio::verify_executable_hash(digest).is_err()
    {
        return None;
    }
    render(
        binary.to_str()?,
        digest,
        python.to_str()?,
        path.to_str()?,
        directory.to_str()?,
        extension.to_str()?,
        archive.to_str()?,
    )
}

pub(super) fn run(args: &[OsString]) -> Option<String> {
    let encoded = serde_json::to_string(&verified_plan(args)?).ok()?;
    (encoded.len() < 65_536).then_some(encoded)
}

// Parse only the generated shell-word subset, then require a byte-exact
// rerender. No command execution or acceptance of arbitrary shell syntax.
fn generated_words(line: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut chars = line.chars().peekable();
    while chars.peek().is_some() {
        let mut word = String::new();
        while let Some(c) = chars.next() {
            match c {
                ' ' => break,
                '\'' | '"' => loop {
                    let next = chars.next()?;
                    if next == c {
                        break;
                    }
                    word.push(next);
                },
                _ => word.push(c),
            }
        }
        words.push(word);
    }
    Some(words)
}

pub(super) fn prior_launcher(args: &[OsString], discover: bool, body: &[u8]) -> bool {
    let [_, _, _, db, _, extension, archive] = args else {
        return false;
    };
    let (Some(db), Some(extension), Some(archive)) =
        (db.to_str(), extension.to_str(), archive.to_str())
    else {
        return false;
    };
    let origin = format!("chrome-extension://{extension}/");
    let mode = if discover { "discover" } else { "paired" };
    let Some(text) = std::str::from_utf8(body).ok() else {
        return false;
    };
    let Some(line) = text
        .lines()
        .last()
        .and_then(|s| s.strip_prefix("exec "))
        .and_then(|s| s.strip_suffix(r#" "$@""#))
    else {
        return false;
    };
    let Some(words) = generated_words(line) else {
        return false;
    };
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let absolute = |p: &str| Path::new(p).is_absolute() && p.len() <= 4096;
    match words.as_slice() {
        [
            binary,
            "--ordinary-native-stdio",
            old_mode,
            digest,
            python,
            old_db,
            old_archive,
            old_origin,
        ] if *old_mode == mode
            && absolute(binary)
            && absolute(python)
            && digest.len() == 64
            && lower_hex(digest)
            && *old_db == db
            && *old_archive == archive
            && *old_origin == origin.as_str() =>
        {
            launcher(binary, mode, digest, python, db, archive, &origin).as_bytes() == body
        }
        [python, "-m", "ai_memory.native", tail @ ..] if absolute(python) => {
            let expected = if discover {
                vec!["--discover", db, archive, origin.as_str()]
            } else {
                vec![db, archive, origin.as_str()]
            };
            *tail == expected[..]
                && format!("#!/bin/sh\nexec {} \"$@\"\n", join(&words)).as_bytes() == body
        }
        _ => false,
    }
}

const MAX_REPAIR_DESCRIPTOR: usize = 65_536;

/// Validate the exact generated descriptor, not a merely equivalent JSON object.
/// The caller holds the original owned-file snapshot and checks it again before
/// replacing launchers. This helper has no archive or profile access.
fn descriptor_archive(content: &[u8]) -> Option<String> {
    let value: serde_json::Value = serde_json::from_slice(content).ok()?;
    let archive = value.get("archive_instance_id")?.as_str()?;
    if archive.len() != 32 || !lower_hex(archive) {
        return None;
    }
    let host = format!("org.ai_memory.archive_{archive}");
    let canonical = artifact(&Descriptor {
        schema: 2,
        application: "ai-memory",
        transport: "native",
        native_host: &host,
        archive_instance_id: archive,
    })?;
    (canonical.as_bytes() == content).then(|| archive.to_owned())
}

pub(super) fn repair_descriptor(args: &[OsString], input: &mut impl Read) -> Option<String> {
    let [digest] = args else {
        return None;
    };
    let digest = digest.to_str()?;
    if digest.len() != 64
        || !lower_hex(digest)
        || isolated_stdio::verify_executable_hash(digest).is_err()
    {
        return None;
    }
    let mut prefix = [0; 4];
    input.read_exact(&mut prefix).ok()?;
    let size = u32::from_ne_bytes(prefix) as usize;
    if size > MAX_REPAIR_DESCRIPTOR {
        return None;
    }
    let mut content = vec![0; size];
    input.read_exact(&mut content).ok()?;
    // Internal one-shot registration IPC must consume the complete request.
    let mut extra = [0; 1];
    if input.read(&mut extra).ok()? != 0 {
        return None;
    }
    let archive = descriptor_archive(&content)?;
    Some(format!("{archive} {:x}", Sha256::digest(&content)))
}
