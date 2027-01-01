//! Make the device fail on purpose, so the code that exists for failures runs.
//!
//! Every crash-safety claim in this filesystem was, until this module, a claim
//! about code that had been read. `abort_transaction`, `verify_slot_roots`,
//! `verify_bitmap`, `require_trusted_bitmap`, `seal_transaction`,
//! `release_all_deferred` and the deferred-free rotation are named in no test
//! anywhere in the tree — the two-barrier commit protocol has never once been
//! interrupted between its barriers by anything but a reviewer's imagination.
//!
//! A `SIGKILL` of a live mount, which the stress harness does, is not the same
//! experiment. It stops the process cleanly between syscalls; it never leaves
//! half a block on the platter, never fails an `fdatasync` that has already
//! started, and never puts a stale sector back under a valid checksum. Those
//! are the cases the machinery above was written for.
//!
//! ## What it injects
//!
//! - **Fail**: the write returns an error. Models a device that rejects I/O —
//!   ENOSPC on a thin volume, a disconnected disk, a returned write error.
//! - **Tear**: the write lands *partially*. Only the first `TORN_PREFIX` bytes
//!   reach the file and the rest of the block keeps its previous contents. This
//!   is what a real interrupted write looks like: sectors are atomic, blocks
//!   are not, so a 4 KiB write is eight independent 512-byte events and a power
//!   cut can land any prefix of them.
//!
//! A torn block is the more interesting of the two, because it is the one that
//! defeats a checksum stored *inside* the block it protects: the old footer no
//! longer matches the new head, which is exactly what Fletcher-64 is there to
//! catch — and exactly what nothing has ever verified it catches.

use std::cell::Cell;

/// How much of a torn write survives. A disk sector, because that is the unit
/// the hardware actually makes atomic.
pub const TORN_PREFIX: usize = 512;

/// What to do to the write the counter lands on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// Return an error without writing anything.
    Fail,
    /// Write only the first `TORN_PREFIX` bytes and report success. The block
    /// keeps its old tail, so any checksum covering the whole block now fails —
    /// which is the point.
    Tear,
}

// Per-thread, not global. The harness runs tests in parallel, and a global
// injector armed by one test fires inside another one's fixture setup: the
// first version of this file did exactly that, and the failures looked like
// filesystem bugs rather than harness bugs. Thread-local state means a test can
// only ever break its own writes, and no serialisation is needed.
thread_local! {
    static COUNTDOWN: Cell<i64> = const { Cell::new(-1) };
    static MODE: Cell<u8> = const { Cell::new(0) };
    static WRITES: Cell<u64> = const { Cell::new(0) };
}

const MODE_FAIL: u8 = 0;
const MODE_TEAR: u8 = 1;

/// Arm: the `nth` physical write from now, on this thread, gets `fault`.
pub fn arm(nth: u64, fault: Fault) {
    MODE.with(|m| m.set(match fault { Fault::Fail => MODE_FAIL, Fault::Tear => MODE_TEAR }));
    COUNTDOWN.with(|c| c.set(nth as i64));
}

pub fn disarm() {
    COUNTDOWN.with(|c| c.set(-1));
}

/// Physical writes seen on this thread since `reset_counter`. Measure an
/// unperturbed run with it, then arm a fault at a specific point in that run.
pub fn writes_seen() -> u64 {
    WRITES.with(|w| w.get())
}

pub fn reset_counter() {
    WRITES.with(|w| w.set(0));
}

/// Called by `BlockDevice` on the way to the file. `None` means write normally.
pub fn take(_addr: u64) -> Option<Fault> {
    WRITES.with(|w| w.set(w.get() + 1));
    let remaining = COUNTDOWN.with(|c| {
        let v = c.get();
        c.set(v - 1);
        v
    });
    if remaining != 1 {
        return None;
    }
    // Landed on it. The counter is now 0 and keeps decrementing, so it fires
    // exactly once.
    Some(if MODE.with(|m| m.get()) == MODE_TEAR { Fault::Tear } else { Fault::Fail })
}

/// Holds the injector for the life of a test and disarms on drop, so a test
/// that panics mid-injection cannot leave a fault armed for whatever this
/// thread runs next.
pub struct Armed;

impl Armed {
    /// Start clean without arming anything — for measuring how many writes an
    /// operation costs before deciding which one to break.
    pub fn measuring() -> Self {
        disarm();
        reset_counter();
        Armed
    }

    pub fn new(nth: u64, fault: Fault) -> Self {
        let a = Self::measuring();
        arm(nth, fault);
        a
    }

    /// Arm from inside an existing session, so measure-then-break stays one
    /// uninterrupted sequence.
    pub fn rearm(&self, nth: u64, fault: Fault) {
        reset_counter();
        arm(nth, fault);
    }
}

impl Drop for Armed {
    fn drop(&mut self) {
        disarm();
    }
}

#[cfg(test)]
#[path = "faultdev_test.rs"]
mod tests;
