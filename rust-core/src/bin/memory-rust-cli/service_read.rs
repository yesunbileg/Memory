//! CLI dispatch for the reviewed isolated service projection client.

use memory_rust_catalog::isolated_service_read::{Kind, request};
use std::{
    env,
    ffi::{OsStr, OsString},
    path::{Component, Path},
    process::ExitCode,
    time::Duration,
};

const MCP_CONFIG: [&str; 3] = [
    "AI_MEMORY_MCP_ISOLATED_ENDPOINT",
    "AI_MEMORY_MCP_ISOLATED_SERVICE_UID",
    "AI_MEMORY_MCP_ISOLATED_ARCHIVE_ID",
];

fn enrolled_mcp(
    args: &[OsString],
    config: [Option<OsString>; 3],
    client_uid: u32,
) -> Result<Option<[OsString; 6]>, ()> {
    // A client profile opts in directly; a TUI or browser authorization is
    // not interchangeable with consent to expose MCP archive-wide status.
    if args.last().is_none_or(|arg| arg != "mcp") || config.iter().all(Option::is_none) {
        return Ok(None);
    }
    let [Some(path), Some(uid), Some(identity)] = config else {
        return Err(());
    };
    let pathname = Path::new(&path);
    let id = identity.to_str().ok_or(())?;
    let service_uid: u32 = uid.to_str().ok_or(())?.parse().map_err(|_| ())?;
    if args != [OsString::from("mcp")]
        || !pathname.is_absolute()
        || pathname.file_name().is_none()
        || pathname
            .components()
            .any(|part| part == Component::ParentDir)
        || service_uid == 0
        || client_uid == 0
        || service_uid == client_uid
        || uid != OsStr::new(&service_uid.to_string())
        || id.len() != 32
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    {
        return Err(());
    }
    Ok(Some([
        "--isolated-socket".into(),
        path,
        "--isolated-service-uid".into(),
        uid,
        "--isolated-archive-id".into(),
        identity,
    ]))
}

pub fn from_args(args: &[OsString]) -> Option<ExitCode> {
    match enrolled_mcp(
        args,
        MCP_CONFIG.map(env::var_os),
        rustix::process::geteuid().as_raw(),
    ) {
        Ok(Some(profile)) => return Some(super::installed_command::isolated_mcp(&profile)),
        Ok(None) => {}
        Err(()) => {
            // No stdio consumed, no local DB opened and no provider fallback.
            eprintln!("ai-memory: invalid reviewed isolated MCP endpoint configuration.");
            return Some(ExitCode::from(2));
        }
    }

    if args.first().is_none_or(|flag| flag != "--isolated-socket") {
        return None;
    }
    if let [_, _, uid, _, instance, _, command] = args {
        if uid == "--isolated-service-uid"
            && instance == "--isolated-archive-id"
            && command == "mcp"
        {
            return Some(super::installed_command::isolated_mcp(&args[..6]));
        }
    }
    let result = (|| {
        let [_, path, uid_flag, uid, id_flag, id, command, tail @ ..] = args else {
            return Err("invalid_configuration");
        };
        if uid_flag != "--isolated-service-uid" || id_flag != "--isolated-archive-id" {
            return Err("invalid_configuration");
        }
        let uid: u32 = uid
            .to_str()
            .and_then(|uid| uid.parse().ok())
            .ok_or("invalid_configuration")?;
        let kind = match (command.to_str(), tail) {
            (Some("status"), []) => Kind::Status,
            (Some("show"), [chat]) => Kind::Show(chat.to_str().ok_or("invalid_configuration")?),
            _ => return Err("invalid_configuration"),
        };
        request(
            Path::new(path),
            uid,
            id.to_str().ok_or("invalid_configuration")?,
            kind,
            Duration::from_secs(10),
        )
    })();
    Some(match result {
        Ok(text) => super::output(text.as_bytes(), ExitCode::SUCCESS),
        Err(code) => super::output(
            format!("{{\"error\":{{\"code\":\"{code}\",\"message\":\"Unable to read from the reviewed isolated archive.\"}}}}\n").as_bytes(),
            ExitCode::FAILURE,
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    fn profile() -> [Option<OsString>; 3] {
        [
            Some("/run/user/1234/reviewed/socket".into()),
            Some("1234".into()),
            Some("0123456789abcdef0123456789abcdef".into()),
        ]
    }

    #[test]
    fn only_an_explicit_complete_profile_routes_bare_mcp() {
        let bare = args(&["mcp"]);
        assert_eq!(enrolled_mcp(&bare, [None, None, None], 1235), Ok(None));
        let command = enrolled_mcp(&bare, profile(), 1235).unwrap().unwrap();
        assert_eq!(
            command,
            args(&[
                "--isolated-socket",
                "/run/user/1234/reviewed/socket",
                "--isolated-service-uid",
                "1234",
                "--isolated-archive-id",
                "0123456789abcdef0123456789abcdef",
            ])
            .as_slice()
        );

        assert_eq!(enrolled_mcp(&args(&["status"]), profile(), 1235), Ok(None));
        assert!(enrolled_mcp(&args(&["--db", "/other", "mcp"]), profile(), 1235).is_err());
        assert!(enrolled_mcp(&bare, [None, profile()[1].clone(), None], 1235).is_err());
    }

    #[test]
    fn rejects_an_ambiguous_path_noncanonical_uid_or_wrong_identity_shape() {
        let bare = args(&["mcp"]);
        for (index, invalid) in [
            (0, "relative"),
            (0, "/run/../socket"),
            (0, ""),
            (1, "0"),
            (1, "+1234"),
            (1, "01234"),
            (2, "0123456789ABCDEF0123456789abcdef"),
            (2, "00001234"),
        ] {
            let mut config = profile();
            config[index] = Some(invalid.into());
            assert!(enrolled_mcp(&bare, config, 1235).is_err());
        }
        assert!(enrolled_mcp(&bare, profile(), 0).is_err());
        assert!(enrolled_mcp(&bare, profile(), 1234).is_err());
    }
}
