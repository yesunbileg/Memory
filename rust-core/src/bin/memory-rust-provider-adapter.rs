//! Local provider policy and a supervisor for the existing browser adapter.
use serde::Deserialize;
use std::io::{self, Read, Write};

#[cfg(target_os = "linux")]
#[path = "memory-rust-provider-adapter/docs_channel.rs"]
mod docs_channel;
#[path = "memory-rust-provider-adapter/docs_preflight.rs"]
mod docs_preflight;
#[path = "memory-rust-provider-adapter/docs_receipt.rs"]
mod docs_receipt;
#[path = "memory-rust-provider-adapter/docs_repair.rs"]
mod docs_repair;
#[path = "memory-rust-provider-adapter/inventory_read.rs"]
mod inventory_read;
#[path = "memory-rust-provider-adapter/readiness.rs"]
mod readiness;
#[path = "memory-rust-provider-adapter/setup_status.rs"]
mod setup_status;
#[path = "memory-rust-provider-adapter/upload_finalize.rs"]
mod upload_finalize;
#[cfg(test)]
use inventory_read::MAX_INPUT;
use inventory_read::run;

// The Python SDK boundary projects only type/enum facts, never exception
// strings, provider IDs, credentials, request bodies or arbitrary metadata.
#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Operation {
    Read,
    Drive,
    Upload,
}
#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Commit {
    NotSent,
    Rejected,
    Unknown,
}
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Error {
        operation: Operation,
        // In precedence order: auth, auth-storage, rate, missing, processing,
        // source-timeout, timeout, network.
        matches: [bool; 8],
        loading_auth: bool,
        commit: Commit,
        valid_id: bool,
        start_session: bool,
    },
    Registration {
        started: bool,
        matches: bool,
    },
    Readiness {
        request: readiness::Readiness,
    },
    UploadFinalize {
        request: upload_finalize::Receipt,
    },
    DocsPreflight {
        request: docs_preflight::JournalState,
    },
    DocsRepair {
        request: docs_repair::RepairState,
    },
    DocsReceipt {
        request: docs_receipt::Receipt,
    },
}

fn operation_decision(input: &[u8]) -> Option<String> {
    match serde_json::from_slice(input).ok()? {
        Request::Readiness { request } => Some(readiness::decision(request)),
        Request::DocsPreflight { request } => docs_preflight::decision(request).map(str::to_owned),
        Request::DocsRepair { request } => Some(docs_repair::decision(request).to_owned()),
        Request::DocsReceipt { request } => Some(docs_receipt::decision(request).to_owned()),
        Request::UploadFinalize { request } => {
            upload_finalize::decision(request).map(str::to_owned)
        }
        Request::Registration { started, matches } => Some(
            if !started && matches {
                "allow\n"
            } else {
                "refuse\n"
            }
            .into(),
        ),
        Request::Error {
            operation,
            matches,
            loading_auth,
            commit,
            valid_id,
            start_session,
        } => {
            if (operation != Operation::Upload && (valid_id || start_session))
                || (operation == Operation::Read && commit != Commit::Unknown)
            {
                return None;
            }
            let code = if matches[0] || (loading_auth && matches[1]) {
                "auth_required"
            } else if matches[2] {
                "rate_limited"
            } else if matches[3] {
                "remote_missing"
            } else if matches[4] {
                "processing_failed"
            } else if matches[5] {
                "not_ready"
            } else if matches[6] {
                "timeout"
            } else if matches[7] {
                "network_error"
            } else {
                "notebooklm_error"
            };
            let retain = operation == Operation::Upload && valid_id;
            let not_sent = operation != Operation::Read
                && (commit != Commit::Unknown || (retain && start_session));
            Some(format!(
                "{code}|{}|{}\n",
                u8::from(retain),
                u8::from(not_sent)
            ))
        }
    }
}

fn run_operation(input: impl Read, mut output: impl Write) -> Option<()> {
    const MAX: usize = 1024;
    let mut bytes = Vec::new();
    input.take((MAX + 1) as u64).read_to_end(&mut bytes).ok()?;
    if bytes.len() > MAX {
        return None;
    }
    output
        .write_all(operation_decision(&bytes)?.as_bytes())
        .ok()
}

fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let result = match args.as_slice() {
        #[cfg(target_os = "linux")]
        [arg, node, child @ ..] if arg == "--docs-worker-channel-v1" => {
            docs_channel::run(node, child, io::stdout().lock())
        }
        [arg] if arg == "--provider-adapter-protocol" => io::stdout()
            .lock()
            .write_all(b"memory-rust-provider-adapter-v1\n")
            .ok(),
        [arg] if arg == "--validate-inventory-v1" => run(io::stdin().lock(), io::stdout().lock()),
        [arg] if arg == "--validate-sdk-inventory-v1" => {
            inventory_read::run_read(io::stdin().lock(), io::stdout().lock())
        }
        [arg] if arg == "--summarize-setup-inventory-v1" => {
            setup_status::run(io::stdin().lock(), io::stdout().lock())
        }
        [arg] if arg == "--provider-operation-v1" => {
            run_operation(io::stdin().lock(), io::stdout().lock())
        }
        _ => None,
    };
    if result.is_none() {
        std::process::exit(2);
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_INPUT, run, run_operation};
    use serde_json::json;

    #[test]
    fn error_precedence_and_dispatch_evidence() {
        let categories = [
            "auth_required",
            "auth_required",
            "rate_limited",
            "remote_missing",
            "processing_failed",
            "not_ready",
            "timeout",
            "network_error",
        ];
        for (index, expected) in categories.iter().enumerate() {
            let mut matches = [false; 8];
            matches[index..].fill(true);
            for (operation, commit, valid_id, start_session, retain, not_sent) in [
                ("read", "unknown", false, false, 0, 0),
                ("drive", "rejected", false, false, 0, 1),
                ("drive", "unknown", false, false, 0, 0),
                ("upload", "unknown", true, false, 1, 0),
                ("upload", "unknown", true, true, 1, 1),
                ("upload", "unknown", false, true, 0, 0),
                ("upload", "not_sent", false, false, 0, 1),
            ] {
                let facts = json!({"kind":"error", "operation":operation,
                    "matches":matches,"loading_auth":true,"commit":commit,
                    "valid_id":valid_id,"start_session":start_session});
                let mut out = Vec::new();
                assert_eq!(
                    run_operation(facts.to_string().as_bytes(), &mut out),
                    Some(())
                );
                assert_eq!(out, format!("{expected}|{retain}|{not_sent}\n").as_bytes());
            }
        }
    }

    #[test]
    fn registration_once_only_and_strict_protocol() {
        for (started, matches, expected) in [
            (false, true, b"allow\n".as_slice()),
            (false, false, b"refuse\n"),
            (true, true, b"refuse\n"),
            (true, false, b"refuse\n"),
        ] {
            let facts = json!({"kind":"registration","started":started,"matches":matches});
            let mut out = Vec::new();
            assert_eq!(
                run_operation(facts.to_string().as_bytes(), &mut out),
                Some(())
            );
            assert_eq!(out, expected);
        }
        for bad in [
            br#"{"kind":"registration","started":false,"matches":true,"secret":"synthetic"}"#.as_slice(),
            br#"{"kind":"registration","started":0,"matches":true}"#,
            br#"{"kind":"registration","started":false,"started":true,"matches":true}"#,
            br#"{"kind":"error","operation":"read","matches":[false,false,false,false,false,false,false,false],"loading_auth":false,"commit":"not_sent","valid_id":false,"start_session":false}"#,
            br#"{"kind":"error","operation":"drive","matches":[false,false,false,false,false,false,false,false],"loading_auth":false,"commit":"unknown","valid_id":true,"start_session":false}"#,
            &vec![b' '; 1025],
        ] {
            let mut out = Vec::new();
            assert_eq!(run_operation(bad, &mut out), None);
            assert!(out.is_empty());
        }
    }

    #[test]
    fn typed_decisions() {
        for (input, expected) in [
            ("null", "not-list\n"),
            ("[]", "valid\n"),
            (r#"["61","62","20","00","eda080"]"#, "valid\n"),
            (r#"["61","61"]"#, "invalid-ids\n"),
            (r#"[""]"#, "invalid-ids\n"),
            ("[null]", "invalid-ids\n"),
        ] {
            let mut output = Vec::new();
            assert_eq!(run(input.as_bytes(), &mut output), Some(()));
            assert_eq!(output, expected.as_bytes());
        }
    }

    #[test]
    fn malformed_or_oversized_requests_are_silent() {
        for input in [
            b"{}".as_slice(),
            b"[1]",
            br#"["A0"]"#,
            br#"["f"]"#,
            b"[] trailing",
            &vec![b' '; MAX_INPUT + 1],
        ] {
            let mut output = Vec::new();
            assert_eq!(run(input, &mut output), None);
            assert!(output.is_empty());
        }
    }
}
