//! Bounded advisory frames on the paired Rust prompt's dedicated stdout pipe.
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::{self, Read};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Frame {
    protocol: String,
    device: u64,
    inode: u64,
    owner: u32,
    phase: Phase,
    ack_bytes: Option<u64>,
    grant_seconds: Option<f64>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Reconcile,
    Upload,
    Readiness,
    Cleanup,
}

#[derive(Default)]
pub(super) struct Frames {
    poisoned: bool,
    partial: Vec<u8>,
    last: Option<Frame>,
}

impl Frames {
    fn update(&mut self, bytes: &[u8]) -> Option<()> {
        for &byte in bytes {
            if byte != b'\n' {
                if self.partial.len() >= 512 {
                    return None;
                }
                self.partial.push(byte);
                continue;
            }
            let frame: Frame = serde_json::from_slice(&self.partial).ok()?;
            self.partial.clear();
            let has_exact_ack = matches!((frame.ack_bytes, frame.grant_seconds),
                (Some(1..=2_097_152), Some(seconds)) if seconds > 0.0 && seconds <= 600.0);
            if frame.protocol != "memory-native-prompt-progress-v1"
                || frame.owner == 0
                || if matches!(frame.phase, Phase::Readiness | Phase::Cleanup) {
                    !has_exact_ack
                } else {
                    frame.ack_bytes.is_some() || frame.grant_seconds.is_some()
                }
                || match &self.last {
                    None => frame.phase != Phase::Reconcile,
                    Some(last) => {
                        (last.owner, last.device, last.inode)
                            != (frame.owner, frame.device, frame.inode)
                            || last.phase >= frame.phase
                            || (frame.phase == Phase::Cleanup
                                && (last.phase != Phase::Readiness
                                    || frame.ack_bytes != last.ack_bytes
                                    || frame.grant_seconds != last.grant_seconds))
                    }
                }
            {
                return None;
            }
            self.last = Some(frame);
        }
        Some(())
    }

    pub(super) fn drain(&mut self, pipe: &mut impl Read) {
        if self.poisoned {
            return;
        }
        let mut bytes = [0; 512];
        // At most four short frames are emitted. Bound polling even if a
        // replacement process writes unexpected data.
        for _ in 0..4 {
            match pipe.read(&mut bytes) {
                Ok(0) => break,
                Ok(n) if self.update(&bytes[..n]).is_some() => (),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                _ => {
                    self.poisoned = true;
                    break;
                }
            }
        }
    }

    pub(super) fn current(&self, archive: (u64, u64)) -> Option<(u32, Value)> {
        let frame = self.last.as_ref()?;
        if self.poisoned || (frame.device, frame.inode) != archive {
            return None;
        }
        let mut value = json!({
            "phase": match frame.phase {
                Phase::Reconcile => "reconcile",
                Phase::Upload => "upload",
                Phase::Readiness => "readiness",
                Phase::Cleanup => "cleanup",
            },
            "batch_id": 1, "tasks_total": 1, "tasks_processed": 0, "tasks_completed": 0,
        });
        if let (Some(bytes), Some(seconds)) = (frame.ack_bytes, frame.grant_seconds) {
            value["upload_bytes_acknowledged"] = json!(bytes);
            value["upload_seconds"] = json!(seconds);
            value["grant_ack_elapsed"] = json!(true);
        }
        Some((frame.owner, value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(phase: &str, bytes: Option<u64>, seconds: Option<f64>) -> String {
        json!({
            "protocol":"memory-native-prompt-progress-v1", "device":9, "inode":12,
            "phase":phase, "owner":24, "ack_bytes":bytes, "grant_seconds":seconds
        })
        .to_string()
            + "\n"
    }

    #[test]
    fn frame_never_treats_ack_as_completion() {
        let mut frames = Frames::default();
        let start = event("reconcile", None, None);
        frames.drain(&mut start[..10].as_bytes());
        assert!(frames.current((9, 12)).is_none());
        frames.drain(&mut start[10..].as_bytes());
        assert!(frames.current((9, 999)).is_none());
        let (_, value) = frames.current((9, 12)).unwrap();
        assert!(value.get("upload_bytes_acknowledged").is_none());
        let body = event("readiness", Some(733), Some(3.2));
        frames.drain(&mut body.as_bytes());
        let (_, value) = frames.current((9, 12)).unwrap();
        assert_eq!(value["tasks_completed"], 0);
        assert_eq!(value["upload_bytes_acknowledged"], 733);
        assert_eq!(value["upload_seconds"], 3.2);
    }

    #[test]
    fn replacement_cleanup_requires_the_same_ack_and_does_not_finish_the_job() {
        for (prior_phase, cleanup_bytes, cleanup_seconds, accepted) in [
            ("readiness", 733, 3.2, true),
            ("readiness", 734, 3.2, false),
            ("readiness", 733, 3.3, false),
            ("upload", 733, 3.2, false),
        ] {
            let mut frames = Frames::default();
            frames.drain(&mut event("reconcile", None, None).as_bytes());
            let ack = (prior_phase == "readiness").then_some(733);
            let time = (prior_phase == "readiness").then_some(3.2);
            frames.drain(&mut event(prior_phase, ack, time).as_bytes());
            frames.drain(
                &mut event("cleanup", Some(cleanup_bytes), Some(cleanup_seconds)).as_bytes(),
            );
            match frames.current((9, 12)) {
                Some((_, value)) => {
                    assert!(accepted);
                    assert_eq!(value["phase"], "cleanup");
                    assert_eq!(value["tasks_completed"], 0);
                    assert_eq!(value["upload_bytes_acknowledged"], 733);
                }
                None => assert!(!accepted),
            }
        }
    }

    #[test]
    fn forged_partial_and_wrong_phase_acks_fail_closed() {
        let mut frames = Frames::default();
        frames.drain(&mut event("reconcile", None, None).as_bytes());
        frames.drain(&mut event("upload", Some(733), Some(3.2)).as_bytes());
        assert!(frames.current((9, 12)).is_none());
        frames.drain(&mut event("readiness", Some(733), Some(3.2)).as_bytes());
        assert!(frames.current((9, 12)).is_none());
    }
}
