#![forbid(unsafe_code)]

//! Explicit-only Linux writer service. No inputs from environment or default
//! archive selection. Reviewed provisioning writes a new inode without
//! starting a listener or adopting the original snapshot's inode.

#[cfg(target_os = "linux")]
fn run() -> std::result::Result<(), &'static str> {
    use memory_rust_catalog::import_writer::isolated_owner::{
        BrowserWriterListener, IsolatedOwner, assess_portable, provision_portable,
    };
    use std::{
        env,
        io::{self, Write},
        path::PathBuf,
    };
    let mut args = env::args_os().skip(1);
    let invalid = "usage: memory-rust-browser-writer [--preprovisioned|--check-preprovisioned] ARCHIVE_DIRECTORY SOCKET CLIENT_UID or [--provision-portable|--assess-portable] EMPTY_PRIVATE_DIRECTORY CLIENT_UID ARCHIVE_ID SHA256 < PORTABLE_ARCHIVE";
    let operation = args.next().ok_or(invalid)?;
    if operation == "--read-metadata" {
        use memory_rust_catalog::isolated_service_read::{Kind, request};
        use std::time::Duration;
        let invalid = "usage: memory-rust-browser-writer --read-metadata SOCKET SERVICE_UID ARCHIVE_ID CHAT_ID";
        let endpoint = PathBuf::from(args.next().ok_or(invalid)?);
        let uid = args
            .next()
            .and_then(|arg| arg.to_str()?.parse::<u32>().ok())
            .ok_or(invalid)?;
        let instance = args.next().ok_or(invalid)?;
        let chat = args.next().ok_or(invalid)?;
        if args.next().is_some() {
            return Err(invalid);
        }
        let payload = request(
            &endpoint,
            uid,
            instance.to_str().ok_or(invalid)?,
            Kind::ConversationMetadata(chat.to_str().ok_or(invalid)?),
            Duration::from_secs(10),
        )?;
        let mut output = io::stdout().lock();
        output
            .write_all(payload.as_bytes())
            .and_then(|_| output.flush())
            .map_err(|_| "metadata_output_failed")?;
        return Ok(());
    }
    if operation == "--provision-portable" || operation == "--assess-portable" {
        let destination = PathBuf::from(args.next().ok_or(invalid)?);
        let uid = args
            .next()
            .and_then(|arg| arg.to_str()?.parse::<u32>().ok())
            .ok_or(invalid)?;
        let instance = args.next().ok_or(invalid)?;
        let sha = args.next().ok_or(invalid)?;
        if args.next().is_some() {
            return Err(invalid);
        }
        let instance = instance.to_str().ok_or(invalid)?;
        let sha = sha.to_str().ok_or(invalid)?;
        let publish = operation == "--provision-portable";
        let receipt = if publish {
            provision_portable(&destination, uid, instance, sha, io::stdin().lock())
        } else {
            assess_portable(&destination, uid, instance, sha, io::stdin().lock())
        }?;
        let mut output = io::stdout().lock();
        writeln!(output, "{receipt}")
            .and_then(|_| output.flush())
            .map_err(|_| {
                if publish {
                    "provision_commit_unconfirmed"
                } else {
                    "provision_assessment_failed"
                }
            })?;
        return Ok(());
    }
    if operation == "--preprovisioned-bound-read" {
        let invalid = "usage: memory-rust-browser-writer --preprovisioned-bound-read ARCHIVE_DIRECTORY SOCKET CLIENT_UID ARCHIVE_ID";
        let archive = PathBuf::from(args.next().ok_or(invalid)?);
        let socket = PathBuf::from(args.next().ok_or(invalid)?);
        let uid = args
            .next()
            .and_then(|arg| arg.to_str()?.parse::<u32>().ok())
            .ok_or(invalid)?;
        let instance = args.next().ok_or(invalid)?;
        if args.next().is_some() {
            return Err(invalid);
        }
        let mut owner = IsolatedOwner::open_bound_read_service(
            &archive,
            uid,
            instance.to_str().ok_or(invalid)?,
        )
        .map_err(|_| "bound_read_start_refused")?;
        let listener =
            BrowserWriterListener::bind(&owner, &socket).map_err(|_| "writer_socket_refused")?;
        loop {
            listener
                .serve_once(&mut owner)
                .map_err(|_| "writer_listener_failed")?;
        }
    }
    if !matches!(
        operation.to_str(),
        Some("--preprovisioned" | "--check-preprovisioned")
    ) {
        return Err(invalid);
    }
    let archive = PathBuf::from(args.next().ok_or(invalid)?);
    let socket = PathBuf::from(args.next().ok_or(invalid)?);
    let uid = args
        .next()
        .and_then(|arg| arg.to_str()?.parse::<u32>().ok())
        .ok_or(invalid)?;
    if args.next().is_some() {
        return Err(invalid);
    }
    if operation == "--check-preprovisioned" {
        IsolatedOwner::check_preprovisioned(&archive, &socket, uid).map_err(|error| {
            use memory_rust_catalog::import_writer::DetachedImportError::*;
            match error {
                OwnerRequired => "writer_preflight_fence_refused",
                Busy => "writer_preflight_busy",
                UnsupportedArchive => "writer_preflight_archive_refused",
                UnsupportedState => "writer_preflight_state_refused",
                _ => "writer_preflight_unavailable",
            }
        })?;
        println!("writer_preflight_ok_not_activated");
        return Ok(());
    }
    let mut owner =
        IsolatedOwner::open_browser_service(&archive, uid).map_err(|_| "writer_start_refused")?;
    let listener =
        BrowserWriterListener::bind(&owner, &socket).map_err(|_| "writer_socket_refused")?;
    loop {
        listener
            .serve_once(&mut owner)
            .map_err(|_| "writer_listener_failed")?;
    }
}

#[cfg(not(target_os = "linux"))]
fn run() -> std::result::Result<(), &'static str> {
    Err("writer_requires_linux")
}

fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            std::process::ExitCode::FAILURE
        }
    }
}
