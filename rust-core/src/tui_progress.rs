//! Experimental pure projection of local sync telemetry for the terminal UI.
//! It does not read the sidecar, control a publisher or replace the Textual UI.
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgressView {
    pub phase_label: String,
    pub metrics: Vec<String>,
}

/// Format sanitized worker/sidecar telemetry into the existing UI copy.
/// Invalid or unknown fields never produce rates or echo raw input.
pub fn render_progress(activity: &Value, compact: bool, show_batch: bool) -> ProgressView {
    let phase = activity["phase"].as_str().unwrap_or_default();
    let (full, short) = match phase {
        "prepare" => ("Илгээх багцыг бэлтгэж байна", "Бэлтгэж байна"),
        "reconcile" => ("Одоо байгаа эхийг тулгаж байна", "Тулгаж байна"),
        "upload" => ("Шинэ хувилбарыг илгээж байна", "Илгээж байна"),
        "readiness" => ("Эх индексжихийг хүлээж байна", "Индекс хүлээж байна"),
        "cleanup" => (
            "Баталгаажуулж, хуучин хувилбарыг цэвэрлэж байна",
            "Баталгаажуулж байна",
        ),
        _ => ("NotebookLM sync явагдаж байна", "Sync явагдаж байна"),
    };
    let phase_label = if compact {
        short.to_owned()
    } else if let Some(segment) = activity["segment_id"]
        .as_str()
        .filter(|id| valid_segment(id))
    {
        format!("{segment} · {full}")
    } else {
        full.to_owned()
    };

    let mut metrics = Vec::with_capacity(4);
    if show_batch {
        match (
            activity["tasks_processed"].as_u64(),
            activity["tasks_total"].as_u64(),
        ) {
            (Some(done), Some(total)) if 0 < total && done <= total => {
                metrics.push(format!(
                    "Багц · {}/{} боловсруулсан · {}%",
                    group_digits(done),
                    group_digits(total),
                    u128::from(done) * 100 / u128::from(total),
                ));
                if let Some(completed) = activity["tasks_completed"].as_u64().filter(|v| *v <= done)
                {
                    metrics.push(format!(
                        "Дууссан · {}/{}",
                        group_digits(completed),
                        group_digits(total),
                    ));
                }
            }
            _ if phase == "upload" => metrics.push("Багцын нийт хэмжээ тодорхойгүй".into()),
            _ => {}
        }
    }
    let measures = [
        payload_line(
            activity,
            "Markdown",
            "upload_bytes_acknowledged",
            "upload_seconds",
        ),
        payload_line(
            activity,
            "Docs",
            "docs_write_bytes_acknowledged",
            "docs_write_seconds",
        ),
    ];
    if show_batch && phase == "upload" && measures.iter().all(Option::is_none) {
        metrics.push("Хурд · эхний баталгаажуулалт хүлээж байна".into());
    }
    metrics.extend(measures.into_iter().flatten());
    ProgressView {
        phase_label,
        metrics,
    }
}

fn valid_segment(id: &str) -> bool {
    id.strip_prefix("SEG-").is_some_and(|digits| {
        (3..=19).contains(&digits.len()) && digits.bytes().all(|d| d.is_ascii_digit())
    })
}

fn group_digits(value: u64) -> String {
    let digits = value.to_string();
    let mut output = String::with_capacity(digits.len() + digits.len() / 3);
    for (idx, digit) in digits.bytes().enumerate() {
        if idx > 0 && (digits.len() - idx) % 3 == 0 {
            output.push(',');
        }
        output.push(char::from(digit));
    }
    output
}

fn payload_line(
    activity: &Value,
    label: &str,
    byte_field: &str,
    time_field: &str,
) -> Option<String> {
    let amount = activity[byte_field].as_i64().filter(|bytes| *bytes > 0)?;
    let duration = &activity[time_field];
    let seconds = if let Some(integer) = duration.as_i64() {
        (integer >= 0).then_some(integer as f64)?
    } else {
        // Python compares the integer limit to a float exactly. 2^63 is the
        // next representable float above i64::MAX and is already invalid.
        const TWO_TO_63: f64 = 9_223_372_036_854_775_808.0;
        duration
            .as_f64()
            .filter(|secs| 0.0 <= *secs && *secs < TWO_TO_63)?
    };
    let bytes = format!("{label} · {}", payload_size(amount as f64));
    // A verified ACK is preserved even when elapsed time cannot produce a
    // ratio; only the rate suffix is omitted in that case.
    if seconds == 0.0 {
        return Some(bytes);
    }
    let average = amount as f64 / seconds;
    if average.is_finite() {
        Some(format!("{bytes} · дундаж {}/с", payload_size(average)))
    } else {
        Some(bytes)
    }
}

fn payload_size(amount: f64) -> String {
    for (divisor, unit) in [
        (1_073_741_824.0, "GiB"),
        (1_048_576.0, "MiB"),
        (1024.0, "KiB"),
    ] {
        if amount >= divisor {
            let scaled = amount / divisor;
            // A finite rate can have hundreds of digits. Keep the numeric
            // token within even the minimum supported terminal width.
            return if scaled >= 1e20 {
                format!("{scaled:.1e} {unit}")
            } else {
                format!("{scaled:.1} {unit}")
            };
        }
    }
    if 0.0 < amount && amount < 1.0 {
        return "<1 B".into();
    }
    format!("{amount:.0} B")
}
