# engram-fs — Operator's Data-Loss Report

**What makes me lose data?**

Tested: 2026-08-03, commit `064aa66` plus uncommitted working-tree changes
(6 files, +228/-17) that were rebuilt *during* this hunt. Every finding marked
**[re-verified]** was re-executed against a pinned copy of the final binaries
(`/tmp/report-hunt/bin`) after that rebuild. Findings marked **[corpus]** come
from a 20-hunter, 141-scenario campaign whose reproductions I did not re-execute
myself; treat their line numbers as indicative, their existence as established.

> **Caveat on moving ground.** The source tree was being edited by another
> session while this hunt ran. One result changed underneath me mid-hunt
> (`scrub --full` went from claiming "Blocks verified: 1024" to honestly
> reporting "Blocks checksummed: 23 (4.5%)"). Anything not marked
> [re-verified] should be re-confirmed before it is acted on.

---

## 1. Verdict per threat class

### Power loss — **the checkpoint ring is the whole risk, and it is one block deep**

Ordinary crashes are handled correctly. `fsync()` is honoured, `close()` is not
(that is POSIX, not a bug), and the background committer bounds unsynced loss to
roughly its interval — under a genuine mid-flight `kill -9` with four concurrent
writers, 117 of 268 acked-and-closed files survived, which is the expected shape
of "lost the last few seconds". The danger is not the crash, it is the
**recovery structure**. engram-fs advertises a 64-slot checkpoint ring and
`checkpoint list` prints those slots as available, but every commit hole-punches
the previous generation's metadata. In practice **only the newest slot is real**.
Damage one 4 KiB block — the head slot — and Fletcher-64 correctly detects it,
correctly falls back to the previous checkpoint, and lands on metadata that has
already been zeroed. The result is total, unrecoverable loss of the container
from a single torn block, which is precisely the failure a checkpoint ring exists
to survive. Detection is excellent; recovery does not exist.

### Normal operation — **two shipped commands destroy data while reporting success**

You can lose everything without a crash, without malware, by running documented
commands. `engramctl checkpoint rollback` aimed at the immediately-previous
checkpoint — one the tool itself lists as valid — prints a success table and
leaves the container unmountable and un-fsck-able. `engram-fs receive` reports
"Receive complete" with a byte count and bricks the destination image; the
`engramctl replication receive --yes` path for the same stream is correct. Beyond
that, two ordinary idioms silently under-deliver: `syncfs(2)` and bare `sync(1)`
return 0 having committed **nothing**, and every clean unmount leaks two orphan
blocks so that `fsck` reports "ERRORS DETECTED" on a perfectly healthy
filesystem — which trains operators to ignore the one tool that would warn them.

### Malware — **detection has a 95% blind spot and backup streams are unauthenticated**

Data blocks carry checksums on roughly a 1-in-64 sample. Everything else is read
and *not compared*. An attacker (or bit rot) with write access to the image file
can alter the other ~95% of data blocks and `fsck` says CLEAN, `scrub --full`
says CLEAN, and applications are served the altered bytes with exit status 0.
Separately, the receive path trusts stream contents as authorisation: a
**100-byte crafted stream** whose only record is a DELETE, resolved by *name
only* against the live tree, deletes an arbitrary named top-level directory in
the operator's real volume — through the *correct* `engramctl` path, with
`checksum_verified yes`, exit 0, and `fsck` CLEAN afterward. Snapshots are not
immutable and are deleted with a single command, so they are not a ransomware
control.

---

## 2. Confirmed harms, worst first

Ordered by (how much data) x (how silently) x (how likely).

### H1. `checkpoint rollback` to a valid checkpoint destroys the container — **[re-verified]**
*Class: UNRECOVERABLE / critical. No crash, no malware required.*

**What you lose:** every volume, snapshot and file. The image stops being
parseable by any tool.

**Trigger:** `engramctl checkpoint rollback <img> <seq> --yes` targeting a
checkpoint `checkpoint list` reports as present.

```
$ engramctl checkpoint rollback r.img 2 --yes          # EXIT=1
  target_seq 2   target_slot 2   previous_seq 3   new_seq 4
  orphans_reclaimed 3   reclaimed 12.0 KiB
  ENG-W-0102 warning  rollback reclaimed 3 orphan block(s)
            hint: expected after a crash; run `health check` to confirm

$ engram-fs fsck r.img                                  # EXIT=2
fsck failed: list volumes: volume: btree: format error:
  omap resolve OID 2: omap: btree: fletcher64 mismatch at block 860:
  expected ffffffffffffffff, found 0000000000000000
```

`mount`, `mount-ro`, `engramctl volume list` and `engramctl health repair` all
die with the same error. The hint text actively misleads — it tells you to run a
health check that cannot open the image.

**Detectable:** only *after* the fact, and the exit code (1, a "warning") does
not signal catastrophe. The dry-run preview shows a clean plan.

**Escape hatch:** rolling *forward* to the last-good seq recovers all data
byte-identically (verified: 5/5 files sha256-identical) but leaves `fsck`
permanently at ERRORS DETECTED. Nothing tells the operator this is the move.

**Root cause (shared with H2):** each commit's `punch_trims()` hole-punches the
previous generation's metadata while the ring still advertises those slots.

---

### H2. One torn 4 KiB checkpoint slot destroys the entire filesystem — **[re-verified]**
*Class: UNRECOVERABLE / critical. This is the plain power-loss case.*

**What you lose:** everything, including files that were explicitly `fsync()`ed
and a cleanly-unmounted image that `fsck` called CLEAN moments earlier.

**Trigger:** zero or tear half of the active checkpoint slot — a single
interrupted 4 KiB metadata write.

```
$ python3 -c "f=open('T.img','r+b'); f.seek(3*4096+2048); f.write(bytes(2048))"
$ engramctl checkpoint list T.img
2 checkpoints
  SLOT  SEQ  ACTIVE
     1    1  -
     2    2  yes          # Fletcher-64 correctly rejected the torn slot

$ engram-fs fsck T.img                                  # EXIT=2
fsck failed: ... fletcher64 mismatch at block 860 ...
$ engram-fs mount-ro T.img mt
mount-ro failed: volume lookup 'root': ... fletcher64 mismatch at block 860 ...
```

Every recovery path was exhausted on the same image — `fsck --repair`, `info`,
`scrub --full`, `engramctl health repair --yes`, and `checkpoint rollback` to
each of the remaining slots (all returned rb_exit 1 or 2, fsck_exit 2). Nothing
opens it.

**Detectable:** yes, immediately and loudly — and that is the entire problem.
Detection works perfectly; there is no fallback behind it. The advertised ~63
generations of reserve are decorative.

---

### H3. Silent data corruption: ~95% of data blocks are unverifiable — **[re-verified]**
*Class: SILENT_WRONG / critical. The worst class: reads succeed and lie.*

**What you lose:** trust in every read. Corrupt bytes propagate into backups,
because `send` re-reads the same wrong bytes.

**Trigger:** bit rot, a torn data write, or any write access to the image file.

```
$ # 3 tampered data blocks in a 512-block file
$ engram-fs scrub c.img --full
Verdict:             CLEAN
Blocks checksummed:  23 (4.5% — the rest were read but carry no recorded
                     checksum, so nothing was compared)
Checksum errors:     0

$ sha256sum mc/big.bin
acb46a99145c1d47e32f44a8b84ba73125c58c86e9ba46464f0411e90f27863d
  expected: 5b766f6d76a999636fd93b4e039d5a32187f84a19c0950449f0c721da0223914
$ grep -c MALWARE-WAS-HERE mc/big.bin
1
```

The application receives the attacker's bytes with rc=0. `fsck` reports
`Data checksums: OK`.

**Detectable:** **no.** Both verification commands return CLEAN.

**Credit where due:** the current build's scrub output is now *honest* about its
coverage ("4.5% … nothing was compared") instead of claiming those blocks were
verified. That is a real improvement in the reporting. The detection gap itself
is unchanged, and the top-line `Verdict: CLEAN` still overstates the result.

---

### H4. A 100-byte crafted stream deletes arbitrary directories — **[re-verified]**
*Class: DATA_LOSS / critical. Malware, or a hostile/compromised backup source.*

**What you lose:** any named top-level path the attacker can guess, plus
everything under it, orphaned and leaked.

**Trigger:** feeding a crafted incremental stream to the receive path. This works
through the **correct** `engramctl` path.

```
$ engramctl replication receive V.img --yes < evil.stream   # EXIT=0
  checksum_verified  yes
  inodes_deleted     1
$ engram-fs mount-ro V.img mv && ls mv
mine.txt                       # 'precious/' and its 3 files are gone
```

**Root cause** (`src/sendrecv.rs:1082-1097`): the DELETE handler discards the
stream's parent id (`let (_stream_parent, name, _stream_type) = ...`) and
resolves by **name alone** against a map built from the entire live volume
(`build_name_map_recursive(dev, vol, omap, ROOT_INODE, ...)`, line 1066). A
DELETE for a path the stream never created is honoured. The stream SHA-256 is an
*integrity* check, not an *authorisation* check — `checksum_verified yes` means
only "these bytes arrived intact", never "this sender may delete your files".

**Detectable:** **no.** `fsck` reports CLEAN afterwards.

---

### H5. `engram-fs receive` bricks the destination and reports success — **[re-verified]**
*Class: UNRECOVERABLE / critical. Normal operation — this is your restore path.*

**What you lose:** the backup destination, at the moment you are restoring into
it. The reported bytes are unreachable.

```
$ engram-fs mkfs d1.img 65536 && engram-fs fsck d1.img     # CLEAN
$ engram-fs receive d1.img < full.stream                   # EXIT=0
Receive complete: 6 inodes created, 0 deleted, 0 modified, 12310 bytes written
$ engram-fs fsck d1.img                                    # EXIT=2
fsck failed: list volumes: volume: btree: format error:
  omap resolve OID 1: omap: OID 1 not found
```

**Detectable:** yes, but only if you `fsck` after every restore — the command
itself reports success with a plausible byte count.

**Workaround that works today:** `engramctl replication receive <img> --yes`
on the identical stream produces a CLEAN image with all files present
(verified). Use only the `engramctl` form.

---

### H6. `syncfs(2)` and bare `sync(1)` return success and commit nothing — **[re-verified]**
*Class: DATA_LOSS / medium-high. Normal operation, very common idiom.*

Five-way comparison, each: mkfs → mount → write 64 KiB → sync variant →
`kill -9` the FUSE server → remount → compare sha256.

| Variant | Result |
|---|---|
| `syncfs(2)` (returns 0) | **LOST** |
| bare `sync(1)` (returns 0) | **LOST** |
| `sync <mountpoint>` | SURVIVED |
| `fsync(fd)` | SURVIVED |

**Why it matters:** `sync` is the universal "make it safe now" idiom —
`tar xf … -C /mnt; sync; poweroff`, installer and OTA scripts, "sync before you
pull the device". It returns 0 having flushed nothing. Loss is bounded to the
background-commit window rather than unbounded, but the syscall lies.

**Detectable:** no — the syscall returns success.

---

### H7. Every clean unmount leaves `fsck` reporting ERRORS DETECTED — **[re-verified]**
*Class: signal destruction / medium. No data is lost — that is what makes it
dangerous.*

Write one file, `sync`, unmount cleanly. 3/3 trials, deterministic:

```
$ engram-fs fsck X1.img                                # EXIT=1
[Error] bitmap: block 99: allocated in bitmap but unreachable (orphan)
[Error] bitmap: block 101: allocated in bitmap but unreachable (orphan)
--- Verdict: ERRORS DETECTED ---
```

`fsck --repair --yes` clears it ("Post-repair fsck clean: YES") and the data is
intact. But a filesystem that cries wolf after *every* clean shutdown destroys
the operator's ability to distinguish routine from catastrophic. After a real
crash, "ERRORS DETECTED" is exactly what you would see either way. This finding
is not itself data loss; it is what will cause H1–H5 to be **ignored**.

---

### H8. Stale lock file with a recycled PID denies all access — **[re-verified]**
*Class: DENIAL / low. No data at risk.*

```
$ echo 1 > s9.img.lock
$ engram-fs mount s9.img mp
mount failed: image is already mounted read-write by PID 1
  (lock file: "s9.img.lock"). Use `fusermount3 -u` to unmount first.
$ engram-fs snapshot create s9.img foo
Error: image is mounted read-write by PID 1 — offline changes would corrupt it.
```

`snapshot create`, `trim`, and every other mutating command refuse identically.
There is no `--force` for mount. The suggested fix (`fusermount3 -u`) does
nothing. The real fix — `rm <image>.lock` — is documented nowhere. Read-only
`fsck` still works, so nothing is at risk but availability.

---

### Additional confirmed harms — **[corpus]**, independently reproduced, not re-executed here

| # | Harm | Class | Note |
|---|---|---|---|
| H9 | Torn **bitmap** block → next write session hands out live blocks; `cat` on an untouched file returns another file's bytes | SILENT_WRONG / critical | Cross-file disclosure. Escalates to mass EIO. |
| H10 | Two ring slots claiming the same seq → recovery silently picks the **lowest slot number**, loses committed files | SILENT_WRONG / high | Strict `>` scan, no tie-break, no diagnostic. |
| H11 | `checkpoint rollback` then `trim --force` → permanent total loss; the guard's own advice steers you to `--force` | UNRECOVERABLE / critical | Both commands exit 0. |
| H12 | Torn **refcount B-tree root** → allocator refuses to load; no mount/fsck/repair/rollback | UNRECOVERABLE / critical | Eagerly loaded, single point of failure. |
| H13 | Torn **directory B-tree leaf** → 199/205 files unreachable; `fsck --repair` says "No repairs needed" | DATA_LOSS / high | Inodes and data intact; no rebuild-from-inodes path. |
| H14 | All 64 ring slots destroyed → honest refusal, but no superblock-rebuild or scavenge tool exists | UNRECOVERABLE / critical | 256 KB of damage is terminal though all data survives. |
| H15 | Recovery never verifies the root CRC32C it stores, and never falls back to an older valid slot | DENIAL / high | The CRC is computed on commit and then never checked. |
| H16 | Crash between barrier 1 and slot write → atomic (correct) but blocks leak permanently; nothing calls `recover_orphans` on mount | DENIAL / medium | Contradicts checkpoint.rs CONTRACT §6. |
| H17 | Torn **extent-overflow** block → only the owning file is lost | DATA_LOSS / medium | Blast radius correctly contained. Sprint 13.16 footer works. |
| H18 | Received `DIR_ENTRY` can form a directory **cycle**; `fsck` reports CLEAN | SILENT_WRONG / medium | No ancestry check (`sendrecv.rs:901`). |
| H19 | Online defrag reports "defragged 20 of 20 files" having defragmented nothing | SILENT_WRONG / low | Extent counts unchanged after. |
| H20 | Interrupted `checkpoint rollback` leaves live metadata marked free in the bitmap | SILENT_WRONG / medium | Latent overwrite hazard; `fsck --repair` calls it NOT auto-repairable. |

---

## 3. What HELD — the attacks that failed

This section is the evidence that the rest of the report is honest. Several
findings from the earlier campaign are **fixed** in the current tree, and I
confirmed the fixes rather than repeating the claims.

- **POSIX unlink-while-open now works.** `open(O_RDONLY)` → `unlink()` → `read()`
  returns the full 1 MiB, `MATCH`. `tempfile`-style create-then-unlink on the same
  handle also works. The earlier "deleting an open file loses it instantly"
  finding is **fixed** (open-handle tracking, `8da74d3`). **[re-verified]**
- **The background committer bounds the loss window.** Single writer, 15 s of
  create+close, hard `kill -9`: **574 acked / 574 survived**. Four concurrent
  writers with a true mid-flight kill: 117 of 268 survived — a bounded
  last-few-seconds loss, which is correct POSIX behaviour without `fsync`. The
  earlier "unbounded starvation, 294 MB lost" finding is **fixed**.
  **[re-verified]**
- **`fsync()` is genuinely honoured.** Survived `kill -9` in every trial, sha256
  identical. So did `sync <mountpoint>`. **[re-verified]**
- **CIB corruption is now recoverable.** XOR-ing the CIB footer no longer bricks
  the image: `engramctl health repair --yes` rebuilt it ("check clean"), and all
  60 files read back **byte-identical** to the pristine image. The earlier
  "derived cache bricks the container" finding is **fixed**. **[re-verified]**
- **Rollback to the *oldest* checkpoint now aborts safely** instead of committing
  destruction — it errors out (exit 2) and leaves the image CLEAN and fully
  mountable with all files intact. Note this is *partial*: rollback to the
  *previous* checkpoint still destroys the image (H1). **[re-verified]**
- **Fletcher-64 does its job everywhere it is deployed.** Every torn metadata
  block I introduced was detected — checkpoint slots, B-tree nodes, extent
  overflow blocks. No torn metadata was ever silently accepted. The failures in
  this report are recovery failures, never detection failures.
- **`scrub` no longer overstates its coverage.** It now prints the checksummed
  percentage and states plainly that the rest "carry no recorded checksum, so
  nothing was compared".
- **Damage is refused cleanly, not mounted as garbage.** In every destroyed-image
  case the tools failed loudly with a precise block number rather than serving
  corrupt data.
- **`engramctl` guards destructive operations.** `replication receive` refuses
  without `--yes` and offers `--dry-run`.

---

## 4. Fix list, ordered by (data at risk) / (effort)

### Bugs — fix these

| # | Fix | Design sketch | Fixes |
|---|---|---|---|
| F1 | **Stop hole-punching the previous generation's metadata** | Defer `punch_trims()` / deferred-frees by N generations (a simple "free epoch >= current-N" gate) so the ring's older slots stay genuinely reachable. Single highest-value change in this report. | H1, H2, H11, and the whole "ring is fake" class |
| F2 | **Verify the root CRC32C that recovery already stores, and fall back on mismatch** | `read_slot()` checks only the slot's own Fletcher-64. Add: after picking a slot, verify the omap/refcount/catalog root CRC32Cs it carries; on mismatch, continue scanning to the next-newest valid slot. The CRCs are already computed and written on every commit — this is checking a value that is sitting right there. | H15, softens H2 |
| F3 | **Authorise DELETE against the stream, not the live tree** | In `sendrecv.rs:1082`, resolve the target through the stream's own id map / parent id and refuse any DELETE naming a path the stream did not create. Stop resolving by bare name over `build_name_map_recursive(ROOT_INODE)`. | H4 |
| F4 | **Make `engram-fs receive` use the same code path as `engramctl replication receive`** | The `engramctl` path is already correct; the `engram-fs` subcommand is not committing/wiring the omap the same way. Delete the divergent path rather than fixing it twice. | H5 |
| F5 | **Fix the two orphan blocks leaked on every clean unmount** | Deterministic 2 blocks per mount session. Until fixed, `fsck` is a broken smoke alarm. Cheap fix, disproportionate value — it restores the trustworthiness of every other signal. | H7 |
| F6 | **Honour `syncfs(2)`** | Implement the FUSE-level flush so `syncfs`/bare `sync` trigger the same commit `sync <mountpoint>` does. If it genuinely cannot be honoured, that is a documentation item, not silence. | H6 |
| F7 | **Checksum the bitmap block** | It is the only metadata block with no integrity protection, and it is the one whose corruption yields cross-file disclosure. Same Fletcher-64 footer convention as B-tree nodes. | H9 |
| F8 | **Break seq ties deterministically and warn** | Recovery scans slots ascending with a strict `>`, so a duplicate seq silently selects the lowest slot. Prefer the highest slot on a tie and emit a diagnostic — duplicate seqs mean something is already wrong. | H10 |
| F9 | **Reclaim orphans on the mount path** | Nothing calls `recover_orphans` at mount, so every crash leaks blocks and leaves a permanent "ERRORS DETECTED". checkpoint.rs CONTRACT §6 already promises this happens "during recovery, not eventually". | H16 |
| F10 | **Correct the `trim` guard's advice** | It recommends "`fsck --repair` first, or pass `--force`" for a class repair provably cannot fix, steering operators into permanent loss. Refuse outright on use-after-free. | H11 |
| F11 | **Make the online-defrag status reflect reality** | Report per-inode outcomes rather than "defragged N of N" regardless of what happened. | H19 |
| F12 | **Reject received `DIR_ENTRY` records that form a cycle** | Ancestry walk before linking (`sendrecv.rs:901`). | H18 |

### Missing features — build these

| # | Feature | Sketch |
|---|---|---|
| F13 | **Full data checksumming (or an opt-in mode)** | Sampling at 1/64 means ~95% of data is unverifiable, so bit rot and tampering are undetectable and propagate into backups. At minimum ship a `checksum=full` mount/mkfs option for operators who want it. Addresses H3. |
| F14 | **A salvage / scavenge tool** | Today, damage to the ring head or the refcount root is terminal even though every byte of user data is intact on disk. A read-only scavenger that walks inodes directly and extracts files would convert H2/H12/H13/H14 from total loss into partial recovery. |
| F15 | **Rebuild-directory-from-inodes** | H13 loses 199 files to one torn directory leaf while the inodes and data survive untouched. |
| F16 | **Immutable / append-only snapshots** | Snapshots are deleted by one unprivileged command, so they are not a defence against ransomware or operator error. |
| F17 | **Stream authentication** | The SHA-256 footer proves integrity, not provenance. Signed or keyed streams, so `checksum_verified` cannot be mistaken for "this sender is allowed to delete my files". |
| F18 | **Lock-file staleness detection / `--force`** | Validate the recorded PID actually owns the image (start-time check), and document `rm <image>.lock`. Addresses H8. |

### Inherent to the design — document these

- **`close()` is not durable; only `fsync()` is.** Correct POSIX, but the manual
  should say so next to the 5 s commit-interval claim.
- **A crash loses roughly the last commit interval of unsynced writes.** Expected;
  state the bound explicitly.
- **Reflink clones and snapshots share blocks**, so a single block's corruption
  can surface in several files at once. Worth stating plainly.
- **`--dry-run` for `checkpoint rollback` cannot predict the outcome** while F1 is
  outstanding — a clean plan is not a safe plan.

---

## 5. Operator's runbook — what to do today

### Mounting and writing

1. **Never trust `sync` or `syncfs(2)`.** Use `sync <mountpoint>` (with the path)
   or `fsync()`. In scripts, replace `tar xf … ; sync` with
   `tar xf … ; sync /mnt/point`.
2. **`fsync()` anything you cannot afford to lose**, and check its return value.
   `close()` alone buys you nothing; expect to lose the last few seconds of
   unsynced work on a crash.
3. **Do not treat a completed command as durable.** `cp -a` finishing means the
   data reached the filesystem, not the disk.

### Admin commands — the danger list

4. **Do not run `engramctl checkpoint rollback`.** It is the single most
   destructive command available and it reports success while bricking the
   container (H1). If you have already run it and the image is dead, **roll
   *forward* to the highest seq you had before the rollback** — that recovered
   all data byte-identically in testing — then immediately
   `send`/`replication send` the contents to a fresh image, because `fsck` will
   never be clean again.
5. **Never run `trim --force` on an image that fsck reports as unclean**, whatever
   the hint text says. That combination is permanent, total loss (H11).
6. **Use `engramctl replication receive <img> --yes`, never `engram-fs receive`.**
   The latter bricks the destination (H5).
7. **Take a copy of the image file before any admin command.**
   `cp --reflink=auto img img.bak` costs nothing on a CoW host and is currently
   the only reliable undo — the checkpoint ring is not one.

### Backups

8. **Only accept streams from sources you trust as much as root.** A 100-byte
   crafted stream deletes arbitrary directories in your live volume, and
   `checksum_verified yes` does not mean the sender was authorised (H4).
9. **Verify every restore:** after any receive, run `engram-fs fsck <img>` and
   mount it before you rely on it or rotate the source away.
10. **Keep backups off this filesystem, and verify them by content.** Because
    ~95% of data blocks are unverifiable (H3), corruption propagates silently
    into `send` streams. Compare sha256 of restored files against an
    independently-kept manifest — do not rely on `fsck`/`scrub` to tell you a
    backup is good.
11. **Do not treat snapshots as backups.** They are not immutable and one command
    deletes them.

### After a crash — triage order

12. **Copy the image before touching it.** Every recovery attempt below can make
    things worse.
13. `engramctl checkpoint list <img>` — but **do not believe the slot count**.
    Only the newest slot is real. A list showing 63 valid checkpoints does not
    mean you have 63 recovery options; you have at most one.
14. `engram-fs fsck <img>`. **Expect 2 orphan blocks and "ERRORS DETECTED" even
    on a perfectly healthy image** (H7). That specific finding —
    `bitmap: block N: allocated in bitmap but unreachable (orphan)`, count 2 — is
    routine. Anything else is real.
15. If fsck reports only those orphans: `engram-fs fsck <img> --repair --yes`
    clears them safely (verified: "Post-repair fsck clean: YES", data intact).
16. **If you see `fletcher64 mismatch` on a metadata block, stop.** Do not run
    repair, rollback, or trim — none of them can fix it and trim will finish the
    job. Preserve the image and restore from backup.
17. **Do not use `scrub --full` as an all-clear.** Read the
    `Blocks checksummed: N (X%)` line, not the `Verdict:` line. At ~4% coverage,
    CLEAN means "we found nothing in the 4% we could actually check".

### Monitoring

18. Alert on `fletcher64 mismatch` in any tool output — that is the signature of
    the unrecoverable class.
19. Track `fsck` orphan counts over time; a count that is not exactly 2 after a
    clean unmount is a real change.
20. If mounts start failing with "already mounted read-write by PID N", check
    whether that PID is really an engram-fs process. If not, the fix is
    `rm <image>.lock` (H8).

---

## Appendix — reproduction environment

- Commit `064aa66` + uncommitted working-tree changes (`src/allocator.rs`,
  `src/crypto.rs`, `src/fsck.rs`, `src/fuse_fs.rs`, `src/main.rs`).
- Binaries pinned mid-hunt to `/tmp/report-hunt/bin/` after an external rebuild.
- All work in `/tmp/report-hunt/`; no image outside `/tmp` was touched; no source
  file was modified. All FUSE mounts created by this hunt were unmounted.
- Power loss simulated by `kill -9` of the FUSE server; torn writes simulated by
  direct `python3` writes to the backing image at chosen offsets.
