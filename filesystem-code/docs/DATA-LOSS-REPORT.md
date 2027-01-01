# engram-fs — Operator's Data-Loss Report

**What makes me lose data?**

This report exists because a code review is not evidence. Every verdict below
was produced by running the shipped binaries against a real image and watching
what happened to the bytes: pulling power mid-write, tearing individual 4 KiB
blocks, feeding the receive path a hand-written stream, and running the admin
commands the documentation tells operators to run.

Re-verified 2026-08-03 against commit `ff033b6`. Findings still marked **open**
were reproduced and remain reproducible today; findings marked **fixed** were
re-executed after the fix and are accompanied by the regression test that keeps
them fixed.

Test surface at time of writing: 1054 tests (999 library, 16 integration, 27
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
| H18 | A received `DIR_ENTRY` could make a directory its own ancestor | The path through it never ends, so find, rm -r and any backup ran until killed — and fsck called it CLEAN | Both receive paths refuse to close a loop; fsck detects one already in an image | `a_received_stream_cannot_link_a_directory_into_itself`, `a_directory_that_is_its_own_ancestor_is_reported` |
| H21 | `ModifyStart` resolved an unmapped stream id to the same local inode | A crafted stream truncated any inode it named — no base snapshot, no DELETE record, and the truncation lands before any content arrives, so even an aborted stream destroyed the file. Receive reported success | Same authority as DELETE: only inodes the declared base held may be modified | `a_crafted_stream_cannot_truncate_an_inode_it_never_created` |
| H8 | Stale lock file with a recycled PID | All access denied | Liveness check plus one removal-and-retry | `fuse_fs` lock tests |
| — | Cross-volume `move` left the legacy superblock fields on the pre-move roots | fsck reported use-after-free; a legacy reader would follow freed blocks | Legacy fields refreshed for volume 1 after the move | verified: fsck CLEAN after move |
| — | Online fsck walked without the retained generation | A healthy idle filesystem reported errors on every run; up to 135 under stress | Same retention-aware path as offline fsck | verified idle, after writes, and under 8 writers |

### Open — reproduced today, not yet fixed

Nothing in this section. Every finding this report opened with has been closed,
refuted, or reclassified as a platform limitation with its mechanism stated.



### Inherent to the design — documented, not defects

- **Data checksums are sampled by default** (one block in 64). Full coverage is
  available with `mkfs --checksum-all` and costs a checksum-tree entry per block.
- **Encryption is confidentiality only.** AES-256-XTS with no authentication
  tag: an attacker with write access to the image can flip ciphertext bits and
  the plaintext changes unpredictably rather than being rejected. See
  SECURITY.md.
- **`close(2)` is not a durability barrier.** That is POSIX, not a bug.
- **`syncfs(2)` is a no-op on every non-fuseblk FUSE mount on Linux**, engram-fs
  included, and no change to this filesystem can alter that. The kernel gates
  `FUSE_SYNCFS` on `fc->sync_fs`, which is set only for `fuseblk` and virtiofs
  mounts (`fs/fuse/inode.c`), so on an ordinary `-t fuse` mount `fuse_sync_fs()`
  returns 0 without sending anything. This was checked against the kernel source
  and confirmed twice by experiment, including a control filesystem built on
  libfuse3 negotiating protocol 7.45 — opcode 50 never arrived there either. The
  refusal is deliberate: an untrusted userspace server could otherwise stall the
  whole system's `sync()`. sshfs, s3fs and gocryptfs all behave the same way.
  The exposure is narrower than it sounds: engram-fs does not enable writeback
  caching, so every `write()` has already reached the filesystem by the time
  `syncfs` is called. What is outstanding is the checkpoint, bounded by the
  committer's quiet period. **`fsync(fd)` and `sync <mountpoint>` are honoured**
  — the latter because `sync(1)` on a path calls `fsync`, not `syncfs`.
- **Snapshots are deletable by one unprivileged command.** They are a recovery
  convenience, not a ransomware defence.

### H22 — Encryption polarity was decided at flush time from ambient state

*Closed.* The reproductions are `smoke_m_trim_defrag_encrypted`,
`smoke_ab_encrypted_refcount_tree_polarity`, `smoke_ac_encrypted_cold_container_read`
and `smoke_ad_volume_data_never_lands_plaintext`; all four pass and none is ignored.

`BlockDevice::flush_dirty_locked` read two globals — is a key installed, is the
address above `encrypt_start` — and applied that answer to every dirty block,
whoever owned it. Being stored in the clear is a property of the structure that
owns a block, and ownership moves: one measured address held a per-volume omap
node, encrypted, at mkfs; a defrag copy-on-write freed it; it came back as the
allocator's checksum-tree root, in the clear. No positional rule can be right
about that block at both moments.

The exact write, from an instrumented run:

```
DISK-WRITE addr=72 key=false enc_start=72 above_boundary=true
           ENCRYPTED=false cache=ERT2(type=Checksum oid=72 xid=4)
           disk_head=[45, 52, 54, 32, ...]
```

Proof it was not "encrypted under a different key": the correct ciphertext for
that block starts `0f 8c 14 f7`, while the disk held `45 52 54 32` with a
self-consistent PLAINTEXT Fletcher-64 and a decodable object trailer. Under any
key the bytes would be pseudorandom and could carry neither.

**The fix.** The class travels with the write. A cache entry records what its
writer declared, the flush obeys the entry, and `BTree` carries the same bit
into every node it touches. The flag is named `plain`, not `encrypt`, so that
forgetting to declare a container structure encrypts it and fails loudly on a
checksum — the opposite default would put user data on the platter in the clear
and say nothing. Nothing on disk changed: the class partition a fixed workload
produces is identical before and after, which is checked rather than argued.

**What measurement contradicted in the first write-up of this finding**, all of
it wrong in the direction of making the bug look smaller:

- *"Only the allocator's two physical trees are exposed."* False. The volume
  catalog and the container omap are in the same class and were merely masked —
  `load_volume` reads them with no key installed, warming a cache keyed by
  address alone that is never invalidated when a key appears. On a cold device
  with the key installed first, `load_volume` itself fails.
- *"Every other path keeps the key off on both sides."* False. Which structures
  came out in the clear was decided entirely by which side of a `dev.sync()`
  they were dirtied on; which of them ever FAILED was decided by whether their
  reader unlocked before or after touching them.
- *"A keyless read poisons that entry for every subsequent keyed reader."* Over-
  general. Poisoning is class-specific. The RAII guard failed because it was
  scoped over structures whose owner writes them encrypted, not because guards
  poison.
- *"The physical trees already carry a NodeType, so the fix can route on it."*
  Refuted on all three clauses: the stamp is not durable (`Allocator::load`
  rebuilt the refcount tree untyped and `set_checksum_tree_root` dropped the
  type, so after one reopen both roots wrote v1 nodes with no identity),
  `NodeType::Omap` is worn by both the container omap and every per-volume omap
  so it cannot discriminate anyway, and `read_block_raw` bypasses dirty cache
  entries and would hand back a superseded generation mid-flush.
- *"No user data is lost."* Understated both ways. The refcount tree fails
  harder than the checksum tree, because `Allocator::load` walks it — an
  unlock-then-load ordering could not open the image at all. And the
  confidentiality half was held by exactly one `dev.sync()` placed before the
  keyless window: remove that one call and a file written as `0xBB` reaches the
  platter as `0xBB`.

`encrypt_start` cannot be part of any fix, and a reserved plaintext arena cannot
work either: the metadata trees scale with the container, and against the
existing `ceil(N/1024)` reserve a realistic checksum tree overshoots by ~13.5x at
every container size. Rekey is inert with respect to all of this — `Keybag::rekey`
re-wraps the same VEK and neither rekey path installs a device key; measured, 2
of 5000 blocks changed.

### H23 — `volume create` writes an unencrypted volume inside an encrypted container

*Open, and now refused.* Reachable with three shipping commands and no injected
damage: `mkfs --encrypt`, then `volume create`.

`volume_create` has no encryption path. It builds a `VolumeRecord` with
`encrypted: false` and no keybag, so the new volume's omap, directory nodes and
user data all land in the clear inside an image whose whole purpose is that they
do not. Measured on a fresh `mkfs --encrypt`: volume 1's omap root reads as
ciphertext, volume 2's reads as a plain B-tree node.

Downstream it is worse than a leak. The device key comes from the root volume's
keybag, so fsck cannot walk the new volume at all, counts its live blocks as
orphans, and `fsck --repair --yes` frees them — 24 blocks in one measured case,
165 in a three-volume image, whose volumes then returned EIO on every access.

`volume create` now refuses on an encrypted container and says why. Giving each
volume its own keybag is the real fix and it is a feature, not a guard.

This is also why offline `fsck` and `scrub` still refuse volume-wide encrypted
images. That refusal was lifted once H22 gave every block a declared class, and
put back after the scenario matrix found the verdict wrong in both directions on
images built entirely from shipping commands. Re-lifting needs, at minimum:
`volume create` becoming passphrase-aware, and the full matrix — mount/write
cycles, remount-and-rewrite, snapshots, defrag, trim, clone, multi-volume, crash,
scrub — re-run with repair a bit-exact no-op on every healthy image.

---

## 3. Fix list, ordered by (data at risk) / (effort)

| # | Fix | Sketch |
|---|-----|--------|
| F1 | ~~A scavenge tool~~ | **Shipped** as `engram-fs rescue`. Not the scan that was sketched here: a blind sweep finds mostly superseded CoW generations (37 nodes on a fresh image, 7 of them current) and would write empty files under correct names. The allocation bitmap outlives the superblock and is the liveness oracle, so the tool reconstructs through it and descends the real trees. It refuses rather than guesses when that oracle is gone. |
| F2 | ~~Honour `syncfs(2)`~~ | **Cannot be done, and the premise was wrong.** The blocker is the kernel, not fuser — see the platform-limitation note above. Forking fuser would change nothing. |
| F3 | ~~Reject received `DIR_ENTRY` records that form a cycle~~ | **Done.** Both receive paths refuse to close a loop, and fsck detects one already in an image. |
| F4 | ~~Per-inode outcomes in the online-defrag status~~ | **Done**, and the underlying claim was false: the defragmenter worked all along (59 extents per file down to 12 total). What was broken was `defrag --online <mnt> --analyze`, which took the flag as the image, so nobody could see the result. Failures are now counted separately from files that needed nothing. |
| F5 | ~~Stream authentication~~ | **Dropped, and the real bug fixed instead.** Investigating it turned up a reproduced hole: `ModifyStart` kept an identity fallback, so a crafted stream truncated any inode it named — no base snapshot, no DELETE record. That is authorization, not authentication, and it is closed. A MAC would not have helped: the usual transport is `send \| ssh host receive`, already authenticated, and a keyed sender that is compromised walks through the same hole. |
| F6 | ~~Immutable snapshots~~ | **Shipped as a lock**, motivated by auto-pruning rather than ransomware — see SECURITY.md for what it is not. Time-based retention deliberately not built: it would be evaluated against a clock the attacker sets. |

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
