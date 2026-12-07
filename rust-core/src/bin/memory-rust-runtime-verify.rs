//! Read-only verification of independently pinned, canonical Linux runtime tar bundles.
//! Never extracts or executes a member. The authenticated bytes are sealed before parsing.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod linux {
    use rustix::fs::{self, MemfdFlags, Mode, OFlags, SealFlags};
    use serde::{Deserialize, Serialize};
    use sha2::{Digest, Sha256};
    use std::{
        fs::{File, Metadata},
        io::{Read, Seek, SeekFrom, Write},
        os::unix::fs::MetadataExt,
        path::Path,
    };

    const BLOCK: usize = 512;
    const RECORD: usize = 10240;
    const MAX_MANIFEST: usize = 16 * 1024;
    const MAX_BINARY: usize = 32 * 1024 * 1024;
    const MAX_ARCHIVE: usize = 7 * MAX_BINARY + MAX_MANIFEST + 2 * RECORD;
    const NAMES: [&str; 7] = [
        "memory-rust-catalog",
        "memory-rust-detached-import",
        "memory-rust-mcp",
        "memory-rust-progress",
        "memory-rust-sync-advisory",
        "memory-rust-terminal",
        "memory-rust-cli",
    ];
    type Result<T> = std::result::Result<T, &'static str>;
    const UNAVAILABLE: &str = "runtime_unavailable";
    const MEMBER: &str = "invalid_runtime_member";
    const MANIFEST: &str = "invalid_runtime_manifest";
    const PADDING: &str = "invalid_runtime_padding";

    #[derive(Deserialize, Serialize)]
    #[serde(deny_unknown_fields)]
    struct Binary {
        name: String,
        bytes: usize,
        sha256: String,
    }

    #[derive(Deserialize, Serialize)]
    #[serde(deny_unknown_fields)]
    struct Manifest {
        format_version: u32,
        commit: String,
        rust_version: String,
        os: String,
        architecture: String,
        binaries: Vec<Binary>,
    }

    #[derive(Serialize)]
    pub struct Verified {
        archive_sha256: String,
        #[serde(flatten)]
        manifest: Manifest,
    }

    #[derive(Serialize)]
    pub struct StagePlan {
        receipt: Verified,
        manifest_bytes: usize,
        archive_bytes: u64,
        offsets: Vec<u64>,
    }

    fn hex_pin(s: &str, len: usize) -> bool {
        s.len() == len
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }

    fn stamp(m: &Metadata) -> (u64, u64, u64, i64, i64, i64, i64, u64) {
        (
            m.dev(),
            m.ino(),
            m.size(),
            m.mtime(),
            m.mtime_nsec(),
            m.ctime(),
            m.ctime_nsec(),
            m.nlink(),
        )
    }

    fn snapshot(path: &Path, expected: &str) -> Result<File> {
        let mut source = File::from(
            fs::open(
                path,
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|_| UNAVAILABLE)?,
        );
        let before = source.metadata().map_err(|_| UNAVAILABLE)?;
        // Python fdopen rejects directory descriptors before fstat validation.
        if before.is_dir() {
            return Err(UNAVAILABLE);
        }
        if !before.is_file()
            || before.nlink() != 1
            || before.mode() & 0o022 != 0
            || !(RECORD as u64..=MAX_ARCHIVE as u64).contains(&before.len())
            || before.len() % RECORD as u64 != 0
        {
            return Err("unsafe_runtime_file");
        }
        let mut copy = File::from(
            fs::memfd_create(
                "memory-runtime-verification",
                MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
            )
            .map_err(|_| UNAVAILABLE)?,
        );
        fs::fchmod(&copy, Mode::RUSR | Mode::WUSR).map_err(|_| UNAVAILABLE)?;
        let mut hash = Sha256::new();
        let mut remaining = before.len() as usize;
        let mut buffer = vec![0; 1024 * 1024];
        while remaining != 0 {
            let count = remaining.min(buffer.len());
            let read = source.read(&mut buffer[..count]).map_err(|_| UNAVAILABLE)?;
            if read == 0 {
                return Err("runtime_changed");
            }
            hash.update(&buffer[..read]);
            copy.write_all(&buffer[..read]).map_err(|_| UNAVAILABLE)?;
            remaining -= read;
        }
        if source.read(&mut buffer[..1]).map_err(|_| UNAVAILABLE)? != 0
            || stamp(&source.metadata().map_err(|_| UNAVAILABLE)?) != stamp(&before)
        {
            return Err("runtime_changed");
        }
        fs::fcntl_add_seals(
            &copy,
            SealFlags::WRITE | SealFlags::GROW | SealFlags::SHRINK | SealFlags::SEAL,
        )
        .map_err(|_| UNAVAILABLE)?;
        // Authenticate the sealed descriptor itself: no pathname reread or mutable parse input.
        if format!("{:x}", hash.finalize()) != expected {
            return Err("runtime_digest_mismatch");
        }
        copy.seek(SeekFrom::Start(0)).map_err(|_| UNAVAILABLE)?;
        let mut sealed_hash = Sha256::new();
        loop {
            let count = copy.read(&mut buffer).map_err(|_| UNAVAILABLE)?;
            if count == 0 {
                break;
            }
            sealed_hash.update(&buffer[..count]);
        }
        if format!("{:x}", sealed_hash.finalize()) != expected {
            return Err("runtime_digest_mismatch");
        }
        copy.seek(SeekFrom::Start(0)).map_err(|_| UNAVAILABLE)?;
        Ok(copy)
    }

    // Exact canonical header emitted by Python TarInfo.tobuf(PAX_FORMAT) for
    // short, regular names with default metadata and no extended headers.
    fn header(name: &str, mode: u32, size: usize) -> [u8; BLOCK] {
        let mut h = [0; BLOCK];
        h[..name.len()].copy_from_slice(name.as_bytes());
        h[100..108].copy_from_slice(format!("{mode:07o}\0").as_bytes());
        h[108..116].copy_from_slice(b"0000000\0");
        h[116..124].copy_from_slice(b"0000000\0");
        h[124..136].copy_from_slice(format!("{size:011o}\0").as_bytes());
        h[136..148].copy_from_slice(b"00000000000\0");
        h[148..156].fill(b' ');
        h[156] = b'0';
        h[257..265].copy_from_slice(b"ustar\x0000");
        let sum: u32 = h.iter().map(|&b| u32::from(b)).sum();
        h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        h
    }

    fn member(f: &mut File, name: &str, mode: u32, low: usize, high: usize) -> Result<usize> {
        let mut h = [0; BLOCK];
        f.read_exact(&mut h).map_err(|_| MEMBER)?;
        let field = &h[124..135];
        if h[135] != 0 || !field.iter().all(|b| (b'0'..=b'7').contains(b)) {
            return Err(MEMBER);
        }
        let size = usize::from_str_radix(std::str::from_utf8(field).map_err(|_| MEMBER)?, 8)
            .map_err(|_| MEMBER)?;
        if !(low..=high).contains(&size) || h != header(name, mode, size) {
            return Err(MEMBER);
        }
        Ok(size)
    }

    fn zeros(f: &mut File, size: usize) -> Result<()> {
        let mut bytes = vec![0; size];
        f.read_exact(&mut bytes).map_err(|_| PADDING)?;
        if bytes.iter().any(|&b| b != 0) {
            return Err(PADDING);
        }
        Ok(())
    }

    fn padding(f: &mut File, size: usize) -> Result<()> {
        zeros(f, (BLOCK - size % BLOCK) % BLOCK)
    }

    fn manifest(f: &mut File, commit: &str) -> Result<(Manifest, usize)> {
        let size = member(f, "manifest.json", 0o644, 2, MAX_MANIFEST)?;
        let mut data = vec![0; size];
        f.read_exact(&mut data).map_err(|_| MANIFEST)?;
        padding(f, size)?;
        // Serde structs also accept positional arrays by default. Require JSON
        // objects here, then deserialize the original bytes to reject duplicate keys.
        let shape: serde_json::Value = serde_json::from_slice(&data).map_err(|_| MANIFEST)?;
        if !shape.is_object()
            || !shape
                .get("binaries")
                .and_then(|v| v.as_array())
                .is_some_and(|entries| entries.iter().all(|v| v.is_object()))
        {
            return Err(MANIFEST);
        }
        let m: Manifest = serde_json::from_slice(&data).map_err(|_| MANIFEST)?;
        let count = match m.format_version {
            1 => 6,
            2 => 7,
            _ => return Err(MANIFEST),
        };
        if m.commit != commit {
            return Err("runtime_commit_mismatch");
        }
        if m.os != "linux" || m.architecture != "x86_64" {
            return Err("runtime_platform_mismatch");
        }
        let suffix = m.rust_version.strip_prefix("rustc ").ok_or(MANIFEST)?;
        if !(1..=154).contains(&suffix.len())
            || !suffix.bytes().all(|b| (32..=126).contains(&b))
            || m.binaries.len() != count
        {
            return Err(MANIFEST);
        }
        for (record, name) in m.binaries.iter().zip(NAMES) {
            if record.name != name
                || !(4..=MAX_BINARY).contains(&record.bytes)
                || !hex_pin(&record.sha256, 64)
            {
                return Err(MANIFEST);
            }
        }
        Ok((m, size))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn canonical_header_matches_packager_fields() {
            let h = header("manifest.json", 0o644, 100);
            assert_eq!(&h[148..156], b"010445\0 ");
            assert_eq!(&h[257..265], b"ustar\x0000");
            assert_eq!(&h[329..345], &[0; 16]);
        }

        #[test]
        fn invalid_pins_fail_before_file_open() {
            assert!(matches!(
                verify(Path::new("/does-not-exist"), "A", "bad"),
                Err("invalid_trust_pin")
            ));
            assert!(hex_pin(&"a".repeat(40), 40));
            assert!(!hex_pin(&"A".repeat(40), 40));
        }
    }

    pub fn verify(path: &Path, digest: &str, commit: &str) -> Result<Verified> {
        Ok(stage_plan(path, digest, commit)?.receipt)
    }

    /// Plan offsets are captured only from the fully authenticated sealed tar.
    /// No destination is opened; the caller may reauthenticate and stage it.
    pub fn stage_plan(path: &Path, digest: &str, commit: &str) -> Result<StagePlan> {
        if !hex_pin(digest, 64) || !hex_pin(commit, 40) {
            return Err("invalid_trust_pin");
        }
        let mut f = snapshot(path, digest)?;
        let (m, manifest_bytes) = manifest(&mut f, commit)?;
        let mut offsets = Vec::with_capacity(m.binaries.len());
        let mut buffer = vec![0; 1024 * 1024];
        for record in &m.binaries {
            member(
                &mut f,
                &format!("bin/{}", record.name),
                0o755,
                record.bytes,
                record.bytes,
            )?;
            offsets.push(f.stream_position().map_err(|_| UNAVAILABLE)?);
            let mut remaining = record.bytes;
            let mut hash = Sha256::new();
            while remaining != 0 {
                let count = remaining.min(buffer.len());
                f.read_exact(&mut buffer[..count])
                    .map_err(|_| "invalid_runtime_binary")?;
                if remaining == record.bytes && !buffer[..count].starts_with(b"\x7fELF") {
                    return Err("invalid_runtime_binary");
                }
                hash.update(&buffer[..count]);
                remaining -= count;
            }
            if format!("{:x}", hash.finalize()) != record.sha256 {
                return Err("runtime_binary_digest_mismatch");
            }
            padding(&mut f, record.bytes)?;
        }
        let end = f.stream_position().map_err(|_| UNAVAILABLE)? as usize + 2 * BLOCK;
        zeros(&mut f, 2 * BLOCK + (RECORD - end % RECORD) % RECORD)?;
        if f.read(&mut buffer[..1]).map_err(|_| UNAVAILABLE)? != 0 {
            return Err(PADDING);
        }
        Ok(StagePlan {
            receipt: Verified {
                archive_sha256: digest.to_owned(),
                manifest: m,
            },
            manifest_bytes,
            archive_bytes: f.stream_position().map_err(|_| UNAVAILABLE)?,
            offsets,
        })
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn main() {
    // Positional interface: BUNDLE EXPECTED_SHA256 EXPECTED_COMMIT.
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.len() == 1 && args[0] == "--runtime-verify-protocol" {
        println!("memory-rust-runtime-verify-v1");
        return;
    }
    if args.len() == 1 && args[0] == "--runtime-stage-plan-protocol" {
        println!("memory-rust-runtime-stage-plan-v1");
        return;
    }
    let result = match args.as_slice() {
        [command, path, digest, commit] if command == "--runtime-stage-plan" => {
            match (digest.to_str(), commit.to_str()) {
                (Some(d), Some(c)) => linux::stage_plan(std::path::Path::new(path), d, c)
                    .map(|out| serde_json::to_string(&out).expect("verified plan serializes")),
                _ => Err("invalid_trust_pin"),
            }
        }
        [path, digest, commit] => match (digest.to_str(), commit.to_str()) {
            (Some(d), Some(c)) => linux::verify(std::path::Path::new(path), d, c)
                .map(|out| serde_json::to_string(&out).expect("verified receipt serializes")),
            _ => Err("invalid_trust_pin"),
        },
        _ => Err("invalid_arguments"),
    };
    match result {
        Ok(out) => println!("{out}"),
        Err(code) => {
            eprintln!("{code}");
            std::process::exit(1);
        }
    }
}

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn main() {
    eprintln!("unsupported_host");
    std::process::exit(1);
}
