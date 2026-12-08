use memory_rust_catalog::{
    privacy::prepare_raw_outbound,
    sync_engine::{JobDisposition, SyncEngine, SyncPayload, SyncProvider, UploadOutcome},
};
use std::{hint::black_box, time::Instant};

struct Fake<'a>(&'a str);
impl SyncProvider for Fake<'_> {
    fn upload_segment(&mut self, payload: &SyncPayload) -> UploadOutcome {
        assert_eq!(payload.content.as_bytes(), self.0.as_bytes());
        black_box(&payload.content_sha256);
        UploadOutcome::Confirmed {
            remote_id: "synthetic".into(),
        }
    }
}
fn percentiles(mut samples: Vec<u128>) -> (u128, u128) {
    samples.sort_unstable();
    (samples[50], samples[95])
}
#[test]
#[ignore = "explicit synthetic latency benchmark"]
fn raw_preparation_and_fake_dispatch() {
    for n in [1_000, 100_000, 1_000_000] {
        let pattern = "Authorization: Bearer synthetic-fixture\r\n";
        let raw = pattern.repeat(n / pattern.len() + 1)[..n].to_owned();
        let mut engine = SyncEngine::new(Fake(&raw));
        let expected = prepare_raw_outbound(&raw).content_sha256;
        let mut preparation = Vec::new();
        let mut dispatch = Vec::new();
        for i in 0..111 {
            let start = Instant::now();
            let prepared = black_box(prepare_raw_outbound(black_box(&raw)));
            let p = start.elapsed().as_nanos();
            assert_eq!(prepared.content.as_bytes(), raw.as_bytes());
            assert_eq!(prepared.content_sha256, expected);
            let start = Instant::now();
            let result = black_box(engine.execute_job(i, "SEG-001", black_box(&raw)));
            let d = start.elapsed().as_nanos();
            assert!(
                matches!(result, JobDisposition::Completed { content_sha256, .. } if content_sha256 == expected)
            );
            if i >= 10 {
                preparation.push(p);
                dispatch.push(d);
            }
        }
        let (p50, p95) = percentiles(preparation);
        let (d50, d95) = percentiles(dispatch);
        println!(
            "bytes={n} samples=101 prep_p50_ns={p50} prep_p95_ns={p95} dispatch_p50_ns={d50} dispatch_p95_ns={d95}"
        );
    }
}
