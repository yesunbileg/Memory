//! A narrow Rust replacement for Policy3's compact-heading wall clock.
//! An unsupported stamp retains the installed authoritative clock path.
use crate::render::CompactClock;
use sha2::{Digest, Sha256};
use std::{fs::File, io::Read as _, os::unix::fs::MetadataExt as _};

const ZONE: &str = "/usr/share/zoneinfo/Asia/Ulaanbaatar";
const PINNED_ZONE_SHA: &str = "a9491746c4dcfeeec1f7427150b4aeef2cca6c6b467ca71f10521ab063c2d9e7";
const MAX_ZONE_BYTES: u64 = 65_536;

/// One approved, privately snapshotted TZif image for preparation. Hashing the
/// reviewed bytes limits trust in the intentionally small TZif footer parser:
/// a different historical table or layout is unsupported, never assumed +08.
pub struct PinnedCompactClock(Vec<u8>);

impl PinnedCompactClock {
    /// Only the installed Linux Python default ZoneInfo first location is
    /// supported. Do not replicate fallback directories or PyPI tzdata.
    pub fn open() -> Option<Self> {
        if std::env::var_os("PYTHONTZPATH").is_some() {
            return None;
        }
        let file = File::open(ZONE).ok()?;
        let stat = file.metadata().ok()?;
        if !stat.is_file() || stat.mode() & 0o022 != 0 || stat.len() > MAX_ZONE_BYTES {
            return None;
        }
        let mut bytes = Vec::new();
        file.take(MAX_ZONE_BYTES + 1).read_to_end(&mut bytes).ok()?;
        Self::approved(bytes)
    }

    fn approved(bytes: Vec<u8>) -> Option<Self> {
        (bytes.len() as u64 <= MAX_ZONE_BYTES
            && format!("{:x}", Sha256::digest(&bytes)) == PINNED_ZONE_SHA)
            .then_some(Self(bytes))
    }

    /// None = deliberately unsupported. Some(None) = exact absent heading
    /// clock. Other empty/invalid, naive and noncanonical strings need Python.
    pub fn compact_clock(&self, stamp: Option<&str>) -> Option<Option<CompactClock>> {
        let Some(stamp) = stamp.filter(|s| !s.is_empty()) else {
            return Some(None);
        };
        let bytes = stamp.as_bytes();
        let micros = crate::storage::aware_timestamp_micros(stamp)?;
        let at_utc = bytes.ends_with(b"Z") || bytes.ends_with(b"+00:00");
        if !(at_utc || bytes.ends_with(b"+08:00")) {
            return None;
        }
        super::current_fixed_eight(&self.0, micros.div_euclid(1_000_000))?;
        let digits = |a: usize, b: usize| -> u16 {
            bytes[a..b]
                .iter()
                .fold(0, |n, c| n * 10 + u16::from(*c - b'0'))
        };
        // The shared ISO parser already verified each digit, Gregorian
        // legality, exact seconds and 1–6 optional fractional digits.
        let mut month = digits(5, 7) as u8;
        let mut day = digits(8, 10) as u8;
        let mut hour = digits(11, 13) as u8;
        let minute = digits(14, 16) as u8;
        if at_utc {
            hour += 8;
            if hour >= 24 {
                hour -= 24;
                let year = digits(0, 4);
                let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
                let cap = match month {
                    2 if leap => 29,
                    2 => 28,
                    4 | 6 | 9 | 11 => 30,
                    _ => 31,
                };
                day += 1;
                if day > cap {
                    day = 1;
                    month += 1;
                    if month == 13 {
                        if year == 9999 {
                            // Python's conversion overflows; do not assert the
                            // local dynamic adapter returns the same outcome.
                            return None;
                        }
                        month = 1;
                    }
                }
            }
        }
        Some(Some(CompactClock {
            month,
            day,
            hour,
            minute,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn bits(clock: Option<CompactClock>) -> Option<[u8; 4]> {
        clock.map(|c| [c.month, c.day, c.hour, c.minute])
    }

    #[test]
    fn rejects_changed_and_unverified_zone_table() {
        assert!(PinnedCompactClock::approved(vec![]).is_none());
        assert!(PinnedCompactClock::approved(b"TZif2\n<+08>-8\n".to_vec()).is_none());
        if let Some(clock) = PinnedCompactClock::open() {
            let mut altered = clock.0;
            altered[5] ^= 1;
            assert!(PinnedCompactClock::approved(altered).is_none());
        }
    }

    #[test]
    #[ignore = "requires reviewed Linux timezone and Python policy fixture"]
    fn matches_exact_resident_python_clock() {
        let clock = PinnedCompactClock::open().expect("exact Linux ZoneInfo bytes");
        let python = std::env::var_os("AI_MEMORY_POLICY_PYTHON").expect("verified Python");
        let oracle = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../src/ai_memory/rust_mcp_policy3_worker.py"
        );
        let cases = [
            None,
            Some(""),
            Some("2016-09-23T15:00:01Z"),
            Some("2016-09-23T23:00:01+08:00"),
            Some("2026-12-31T16:00:00+00:00"),
            Some("2026-12-31T23:59:59.999999+08:00"),
            Some("2024-02-28T23:59:59.1Z"),
            Some("2024-02-29T16:00:00.123456Z"),
            Some("2100-02-28T20:13:12+00:00"),
            Some("2026-09-30T19:37:31Z"),
            Some("9999-12-31T23:59:59.000001+08:00"),
        ];
        let expected = Command::new(python)
            .env_clear().env("LC_ALL", "C.UTF-8")
            .args(["-I", "-B", "-c",
                "import json,runpy,sys; f=runpy.run_path(sys.argv[1])['_clock']; print(json.dumps([f(x) for x in json.loads(sys.argv[2])]))",
                oracle, &serde_json::to_string(&cases).unwrap()])
            .output().unwrap();
        assert!(expected.status.success(), "{:?}", expected.stderr);
        let expected: Vec<Option<[u8; 4]>> = serde_json::from_slice(&expected.stdout).unwrap();
        for (stamp, want) in cases.into_iter().zip(expected) {
            assert_eq!(
                clock.compact_clock(stamp).map(bits),
                Some(want),
                "{stamp:?}"
            );
        }
        for refusal in [
            "2016-09-23T15:00:00.999999Z",
            "2016-09-23T22:59:59+08:00",
            "1984-01-01T00:00:00Z",
            "2026-07-01T10:15",
            "2026-02-30T00:00:00Z",
            "2026-07-01T10:15:03+07:00",
            "2026-07-01T10:15:03-00:00",
            "2026-07-01T10:15:03,1Z",
            "9999-12-31T17:00:00Z",
        ] {
            assert!(clock.compact_clock(Some(refusal)).is_none(), "{refusal}");
        }
    }
}
