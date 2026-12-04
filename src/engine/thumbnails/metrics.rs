//! Thread-local, opt-in measurement of the synchronous extraction path.
use serde::Serialize;
use std::cell::RefCell;
use std::time::Instant;

#[derive(Default, Debug, Serialize)]
pub(crate) struct ExtractionMetrics {
    #[serde(skip)]
    pub cache: CacheMetrics,
    pub targets: u64,
    pub chapter_skips: u64,
    pub precise_targets: u64,
    pub carry_on_targets: u64,
    pub seek_calls: u64,
    pub keyframe_preroll_seeks: u64,
    pub seek_failures: u64,
    pub receive_calls: u64,
    pub received_frames: u64,
    pub rejected_frames: u64,
    pub duplicate_frames: u64,
    pub conversion_failures: u64,
    pub published_frames: u64,
    pub read_calls: u64,
    pub send_calls: u64,
    pub setup_ms: f64,
    pub seek_ms: f64,
    pub flush_ms: f64,
    pub receive_ms: f64,
    pub read_ms: f64,
    pub send_ms: f64,
    pub convert_ms: f64,
    pub publish_ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub barcode_finalize_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub barcode_write_ms: Option<f64>,
}

/// Successful cache operations; timings are inclusive of their own API work.
#[derive(Default, Debug, Serialize)]
pub(crate) struct CacheMetrics {
    pub jpeg_encode_calls: u64,
    pub jpeg_encode_ms: f64,
    pub jpeg_decode_calls: u64,
    pub jpeg_decode_ms: f64,
    pub index_read_calls: u64,
    pub index_read_ms: f64,
    pub payload_read_calls: u64,
    pub payload_read_ms: f64,
    pub cache_write_calls: u64,
    pub cache_write_ms: f64,
}

thread_local! {
    static ACTIVE: RefCell<Option<ExtractionMetrics>> = const { RefCell::new(None) };
}

pub(crate) fn begin() {
    ACTIVE.with(|slot| *slot.borrow_mut() = Some(ExtractionMetrics::default()));
}

pub(crate) fn finish() -> Option<ExtractionMetrics> {
    ACTIVE.with(|slot| slot.borrow_mut().take())
}

pub(super) fn start() -> Option<Instant> {
    ACTIVE.with(|slot| slot.borrow().as_ref().map(|_| Instant::now()))
}

pub(super) fn elapsed_ms(start: Option<Instant>) -> f64 {
    start.map_or(0.0, |time| time.elapsed().as_secs_f64() * 1000.0)
}

pub(super) fn record(update: impl FnOnce(&mut ExtractionMetrics)) {
    ACTIVE.with(|slot| {
        if let Some(metrics) = slot.borrow_mut().as_mut() {
            update(metrics);
        }
    });
}

#[test]
fn benchmark_extraction_metrics_scope() {
    assert!(finish().is_none());
    begin();
    record(|m| m.seek_calls += 1);
    assert_eq!(finish().unwrap().seek_calls, 1);
    record(|m| m.seek_calls += 1);
    assert!(finish().is_none());
    begin();
    assert_eq!(finish().unwrap().seek_calls, 0);
}
