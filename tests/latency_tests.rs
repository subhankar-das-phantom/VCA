mod common;

use common::{MockPlatform, build_test_registry, default_test_config};
use vca::diagnostics::compute_stats_ms;
use vca::planner::VcaSession;

#[test]
fn computes_exact_p50_p95_and_max() {
    let samples = vec![10.0, 20.0, 30.0, 40.0, 100.0];
    let stats = compute_stats_ms(&samples).unwrap();
    assert_eq!(stats.count, 5);
    assert!((stats.min_ms - 10.0).abs() < 1e-6);
    assert!((stats.p50_ms - 30.0).abs() < 1e-6);
    assert!((stats.p95_ms - 100.0).abs() < 1e-6);
    assert!((stats.max_ms - 100.0).abs() < 1e-6);
}

#[tokio::test]
async fn deterministic_fast_path_dispatch_is_well_under_200ms_target() {
    let platform = MockPlatform::new();
    let mut session = VcaSession::new(platform, default_test_config(), build_test_registry(None));

    let mut dispatch_ms = Vec::new();
    for _ in 0..30 {
        let rep = session.handle_utterance("Open Chrome.").await.unwrap();
        let ms = rep.outcomes[0]
            .latencies
            .intent_to_native_dispatch_ms
            .unwrap();
        dispatch_ms.push(ms);
    }

    let stats = compute_stats_ms(&dispatch_ms).unwrap();
    assert!(
        stats.p95_ms < 50.0,
        "mock deterministic dispatch p95 unexpectedly high: {:.3} ms",
        stats.p95_ms
    );
}
