# System Contract — Filesystem Invariants

This document defines the non-negotiable invariants of the filesystem.
Every component, test, and recovery path must uphold these rules.
Violations are implementation defects — not edge cases, not "future work".

---

## 1. Reference Counting

- Every data block has a reference count (refcount).
- Refcount is incremented on clone, snapshot, or any operation that shares the block.
- Refcount is decremented on delete, unlink, or CoW divergence.
- **Refcount = 0 → the block is logically dead immediately.** Its physical release obeys the transaction boundary (§7a): blocks freed within a transaction return to the pool the instant the next checkpoint commit is durable — not before, so a crash can never hand a committed checkpoint's block to a new owner. There is no background GC; the deferral window is exactly one commit.
- **Refcount > 1 → block is immutable.** No writes, no partial reuse, no "optimization" may touch it.
- **Refcount = 1 → in-place write is permitted only for blocks allocated in the current transaction.** A sole-owner block that a durable checkpoint references must relocate on write (CoW), or crash rollback could not restore its content.

## 2. Copy-on-Write Sequence

When a write targets a block with refcount > 1, the following sequence is mandatory and atomic:

1. Read current refcount — confirm > 1.
2. Allocate a new block from the pool.
3. Copy original data to the new block.
4. Apply the modification to the new block.
5. Update the pointer in the owning inode/extent to reference the new block.
6. Decrement refcount of the original block.

**The original block is never modified.** If the sequence is interrupted at any point, checkpoint recovery must either complete or roll back the operation. No partial state is acceptable.

## 3. Clone Semantics

- Cloning a file creates a new inode pointing to the same data blocks.
- Refcounts are incremented for each shared block.
- **No data is duplicated.** A 1GB file cloned 10 times consumes ~1GB of data + metadata overhead.
- Clones are first-class files — indistinguishable from originals after creation.

## 4. Delete Semantics

- Deleting a file decrements the refcount of every block it references.
- If refcount reaches 0, the block is freed immediately.
- If refcount remains > 0 (other clones or snapshots reference it), **nothing else happens.** The block stays in place, untouched, for the remaining references.
- **No duplication on delete.** Blocks are never copied "defensively" to protect surviving references. The surviving references already point to the block — that is sufficient.

## 5. Move Semantics

- Move within the same volume: metadata-only operation (directory entry update). Zero data blocks written.
- Move between volumes in the same container: new inode in destination, refcount increment on shared blocks, source entry removed. Zero data duplication.
- Move to a different container: full data copy (unavoidable — different physical pool).

## 6. Space Reclamation

- No orphaned blocks are tolerated in normal operation. The one sanctioned transient: blocks freed inside the current transaction stay allocated until the commit drains them (§7a) — bounded by the pressure valve, gone at every commit.
- If a crash leaves allocated-but-unreachable blocks (an interrupted transaction), checkpoint recovery / fsck identifies and reclaims them.
- Reclamation happens during recovery, not "eventually" or "when convenient".
- There is no background garbage collector. The refcount mechanism IS the space management.

## 7. Crash Safety

- The filesystem uses checkpoint-based consistency, not journaling.
- A crash reverts to the last valid checkpoint. Data written between checkpoints may be lost, but **pre-existing data is never corrupted.**
- The CoW model guarantees that old data remains intact until the new version is fully committed.

## 7a. Transaction Boundary

- A transaction is everything between two checkpoint commits.
- Commit uses a two-fsync barrier: all metadata becomes durable BEFORE the checkpoint slot that points at it.
- Within a transaction, no block referenced by the last durable checkpoint may be overwritten in place or returned to the free pool. Writes relocate (CoW); frees defer.
- Deferred frees drain immediately after the commit fsync. If the drain released blocks, a follow-up commit persists the updated bitmap so one-shot processes leave no orphans.
- A crash at ANY instant therefore yields, at worst, allocated-but-unreachable blocks (orphans, reclaimed by recovery/fsck) — never a reachable block with foreign content.
- TRIM (hole punching) is issued only after the commit that stops referencing the trimmed blocks, and only for blocks still free at punch time.
- Checkpoint writes are atomic — a half-written checkpoint is detectable and discarded.

## 8. Space Reporting

- Free space reported to the user reflects actually available space.
- Reserves, pending metadata overhead, and snapshot-exclusive space are accounted for.
- **If the system reports N bytes free, a write of N bytes must succeed.** No silent failures after optimistic reporting.

## 9. Snapshot Discipline

- Snapshots are immutable, point-in-time captures of a volume.
- Creating a snapshot is a metadata operation (freeze current pointers). Near-zero cost.
- Each snapshot must expose its **exclusive space cost**: how much space would be freed if this snapshot — and only this snapshot — were deleted.
- Snapshots that are no longer needed must be explicitly deleted. There is no auto-expiry unless configured by the user.
- Snapshot accumulation without visibility is a design failure.

## 10. Quota Enforcement

- If a volume has a quota, no operation may exceed it — including CoW-induced allocations.
- A write that would push a volume past its quota fails with an explicit error.
- Space is never silently "borrowed" from other volumes or the container reserve.
- Reserve (minimum guaranteed space) and quota (maximum allowed) are independently configurable per volume.

## 11. Metadata Integrity

- All metadata structures carry checksums.
- Checksum verification is mandatory on read. A failed checksum is a hard error, not a warning.
- Data block checksums are optional, configurable per volume.

## 12. Deterministic State

- Given the superblock and B-trees on disk, the complete filesystem state is derivable.
- No implicit state. No "inferred from context". No runtime-only knowledge required to understand what is on disk.
- An offline verifier must be able to read the on-disk structures and determine full consistency without replaying any log or journal.
