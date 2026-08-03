# Sprint 15.3 — Recovery, and closing the data-loss list

**Range:** `064aa66..cdc788b` — 21 commits, 46 files, +5229/−266
**Exit state:** 1054 tests (1011 lib, 16 integration, 27 smoke) · 0 warnings ·
stress 9/9 · driver 35/35 format + 18/18 mount · sub-version **8j**

---

## The shape of this sprint

The previous sprint produced `docs/DATA-LOSS-REPORT.md` by *executing* failure
scenarios instead of reading code — power loss, unclear durability semantics,
hostile input. This sprint closed everything it opened.

The pattern worth carrying forward is not the fixes. It is that **three of the
findings were wrong**, and establishing that took as much work as fixing the
rest and mattered as much. A defect list that is never re-tested against the
code becomes folklore, and folklore sends work to the wrong place.

The report's open section is now empty — not by declaring items done, but
because each was fixed, refuted with evidence, or reclassified as a platform
limit with its mechanism written down.

---

## 1. Salvage — `engram-fs rescue` (closes H14)

Destroying all 64 checkpoint-ring slots (256 KiB at the front of the image —
what a stray `dd` or a wiper does) made every mount, fsck, repair and rollback
path refuse, while every byte of user data sat untouched. Largest remaining
exposure, and it had no answer at all.

**The decision the whole tool rests on.** A blind sweep for valid B-tree nodes
finds mostly garbage: a freshly populated 60000-block image holds 37 valid nodes
of which **7 are current**. One inode had 20 on-disk generations, and the oldest
says `size = 0`. Stitching those together writes an empty file *under the
correct name* — worse than recovering nothing, because the operator cannot tell.

What separates the 7 from the 37 is the allocation bitmap, and **the bitmap
outlives the superblock**: `bitmap_start` is always `FIRST_DATA_BLOCK`, its
length follows from the image size. So rescue is a *reconstruction* — bitmap as
liveness oracle, then descend the real trees, volume-scoped so inode ids from
different volumes never merge.

| fixture | result |
|---|---|
| healthy control | 8/8 byte-exact |
| ring destroyed | **8/8 byte-exact** |
| ring + directory leaf destroyed | 7/8 exact, 8th in `lost+found`, byte-identical |
| ring + bitmap destroyed | refuses, exit 3 |
| first MiB zeroed | refuses, exit 3 |
| encrypted volume | refuses, exit 3 |

It refuses rather than guesses when the bitmap is gone (nothing can be told from
a superseded copy of itself) and when a volume is encrypted (AES-XTS is
unauthenticated — a wrong key yields plausible bytes, not an error).

**It vouches for what it returns.** The data-checksum tree is recovered by
*self-validation*: same shape as the refcount tree (8-byte key, 4-byte value, no
tag separating them), but a checksum leaf can prove itself, because its values
are the CRC32Cs of the blocks they name — a refcount leaf passes at 2⁻³² per
entry. With the ring destroyed and one byte flipped inside a data block:
`tampered.bin → CORRUPT, 1 of 15 blocks failed`; `good.bin → OK, 15 of 15`.

**Hardened adversarially** (5 attackers, every finding independently verified):
27 confirmed defects against the first version. The worst needed no attacker —
volume discovery swept every live block and took the first thing that parsed, so
*an ordinary engram image stored as a backup file inside another one* silently
redirected the whole recovery. Discovery is now anchored: a candidate's address
must be one an object map actually points at, which file data never is.

## 2. Directory rebuild (closes H13)

Measured, and worse than documented. With 122 of 200 entries in the torn leaf:

- `ls` returned **EIO and listed nothing** — the walk aborted on the first bad
  node and took the intact leaves with it
- `cat wide/file-0001.txt` **worked** — a lookup descends one path and never
  touches the torn node
- `fsck --repair` said **"No repairs needed"** over 200 unreachable files

Every file present and reachable *if you already knew its name*, and nothing able
to enumerate them. Two independent fixes:

**Tolerant reads.** `for_each_tolerant_with_omap` skips what it cannot read and
counts it. Iterative with a visited set — the depth cap bounds height, not work,
and a child pointing at an ancestor costs exponential visits. `ls` goes from
EIO/0 to the survivors with no repair and no writes to the image.

**`fsck --repair` rebuilds.** Damaged directories are rebuilt from surviving
entries (the old tree cannot be edited — every insert descends through the
damage); unreachable inodes are linked into `/lost+found`. On 300 files with one
torn leaf: 156 under their real names, 144 under their inode numbers, **300 of
300 with contents intact**, post-repair fsck clean.

The phase order is load-bearing: reserve reachable-but-free *before* anything
allocates, rebuild, then **re-detect** before freeing — the first pass's sets
describe a filesystem that no longer exists.

Two refusals matter more than the recovery: if the inode tree itself is damaged
nothing is called an orphan (an incomplete list would sweep a working filesystem
into lost+found), and only the *top* of an orphaned subtree is linked.

## 3. The rest of the list

| item | outcome |
|---|---|
| H18 directory cycle | **Fixed.** Both receive paths refuse to close a loop; fsck detects one already present |
| **H21 (new)** | `ModifyStart` resolved an unmapped id to the *same local inode* — a crafted stream truncated any inode it named, with no base snapshot and no DELETE record. The truncate lands before content arrives, so even an aborted stream destroyed the file, and receive reported success. Found while investigating stream authentication; worth more than the feature that led to it |
| F6 snapshot locks | **Shipped**, motivated by auto-pruning rather than ransomware |
| H6 `syncfs(2)` | **Refuted.** Not a fuser gap — the kernel gates `FUSE_SYNCFS` on `fc->sync_fs`, set only for `fuseblk`/virtiofs. Confirmed against kernel source and by a libfuse3 control at protocol 7.45 that never received opcode 50 either. Forking fuser achieves nothing |
| H19 online defrag | **Refuted.** It worked all along — 59 extents per file down to 12 total. What was broken was `defrag --online <mnt> --analyze` parsing the flag as the image, so nobody could see the result |

Found in passing: **`collect_overflow_blocks` never verified the Fletcher-64
footer** Sprint 13.16 added for exactly that purpose — a flipped bit in an extent
address read back as a valid block pointer, for every caller.

---

## Before touching this code

- **The bitmap is the only liveness oracle in the image**, and it survives the
  superblock. Everything in `src/rescue.rs` depends on that.
- **Metadata nodes carry no oid, no xid, no type tag.** This is the structural
  gap behind most of the rescue difficulty: two generations of the same
  structure are identical in kind, and only the bitmap separates them. It is the
  first item of the next round for that reason.
- **Two commit variants** — retaining (in-session) vs releasing (one-shot CLI
  *and* the final unmount checkpoint). Picking wrong leaks or destroys.
- **Any operation touching a volume must refresh the legacy superblock fields**,
  not just the catalog. This bit `move` and `receive` independently;
  `commit_volume_state()` is the shared path.
- `make format-test` in the driver needs no root and catches a Rust/C divergence
  byte for byte. Run it after any on-disk change.

## New tooling

| tool | purpose |
|---|---|
| `tools/rescue_fixtures.sh` | six damaged images with a pre-damage manifest |
| `tools/rescue_grade.sh` | scores a recovery, keeping **WRONG** apart from **missing** |
| `tools/torn_dir.sh` | reproduces the torn-directory damage and reports what the filesystem does |

The WRONG/missing distinction is the point: a file handed back under the right
name with another file's bytes is the one outcome worse than recovering nothing.

## Deliberately not done

- **Time-based snapshot retention** — evaluated against a clock the attacker
  sets; the phrase promises an authority this design cannot supply.
- **Stream MAC** — the transport is `send | ssh host receive`, already
  authenticated, and a keyed sender that is compromised walks through the same
  hole. The bug was authorization, and it is closed at the decision point.
- **`syncfs(2)`** — cannot be done from this side of the kernel.
