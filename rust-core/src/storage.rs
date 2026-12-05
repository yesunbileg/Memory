//! Read-only local chronology projection. The caller owns the live read snapshot.

use std::{cmp::Ordering, collections::BinaryHeap};

use rusqlite::{Row, Transaction};

use crate::validate_live_owner;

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

fn aware_timestamp(value: &str) -> Option<f64> {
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
    // Python's aware timestamp conversion rounds the exact rational result once.
    // For ordinary archive dates the microsecond integer is exactly representable.
    let total_micros = seconds * 1_000_000 + micros;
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
    if !(1..=100).contains(&limit) {
        return Err("invalid_limit");
    }
    validate_live_owner(tx)?;
    let mut statement = tx
        .prepare("SELECT id,created_at,updated_at,revision FROM main.conversations")
        .map_err(|_| "not_memory_archive")?;
    let mut rows = statement.query([]).map_err(|_| "not_memory_archive")?;
    let mut ranks = BinaryHeap::with_capacity(limit);
    let mut has_more = false;
    while let Some(row) = rows.next().map_err(|_| "not_memory_archive")? {
        let id: String = row.get(0).map_err(|_| "not_memory_archive")?;
        if !known_id(&id) {
            return Err("not_memory_archive");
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
                let mut weakest = ranks.peek_mut().expect("limit is positive");
                *weakest = rank;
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
