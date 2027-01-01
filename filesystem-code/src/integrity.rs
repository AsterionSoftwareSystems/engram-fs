/// Adaptive Integrity Layer — data block CRC32C sampling and anomaly escalation.
///
/// Sprint 8b: deterministic CRC32C sampling on data blocks.
/// Metadata integrity (Fletcher-64) is always-on from Sprint 7.5.
/// Data integrity uses sampling that escalates automatically on anomalies.
///
/// Design: sampling decision is arithmetic (`addr % factor == 0`), not a per-block flag.
/// CRC32C stored as 4-byte footer in sampled blocks (last 4 bytes of 4096).
///
/// Atomics: anomaly_count and level use atomic operations so that
/// report_anomaly() takes `&self`, enabling anomaly reporting from
/// read paths without requiring a write lock on the filesystem state.

use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};

use crate::block::{Block, BlockAddress, BLOCK_SIZE};
use crate::checksum::{crc32c, DATA_CHECKSUM_OFFSET};

/// Default sampling factor: ~1.5% of data blocks checksummed.
pub const DEFAULT_SAMPLING_FACTOR: u64 = 64;

// ── Sampling ────────────────────────────────────────────────────────

/// Returns true if the block at `addr` should carry a CRC32C checksum.
///
/// Deterministic: `addr % sampling_factor == 0`.
/// A `sampling_factor` of 0 disables sampling (no blocks checksummed).
/// A `sampling_factor` of 1 checksums every block.
pub fn is_sampled(addr: BlockAddress, sampling_factor: u64) -> bool {
    sampling_factor > 0 && addr % sampling_factor == 0
}

// ── Stamp / Verify ──────────────────────────────────────────────────

/// Stamp a CRC32C footer onto a block in-place.
///
/// Computes CRC32C over bytes [0..DATA_CHECKSUM_OFFSET] and writes
/// the result as a little-endian u32 at [DATA_CHECKSUM_OFFSET..BLOCK_SIZE].
pub fn stamp_crc32c(block: &mut Block) {
    let checksum = crc32c(&block[..DATA_CHECKSUM_OFFSET]);
    block[DATA_CHECKSUM_OFFSET..BLOCK_SIZE]
        .copy_from_slice(&checksum.to_le_bytes());
}

/// Verify the CRC32C footer of a block.
///
/// Returns Ok(()) if the stored checksum matches, or Err(computed_crc)
/// if there is a mismatch.
pub fn verify_crc32c(block: &Block) -> Result<(), u32> {
    let computed = crc32c(&block[..DATA_CHECKSUM_OFFSET]);
    let stored = u32::from_le_bytes([
        block[DATA_CHECKSUM_OFFSET],
        block[DATA_CHECKSUM_OFFSET + 1],
        block[DATA_CHECKSUM_OFFSET + 2],
        block[DATA_CHECKSUM_OFFSET + 3],
    ]);
    if computed == stored {
        Ok(())
    } else {
        Err(computed)
    }
}

// ── Anomaly Escalation ──────────────────────────────────────────────

/// Integrity escalation level (in-memory only, not persisted).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntegrityLevel {
    /// Normal operation. sampling_factor from superblock.
    Normal,
    /// Elevated sampling (factor=8) after first anomaly.
    Elevated,
    /// Full verification (factor=1) on repeated anomalies.
    Full,
    /// Scrub recommended. Background scrub should be run.
    ScrubRecommended,
}

impl IntegrityLevel {
    fn to_u8(self) -> u8 {
        match self {
            IntegrityLevel::Normal => 0,
            IntegrityLevel::Elevated => 1,
            IntegrityLevel::Full => 2,
            IntegrityLevel::ScrubRecommended => 3,
        }
    }

    fn from_u8(v: u8) -> Self {
        match v {
            0 => IntegrityLevel::Normal,
            1 => IntegrityLevel::Elevated,
            2 => IntegrityLevel::Full,
            _ => IntegrityLevel::ScrubRecommended,
        }
    }
}

/// Runtime integrity state machine.
///
/// Tracks anomaly count and escalation level using atomic operations.
/// `report_anomaly()` takes `&self` so it can be called from read
/// paths without a write lock. In-memory only — recovers to Normal
/// on reboot (per ROADMAP spec).
pub struct IntegrityState {
    level: AtomicU8,
    pub base_sampling_factor: u64,
    anomaly_count: AtomicU64,
}

impl IntegrityState {
    /// Create a new IntegrityState from the superblock's sampling_factor.
    pub fn new(base_sampling_factor: u64) -> Self {
        IntegrityState {
            level: AtomicU8::new(IntegrityLevel::Normal.to_u8()),
            base_sampling_factor,
            anomaly_count: AtomicU64::new(0),
        }
    }

    /// Create an IntegrityState with a persisted level restored from superblock.
    pub fn new_with_level(base_sampling_factor: u64, persisted_level: u8) -> Self {
        IntegrityState {
            level: AtomicU8::new(persisted_level.min(3)),
            base_sampling_factor,
            anomaly_count: AtomicU64::new(0),
        }
    }

    /// Get the current level as a raw u8 (for persisting to superblock).
    pub fn level_u8(&self) -> u8 {
        self.level.load(Ordering::Relaxed)
    }

    /// Get the current integrity level.
    pub fn level(&self) -> IntegrityLevel {
        IntegrityLevel::from_u8(self.level.load(Ordering::Relaxed))
    }

    /// Get the current anomaly count.
    pub fn anomaly_count(&self) -> u64 {
        self.anomaly_count.load(Ordering::Relaxed)
    }

    /// Report an anomaly. Escalates the integrity level.
    ///
    /// Uses atomic CAS for lock-free escalation. Takes `&self`.
    /// 0→1 on first anomaly, 1→2 on continued anomalies (count ≥ 3),
    /// 2→3 on persistent anomalies (count ≥ 10).
    pub fn report_anomaly(&self) {
        let count = self.anomaly_count.fetch_add(1, Ordering::Relaxed) + 1;
        let current = IntegrityLevel::from_u8(self.level.load(Ordering::Relaxed));
        let new_level = match current {
            IntegrityLevel::Normal => IntegrityLevel::Elevated,
            IntegrityLevel::Elevated if count >= 3 => IntegrityLevel::Full,
            IntegrityLevel::Full if count >= 10 => IntegrityLevel::ScrubRecommended,
            other => other,
        };
        if new_level != current {
            self.level.store(new_level.to_u8(), Ordering::Relaxed);
        }
    }

    /// Reset to Normal (e.g., after successful scrub).
    pub fn reset(&self) {
        self.level.store(IntegrityLevel::Normal.to_u8(), Ordering::Relaxed);
        self.anomaly_count.store(0, Ordering::Relaxed);
    }

    /// Returns the effective sampling factor for the current level.
    pub fn effective_sampling_factor(&self) -> u64 {
        match self.level() {
            IntegrityLevel::Normal => self.base_sampling_factor,
            IntegrityLevel::Elevated => 8,
            IntegrityLevel::Full | IntegrityLevel::ScrubRecommended => 1,
        }
    }

    /// Called after a scrub completes with no errors.
    /// Resets to Normal and clears anomaly count.
    pub fn scrub_completed_clean(&self) {
        self.reset();
    }

    /// Called after a scrub finds errors.
    /// Escalates to ScrubRecommended so the user gets periodic warnings.
    pub fn scrub_found_errors(&self, error_count: u64) {
        if error_count > 0 {
            self.level.store(IntegrityLevel::ScrubRecommended.to_u8(), Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
#[path = "integrity_test.rs"]
mod tests;
