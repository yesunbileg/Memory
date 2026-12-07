//! Pure local Docs mirror admission. No archive, provider or mutation authority.
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::io::{self, Read, Write};

const MAX_PACKET: usize = 8 * 1024 * 1024;
const RECEIPT: &str = "Memory publication receipt ";

#[derive(Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Source {
        version: u64,
        segment_id: String,
        mapped_segment: String,
        content_hash: String,
        source_revision: u64,
        revision: u64,
        document_id: String,
        remote_document_id: Option<String>,
    },
    Journal {
        version: u64,
        text: String,
        prefix: String,
        written_hash: String,
    },
}

fn hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn identifier(value: &str) -> bool {
    let count = value.chars().count();
    (1..=512).contains(&count)
}

fn classify(request: Request) -> Result<&'static [u8], ()> {
    match request {
        Request::Source {
            version,
            segment_id,
            mapped_segment,
            content_hash,
            source_revision,
            revision,
            document_id,
            remote_document_id,
        } => {
            if version != 1
                || !identifier(&segment_id)
                || !identifier(&mapped_segment)
                || !identifier(&document_id)
                || remote_document_id
                    .as_deref()
                    .is_some_and(|id| !identifier(id))
                || (!content_hash.is_empty() && !hex(&content_hash, 64))
                || source_revision > i64::MAX as u64
                || revision > i64::MAX as u64
            {
                return Err(());
            }
            let eligible = segment_id == mapped_segment
                && !content_hash.is_empty()
                && source_revision == revision
                && remote_document_id.as_deref() == Some(document_id.as_str());
            Ok(if eligible { b"eligible\n" } else { b"skip\n" })
        }
        Request::Journal {
            version,
            text,
            prefix,
            written_hash,
        } => {
            if version != 1 || !hex(&written_hash, 64) {
                return Err(());
            }
            let receipt = prefix
                .strip_prefix(RECEIPT)
                .and_then(|suffix| suffix.strip_suffix('\n'))
                .ok_or(())?;
            if !hex(receipt, 24) {
                return Err(());
            }
            let exact = text
                .strip_prefix(prefix.as_str())
                .is_some_and(|body| format!("{:x}", Sha256::digest(body.as_bytes())) == written_hash);
            Ok(if exact { b"candidate\n" } else { b"blocked\n" })
        }
    }
}

pub(super) fn serve() -> Result<(), ()> {
    let mut wire = Vec::new();
    io::stdin()
        .lock()
        .take((MAX_PACKET + 1) as u64)
        .read_to_end(&mut wire)
        .map_err(|_| ())?;
    if wire.len() > MAX_PACKET {
        return Err(());
    }
    let request = serde_json::from_slice::<Request>(&wire).map_err(|_| ())?;
    let reply = classify(request)?;
    let mut stdout = io::stdout().lock();
    stdout.write_all(reply).map_err(|_| ())?;
    stdout.flush().map_err(|_| ())
}
