//! Static, width-aware terminal view of one verified offline chronology page.

use crate::{storage::ChronologicalPage, tui_progress::ProgressView};
use unicode_width::UnicodeWidthChar;

pub const MIN_WIDTH: usize = 32;
pub const MAX_WIDTH: usize = 120;
pub const DEFAULT_WIDTH: usize = 80;

/// Render an ASCII-first, non-interactive view. The only optional progress
/// panel is explicitly synthetic; a closed backup does not contain live telemetry.
pub fn render(page: &ChronologicalPage, width: usize, demo: Option<&ProgressView>) -> String {
    let width = width.clamp(MIN_WIDTH, MAX_WIDTH);
    let mut out = String::new();
    out.push_str("Memory | offline backup preview\n");
    write_wrapped(
        &mut out,
        "Metadata only. Newest first. Times in UTC.",
        width,
    );
    out.push('\n');
    if page.items.is_empty() {
        out.push_str("No archived conversations.\n");
    }
    let wide = width >= 72 && !page.items.is_empty();
    if wide {
        out.push_str("Conversation ID     UTC                          Messages  Revision\n");
    }
    for item in &page.items {
        let utc = utc_label(item.epoch_seconds);
        if wide {
            let row = format!(
                "{:<19} {:<28} {:>8} {:>9}",
                item.id, utc, item.message_count, item.revision
            );
            if row.len() <= width {
                out.push_str(&row);
                out.push('\n');
                continue;
            }
        }
        write_wrapped(&mut out, &item.id, width);
        write_wrapped(&mut out, &format!("  {utc}"), width);
        write_wrapped(
            &mut out,
            &format!(
                "  Messages: {}  Revision: {}",
                item.message_count, item.revision
            ),
            width,
        );
    }
    out.push('\n');
    if page.has_more {
        write_wrapped(
            &mut out,
            "First page only; more conversations exist.",
            width,
        );
    }
    if let Some(view) = demo {
        out.push_str("DEMO ONLY: no live sync\n");
        write_wrapped(&mut out, &view.phase_label, width);
        for metric in &view.metrics {
            write_wrapped(&mut out, metric, width);
        }
    } else {
        out.push_str("Live sync is not shown offline.\n");
    }
    out
}

fn write_wrapped(out: &mut String, text: &str, width: usize) {
    let padding = text.bytes().take_while(|byte| *byte == b' ').count().min(4);
    let mut used = padding;
    out.extend(std::iter::repeat_n(' ', padding));
    for word in text.split_whitespace() {
        let len = word
            .chars()
            .map(|ch| ch.width().unwrap_or(0))
            .sum::<usize>();
        if used > padding && used + 1 + len > width {
            out.push('\n');
            out.extend(std::iter::repeat_n(' ', padding));
            used = padding;
        }
        if used > padding {
            out.push(' ');
            used += 1;
        }
        for ch in word.chars() {
            let cells = ch.width().unwrap_or(0);
            if used + cells > width {
                out.push('\n');
                used = 0;
            }
            out.push(ch);
            used += cells;
        }
    }
    out.push('\n');
}

pub(crate) fn utc_label(epoch: f64) -> String {
    // The chronology uses zero as the "no usable timestamp" key.
    if epoch == 0.0 || !(-62_135_683_200.0..253_402_387_200.0).contains(&epoch) {
        return "No timestamp".to_owned();
    }
    let micros = (epoch * 1_000_000.0).round() as i64;
    let seconds = micros.div_euclid(1_000_000);
    let fraction = micros.rem_euclid(1_000_000);
    let clock = seconds.rem_euclid(86_400);
    // Convert a signed Unix day to proleptic Gregorian civil components.
    let day = seconds.div_euclid(86_400) + 719_468;
    let era = day.div_euclid(146_097);
    let era_day = day.rem_euclid(146_097);
    let year_in_era = (era_day - era_day / 1460 + era_day / 36_524 - era_day / 146_096) / 365;
    let mut year = 400 * era + year_in_era;
    let day_of_year = era_day - (365 * year_in_era + year_in_era / 4 - year_in_era / 100);
    let march_month = (5 * day_of_year + 2) / 153;
    let month_day = day_of_year - (153 * march_month + 2) / 5 + 1;
    let month = march_month + if march_month < 10 { 3 } else { -9 };
    if month <= 2 {
        year += 1;
    }
    let (hour, minute, second) = (clock / 3600, clock / 60 % 60, clock % 60);
    format!("{year:04}-{month:02}-{month_day:02}T{hour:02}:{minute:02}:{second:02}.{fraction:06}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_dates_include_negative_epoch_and_unknown() {
        assert_eq!(utc_label(-0.5), "1969-12-31T23:59:59.500000Z");
        assert_eq!(utc_label(0.0), "No timestamp");
        assert_eq!(utc_label(951_782_400.0), "2000-02-29T00:00:00.000000Z");
    }
}
