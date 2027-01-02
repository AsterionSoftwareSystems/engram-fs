use super::*;
use crate::block::zero_block;
use std::sync::Arc;

#[test]
fn crc32c_stamp_and_verify() {
    let mut block = zero_block();
    // Write some data into the block.
    block[0..5].copy_from_slice(b"hello");
    stamp_crc32c(&mut block);
    assert!(verify_crc32c(&block).is_ok());
}

#[test]
fn crc32c_detect_corruption() {
    let mut block = zero_block();
    block[0..5].copy_from_slice(b"hello");
    stamp_crc32c(&mut block);

    // Flip a bit in the data region.
    block[0] ^= 0x01;
    assert!(verify_crc32c(&block).is_err());
}

#[test]
fn is_sampled_basic() {
    // factor=64: block 0, 64, 128 are sampled
    assert!(is_sampled(0, 64));
    assert!(is_sampled(64, 64));
    assert!(is_sampled(128, 64));
    // block 1, 63, 65 are not
    assert!(!is_sampled(1, 64));
    assert!(!is_sampled(63, 64));
    assert!(!is_sampled(65, 64));
}

#[test]
fn is_sampled_factor_1() {
    // factor=1: every block is sampled
    for addr in 0..100 {
        assert!(is_sampled(addr, 1));
    }
}

#[test]
fn is_sampled_factor_0_disables() {
    // factor=0: no blocks sampled (disabled)
    for addr in 0..100 {
        assert!(!is_sampled(addr, 0));
    }
}

#[test]
fn integrity_level_escalation() {
    let state = IntegrityState::new(64);
    assert_eq!(state.level(), IntegrityLevel::Normal);

    // First anomaly → Elevated
    state.report_anomaly();
    assert_eq!(state.level(), IntegrityLevel::Elevated);
    assert_eq!(state.anomaly_count(), 1);

    // Second anomaly — still Elevated (threshold is 3)
    state.report_anomaly();
    assert_eq!(state.level(), IntegrityLevel::Elevated);

    // Third anomaly → Full
    state.report_anomaly();
    assert_eq!(state.level(), IntegrityLevel::Full);

    // Anomalies 4-9 — still Full
    for _ in 4..10 {
        state.report_anomaly();
        assert_eq!(state.level(), IntegrityLevel::Full);
    }

    // 10th anomaly → ScrubRecommended
    state.report_anomaly();
    assert_eq!(state.level(), IntegrityLevel::ScrubRecommended);
    assert_eq!(state.anomaly_count(), 10);
}

#[test]
fn integrity_level_effective_factor() {
    let state = IntegrityState::new(64);
    assert_eq!(state.effective_sampling_factor(), 64);

    state.report_anomaly(); // → Elevated
    assert_eq!(state.effective_sampling_factor(), 8);

    state.report_anomaly();
    state.report_anomaly(); // → Full
    assert_eq!(state.effective_sampling_factor(), 1);
}

#[test]
fn integrity_reset() {
    let state = IntegrityState::new(64);
    state.report_anomaly();
    state.report_anomaly();
    state.report_anomaly(); // Full
    assert_eq!(state.level(), IntegrityLevel::Full);

    state.reset();
    assert_eq!(state.level(), IntegrityLevel::Normal);
    assert_eq!(state.anomaly_count(), 0);
    assert_eq!(state.effective_sampling_factor(), 64);
}

// ── Persistence tests ─────────────────────────────────────────────

#[test]
fn new_with_level_restores_normal() {
    let state = IntegrityState::new_with_level(64, 0);
    assert_eq!(state.level(), IntegrityLevel::Normal);
    assert_eq!(state.effective_sampling_factor(), 64);
}

#[test]
fn new_with_level_restores_elevated() {
    let state = IntegrityState::new_with_level(64, 1);
    assert_eq!(state.level(), IntegrityLevel::Elevated);
    assert_eq!(state.effective_sampling_factor(), 8);
}

#[test]
fn new_with_level_restores_full() {
    let state = IntegrityState::new_with_level(64, 2);
    assert_eq!(state.level(), IntegrityLevel::Full);
    assert_eq!(state.effective_sampling_factor(), 1);
}

#[test]
fn new_with_level_restores_scrub_recommended() {
    let state = IntegrityState::new_with_level(64, 3);
    assert_eq!(state.level(), IntegrityLevel::ScrubRecommended);
    assert_eq!(state.effective_sampling_factor(), 1);
}

#[test]
fn new_with_level_clamps_invalid() {
    // Values > 3 should clamp to ScrubRecommended (3).
    let state = IntegrityState::new_with_level(64, 255);
    assert_eq!(state.level(), IntegrityLevel::ScrubRecommended);
}

#[test]
fn level_u8_matches_level() {
    let state = IntegrityState::new(64);
    assert_eq!(state.level_u8(), 0);

    state.report_anomaly(); // → Elevated
    assert_eq!(state.level_u8(), 1);

    state.report_anomaly();
    state.report_anomaly(); // → Full
    assert_eq!(state.level_u8(), 2);
}

// ── Concurrency tests ──────────────────────────────────────────────

#[test]
fn concurrent_anomaly_reporting() {
    let state = Arc::new(IntegrityState::new(64));

    // 10 threads each report 1 anomaly concurrently.
    let mut handles = Vec::new();
    for _ in 0..10 {
        let st = Arc::clone(&state);
        handles.push(std::thread::spawn(move || {
            st.report_anomaly();
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    // All 10 anomalies must be counted.
    assert_eq!(state.anomaly_count(), 10);
    // With 10 anomalies: must have escalated to ScrubRecommended.
    assert_eq!(state.level(), IntegrityLevel::ScrubRecommended);
    assert_eq!(state.effective_sampling_factor(), 1);
}

#[test]
fn concurrent_anomaly_and_reset() {
    let state = Arc::new(IntegrityState::new(64));

    // Thread 1: report anomalies rapidly.
    let st1 = Arc::clone(&state);
    let reporter = std::thread::spawn(move || {
        for _ in 0..20 {
            st1.report_anomaly();
        }
    });

    // Thread 2: read level and factor concurrently (no panics).
    let st2 = Arc::clone(&state);
    let reader = std::thread::spawn(move || {
        for _ in 0..100 {
            let _level = st2.level();
            let _factor = st2.effective_sampling_factor();
            let _count = st2.anomaly_count();
        }
    });

    reporter.join().unwrap();
    reader.join().unwrap();

    // After 20 anomalies, should be ScrubRecommended.
    assert_eq!(state.level(), IntegrityLevel::ScrubRecommended);
    assert_eq!(state.anomaly_count(), 20);

    // Reset and verify clean state.
    state.reset();
    assert_eq!(state.level(), IntegrityLevel::Normal);
    assert_eq!(state.anomaly_count(), 0);
}
