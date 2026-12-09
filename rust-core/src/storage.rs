//! Read-only local chronology projection. The caller owns the live read snapshot.

use std::{
    cmp::Ordering,
    collections::BinaryHeap,
    fmt::Write as _,
    fs::{self, File},
    io::{self, Read},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    time::Duration,
};

use rusqlite::{Connection, DatabaseName, OpenFlags, Row, Transaction};

use crate::{CatalogResult, valid_archive, validate_live_owner};

#[derive(Debug, PartialEq)]
pub struct ChronologicalPage {
    pub items: Vec<ChronologicalChat>,
    pub has_more: bool,
}

#[derive(Debug, PartialEq)]
pub struct ChronologicalChat {
    pub id: String,
    pub epoch_seconds: f64,
    pub message_count: i64,
    pub revision: i64,
}

#[derive(PartialEq)]
struct Rank {
    id: String,
    epoch: f64,
    revision: i64,
}

impl Eq for Rank {}

impl PartialOrd for Rank {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Rank {
    fn cmp(&self, other: &Self) -> Ordering {
        // Newest first, with binary conversation ID as the stable tie-breaker.
        // A max heap keeps the weakest retained candidate at the top.
        other
            .epoch
            .total_cmp(&self.epoch)
            .then_with(|| self.id.cmp(&other.id))
            .then_with(|| self.revision.cmp(&other.revision))
    }
}

fn digits(bytes: &[u8]) -> Option<i64> {
    if bytes.is_empty() {
        return None;
    }
    bytes.iter().try_fold(0, |value, byte| {
        if byte.is_ascii_digit() {
            Some(value * 10 + i64::from(*byte - b'0'))
        } else {
            None
        }
    })
}

pub(crate) fn aware_timestamp_micros(value: &str) -> Option<i64> {
    let bytes = value.as_bytes();
    if !(20..=32).contains(&bytes.len())
        || [bytes[4], bytes[7], bytes[10], bytes[13], bytes[16]] != *b"--T::"
    {
        return None;
    }
    let year = digits(&bytes[0..4])?;
    let month = digits(&bytes[5..7])?;
    let day = digits(&bytes[8..10])?;
    let hour = digits(&bytes[11..13])?;
    let minute = digits(&bytes[14..16])?;
    let second = digits(&bytes[17..19])?;
    if year == 0 || !(1..=12).contains(&month) || hour >= 24 || minute >= 60 || second >= 60 {
        return None;
    }

    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let months = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    let month_index = month as usize - 1;
    if day == 0 || day > months[month_index] {
        return None;
    }
    let mut suffix = &bytes[19..];
    let mut micros = 0;
    if let Some(fraction) = suffix.strip_prefix(b".") {
        let n = fraction.iter().take_while(|v| v.is_ascii_digit()).count();
        if !(1..=6).contains(&n) {
            return None;
        }
        micros = digits(&fraction[..n])? * 10_i64.pow(6 - n as u32);
        suffix = &fraction[n..];
    }
    let offset_minutes = match suffix {
        b"Z" => 0,
        [sign @ (b'+' | b'-'), h0, h1, b':', m0, m1] => {
            let offset_hour = digits(&[*h0, *h1])?;
            let offset_minute = digits(&[*m0, *m1])?;
            if offset_hour >= 24 || offset_minute >= 60 {
                return None;
            }
            (offset_hour * 60 + offset_minute) * if *sign == b'+' { 1 } else { -1 }
        }
        _ => return None,
    };

    let prior = year - 1;
    let days_from_epoch = 365 * prior + prior / 4 - prior / 100 + prior / 400 - 719_162
        + months[..month_index].iter().sum::<i64>()
        + day
        - 1;
    let seconds = days_from_epoch * 86_400 + hour * 3_600 + (minute - offset_minutes) * 60 + second;
    Some(seconds * 1_000_000 + micros)
}

// The writer and collector use the stricter canonical parser above. For
// chronology only, normalize deterministic legacy forms accepted by Python's
// datetime.fromisoformat; do not admit host-local (naive) timestamps.
fn read_timestamp_micros(value: &str) -> Option<i64> {
    if let Some(micros) = aware_timestamp_micros(value) {
        return Some(micros);
    }
    let date = value.get(..10)?;
    let rest = value.get(10..)?;
    let separator = rest.chars().next()?;
    let rest = rest.get(separator.len_utf8()..)?;
    let time = rest.get(..8)?;
    if !date.is_ascii() || !time.is_ascii() {
        return None;
    }
    let mut normalized = Vec::with_capacity(32);
    normalized.extend_from_slice(date.as_bytes());
    normalized.push(b'T');
    normalized.extend_from_slice(time.as_bytes());
    let mut suffix = rest.get(8..)?.as_bytes();
    if matches!(suffix.first(), Some(b'.' | b',')) {
        let fraction = &suffix[1..];
        let n = fraction.iter().take_while(|v| v.is_ascii_digit()).count();
        if n == 0 {
            return None;
        }
        // Python truncates fractional seconds after six digits, not rounds.
        normalized.push(b'.');
        normalized.extend_from_slice(&fraction[..n.min(6)]);
        suffix = &fraction[n..];
    }
    if suffix == b"Z" {
        normalized.push(b'Z');
        return aware_timestamp_micros(std::str::from_utf8(&normalized).ok()?);
    }
    let (&sign, offset) = suffix.split_first()?;
    if !matches!(sign, b'+' | b'-') {
        return None;
    }
    let (whole, fraction) = match offset.iter().position(|b| matches!(b, b'.' | b',')) {
        Some(i) => {
            let fractional = &offset[i + 1..];
            if fractional.is_empty() || !fractional.iter().all(u8::is_ascii_digit) {
                return None;
            }
            let n = fractional.len().min(6);
            (
                &offset[..i],
                digits(&fractional[..n])? * 10_i64.pow(6 - n as u32),
            )
        }
        None => (offset, 0),
    };
    let (hours, minutes, seconds) = match whole {
        [h0, h1] => (digits(&[*h0, *h1])?, 0, 0),
        [h0, h1, m0, m1] | [h0, h1, b':', m0, m1] => {
            (digits(&[*h0, *h1])?, digits(&[*m0, *m1])?, 0)
        }
        [h0, h1, m0, m1, s0, s1] | [h0, h1, b':', m0, m1, b':', s0, s1] => (
            digits(&[*h0, *h1])?,
            digits(&[*m0, *m1])?,
            digits(&[*s0, *s1])?,
        ),
        _ => return None,
    };
    if hours >= 24 || minutes >= 60 || seconds >= 60 {
        return None;
    }
    let offset_seconds = hours * 3600 + minutes * 60 + seconds;
    // CPython treats a zero whole-second UTC offset as UTC even if it
    // carries a fractional suffix. For nonzero offsets the fraction is
    // fractional seconds, including the abbreviated hour/minute forms.
    let offset_micros = if offset_seconds == 0 {
        0
    } else {
        offset_seconds * 1_000_000 + fraction
    };
    normalized.push(b'Z');
    let local = aware_timestamp_micros(std::str::from_utf8(&normalized).ok()?)?;
    Some(if sign == b'+' {
        local - offset_micros
    } else {
        local + offset_micros
    })
}

fn aware_timestamp(value: &str) -> Option<f64> {
    // Python's aware timestamp conversion rounds the exact rational result once.
    // For ordinary archive dates the microsecond integer is exactly representable.
    let total_micros = read_timestamp_micros(value)?;
    let magnitude = total_micros.unsigned_abs();
    if magnitude <= 1 << 53 {
        return Some(total_micros as f64 / 1_000_000.0);
    }
    // For distant dates use correctly rounded decimal parsing, avoiding an
    // initial floating-point rounding of the microsecond integer.
    let sign = if total_micros < 0 { "-" } else { "" };
    format!(
        "{sign}{}.{:06}",
        magnitude / 1_000_000,
        magnitude % 1_000_000
    )
    .parse()
    .ok()
}

fn epoch(value: Option<&str>) -> Result<f64, &'static str> {
    match value {
        None | Some("") => Ok(0.0),
        Some(timestamp) => aware_timestamp(timestamp).ok_or("unsupported_timestamp"),
    }
}

fn optional_text<'a>(row: &'a Row<'_>, index: usize) -> Result<Option<&'a str>, &'static str> {
    row.get_ref(index)
        .map_err(|_| "not_memory_archive")?
        .as_str_or_null()
        .map_err(|_| "not_memory_archive")
}

fn known_id(id: &str) -> bool {
    let raw = id.as_bytes();
    raw.len() == 19
        && matches!(
            &raw[..3],
            b"CX-" | b"OC-" | b"CG-" | b"CL-" | b"GM-" | b"CV-"
        )
        && raw[3..]
            .iter()
            .all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(b))
}

/// Project the first 1–100 chronological local conversations under a caller-pinned
/// read-only WAL transaction. No titles, source accounts, or message text are read.
///
/// Mirrors Python's descending updated-or-created POSIX time and ascending ID
/// order for UTC/offset-aware ISO timestamps within this slice's supported
/// format. If a relevant timestamp needs Python's wider parser or host-local
/// timezone interpretation, return a category rather than sorting incorrectly.
/// This is a full conversation-metadata scan, with only O(limit) retained rows.
pub fn chronological_first_page(
    tx: &Transaction<'_>,
    limit: usize,
) -> Result<ChronologicalPage, &'static str> {
    validate_live_owner(tx)?;
    chronological_page(tx, limit, None, None)
}

/// Read a provider's chronology before applying the page limit. The caller
/// must already hold the verified detached transaction; this is not a live
/// provider query.
#[doc(hidden)]
pub fn detached_provider_page(
    tx: &Transaction<'_>,
    limit: usize,
    platform: &str,
) -> CatalogResult<ChronologicalPage> {
    chronological_page(tx, limit, Some(platform), None)
}

/// Bounded chronology for an already-detached archive, with a static metadata predicate.
#[doc(hidden)]
pub type ArchiveMetadataFilter<'a> = dyn Fn(&str, &str, &str, &str) -> bool + 'a;

#[doc(hidden)]
pub fn detached_matching_page(
    tx: &Transaction<'_>,
    limit: usize,
    matches: &ArchiveMetadataFilter<'_>,
) -> CatalogResult<ChronologicalPage> {
    chronological_page(tx, limit, None, Some(matches))
}

fn chronological_page(
    tx: &Transaction<'_>,
    limit: usize,
    platform: Option<&str>,
    matches: Option<&ArchiveMetadataFilter<'_>>,
) -> CatalogResult<ChronologicalPage> {
    if !(1..=100).contains(&limit) {
        return Err("invalid_limit");
    }
    // Keep the unfiltered SQL unchanged for the ordinary catalog scan.
    let sql = if matches.is_some() {
        // Bound display-only metadata before pulling it out of SQLite.
        "SELECT id,created_at,updated_at,revision,substr(title,1,4096),                substr(platform,1,128),substr(project,1,4096) FROM main.conversations"
    } else if platform.is_some() {
        "SELECT id,created_at,updated_at,revision FROM main.conversations WHERE platform=?1"
    } else {
        "SELECT id,created_at,updated_at,revision FROM main.conversations"
    };
    let mut statement = tx.prepare(sql).map_err(|_| "not_memory_archive")?;
    let mut rows = match platform {
        Some(provider) => statement.query([provider]),
        None => statement.query([]),
    }
    .map_err(|_| "not_memory_archive")?;
    let mut ranks = BinaryHeap::with_capacity(limit);
    let mut has_more = false;
    while let Some(row) = rows.next().map_err(|_| "not_memory_archive")? {
        let id: String = row.get(0).map_err(|_| "not_memory_archive")?;
        if !known_id(&id) {
            return Err("not_memory_archive");
        }
        if let Some(matches) = matches {
            let selected = matches(
                &id,
                optional_text(row, 4)?.unwrap_or_default(),
                optional_text(row, 5)?.unwrap_or_default(),
                optional_text(row, 6)?.unwrap_or_default(),
            );
            if !selected {
                continue;
            }
        }
        let mut timestamp = epoch(optional_text(row, 2)?)?;
        if timestamp == 0.0 {
            timestamp = epoch(optional_text(row, 1)?)?;
        }
        let rank = Rank {
            id,
            epoch: timestamp,
            revision: row.get(3).map_err(|_| "not_memory_archive")?,
        };
        if ranks.len() < limit {
            ranks.push(rank);
        } else {
            has_more = true;
            if ranks.peek().is_some_and(|weakest| rank < *weakest) {
                if let Some(mut weakest) = ranks.peek_mut() {
                    *weakest = rank;
                }
            }
        }
    }

    let mut count = tx
        .prepare("SELECT count(*) FROM main.messages WHERE conversation_id=?1")
        .map_err(|_| "not_memory_archive")?;
    let items = ranks
        .into_sorted_vec()
        .into_iter()
        .map(|rank| {
            let message_count = count
                .query_row([&rank.id], |row| row.get(0))
                .map_err(|_| "not_memory_archive")?;
            Ok(ChronologicalChat {
                id: rank.id,
                epoch_seconds: rank.epoch,
                message_count,
                revision: rank.revision,
            })
        })
        .collect::<Result<Vec<_>, &'static str>>()?;
    Ok(ChronologicalPage { items, has_more })
}

// Both CLI modes and the chronology entry point share the same detached
// snapshot gates. Exposed for the companion binary, not for live files.
#[doc(hidden)]
pub fn inspect_detached_snapshot<T>(
    path: &Path,
    inspect: impl FnOnce(&Transaction<'_>) -> CatalogResult<T>,
) -> CatalogResult<T> {
    let snapshot = offline_snapshot(path)?;
    // immutable is only appropriate because the caller supplies a detached,
    // closed backup; it avoids SQLite creating temp archive sidecars.
    let mut db = Connection::open_with_flags(
        snapshot_uri(&snapshot),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .map_err(|_| "archive_unavailable")?;
    if !db
        .is_readonly(DatabaseName::Main)
        .map_err(|_| "archive_unavailable")?
    {
        return Err("archive_unavailable");
    }
    db.busy_timeout(Duration::from_millis(250))
        .map_err(|_| "archive_unavailable")?;
    db.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF; PRAGMA temp_store=MEMORY;")
        .map_err(|_| "archive_unavailable")?;
    let tx = db.transaction().map_err(|_| "archive_unavailable")?;
    valid_archive(&tx)?;
    let result = inspect(&tx)?;
    tx.commit().map_err(|_| "archive_unavailable")?;
    reject_sidecars(&snapshot)?;
    Ok(result)
}

fn reject_sidecars(path: &Path) -> CatalogResult<()> {
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut sidecar = path.as_os_str().to_owned();
        sidecar.push(suffix);
        match fs::symlink_metadata(Path::new(&sidecar)) {
            Ok(_) => return Err("snapshot_required"),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Err("archive_unavailable"),
        }
    }
    Ok(())
}

fn offline_snapshot(path: &Path) -> CatalogResult<PathBuf> {
    let path = path.canonicalize().map_err(|_| "archive_unavailable")?;
    if !path
        .metadata()
        .map_err(|_| "archive_unavailable")?
        .is_file()
    {
        return Err("archive_unavailable");
    }
    reject_sidecars(&path)?;
    let mut header = [0u8; 100];
    File::open(&path)
        .map_err(|_| "archive_unavailable")?
        .read_exact(&mut header)
        .map_err(|error| {
            if error.kind() == io::ErrorKind::UnexpectedEof {
                "not_memory_archive"
            } else {
                "archive_unavailable"
            }
        })?;
    if &header[..16] != b"SQLite format 3\0" {
        return Err("not_memory_archive");
    }
    // SQLite database header bytes 18/19 hold write/read pager versions.
    if header[18..=19] != [1, 1] {
        return Err("snapshot_required");
    }
    Ok(path)
}

fn snapshot_uri(path: &Path) -> String {
    let mut uri = String::from("file:");
    for &byte in path.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            uri.push(char::from(byte));
        } else {
            // Encode Unix path bytes (including non-UTF8) before adding URI options.
            let _ = write!(uri, "%{byte:02X}");
        }
    }
    uri.push_str("?mode=ro&immutable=1");
    uri
}

/// Return the same bounded first-page projection as the live reader, but from
/// a caller-designated, closed, detached SQLite backup. The path guard rejects
/// WAL headers and sidecars, and never opens writable or manages the archive.
pub fn detached_chronological_first_page(
    path: &Path,
    limit: usize,
) -> CatalogResult<ChronologicalPage> {
    inspect_detached_chronology(path, limit, |_, page| Ok(page))
}

/// Use one verified, closed backup transaction for metadata and related
/// reads. The callback must not use this API for an active archive.
#[doc(hidden)]
pub fn inspect_detached_chronology<T>(
    path: &Path,
    limit: usize,
    inspect: impl FnOnce(&Transaction<'_>, ChronologicalPage) -> CatalogResult<T>,
) -> CatalogResult<T> {
    inspect_detached_snapshot(path, |tx| {
        inspect(tx, chronological_page(tx, limit, None, None)?)
    })
}
