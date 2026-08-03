# engram-fs — Operator's Data-Loss Report

**What makes me lose data?**

This report exists because a code review is not evidence. Every verdict below
was produced by running the shipped binaries against a real image and watching
what happened to the bytes: pulling power mid-write, tearing individual 4 KiB
blocks, feeding the receive path a hand-written stream, and running the admin
commands the documentation tells operators to run.

Re-verified 2026-08-03 against commit `91e3494`. Findings still marked **open**
were reproduced and remain reproducible today; findings marked **fixed** were
re-executed after the fix and are accompanied by the regression test that keeps
them fixed.

Test surface at time of writing: 1042 tests (999 library, 16 integration, 27
smoke), a nine-scenario stress harness with eight concurrent writers, a
crash-injection suite, and six graded rescue fixtures with a pre-damage
manifest (`tools/rescue_fixtures.sh`, `tools/rescue_grade.sh`).

---

## 1. Verdict per threat class

### Power loss — **survivable, with a bounded and stated loss window**

A crash costs you the writes since the last commit and nothing else. Commits
happen when a write burst goes quiet (about a second) and at least every five
seconds during a sustained one, so the exposure is small and, more importantly,
predictable. The recovery structure is now real rather than advertised: the
allocator holds a freed block for one extra generation, so the checkpoint before
the newest one is genuinely readable, and a torn head slot costs one interval
instead of the filesystem. Recovery verifies the root checksums it records
instead of merely storing them, and refuses a slot whose roots do not match.

The one durability claim that still does not hold is `syncfs(2)`. See H6 — it is
a limitation, not a bug, and it is stated rather than hidden.

### Normal operation — **the shipped commands no longer destroy data**

The two commands that used to destroy a container while reporting success —
`checkpoint rollback` and `engram-fs receive` — are fixed. Rollback now proves
the target is recoverable before writing anything, and `checkpoint list` says
which targets are real instead of offering all 64. Repeated mount/unmount cycles
no longer leak blocks, so `fsck` reporting CLEAN means something. Online fsck
reported errors on a healthy idle filesystem on every single run; it now reports
CLEAN idle, after writes, and under eight concurrent writers.

### Malware and untrusted input — **the two capability holes are closed; detection is opt-in**

A received stream can no longer delete anything its own base snapshot did not
contain, which removes the "hand-written 100-byte stream deletes your Documents"
class entirely. A torn bitmap can no longer hand live blocks to a second file,
because writing against an untrusted bitmap is refused outright.

Detection of silent corruption is now genuinely available but **off by default**.
`mkfs --checksum-all` gives 100% data coverage and catches a single flipped byte;
without it, sampling covers roughly one block in 64 and the rest is read without
comparison. Encryption still provides confidentiality without authentication —
see SECURITY.md.

---

## 2. Findings

Ordered by what they cost you.

### Fixed, with the evidence and the test that holds the line

| # | Harm | What it cost | Fix | Regression test |
|---|------|--------------|-----|-----------------|
| H1 | `checkpoint rollback` to any listed slot — the tool offered 64 targets and at most two were real | Container unmountable and un-fsck-able, reporting success | Rollback verifies every block the target references is still allocated, and refuses with the evidence. `checkpoint list` marks each slot recoverable or not | `missing_blocks_marks_a_released_generation_unrecoverable` |
| H2 | One torn 4 KiB head slot | Total loss of the container | Two-generation retention makes the previous checkpoint genuinely readable; recovery verifies stored root CRC32Cs | `crash_test` suite |
| H4 | A crafted stream's DELETE resolved by bare name over the whole live tree | Arbitrary named directory deleted from the operator's volume | A stream may only delete what its own declared base snapshot held; refusals are counted and printed | `crafted_delete_cannot_touch_entries_the_base_never_had`, `delete_is_refused_when_no_base_snapshot_resolves` |
| H3 | `mkfs --checksum-all` recorded no checksums for anything written offline; scrub compared nothing and said so as success | Silent corruption undetectable across populate, receive, clone, restore, move | The sampling factor is a required argument to `Volume::open`/`snapshot_open` — forgetting it is a compile error. 100% coverage verified; a flipped byte is now reported | `smoke_z_offline_writes_are_checksummed` |
| H5 | `engram-fs receive` updated the catalog but not the legacy superblock fields | "Receive complete", then an image fsck could not open | Routed through `commit_volume_state`, like clone and restore | verified end-to-end: CLEAN, mountable, files present |
| H9 | Torn bitmap block: lost bits read as free | Next write handed live storage to a second file — cross-file disclosure | Mutating paths refuse an untrusted bitmap; `fsck --repair` re-allocates reachable-but-free blocks so the escape hatch works | `repair_reallocates_reachable_blocks_the_bitmap_lost` |
| H7 | Every mount session leaked its retained blocks at process exit | 0 → 3 → 7 fsck errors over three clean cycles, teaching operators to ignore fsck | The session's final checkpoint releases, as a one-shot CLI command does | `smoke_aa_repeated_sessions_leak_nothing` |
| H16 | Nothing reclaimed orphans after a crash, contradicting CONTRACT §6 | Unbounded leak across crash cycles | The stale lock file is exact evidence the last session never unmounted; orphan recovery runs on that path only | verified: crash → mount → CLEAN |
| H10 | Two slots claiming one sequence: the lower slot index won | A stale or forged slot decided which roots got mounted | The canonical slot (`slot_for_seq`) wins the tie | `recover_prefers_canonical_slot_on_duplicate_seq` |
| H12 | Torn refcount B-tree root | Allocator refused to load — no mount, fsck, repair or rollback | Load failure rebuilds from the bitmap; `fsck --repair` returns the image to CLEAN with data intact | verified: torn root → repair → CLEAN, file checksums match |
| H20 | Interrupted rollback left live metadata marked free, and repair called it "NOT auto-repairable" | Latent overwrite hazard with no fix path | Same repair as H9 — reachability from the committed trees is authoritative | `repair_reallocates_reachable_blocks_the_bitmap_lost` |
| H14 | All 64 ring slots destroyed — 256 KiB at the front of the image | Total loss, though every byte of user data survived | `engram-fs rescue` reconstructs from the allocation bitmap, which outlives the superblock, and copies files out. 8/8 byte-exact on the graded fixture | `recovers_files_from_an_image_with_no_valid_checkpoint`, `a_catalog_leaf_sitting_in_file_data_is_not_a_volume` |
| H15 | Recovery stored root CRC32Cs on every commit and never checked them | A slot with corrupt roots was accepted as valid | `verify_slot_roots` | `checkpoint_test` suite |
| H13 | Torn directory B-tree leaf | `ls` returned EIO and listed nothing at all — including the entries in the *intact* leaves — while every file stayed openable by name. `fsck --repair` said "No repairs needed" over 200 unreachable files | readdir lists what still reads and names the damage; `fsck --repair` rebuilds the directory from the survivors and links unreachable inodes into `/lost+found`. 300 of 300 files recovered on the reproduction, post-repair fsck clean | `every_file_comes_back_after_a_directory_leaf_is_destroyed`, `a_tolerant_walk_returns_what_the_intact_leaves_still_hold`, `a_damaged_inode_tree_produces_no_orphans` |
| H8 | Stale lock file with a recycled PID | All access denied | Liveness check plus one removal-and-retry | `fuse_fs` lock tests |
| — | Cross-volume `move` left the legacy superblock fields on the pre-move roots | fsck reported use-after-free; a legacy reader would follow freed blocks | Legacy fields refreshed for volume 1 after the move | verified: fsck CLEAN after move |
| — | Online fsck walked without the retained generation | A healthy idle filesystem reported errors on every run; up to 135 under stress | Same retention-aware path as offline fsck | verified idle, after writes, and under 8 writers |

### Open — reproduced today, not yet fixed

| # | Harm | Class | Why it is still open |
|---|------|-------|----------------------|
| H6 | `syncfs(2)` and bare `sync(1)` return 0 having committed nothing | Durability lie | fuser has no `syncfs` support, so the kernel answers `FUSE_SYNCFS` with ENOSYS and returns success to the application regardless of what we do. **Mitigated**: commits now follow the write burst by about a second, so a file written and `syncfs`'d survives a `kill -9` two seconds later — it did not before. Closing it properly means patching fuser. **`fsync(fd)` and `sync <mountpoint>` are honoured and are the durability barriers.** |

| H18 | A received `DIR_ENTRY` can form a directory cycle; fsck reports CLEAN | Silent wrong | No ancestry check on link (`sendrecv.rs`). Bounded by H4's fix — a stream can now only do this within what it created — but still wrong. |
| H19 | Online defrag reports "defragged N of N files" regardless of outcome | Silent wrong, low | Status is not derived from per-inode results. Cosmetic: no data is at risk. |

### Inherent to the design — documented, not defects

- **Data checksums are sampled by default** (one block in 64). Full coverage is
  available with `mkfs --checksum-all` and costs a checksum-tree entry per block.
- **Encryption is confidentiality only.** AES-256-XTS with no authentication
  tag: an attacker with write access to the image can flip ciphertext bits and
  the plaintext changes unpredictably rather than being rejected. See
  SECURITY.md.
- **`close(2)` is not a durability barrier.** That is POSIX, not a bug.
- **Snapshots are deletable by one unprivileged command.** They are a recovery
  convenience, not a ransomware defence.

---

## 3. Fix list, ordered by (data at risk) / (effort)

| # | Fix | Sketch |
|---|-----|--------|
| F1 | ~~A scavenge tool~~ | **Shipped** as `engram-fs rescue`. Not the scan that was sketched here: a blind sweep finds mostly superseded CoW generations (37 nodes on a fresh image, 7 of them current) and would write empty files under correct names. The allocation bitmap outlives the superblock and is the liveness oracle, so the tool reconstructs through it and descends the real trees. It refuses rather than guesses when that oracle is gone. |
| F2 | **Honour `syncfs(2)`** | Requires `FUSE_SYNCFS` support in fuser. Until then the mitigation above holds and the limitation is stated. |
| F3 | **Reject received `DIR_ENTRY` records that form a cycle** | Ancestry walk before linking. |
| F4 | **Per-inode outcomes in the online-defrag status** | Report what happened rather than the file count. |
| F5 | **Stream authentication** | The SHA-256 footer proves integrity, not provenance. H4 is closed by scoping authority to the base snapshot, but a signed or keyed stream would let `checksum_verified` mean "and this sender is who they claim". |
| F6 | **Immutable or append-only snapshots** | So snapshots become a defence against ransomware and operator error rather than another thing one command can delete. |

---

## 4. Operator's runbook

### Durability — what actually commits

| You call | Committed? |
|----------|-----------|
| `fsync(fd)` | **Yes** |
| `fdatasync(fd)` | **Yes** |
| `sync <mountpoint>` | **Yes** (it fsyncs the directory) |
| `close(fd)` | No — POSIX says so |
| `syncfs(2)` | **No** — returns 0 anyway. See H6 |
| bare `sync(1)` | **No** — same reason |
| nothing at all | Within ~1s of writes going quiet, or 5s during a sustained burst |

If your application needs a durability point, call `fsync`. Everything else is
a bounded window, not a guarantee.

### Formatting

Use `mkfs --checksum-all` unless you have measured the cost and decided against
it. Without it, roughly 95% of your data is read without being compared to
anything, so bit rot and tampering are invisible and propagate into backups.

### Admin commands

- **`checkpoint rollback`** is safe to attempt: it refuses targets whose blocks
  have been reused, before writing anything. Run `checkpoint list` first — the
  ROLLBACK TARGET column tells you which of the listed slots are real.
- **`fsck --repair`** fixes both directions of bitmap disagreement, rebuilds a
  damaged directory from the entries that still read, and links unreachable
  inodes into `/lost+found` under their inode numbers. The names in a destroyed
  directory node are not recoverable by anything — nothing on the disk records
  them — but the files are. It cannot invent a superblock; that is what
  `engram-fs rescue` is for.
- **`trim`** verifies before punching and requires `--force` only for cases it
  cannot prove safe. Do not reach for `--force` to work around a refusal.
- **`receive`** into a volume you care about only from a sender you trust. The
  delete authority is scoped to the stream's base snapshot, but the stream can
  still create and overwrite. Check `deletes_refused` in the output: a non-zero
  count means the stream asked for something it was not entitled to.

### When no checkpoint will open

If `fsck` reports "no valid checkpoint found in ring buffer", stop writing to
the image and run:

    engram-fs rescue <image> <outdir> --report-only

It never writes to the image, so it is safe to run first. If it reports files,
re-run without `--report-only` to copy them into `<outdir>/recovered/`, and read
`<outdir>/MANIFEST.tsv` before trusting anything: `OK` means the header verified
and, on a `--checksum-all` image, that every block matched its recorded
checksum. `CORRUPT` means a block failed one. `PARTIAL` means part of the file
had no storage behind it and reads as zeros.

A refusal is a real answer, not a failure to try. "The allocation bitmap is
destroyed" means nothing in the image can be told apart from a superseded copy
of itself, and any extraction would produce files with the right names and the
wrong contents.

### After a crash

1. Mount read-write. Orphan recovery runs automatically when the previous
   session left a stale lock, and the mount log says what it reclaimed.
2. Run `engram-fs fsck`. CLEAN means clean — it no longer reports leaked blocks
   from ordinary use.
3. If fsck reports errors, run `fsck --repair --yes` and then fsck again. The
   report tells you whether the result is clean.
4. Expect to have lost writes from the last few seconds before the crash unless
   the application called `fsync`.

### Monitoring

Trigger online verification with `setfattr -n engram.fsck_trigger -v verify
<mountpoint>` and read `engram.fsck_status`. It runs against an atomic snapshot,
so it is safe under load, and on a healthy filesystem it says CLEAN — including
under concurrent writers. Anything else is worth investigating.

---

## Appendix — how these were tested

- Power loss: `kill -9` of the mount process at chosen points relative to the
  commit, then remount and compare.
- Media damage: zeroing or corrupting individual 4 KiB blocks at known offsets —
  bitmap, checkpoint slots, refcount root, omap root, data blocks.
- Untrusted input: hand-assembled streams with a valid header and checksum
  carrying a single crafted record.
- Concurrency: `tools/stress.sh`, eight writers, ~220 rounds each, with online
  fsck and defrag running against them, followed by an offline fsck that must
  come back clean.
