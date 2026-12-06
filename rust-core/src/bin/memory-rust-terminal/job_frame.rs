//! Native layout plan for the normal Mem sync monitor.
//! Raw step text and provider operations remain with the UI owner.

use memory_rust_catalog::tui_progress::render_progress;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{self, Read};

const MAX_PACKET: u64 = 16 * 1024;
const MAX_STEPS: usize = 16;

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Status {
    Running,
    Done,
    Partial,
    Failed,
    Cancelled,
    Stopping,
}

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum StepStatus {
    Pending,
    Running,
    Done,
    Fail,
    Skip,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Step {
    state: StepStatus,
    label_cells: usize,
    detail_cells: usize,
    phase_detail: bool,
    metrics: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    width: usize,
    status: Status,
    auth_required: bool,
    steps: Vec<Step>,
}

#[derive(Serialize)]
struct Layout {
    state: StepStatus,
    hide_detail: bool,
    gap: Option<usize>,
    phase: Option<String>,
    metrics: Vec<String>,
}

#[derive(Serialize)]
struct Frame {
    version: u8,
    steps: Vec<Layout>,
    banner: &'static str,
    done_style: bool,
    show_elapsed: bool,
    step_count: Option<(usize, usize)>,
    stop: bool,
    stop_disabled: bool,
    login: bool,
    close: &'static str,
}

pub(super) fn valid_metrics(data: &Value) -> bool {
    data.as_object().is_some_and(|metrics| {
        metrics.iter().all(|(key, v)| match key.as_str() {
            "phase" => matches!(
                v.as_str(),
                Some("prepare" | "reconcile" | "upload" | "readiness" | "cleanup")
            ),
            "tasks_processed"
            | "tasks_completed"
            | "tasks_total"
            | "upload_bytes_acknowledged"
            | "docs_write_bytes_acknowledged" => v.as_u64().is_some_and(|n| n <= i64::MAX as u64),
            "upload_seconds" | "docs_write_seconds" => {
                v.as_u64().is_some_and(|n| n <= i64::MAX as u64)
                    || v.is_f64()
                        && v.as_f64()
                            .is_some_and(|n| (0.0..9_223_372_036_854_775_808.0).contains(&n))
            }
            _ => false,
        })
    })
}

fn project(request: Request) -> Result<Frame, &'static str> {
    if request.version != 1
        || !(30..=160).contains(&request.width)
        || request.steps.len() > MAX_STEPS
        || request
            .steps
            .iter()
            .any(|s| s.label_cells > 4096 || s.detail_cells > 4096 || !valid_metrics(&s.metrics))
    {
        return Err("invalid_sync_frame");
    }
    let live = matches!(request.status, Status::Running | Status::Stopping);
    let stopping = request.status == Status::Stopping;
    let running = request.status == Status::Running;
    let mut completed = 0;
    let mut layout = Vec::with_capacity(request.steps.len());
    for step in request.steps {
        completed += usize::from(step.state == StepStatus::Done);
        let suppress_detail = stopping && step.state == StepStatus::Running;
        let detail = if suppress_detail {
            0
        } else {
            step.detail_cells
        };
        let occupied = step.label_cells + 2 + detail;
        let gap = if detail > 0 && occupied + 2 > request.width {
            None
        } else {
            Some(request.width.saturating_sub(occupied).max(1))
        };
        let progress = (!stopping)
            .then(|| render_progress(&step.metrics, false, step.state == StepStatus::Running));
        let phase = progress.as_ref().and_then(|v| {
            (step.phase_detail && step.metrics["phase"].is_string()).then(|| v.phase_label.clone())
        });
        layout.push(Layout {
            state: step.state,
            hide_detail: suppress_detail,
            gap,
            phase,
            metrics: progress.map(|v| v.metrics).unwrap_or_default(),
        });
    }
    let count = running.then_some((completed, layout.len()));
    Ok(Frame {
        version: 1,
        steps: layout,
        banner: match request.status {
            Status::Running => "Ажиллаж байна",
            Status::Done => "Дууссан",
            Status::Partial => "Дахин илгээх ажил үлдсэн",
            Status::Failed => "Алдаа гарлаа",
            Status::Cancelled => "Зогсоосон",
            Status::Stopping => "Зогсоож байна…",
        },
        done_style: request.status == Status::Done,
        show_elapsed: live,
        step_count: count,
        stop: live,
        stop_disabled: stopping,
        login: request.status == Status::Failed && request.auth_required,
        close: if live { "Нуух" } else { "Хаах" },
    })
}

pub fn run() -> Result<Vec<u8>, &'static str> {
    let mut bytes = Vec::new();
    io::stdin()
        .lock()
        .take(MAX_PACKET + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "sync_frame_unavailable")?;
    if bytes.len() > MAX_PACKET as usize {
        return Err("invalid_sync_frame");
    }
    let request = serde_json::from_slice(&bytes).map_err(|_| "invalid_sync_frame")?;
    let mut output =
        serde_json::to_vec(&project(request)?).map_err(|_| "sync_frame_unavailable")?;
    output.push(b'\n');
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn build(metrics: Value, status: Status, width: usize) -> Request {
        Request {
            version: 1,
            width,
            status,
            auth_required: false,
            steps: vec![Step {
                state: StepStatus::Running,
                label_cells: 25,
                detail_cells: 44,
                phase_detail: true,
                metrics,
            }],
        }
    }

    #[test]
    fn jobs_bytes_and_wait_are_independent() {
        let frames = [
            build(
                json!({"phase":"upload","tasks_processed":0,"tasks_completed":0,
                   "tasks_total":4,"upload_bytes_acknowledged":0,"upload_seconds":2}),
                Status::Running,
                42,
            ),
            build(
                json!({"phase":"readiness","tasks_processed":2,"tasks_completed":1,
                   "tasks_total":4,"upload_bytes_acknowledged":8192,"upload_seconds":0}),
                Status::Running,
                72,
            ),
        ];
        let frame = project(frames.into_iter().next().unwrap()).unwrap();
        assert_eq!(frame.steps[0].gap, None);
        assert!(frame.steps[0].metrics[2].contains("эхний баталгаажуулалт"));
        assert_eq!(frame.step_count, Some((0, 1)));
        let frame = project(build(
            json!({"phase":"readiness","tasks_processed":2,"tasks_completed":1,
                   "tasks_total":4,"upload_bytes_acknowledged":8192,"upload_seconds":0}),
            Status::Running,
            76,
        ))
        .unwrap();
        assert_eq!(frame.steps[0].gap, Some(5));
        assert_eq!(
            frame.steps[0].phase.as_deref(),
            Some("Эх индексжихийг хүлээж байна")
        );
        assert_eq!(frame.steps[0].metrics[1], "Дууссан · 1/4");
        assert_eq!(frame.steps[0].metrics[2], "Markdown · 8.0 KiB");
    }

    #[test]
    fn stopping_hides_old_transfer_data_and_rejects_planned_bytes() {
        let frame = project(build(
            json!({"phase":"upload","upload_seconds":2,"upload_bytes_acknowledged":50}),
            Status::Stopping,
            42,
        ))
        .unwrap();
        assert!(frame.steps[0].hide_detail && frame.steps[0].metrics.is_empty());
        assert!(frame.stop && frame.stop_disabled && frame.step_count.is_none());
        assert!(project(build(json!({"planned_bytes":16}), Status::Running, 42)).is_err());
    }
}
