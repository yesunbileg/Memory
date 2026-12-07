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

fn launcher(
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
