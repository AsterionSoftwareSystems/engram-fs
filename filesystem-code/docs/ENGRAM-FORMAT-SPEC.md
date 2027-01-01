# ENGRAM-fs on-disk format specification (DRAFT)

**Status:** draft, normative intent. Derived from the Rust reference implementation `filesystem-code` @ `972580c` (`src/…`). Where the code and the docs or comments disagree, **the code wins**; every such case is listed in a Discrepancies section.
**Provenance:** assembled from three parts, each derived from the code.
**Verification:** every part was checked by executing the release binaries on freshly made images. `filesystem-code/tools/engram-format-check.py` was written clean-room from this text alone (no source access) and passes on three fresh images: populate+compress+clone+snapshot (94/94 checks), `--checksum-all`+clone (72/72), and a 600-extent-overflow/sparse/symlink/long-name/compressed image (70/70). Usage: `python3 engram-format-check.py IMG [--quiet] [--problems]`; exit 0 = all pass.
**Not covered:** the on-disk format is unchanged by this document (no format change was made). engramctl's JSON and CLI output is out of scope.

Keywords MUST, MUST NOT, SHOULD and MAY are as in RFC 2119. All integers are little-endian unless marked BE. `BLOCK_SIZE` = 4096.

## Contents
- **Part 1.** Conventions, checksums, superblock v8 and sub-versions, checkpoint ring, bitmap/CIB/CAB, refcount tree, data-checksum tree, B-tree nodes (V1/V2 and the object trailer), object map. Discrepancies in §8.
- **Part 2.** Volume catalog and VolumeRecord, inodes v3/v4, extents and overflow chains, directories, xattrs, compression, data checksums. Discrepancies in §2.10.
- **Part 3.** Encryption modes and classes, the XTS tweak, key hierarchy v1/v2, VKB/CKB keybags and keyslots, migrate, snapshots, the send/receive stream, kernel behaviour on encrypted images. Discrepancies in §3.9.
- **Discrepancies (summary),** at the end of this file.

## Compatibility rules in one place
1. `version` MUST be 8. There are no feature flags; compatibility is `sub_version` (0..26 accepted) plus the rule that newer fields read as 0 ("absent") on older images. Decide a field's presence by zero/non-zero, not by `sub_version` (Part 1 §2.2). The one exception: on encrypted volumes, checksum-tree CRCs cover stored (cipher) bytes only if `sub_version ≥ 11` (Part 2 §2.7.3).
2. A writer MUST NOT commit to an image whose `sub_version` exceeds its own, because the serializer rewrites the whole superblock and would zero newer fields such as the CKB locator (Part 1 §2.2, Part 3 §3.4).
3. Inode v3 and v4 are distinguished per record by length ≥ 84 and byte 10 == 0xCC (Part 2 §2.2.2).
4. B-tree V1 and V2 nodes are distinguished per node by magic. V2 is not tied to a sub_version (Part 1 §6).
5. Omap values are 8 bytes (older) or 16 bytes (with xid). Both are valid (Part 1 §7).
6. VolumeRecord optional groups A–D are read in order, each only if enough bytes remain (Part 2 §2.1.2).
7. v2 encryption is detected from `encryption_mode ≥ 3` and `ckb_block ≠ 0`, never from `sub_version`: migrated images keep their old sub_version (Part 3 §3.4).

## Part 1: Conventions, Superblock, Checkpoint Ring, Space Management, Refcount Tree, B-tree Nodes, Object Map

**Source:** `filesystem-code/` at commit `972580c`, the Rust implementation (normative). **Comparison sources:** `engram-driver/*.h` and `engram-driver/*.c` (kernel module, informative), plus `filesystem-code/*.md` and `filesystem-code/docs/*.md` (older, informative). When they disagree, the Rust code wins, and each disagreement is listed in §8.

The keywords MUST, MUST NOT, SHOULD and MAY are used as in RFC 2119. "Rust:" marks what the reference implementation actually does, where that is weaker or stronger than the normative rule.

**Confirmed by running the code.** All offsets and constants below were checked against images built with `target/release/engram-fs` and parsed by an independent Python reader:
- `mkfs a.img 4096`
- the same image after `populate`
- `mkfs --checksum-all` followed by `populate` and `clone` (refcount tree and checksum tree present)
- `mkfs --encrypt` (CKB fields present)
- `mkfs c.img 90000000`, a sparse file of about 343 GiB (CAB present)

Values marked **[exec]** were observed on those images.

---

### 1. Conventions

#### 1.1 Block size and addressing

| Constant | Value | Source |
|---|---|---|
| `BLOCK_SIZE` | 4096 bytes. It is the only value supported. | `src/block.rs:35` |
| `BlockAddress` | u64. A block's byte offset in the container is `addr * 4096`. | `src/block.rs:521` |
| `BLOCK_ADDR_INVALID` | `0xFFFFFFFFFFFFFFFF` (`u64::MAX`) | `src/block.rs:41` |
| `CHECKPOINT_AREA_BLOCKS` / `FIRST_DATA_BLOCK` | 64 | `src/checkpoint.rs:29,33` |
| Minimum container | 64 blocks (plain), 128 blocks (encrypted) | `src/fuse_fs.rs:2931,3042` |

- The container (image file or device) MUST be a non-zero multiple of 4096 bytes (`src/block.rs:242`).
- `block_count` in the superblock MAY be smaller than the device. It MUST NOT be larger.
- Block 0 is **not** a standalone superblock. It is slot 0 of the checkpoint ring (§3). On a freshly formatted image it is all zeros **[exec]**.

**Null pointers.** Every root or pointer field in this part uses two sentinels: `0` and `0xFFFFFFFFFFFFFFFF`.
- A reader MUST treat both as "absent".
- Block 0 can never hold a tree node (it is a ring slot), and OID 0 is reserved.
- The Rust writer uses both sentinels. On a fresh image, `refcount_tree_root` and `checksum_tree_root` are `0xFFFF…FF`, while `snapshot_catalog_root`, `cab_start` and `ckb_block` are `0` **[exec]**.

#### 1.2 Integer encoding

- Every multi-byte integer on disk is **little-endian**, unsigned, and fixed width: u8, u16, u32 or u64.
- There are no signed integers and no floats in the structures of this part.
- Fields are not naturally aligned. For example, `cib_start` is a u64 at offset 140. Readers MUST use byte-wise unaligned loads.
- Magic numbers are u32 values stored little-endian, so the ASCII you see in a hexdump is reversed:

| Name | Value | Bytes on disk | Source |
|---|---|---|---|
| `SUPERBLOCK_MAGIC` | `0x454E4653` ("ENFS") | `53 46 4E 45` ("SFNE") | `src/superblock.rs:27` |
| `BTREE_MAGIC` | `0x42545245` ("BTRE") | `45 52 54 42` ("ERTB") | `src/btree.rs:42` |
| `BTREE_MAGIC_V2` | `0x32545245` | `45 52 54 32` ("ERT2") | `src/btree.rs:49` |

#### 1.3 Checksum algorithms

**Fletcher-64** (`src/checksum.rs:106-123`), used for all metadata blocks in this part:

```
input: byte string D, length L (L MUST be a multiple of 4; trailing L%4 bytes are ignored)
sum1 = sum2 = 0                     (u64, no per-step reduction; cannot overflow for L ≤ 4088)
for each 32-bit little-endian word w of D, in order:
    sum1 += w ; sum2 += sum1
M  = 0xFFFFFFFF
c1 = M - ((sum1 + sum2) mod M)
c2 = M - ((sum1 + c1)   mod M)
result (u64) = (c2 << 32) | c1      stored little-endian (8 bytes)
```

- Reducing mod M at every step gives identical results.
- Test vectors:
  - words `[1,2]` give `0x00000004_FFFFFFF8`
  - words `[1,2,3,4]` give `0x00000014_FFFFFFE1`
  - 4088 zero bytes give `0xFFFFFFFF_FFFFFFFF` (`src/checksum.rs:190-214`)
- An all-zero block therefore never verifies.

**Fletcher-64 footer.** Used by checkpoint slots, B-tree nodes, CIB blocks and CAB blocks:
- The checksum is computed over bytes `[0, 4088)` of the block.
- It is stored as a u64 LE at `[4088, 4096)`.
- A reader MUST verify the footer before interpreting any other byte of the block.

**CRC32C** (Castagnoli; `src/checksum.rs:42-73`):
- Reflected algorithm, polynomial `0x82F63B78`, initial value `0xFFFFFFFF`, final XOR `0xFFFFFFFF`, table-driven LSB-first.
- Test vectors: `crc32c("123456789") = 0xE3069283`, `crc32c("") = 0`.
- It is stored as a u32 LE.
- In every use below, the value `0` means "not recorded" and MUST be skipped, not compared. A genuine CRC of 0 is therefore indistinguishable from "not recorded".

**CRC32 (IEEE, `0xEDB88320`)** (`src/checksum.rs:11-39`) exists in the code but is **not used by any on-disk structure** at this HEAD.

**Which bytes each checksum covers, and where it is stored:**

| Checksum | Covers | Stored at | Verified by (Rust) |
|---|---|---|---|
| Fletcher-64 of checkpoint slot | slot bytes `[0,4088)`: the whole serialized superblock including zero padding | slot `[4088,4096)` | `checkpoint.rs:113-123` |
| Fletcher-64 of B-tree node | node bytes `[0,4088)`: header, entries, padding and (V2) trailer | node `[4088,4096)` | `btree.rs:367-381` |
| Fletcher-64 of CIB/CAB block | `[0,4088)` | `[4088,4096)` | `spaceherd.rs:240-251`, `484-496` |
| `omap_root_crc32c` | all 4096 **raw stored** bytes of the block at `omap_root` (ciphertext when the volume is encrypted) | superblock @128 | slot selection (`checkpoint.rs:157-183`) and fsck (`fsck.rs:3213`) |
| `refcount_root_crc32c` | raw 4096 bytes at `refcount_tree_root` | superblock @132 | slot selection and fsck |
| `snapshot_catalog_root_crc32c` | raw 4096 bytes at the **physical** block that the catalog root OID resolves to through the container omap (or at the physical root itself if `container_omap_root == 0`) | superblock @136 | fsck only (`fsck.rs:3198-3235`) |
| `volume_catalog_root_crc32c` | same, for the volume catalog root | superblock @164 | fsck only |
| `bitmap_crc32c` | the concatenation, in order, of all `bitmap_block_count × 4096` bitmap bytes, including the padding bits past `block_count` | superblock @468 | mutating opens (`fuse_fs.rs:3851`, `allocator.rs:867-884`) |
| `ckb_crc32c` | raw 4096 bytes of the primary container keybag block `ckb_block` | superblock @496 | fsck CKB audit (`fsck.rs:3800-3817`) |
| checksum-tree values | raw 4096 stored bytes of a data block (ciphertext on encrypted volumes since sub_version 11) | checksum B-tree (§5.2) | scrub |

**Encryption interaction.** This is context; key management is outside Part 1.
- The checkpoint ring, bitmap, CIB, CAB, legacy refcount region, refcount tree, checksum tree, container omap and catalogs are "container class". They are always stored in plaintext (`write_block_plain`, `.plain()`).
- Per-volume omaps and per-volume trees are encrypted as whole 4096-byte blocks when their volume is encrypted.
- The Fletcher-64 footer of an encrypted node is computed and verified on the **plaintext** (decrypt first).
- The superblock CRC32C fields always cover the **stored** bytes.

The in-block data footer `DATA_CHECKSUM_OFFSET = 4092` (`src/checksum.rs:98`, `integrity.rs:39-63`) is dead code. Data blocks carry **no** footer; data checksums live out-of-band (§5.2).

---

### 2. Superblock (version 8)

**Source:** `src/superblock.rs:27-34` (constants), `212-300` (`to_block`), `304-415` (`from_block`), `440-495` (`validate`).

The superblock is not stored at a fixed block. It is serialized into a checkpoint ring slot (§3), occupying bytes `[0,4088)` of the slot. All bytes not listed below MUST be written as zero; readers MUST ignore them.

#### 2.1 Layout

All fields are little-endian.

| Off | Size | Type | Name | Meaning | Validation (a reader MUST reject the slot if…) |
|---|---|---|---|---|---|
| 0 | 4 | u32 | `magic` | `0x454E4653` | ≠ `0x454E4653` |
| 4 | 4 | u32 | `version` | `8` (`SUPERBLOCK_VERSION`) | ≠ 8 (exact match; no older or newer version accepted) |
| 8 | 4 | u32 | `block_size` | 4096 | ≠ 4096 |
| 12 | 4 | — | padding | 0 | ignored |
| 16 | 8 | u64 | `block_count` | blocks in the container | `== 0` or `> device_blocks` |
| 24 | 8 | u64 | `bitmap_start` | first bitmap block (mkfs: 64) | see region rules in §2.3 |
| 32 | 8 | u64 | `bitmap_block_count` | number of bitmap blocks | ≠ `ceil(block_count / 32768)` |
| 40 | 8 | u64 | `refcount_start` | **legacy** flat refcount region. It is reserved and marked used in the bitmap, but never written (all zeros). | region rules |
| 48 | 8 | u64 | `refcount_block_count` | legacy region size = `ceil(block_count / 1024)` (`allocator.rs:35`) | region rules |
| 56 | 8 | u64 | `checkpoint_seq` | sequence number of this checkpoint (§3) | — |
| 64 | 8 | u64 | `volume_root` | legacy single-volume inode tree root. It is an **OID** in the volume omap, not a block address (fresh image: `1` **[exec]**). | — |
| 72 | 8 | u64 | `next_inode_id` | legacy, first volume | — |
| 80 | 8 | u64 | `used_blocks` | legacy, first volume | — |
| 88 | 8 | u64 | `omap_root` | **physical** root of the first volume's omap (§7) | — |
| 96 | 8 | u64 | `next_oid` | next OID of that omap (`OID_FIRST = 1`) | — |
| 104 | 8 | u64 | `snapshot_catalog_root` | 0 = none. Otherwise an OID in the container omap (or a physical address if `container_omap_root == 0`, legacy). | — |
| 112 | 8 | u64 | `refcount_tree_root` | physical root of the refcount B-tree (§5); 0 or `u64::MAX` = empty | — |
| 120 | 8 | u64 | `sampling_factor` | data CRC sampling: 0 = off, 1 = every block, default 64 (`integrity.rs:20`). A block is sampled iff `addr % sampling_factor == 0`. | — |
| 128 | 4 | u32 | `omap_root_crc32c` | §1.3 | non-zero and mismatching (§3.3) |
| 132 | 4 | u32 | `refcount_root_crc32c` | §1.3 | non-zero and mismatching (§3.3) |
| 136 | 4 | u32 | `snapshot_catalog_root_crc32c` | §1.3 | fsck error only |
| 140 | 8 | u64 | `cib_start` | first CIB block (§4.2); 0 = no CIB (test/legacy) | region rules |
| 148 | 8 | u64 | `cib_block_count` | number of CIB blocks | region rules; SHOULD equal `cib_blocks_needed` (§4.2) |
| 156 | 8 | u64 | `volume_catalog_root` | 0 = single-volume legacy. Otherwise an OID in the container omap (fresh image: `1` **[exec]**). | — |
| 164 | 4 | u32 | `volume_catalog_root_crc32c` | §1.3 | fsck error only |
| 168 | 8 | u64 | `cab_start` | first CAB block (§4.3); 0 = no CAB | region rules |
| 176 | 8 | u64 | `cab_block_count` | number of CAB blocks | region rules |
| 184 | 8 | u64 | `container_omap_root` | **physical** root of the container omap; 0 = none | — |
| 192 | 8 | u64 | `container_omap_next_oid` | next OID of the container omap | — |
| 200 | 1 | u8 | `integrity_level` | 0 = Normal, 1 = Elevated, 2 = Full, 3 = ScrubRecommended. Values ≥ 3 read as ScrubRecommended (`integrity.rs:89-95`). | — |
| 201 | 1 | u8 | `sub_version` | §2.2 | `> 26` |
| 202 | 1 | u8 | `label_len` | container label length, 0..255 | — |
| 203 | `label_len` | bytes | `container_label` | UTF-8. Writers truncate to 255 bytes. Readers MUST decode lossily (invalid UTF-8 becomes U+FFFD). | — |
| 203+len..459 | — | — | zero | bytes 458..459 are always zero | ignored |
| 460 | 8 | u64 | `checksum_tree_root` | physical root of the data-checksum B-tree (§5.2); 0 or `u64::MAX` = none. Added in sub_version 8 ("8h"). | — |
| 468 | 4 | u32 | `bitmap_crc32c` | §1.3; 0 = not recorded. Added in sub_version 9 ("8i"). | see §4.1 |
| 472 | 8 | u64 | `ckb_block` | container keybag primary; 0 = none. Added in sub_version 12 ("8l"). | — |
| 480 | 8 | u64 | `ckb_mirror` | CKB mirror; 0 = none | — |
| 488 | 8 | u64 | `ckb_generation` | CKB rollback watermark | — |
| 496 | 4 | u32 | `ckb_crc32c` | §1.3; 0 = not recorded | fsck |
| 500 | 3588 | — | zero | MUST be zero on write | ignored |
| 4088 | 8 | u64 | slot Fletcher-64 | §3.1 | mismatch |

Fixed offsets are defined at `SB_OFF_CHECKSUM_TREE = 460`, `SB_OFF_BITMAP_CRC = 468` and `SB_OFF_CKB = 472` (`superblock.rs:63-80`).

**Reference values from a fresh `mkfs 4096` image [exec]** (slot 1):
- magic `0x454E4653`, version 8, block_size 4096
- block_count 4096, bitmap_start 64, bitmap_block_count 1
- refcount_start 66, refcount_block_count 4
- checkpoint_seq 1, volume_root 1, next_inode_id 64, used_blocks 0
- omap_root 71, next_oid 2, snapshot_catalog_root 0, refcount_tree_root `0xFFFFFFFFFFFFFFFF`
- sampling_factor 64
- cib_start 65, cib_block_count 1, volume_catalog_root 1
- cab_start 0, cab_block_count 0
- container_omap_root 73, container_omap_next_oid 2
- integrity_level 0, sub_version 12, label_len 0
- checksum_tree_root `0xFFFFFFFFFFFFFFFF`
- **all five CRC fields and `bitmap_crc32c` are 0**, because mkfs does not compute them (`checkpoint.rs:358-369`)
- ckb_* all 0 (plain image)

An encrypted mkfs sets ckb_block 72, ckb_mirror 73, ckb_generation 1 and ckb_crc32c non-zero **[exec]**.

#### 2.2 Versioning, sub_version and compatibility

- There are **no feature flags** of any kind: no compat, incompat or ro-compat bitmaps. Compatibility is expressed only by `version` and `sub_version`, together with the rule that every field added after the base layout reads as zero on older images and zero means "absent / not recorded".
- `version` MUST equal 8. Any other value MUST be rejected (`superblock.rs:315-318`).
- `sub_version` is displayed as a letter: 0 is "8", n ≥ 1 is "8" followed by `'a'+n-1` (`superblock.rs:499-506`). The current writer emits **12 ("8l")** (`superblock.rs:34`).
- Readers MUST reject `sub_version > 26` (`superblock.rs:491`). Values 0..26 are accepted.
- A reader that meets a `sub_version` greater than it understands SHOULD treat the image as read-only.
  - Rust only warns, with `ENG-W-0101` (`ctl/image.rs:105-117`), and `engram-fs` does not check at all.
  - The Rust serializer rewrites the whole block from known fields, so an older writer **zeroes** every newer field. For example, a pre-8l writer drops the CKB locator. A writer MUST NOT commit an image whose `sub_version` exceeds its own.
- Writers preserve the loaded `sub_version`. It is raised to 12 only by mkfs (`superblock.rs:200`) and by `scrub --rebuild-checksums` (`main.rs:1524`). A low `sub_version` therefore does **not** guarantee that newer fields are zero: an 8h image committed by the current code carries a valid `bitmap_crc32c`. Readers MUST decide a field's presence by the zero / non-zero rule, not by `sub_version`.
  - The single exception: checksum-tree values on encrypted volumes cover ciphertext only if `sub_version ≥ 11` (`main.rs:1475,1551,1568`).

What is known about each sub_version:

| sub_version | Letter | Change | Evidence |
|---|---|---|---|
| 0–1 | 8, 8a | base v8 layout (offsets 0..202 + label) | — |
| 2 | 8b | volume record gains `encryption_mode` (Part 2) | `volume.rs:147,291` |
| 3–7 | 8c–8g | not recoverable from code or git (history predates import `6d7708d`); no superblock-layout change is attributed | — |
| 8 | 8h | `checksum_tree_root` @460, out-of-band data checksum tree | `git show 064aa66` (`sub_version: 8, // 'h'`), `superblock.rs:369` |
| 9 | 8i | `bitmap_crc32c` @468 | commit `064aa66`, `superblock.rs:71` |
| 10 | 8j | snapshot record "locked" flag (Part 2). B-tree object trailers (`BTREE_MAGIC_V2`, §6.3) arrived later in the 8j era (`1c499cc`) **without a bump**: nodes are self-describing by magic. | commits `ff033b6`, `1c499cc` |
| 11 | 8k | checksum-tree CRCs cover stored (cipher) bytes | commit `6772bac` |
| 12 | 8l | CKB locator @472..500; per-volume v2 keybags | commit `d9bb90e`, `superblock.rs:79` |

#### 2.3 Superblock validation (`superblock.rs:440-495`)

A slot whose superblock fails any of these rules MUST be treated as invalid (the same as a checksum failure). The regions are bitmap, refcount (legacy), CIB and CAB, each given as `(start, count)`.

1. `block_size == 4096`.
2. `0 < block_count ≤ device_blocks`.
3. `bitmap_block_count == ceil(block_count/32768)`.
4. For each region with `count ≠ 0`: `start ≥ 64`, and `start + count` does not overflow and is `≤ block_count`.
5. Regions with non-zero count are pairwise disjoint.
6. `sub_version ≤ 26`.

Rust does **not** validate that `cib_block_count` and `cab_block_count` equal their computed sizes. Its loaders use the computed CIB count (`spaceherd.rs:231`) and the stored CAB count. A reader SHOULD reject a mismatch.

**Standard mkfs layout** (`fuse_fs.rs:2930-2960`): `[ring 0..63][bitmap][CIB][CAB (if any)][legacy refcount][data…]`.

- Blocks `0 .. 64+bitmap+CIB+CAB+refcount-1` are marked used in the bitmap.
- Example, 4096 blocks: bitmap 64, CIB 65, refcount 66..69, first allocation 70 **[exec]**.
- Example, 90,000,000 blocks: bitmap 64..2810, CIB 2811..2827, CAB 2828, refcount 2829..90719 **[exec]**.

---

### 3. Checkpoint ring

**Source:** `src/checkpoint.rs:27-406`.

#### 3.1 Slot layout

- Slots are blocks `0..63`. Each slot holds one serialized superblock (§2) in bytes `[0,4088)` and `fletcher64(slot[0..4088))` as a u64 LE at `[4088,4096)` (`checkpoint.rs:86-97`).
- Slots are always container class (plaintext).
- The canonical slot for a sequence is `slot_for_seq(seq) = seq mod 64` (`checkpoint.rs:81-83`).
- mkfs writes `checkpoint_seq = 1` into **slot 1**. Slot 0 stays zeroed until seq 64 **[exec]**.

#### 3.2 Sequence numbers

- `checkpoint_seq` starts at 1 (`superblock.rs:178`).
- Each commit increments the in-memory value by 1 **before** writing the slot (`checkpoint.rs:337`).
  - A failed slot write still consumes the number, so readers MUST NOT assume the ring holds contiguous sequences.
- A rollback re-commits the old state with `seq = max(ring) + 1` (`main.rs:1803-1807`), so valid sequences are strictly increasing in commit order.
- A one-shot command (`checkpoint_commit`) may write two consecutive slots: a second one after releasing deferred frees (`checkpoint.rs:279-293`). For example, `populate` on a fresh image leaves slots 1, 2 and 3 **[exec]**.

#### 3.3 Slot validity and selection (`read_slot`, `checkpoint_recover`)

A slot is **valid** iff all of the following hold, in this order:
1. The block is readable.
2. The stored Fletcher-64 equals the computed one.
3. `magic` and `version` match (§2.1).
4. `validate(device_blocks)` passes (§2.3).
5. The root cross-check passes: for each pair (`omap_root`, `omap_root_crc32c`) and (`refcount_tree_root`, `refcount_root_crc32c`) where the CRC is non-zero and the address is not 0 or `u64::MAX`:
   - the address MUST be `< block_count`,
   - the block MUST be readable,
   - `crc32c(raw 4096 bytes) == CRC` (`checkpoint.rs:157-183`).
   - The catalog and CKB CRCs are **not** part of slot validity.

The reader MUST scan all 64 slots and select the valid slot with the highest `checkpoint_seq`.
- On a tie, the slot at `seq mod 64` wins. If no tied slot is canonical, the first one found (lowest slot number) wins (`checkpoint.rs:384-403`).
- A valid slot at a non-canonical position is still eligible.
- If no slot is valid, the image MUST be rejected (`NoValidCheckpoint`).
- Rollback to sequence T MUST read exactly slot `T mod 64` and require `checkpoint_seq == T` (`checkpoint.rs:457+`).

#### 3.4 Commit order and what it guarantees on disk (`commit_inner`, `checkpoint.rs:297-352`)

1. Release the frees deferred from the **previous** transaction (two-generation retention, `allocator.rs:808-838`). If any were released, flush the allocator: bitmap, refcount and checksum trees, then CIB and CAB.
2. Set `refcount_tree_root`, `checksum_tree_root` and `bitmap_crc32c` from the allocator's state after the flush.
3. **Barrier 1:** flush all dirty blocks and `fdatasync` (`block.rs:884-896`). Everything the new slot points at is now durable.
4. Recompute the five root CRC32C fields from **raw on-disk bytes** (`refresh_root_crcs`, `checkpoint.rs:192-227`). This MUST follow barrier 1.
5. `checkpoint_seq += 1`, then write the slot at `seq mod 64`.
6. **Barrier 2:** `fdatasync`. On failure the new slot may or may not be durable.

mkfs (`checkpoint_format`, `checkpoint.rs:358-369`) performs sync, slot write, sync, with no CRC refresh.

What this means for readers:
- The newest valid slot references only blocks that were durable before it was written.
- A block freed during transaction N stays allocated in the bitmap until commit N+1. So in a long-running session, slots N and N-1 are both fully intact.
- After a one-shot command (`release_all_deferred`), only the newest slot and the one before it are guaranteed.
- Older valid slots MAY reference blocks that have since been reused. A rollback tool MUST verify reachability before trusting them.
- Writes inside a transaction are in place only for blocks allocated in that same transaction; anything a durable checkpoint references is relocated (copy-on-write).

---

### 4. Space herd: bitmap, CIB, CAB

#### 4.1 Block bitmap (`src/bitmap.rs`)

- The bitmap is `bitmap_block_count` contiguous blocks starting at `bitmap_start`, with no header and no footer. Each block covers `BITS_PER_BITMAP_BLOCK = 32768` blocks (`bitmap.rs:10`).
- Block address `a` maps to bitmap block `a / 32768`, byte `(a % 32768) / 8`, bit `(a % 8)`. Bit 0 is the least significant bit (`bitmap.rs:84-90`).
- A bit value of 1 means used; 0 means free.
- Bits for addresses ≥ `block_count` are written as 0 and MUST be ignored. They are still covered by `bitmap_crc32c`.
- The bitmap is authoritative for allocation.
- Invariant (fsck, `fsck.rs:2056-2110`): every block reachable from the selected checkpoint MUST be marked used. A used but unreachable block is an orphan: a leak, not corruption.
- The bitmap is container class.
- **Integrity:** there is no per-block checksum. If `bitmap_crc32c ≠ 0` and does not match the on-disk bitmap, a writer MUST refuse to mutate the image (`fuse_fs.rs:3851-3857`). Read-only access and repair MAY proceed. Fresh mkfs images record 0, so their bitmap is unprotected until the first commit.

#### 4.2 CIB (Chunk Information Blocks) (`src/spaceherd.rs:14-301`)

| Constant | Value |
|---|---|
| `CHUNK_SIZE` | 32768 blocks (one bitmap block per chunk) |
| `CHUNK_INFO_SIZE` | 24 bytes |
| `ENTRIES_PER_CIB_BLOCK` | `(4096-8)/24` = **170** |
| `chunk_count` | `ceil(block_count/32768)` |
| `cib_blocks_needed` | `ceil(chunk_count/170)` |

- The CIB is `cib_block_count` contiguous blocks at `cib_start`, container class.
- Block `i` holds chunks `170*i .. 170*i+169`, packed from offset 0. The last block holds the remainder. Unused bytes up to 4088 are zero. Fletcher-64 is at 4088.

ChunkInfo entry:

| Off | Size | Type | Name | Meaning | Validation |
|---|---|---|---|---|---|
| 0 | 8 | u64 | `addr` | first block of the chunk | MUST equal `index × 32768` (fsck `fsck.rs:2157-2163`) |
| 8 | 4 | u32 | `bitmap_block_index` | bitmap block covering the chunk | SHOULD equal `index` (not checked by Rust) |
| 12 | 4 | u32 | `free_count` | free blocks in the chunk | MUST equal the number of 0-bits for the chunk's blocks (fsck error) |
| 16 | 4 | u32 | `block_count` | 32768, or `block_count mod 32768` (if non-zero) for the last chunk | SHOULD match (not checked) |
| 20 | 4 | u32 | `alloc_hint` | offset within the chunk where the next scan starts. It is a hint only. | SHOULD be `< block_count` |

- The CIB is a derived index: the writer resyncs `free_count` from the bitmap before every flush (`allocator.rs:493-499`).
- If a CIB block fails Fletcher-64, a reader MAY rebuild the CIB from the bitmap. Rust warns and rebuilds at load (`allocator.rs:296-306`); fsck reports an error.
- Fresh 4096-block image [exec]: `{addr 0, idx 0, free 4022, count 4096, hint 74}`.

#### 4.3 CAB (CIB Address Blocks) (`spaceherd.rs:29-38,150-158,426-541`)

| Constant | Value |
|---|---|
| `CAB_ENTRY_SIZE` | 16 |
| `ENTRIES_PER_CAB_BLOCK` | `(4096-8)/16` = **255** |
| `CAB_THRESHOLD` | 16 |
| `cab_blocks_needed(cib)` | 0 if `cib ≤ 16`, else `ceil(cib/255)` |

- A CAB exists only if `cib_block_count > 16`, that is, `block_count > 16·170·32768 = 89,128,960` blocks (about 340 GiB).
- There is one entry per CIB block, packed, with Fletcher-64 at 4088. The CAB is container class.

| Off | Size | Type | Name | Meaning | Validation |
|---|---|---|---|---|---|
| 0 | 8 | u64 | `cib_block_addr` | physical address of CIB block `i` | MUST equal `cib_start + i` (fsck) |
| 8 | 8 | u64 | `total_free` | sum of `free_count` over that CIB block's chunks | MUST equal that sum (fsck) |

- A Fletcher-64 failure is fatal at mount in Rust (`fuse_fs.rs:3880-3882`), unlike the CIB.
- [exec] on 90,000,000 blocks: 2747 chunks, 17 CIB blocks, 1 CAB block at 2828. Entry 0 is `(2811, 5479836)`; entry 16 is `(2827, 871040)`.

---

### 5. Refcount tree (and its sibling, the checksum tree)

#### 5.1 Refcount B-tree (`src/allocator.rs:1-37,285-400,402-500,535-580`)

- A **physical** B-tree (§6; node addresses are block addresses), container class. Its root is `refcount_tree_root`, where 0 or `u64::MAX` means empty.
- Node trailer type (when stamped) = 5.
- The flat region `refcount_start` / `refcount_block_count` is legacy, reserved, and MUST NOT be interpreted.
- Key: exactly 8 bytes, the block address as a u64 **LE**.
- Value: exactly 4 bytes, the reference count as a u32 LE.
- Only blocks with `rc ≥ 2` appear (`allocator.rs:436-451`).
- The effective refcount of a block not in the tree is 1 if its bitmap bit is set and 0 otherwise (`allocator.rs:535-543`).
- Validation:
  - Entries with `rc < 2` MUST NOT exist.
  - A key ≥ `block_count` is invalid. Rust drops it with a warning (`allocator.rs:333-337`).
  - An entry whose block is free in the bitmap is inconsistent.
  - Rust silently skips keys shorter than 8 bytes and values shorter than 4 (`allocator.rs:325-327`). A strict reader SHOULD reject them.
- **Ordering caveat:** keys are compared as bytes (§6.4), so tree order is *not* numeric address order. For example, key 256 (`00 01 …`) sorts before key 1 (`01 00 …`).
- [exec] after `clone`: one leaf at block 70 holding `{key 0x65 → rc 2}`, trailer `(oid 70, xid 4, type 5)`.

#### 5.2 Data-checksum B-tree (`allocator.rs:402-500,659-735`; `cow.rs:20-45`)

- A physical B-tree, container class. Its root is `checksum_tree_root`. Trailer type = 6.
- Key: u64 LE block address (8 bytes). Value: u32 LE CRC32C of the block's 4096 stored bytes (4 bytes).
- Entries exist for data blocks whose `addr % sampling_factor == 0`.
- [exec] value bytes `a7 7a 4a 19` equal `crc32c(block 0x4c) = 0x194A7AA7`.

---

### 6. B-tree node format (`src/btree.rs:1-600`)

Every node is one 4096-byte block. There are two formats, chosen by magic:

| Format | Magic | Entry area | Trailer | Fletcher-64 |
|---|---|---|---|---|
| V1 | `0x42545245` | `[16, 4088)` | none | `[4088,4096)` |
| V2 | `0x32545245` | `[16, 4064)` | `[4064,4088)` | `[4088,4096)` |

#### 6.1 Header (offsets 0..15)

| Off | Size | Type | Name | Meaning | Validation |
|---|---|---|---|---|---|
| 0 | 4 | u32 | `magic` | V1 or V2 | neither → reject (`btree.rs:399-401`) |
| 4 | 4 | u32 | `flags` | bit 0 = leaf (`FLAG_LEAF = 1`); other bits are written as 0 | other bits ignored |
| 8 | 4 | u32 | `num_keys` | number of entries | `> 1018` = `(4088-16)/4` → reject (`btree.rs:418-422`) |
| 12 | 4 | u32 | reserved | written as 0 | ignored (Rust and kernel) |

#### 6.2 Entries

- **Leaf entry**, repeated `num_keys` times from offset 16: `key_len u16`, `val_len u16`, `key[key_len]`, `val[val_len]` (`btree.rs:316-329`).
- **Internal node:** `child0 u64` at offset 16, then `num_keys` × (`key_len u16`, `key[key_len]`, `child u64`) (`btree.rs:330-343`). An internal node has exactly `num_keys + 1` children.
  - Children are physical block addresses in physical trees (omap, refcount, checksum) and OIDs in omap-routed trees.
- Bytes after the last entry MUST be zero on write.
- Readers MUST reject an entry that extends past the end of the entry area: 4088 for V1, 4064 for V2.
  - Rust only rejects entries past 4096 (`btree.rs:429-466`).
  - Writers never exceed 4064 (`SPLIT_LIMIT = USABLE_SIZE_V2`, `btree.rs:87`; `NodeOverflow` at `btree.rs:297-300`).
- Verification order: Fletcher-64, then magic, then parse.

#### 6.3 V2 object trailer (`btree.rs:63-75,346-355,390-398`)

| Off | Size | Type | Name | Meaning |
|---|---|---|---|---|
| 4064 | 8 | u64 | `oid` | physical trees: the node's **own block address**; omap-routed trees: the node's OID |
| 4072 | 8 | u64 | `xid` | transaction that wrote the node = `checkpoint_seq_at_open + 1` (constant for a whole session; `allocator.rs:390,628`) |
| 4080 | 4 | u32 | `node_type` | 0 Unknown, 1 Omap, 2 InodeTree, 3 Directory, 4 Xattr, 5 Refcount, 6 Checksum, 7 VolumeCatalog, 8 SnapshotCatalog (`btree.rs:93-103`); unknown values read as 0 |
| 4084 | 4 | u32 | reserved (kernel: "subtype") | written as 0, ignored |

When a node is V2:
- A node is stamped (V2) iff its tree is typed and `xid ≠ 0` (`btree.rs:760-774`).
- mkfs runs with `xid = 0`, so **a fresh mkfs image contains only V1 nodes** **[exec]**.
- Types 4 and 8 are defined but never written: xattr and snapshot-catalog trees are untyped and always V1.

Validation:
- For omap-routed reads, a V2 node MUST be rejected if `trailer.oid ≠ requested OID` (misdirected write), or if the omap mapping's xid is non-zero and `trailer.xid ≠ mapping xid` (stale node) (`btree.rs:1156-1188`).
- Readers SHOULD reject a physical-tree V2 node whose `oid ≠` its address, or whose `node_type` does not match the tree's type. Rust checks neither.
- V1 nodes carry no identity and are accepted as is.

#### 6.4 Key ordering, search semantics and limits

- Keys are compared as **unsigned bytes, lexicographically; a proper prefix sorts first** (Rust `[u8]::cmp`; kernel `keycmp`, `btree.c:69-81`).
- Keys within a node MUST be strictly ascending. Rust checks this on walks and fsck (`btree.rs:492-508`, `1118`), not on point lookups.
- **Search:** in an internal node, let `i` be the position of the key K among the node's keys. If K equals `key[i]`, descend into `child[i+1]`; otherwise descend into `child[i]`, where `i` is the number of keys smaller than K (`btree.rs:845-849`).
- Invariant: keys in the subtree `child[i]` satisfy `key[i-1] ≤ k < key[i]`. A split promotes the first key of the right half (`btree.rs:537-575`).
- Deletion never rebalances:
  - Non-root leaves MAY be empty.
  - Separator keys MAY be absent from the leaves.
  - Only the root collapses: an internal root with 0 keys is replaced by its child, and an empty leaf root makes the tree empty (`btree.rs:981-993`).
- `MAX_BTREE_DEPTH = 64` (`btree.rs:56`). Descent fails once depth exceeds 64 (root = depth 0), so the maximum is 65 levels. Readers MUST bound descent.
- Kernel compatibility: writers SHOULD NOT exceed 32 levels (`engram-driver/btree.c:22`).
- `key_len` and `val_len` are u16, but the node must still fit in 4064 bytes.

---

### 7. Object map (omap) (`src/omap.rs`)

- A **physical**, always copy-on-write B-tree (§6), trailer type 1. Every modification relocates nodes; superseded blocks are unref'd after flush.
- Scopes:
  - one per volume: root `omap_root` / `next_oid` for the first volume; other volumes keep theirs in the volume record (Part 2). It is encrypted with its volume.
  - one container omap: `container_omap_root` / `container_omap_next_oid`, always plaintext. It maps the catalog OIDs.

| Field | Size | Encoding | Meaning | Validation |
|---|---|---|---|---|
| key | 8 | u64 LE | OID | — |
| value[0..8] | 8 | u64 LE | physical block address | length < 8 → reject; `u64::MAX` → reject (`omap.rs:236-251`) |
| value[8..16] | 8 | u64 LE | xid of the last write (present iff written with xid ≠ 0) | length 8 → xid 0 ("unknown freshness"); lengths 9–15 are treated as 8 |

OID reservations (`omap.rs:39-42`):
- `0` is reserved ("no omap root").
- `OID_FIRST = 1`.
- `OID_INVALID = u64::MAX`.
- Allocated OIDs SHOULD be `< next_oid`.

Observed values [exec]:
- Fresh image: volume omap leaf `{OID 1 → 70}` and container omap leaf `{OID 1 → 72}`, both V1 with 8-byte values.
- After `populate`: 16-byte values with xid 2, and V2 nodes with trailer `(own address, 2, 1)`.

---

### 8. Discrepancies

**Rust internal (comments vs behaviour):**
1. **Superblock location.** `superblock.rs:3` says "Stored at … block 0" and `superblock.rs:35,419-429` define `SUPERBLOCK_ADDR = 0` with an unchecksummed `write`/`read` (used only by tests). In reality the superblock lives in slot `seq%64` (`checkpoint.rs:81,86-97`), and block 0 is zero on a fresh image [exec].
2. **Layout comment.** `superblock.rs:8-24` omits the @12 padding, lists `used_blocks` twice (lines 19-20), and omits every field after `next_oid`.
3. **Catalog roots are OIDs.** `superblock.rs:93` calls `volume_root` a "block address", but it is an OID (value 1 [exec]). `superblock.rs:104,121` also call the catalog roots "physical", while `checkpoint.rs:211-219` and `fsck.rs:3197` treat them as OIDs.
4. **Checkpoint slot comments.** `checkpoint.rs:354` says "initial checkpoint to slot 0"; it goes to slot 1. `fuse_fs.rs:3018` says "writes to both slots"; it writes one.
5. **Rollback depth.** `checkpoint.rs:8` says "rollback to any of the last ~63 states", but retention guarantees only N and N-1 (`allocator.rs:808-830`).
6. **Stale CRC32 wording.** `btree.rs:279-282` and `btree.rs:726` mention a "CRC32 … 4 bytes" footer, and `omap.rs:27` says "CRC32 integrity"; the code uses Fletcher-64, 8 bytes (`btree.rs:358-360`). `omap.rs:22-24` says the value is 8 bytes; it is 8 or 16 (`omap.rs:362-365`).
7. **node_type never checked.** `btree.rs:89-92` claims the trailer type keeps a node from being read as the wrong tree, but no reader checks `node_type`, and physical-tree `oid` is never checked.
8. **Reader bounds.** `btree.rs:418` bounds `num_keys` by 4088, but the entry checks (`btree.rs:429-466`) bound by 4096, not 4088/4064.
9. **CAB threshold size.** `spaceherd.rs:37` says the CAB threshold is "~10.4 GB"; the real figure is about 340 GiB (16×170×128 MiB), confirmed by execution (a CAB appears at 90M blocks).
10. **integrity_level persistence.** `integrity.rs:66` says "in-memory only, not persisted", but it is persisted at @200 (`superblock.rs:274-275`).
11. **Deferred frees.** `allocator.rs:9` says "No deferred GC. No pending free list.", contradicted by `deferred_free`/`deferred_prev` (`allocator.rs:808-838`).
12. **mkfs layout comment.** `fuse_fs.rs:2939,3050,3234` give the layout as "[checkpoint][bitmap][CIB][CAB][data]", omitting the legacy refcount region that is reserved before the data (`fuse_fs.rs:2946-2948`).
13. **CIB vs CAB tolerance.** A CIB Fletcher failure is tolerated and rebuilt (`allocator.rs:296-306`), while a CAB failure aborts the mount (`fuse_fs.rs:3880-3882`).
14. **Slot root cross-check.** Slot validity checks only 2 of the 5 root CRCs (`checkpoint.rs:158-161`), although all 5 are recorded (`checkpoint.rs:209-226`).
15. **Stale sub-version comments.** `ctl/mod.rs:42` and `ctl/bundle.rs:27` say the build writes "8 ⇒ 8h"; it writes 12 ("8l") (`superblock.rs:34`).
16. **Unchecked sizes.** `cib_block_count` and `cab_block_count` are not validated (`superblock.rs:440-495`).

**Rust vs kernel (`engram-driver/`):**
17. **Missing superblock fields.** The kernel superblock lacks `checksum_tree_root` (@460), `bitmap_crc32c` (@468) and `ckb_*` (@472..500). See `engram-driver/engram.h:40-115,118-149` vs `superblock.rs:63-80,287-298`. Its in-memory struct also orders `container_label` before `container_label_len`, which is harmless because parsing is by offset.
18. **Slot selection.** The kernel takes the highest seq with the lowest slot winning ties, with no canonical-slot tie-break and no root-CRC cross-check (`engram-driver/super.c:166-220`). Rust: `checkpoint.rs:137,391-396`.
19. **Empty tree sentinel.** The kernel treats only `root == 0` as empty (`engram-driver/btree.c:199-200,261-262`). Rust uses `u64::MAX` (`btree.rs:627,722`), and fresh images store `u64::MAX` for the refcount and checksum roots [exec].
20. **Depth limit.** `MAX_BTREE_DEPTH` is 32 in the kernel (`engram-driver/btree.c:22`) and 64 in Rust (`btree.rs:56`).
21. **Entry bounds.** The kernel bounds entries by 4088 for V2 nodes too (`engram-driver/btree.c:101-108,158-163`). Rust bounds by 4096, and V2 entries actually end at 4064.
22. **No identity checks in the kernel.** It parses the trailer (`engram-driver/engram_parse.h:435-441`) but never checks oid or xid. Rust: `btree.rs:1174-1186`.
23. **Omap value length.** `engram-driver/omap.h:13-14` says the value is 8 bytes; Rust writes 16 once stamped (`omap.rs:362-365`). The kernel accepts ≥ 8 (`engram-driver/omap.c:30`), so the two are compatible, but the kernel ignores the xid.
24. **Reserved header word.** `engram-driver/engram_parse.h:152` says the reserved word "must be 0"; neither implementation enforces it.
25. **Data block footer.** `engram-driver/engram_parse.h:320-327` says data blocks "may carry a CRC32C footer at 4092". Rust never writes one; data checksums are out-of-band (`cow.rs:20-45`; `integrity.rs:39` is unused).
26. **Stricter region check in the kernel.** The kernel checks `count > block_count` separately before the overflow test (`engram-driver/super.c:141-143`). This is equivalent in effect to Rust's `checked_add` (`superblock.rs:470-475`).

**Rust vs docs:**
27. **Superblock version.** `CHANGELOG.md:22-169` and `NEXT-SESSION-HANDOVER.md:7,119` say `SUPERBLOCK_VERSION = 7`; the code says 8 (`superblock.rs:28`). `docs/ENGRAMCTL.md:13,213` say sub-version "8h", and `docs/ENGRAMCTL-SPEC.md:554,812` say "8g"; the code writes "8l".
28. **Ancient checkpoint layout.** `CHANGELOG_v0.6.md:25,105-114` describes a dual-slot (blocks 0 and 1) checkpoint with a CRC32 4-byte footer; the code uses a 64-slot ring with Fletcher-64 (`checkpoint.rs:29,86-97`).
29. **Free release timing.** `CONTRACT.md:14,69` says frees return one commit later and that a "follow-up commit persists the bitmap". The code uses two-generation retention (`allocator.rs:808-830`), and `checkpoint.rs:244-251` documents that the follow-up was removed, except in `checkpoint_commit` (`checkpoint.rs:279-293`).
30. **Metadata checksums.** `CONTRACT.md:97` says "all metadata structures carry checksums". Bitmap blocks have none (`bitmap.rs:187-191`), and `bitmap_crc32c` is 0 on fresh mkfs images [exec].
31. **No in-place writes.** `DESIGN.md:34` says "no write-in-place for … metadata", but blocks allocated in the current transaction are written in place (`btree.rs:792-811`, `1709-1712`). `DESIGN.md:38` says allocation state is stored in B-trees; the bitmap, CIB and CAB are flat arrays.
32. **CAB scale.** `SPRINT12.3-HANDOFF.md:1,12` gives the CAB threshold as "~10.4GB" and says ">2TB"; the real threshold is about 340 GiB (see item 9).
33. **Encryption boundary.** `SPRINT12-HANDOFF.md:237` says `encrypt_start = keybag_block + 1`. mkfs uses the fixed metadata frontier (`fuse_fs.rs:3138`). `fuse_fs.rs:3376` still uses `keybag_block + 1` on another path.
## Part 2: Volume catalog, inodes, extents, directories, xattrs, compression, data checksums

**Status:** normative. Derived from the Rust source at HEAD `972580c` (`filesystem-code/src/…`). Where code and prose disagree, the code wins and the disagreement is listed in §2.10. Superblock, checkpoint ring, space maps, refcount tree, B-tree node format, object map (omap) and object trailer are in **Part 1**. Key hierarchy, keybags, AES-XTS and snapshots are in **Part 3**.

**Conventions.** Every integer is little-endian (LE) unless stated otherwise. "u64" is an unsigned 64-bit integer. Offsets are in bytes from the start of the record. `BLOCK_SIZE` = 4096 (`block.rs:35`). "OID" means an object id resolved through an omap (Part 1). "Physical" means a raw block address. CRC32C is Castagnoli: reflected polynomial 0x82F63B78, init 0xFFFFFFFF, final XOR 0xFFFFFFFF (`checksum.rs:42-73`); `crc32c("123456789") = 0xE3069283`. Fletcher-64 is the Part 1 algorithm (`checksum.rs:106`).

**B-tree facts this Part relies on (details in Part 1).**
- Keys compare as raw bytes, lexicographically; a shorter key that is a prefix of a longer one sorts first (`btree.rs:484`, `Vec<u8>::cmp`).
- The tree types are: InodeTree = 2, Directory = 3, Xattr = 4, Checksum = 6, VolumeCatalog = 7 (`btree.rs:94-106`).
- Leaf entries carry `key_len: u16` and `val_len: u16` (`btree.rs:318-319`), so one key or value is at most 65535 bytes on disk.
- One entry must fit in one node. A V1 node (no trailer) has 4088 − 16 = **4072** bytes of entry space. A V2 node (with trailer) has 4064 − 16 = **4048** (`btree.rs:77-79`).
- A node gets a trailer (V2) only if its tree has a type and a transaction id is set (`btree.rs:760-766`).

---

### 2.1 Volume catalog

#### 2.1.1 Placement

| Item | Value | Source |
|---|---|---|
| Tree | Volume catalog B-tree, node type 7 | `volume.rs:2687-2700` |
| Root | OID in `sb.volume_catalog_root` (Part 1, @156), resolved through the **container omap** (`sb.container_omap_root` @184 / `container_omap_next_oid` @192) | `fuse_fs.rs:3575-3583, 3613-3617` |
| Key slot | Always plaintext (container key, `.plain()`), even in encrypted containers | `volume.rs:2694,2699` |
| Key | 8 bytes: `volume_id` as u64 LE | `volume.rs:2715,2733` |
| Value | `VolumeRecord` (§2.1.2), variable length | `volume.rs:217-319` |

- A reader **MUST** reject a catalog key whose length is not 8, and **MUST** reject a record whose `volume_id` differs from its key.
- Volume names are unique within a catalog. Only writers enforce this, by a linear scan (`volume.rs:2744-2763, 2820-2837`); the key does not. A reader finding two records with the same name **MUST** treat the catalog as corrupt.
- New ids are `max(existing id) + 1` (`volume.rs:2889-2908`). mkfs creates volume id 1, name `"root"` (`fuse_fs.rs:2964-2985`).
- Catalog order is byte-lexicographic on the LE key, so it is numeric only while ids are below 256. Readers **MUST NOT** assume numeric order.

**Legacy single-volume images (no catalog).** If `sb.volume_catalog_root == 0`, the image holds exactly one volume: id 1, name `"root"`. Its fields come from the superblock: `inode_tree_root = sb.volume_root` (@64), `next_inode_id` (@72), `used_blocks` (@80), `omap_root` (@88), `next_oid` (@96). It has no quota, no reserve and no encryption (`fuse_fs.rs:3669-3694`).

On catalog images, writers also copy a volume's current roots into those superblock fields (`fuse_fs.rs:2996-3001`). Which volume depends on the last writer; see Errata E11. **The catalog record is authoritative**, and readers **MUST** use it whenever a catalog exists.

#### 2.1.2 VolumeRecord (catalog value)

Layout from `VolumeRecord::to_bytes` (`volume.rs:217-243`). Let N = `name_len`. Current writers emit exactly **116 + N bytes**; a freshly made image has a 120-byte record for `"root"` (confirmed by execution).

| Offset | Size | Type | LE | Name | Meaning | Validation (reader) |
|---|---|---|---|---|---|---|
| 0 | 8 | u64 | LE | `volume_id` | Catalog id; equals the key | MUST equal the key |
| 8 | 2 | u16 | LE | `name_len` | Bytes of name | MUST reject if `10+N+56 > len` (`volume.rs:257`). SHOULD reject N = 0 or N > 255: writers enforce 1..=255 (`volume.rs:128,410`), the reader does not |
| 10 | N | bytes | – | `name` | UTF-8 volume name | MUST reject invalid UTF-8 (`volume.rs:260`) |
| 10+N | 8 | u64 | LE | `inode_tree_root` | **OID**, in this volume's omap, of the inode B-tree root (§2.2.1) | MUST resolve through the volume omap when `omap_root ≠ 0` |
| 18+N | 8 | u64 | LE | `next_inode_id` | Next inode number to allocate; only ever increases; ids are never reused | SHOULD be ≥ 64; an inode id ≥ this value SHOULD be reported |
| 26+N | 8 | u64 | LE | `quota_blocks` | Hard limit on `used_blocks`, in 4096-byte blocks; **0 = unlimited** | – |
| 34+N | 8 | u64 | LE | `reserve_blocks` | Blocks guaranteed to this volume; 0 = none | Sum over all records SHOULD be ≤ `sb.block_count` (writer check, `volume.rs:2877`) |
| 42+N | 8 | u64 | LE | `used_blocks` | Data blocks charged to this volume; excludes B-tree nodes and overflow blocks (confirmed: equals the data-block count) | Informational |
| 50+N | 8 | u64 | LE | `created` | ns since Unix epoch | – |
| 58+N | 8 | u64 | LE | `modified` | ns since Unix epoch | – |
| 66+N | 8 | u64 | LE | `omap_root` | **Physical** root of this volume's omap B-tree (Part 1). 0 = no omap (pre-v7) | Optional group A |
| 74+N | 8 | u64 | LE | `next_oid` | Next OID for this volume's omap | Optional group A |
| 82+N | 1 | u8 | – | `encrypted` | Any non-zero value = encrypted | Optional group B |
| 83+N | 8 | u64 | LE | `keybag_block` | Physical keybag block, 0 = none (Part 3) | Optional group B |
| 91+N | 1 | u8 | – | `encryption_mode` | See table below | Optional group C |
| 92+N | 16 | bytes | – | `volume_uuid` | v2 key-hierarchy identity; all-zero = not a v2 volume (Part 3) | Optional group D |
| 108+N | 8 | u64 | LE | `vkb_mirror` | Physical mirror of the v2 volume keybag, 0 = none (Part 3) | Optional group D |

**Optional groups and their defaults** (`volume.rs:271-311`). Groups are read in order, each only if enough bytes remain:

| Group | Fields | Read when | Default when absent |
|---|---|---|---|
| A | `omap_root`, `next_oid` | ≥ 16 bytes remain | 0, 0 |
| B | `encrypted`, `keybag_block` | ≥ 9 bytes remain | false, 0 |
| C | `encryption_mode` | ≥ 1 byte remains | 1 if `encrypted`, else 0 |
| D | `volume_uuid`, `vkb_mirror` | ≥ 24 bytes remain | zeros |

A partial group is silently ignored. A conforming reader **MUST** apply exactly these rules. Writers **MUST** emit the full 116 + N form.

**`encryption_mode` values** (`volume.rs:169-173`):

| Value | Meaning |
|---|---|
| 0 | None |
| 1 | Volume-wide, key hierarchy v1 |
| 2 | Per-file, v1 |
| 3 | Volume-wide, v2 |
| 4 | Per-file, v2 (no writer produces this yet; `fuse_fs.rs:3636`) |

- A volume is **volume-wide encrypted** iff `encrypted ≠ 0 && mode ∉ {2, 4}` (`volume.rs:195-197`). All of its volume-class blocks are then stored encrypted under the volume key slot; otherwise they are plaintext (`volume.rs:209-215`). Volume-class blocks are its omap, inode, directory and xattr nodes, its overflow blocks and its data.
- In per-file modes only data blocks of inodes flagged `ENCRYPTED` are encrypted (Part 3).
- A reader **MUST** refuse to mount a volume whose mode is > 4, or whose mode is non-zero when it lacks that mode's crypto.

**Quota and reserve semantics** (normative for writers):
- A write that charges `n` new blocks **MUST** fail if `quota ≠ 0 && used + n > quota` (`volume.rs:854-866`).
- A quota **MUST NOT** be set below `used_blocks` (`volume.rs:2849`).
- The space available to one volume is container free space minus the other volumes' `reserve_blocks` (`fuse_fs.rs:1387-1395`, `3587-3600`).

**Per-volume roots.** All of these OIDs resolve through the **same volume omap** (`omap_root`):
- `inode_tree_root`;
- each directory's tree root (§2.4);
- each inode's xattr tree root (§2.5).

Data blocks, extent-overflow blocks and keybag blocks are **physical**. Which key slot the volume's blocks are read under is in Part 3.

---

### 2.2 Inodes

#### 2.2.1 Placement

| Item | Value | Source |
|---|---|---|
| Tree | Per-volume inode B-tree, node type 2 | `volume.rs:417-419, 520-522` |
| Root | `VolumeRecord.inode_tree_root` (OID, volume omap) | §2.1.2 |
| Key | 8 bytes: inode id as u64 LE | `volume.rs:555,591,1795,1828` |
| Value | Inode record (§2.2.3 or §2.2.4), followed by inline extents or an overflow pointer (§2.3) | `inode.rs:991-1042` |

**Reserved inode numbers** (`inode.rs:22-25`):
- 1 is the root directory (created by volume format, `volume.rs:422-425`).
- 2..63 are reserved and never allocated.
- Ordinary inodes start at 64 (`FIRST_USER_INODE`).

Key order is byte-lexicographic on the LE id: inode 256 (`00 01 …`) sorts **before** inode 1 (`01 00 …`). Searches **MUST** compare keys as bytes.

#### 2.2.2 Distinguishing v3 from v4 (version rules)

A reader **MUST** classify each record on its own, as `Inode::from_bytes_ext` does (`inode.rs:1056-1102`):
1. If `len < 80`, **reject**.
2. If `len ≥ 84 && byte[10] == 0xCC` (`INODE_CHECKSUM_MARKER`, `inode.rs:142`), the record is **v4**.
   - The CRC32C at @80 **MUST** equal `crc32c(bytes[0..80))`; reject on mismatch.
   - The extent area begins at **@84**.
3. Otherwise the record is **v3**.
   - There is no checksum.
   - The extent area begins at **@80**.

Further rules:
- Current writers always emit v4 (`inode.rs:1008`). Any rewrite of an inode converts it to v4.
- No superblock field records which inode format an image uses. A v4 record whose marker byte is damaged is therefore parsed as v3 without an error. Readers **SHOULD** warn when v3 records appear alongside v4 records in one volume; fsck counts them as `inode_checksums_missing` (`fsck.rs:1389-1397`).
- Headers from before v3 (72 bytes with no xattr root, and the older 60-byte header) are excluded by the superblock version gate (Part 1). This Part does not define them.
- Readers that predate v4 **MUST NOT** be used on images that contain v4 records: they read the CRC as the low half of the first extent's `start`.

#### 2.2.3 Inode v4 record (current)

Header: `inode.rs:955-980, 991-1031`.

| Offset | Size | Type | LE | Name | Meaning | Validation (reader) |
|---|---|---|---|---|---|---|
| 0 | 8 | u64 | LE | `id` | Inode number | MUST equal the B-tree key (`fsck.rs:1411`) |
| 8 | 1 | u8 | – | `type` | 1 = File, 2 = Directory, 3 = Symlink (`inode.rs:29-46`) | MUST reject any other value |
| 9 | 1 | u8 | – | `flags` | §2.2.5 | Undefined bits (0xE0): writers MUST write 0; readers SHOULD warn |
| 10 | 1 | u8 | – | `checksum_marker` | 0xCC = v4 | See §2.2.2 |
| 11 | 1 | u8 | – | `_pad` | Written as 0 | Ignored |
| 12 | 4 | u32 | LE | `link_count` | Number of directory entries naming this inode. Directories are always written with 1 (no "."/".." accounting; confirmed) | A file reached by k entries SHOULD have `link_count == k` |
| 16 | 8 | u64 | LE | `size` | Bytes for File and Symlink. Always 0 for Directory (never updated, `volume.rs:1948-1969`) | – |
| 24 | 8 | u64 | LE | `created` | Birth time, ns since Unix epoch | – |
| 32 | 8 | u64 | LE | `modified` | mtime, ns | – |
| 40 | 8 | u64 | LE | `changed` | ctime, ns | – |
| 48 | 8 | u64 | LE | `accessed` | atime, ns; not updated on read | – |
| 56 | 4 | u32 | LE | `mode` | Permission bits | Readers MUST use only `mode & 0o7777` and take the file type from `type`, never from `mode` (`fuse_fs.rs:188`) |
| 60 | 4 | u32 | LE | `uid` | Owner uid | – |
| 64 | 4 | u32 | LE | `gid` | Owner gid | – |
| 68 | 4 | u32 | LE | `num_extents` | Bit 31 (0x8000_0000) = OVERFLOW; bits 0-30 = extent count (§2.3) | See §2.3 |
| 72 | 8 | u64 | LE | `xattr_tree_root` | OID (volume omap) of this inode's xattr tree; 0 = none (§2.5) | – |
| 80 | 4 | u32 | LE | `inode_crc` | `crc32c(bytes[0..80))` | MUST match |
| 84 | … | – | – | extent area | If OVERFLOW is clear: `count` × 16-byte extents (§2.3.1). If OVERFLOW is set: one u64 LE, the physical address of the first overflow block (§2.3.3) | See §2.3 |

**Value length.** Writers produce exactly `84 + 16 × count` bytes when inline, or exactly **92** when OVERFLOW is set.

**Timestamps.** Unsigned nanoseconds since 1970-01-01T00:00:00Z. Times before the epoch are stored as 0 (`fuse_fs.rs:158-160`). The range ends in year 2554.

**Mode.** The `mode` field is stored exactly as the caller supplied it:
- FUSE `create`, `mkdir` and `setattr` copy the kernel's mode verbatim (`fuse_fs.rs:1459, 1558, 1758`), so stored values **MAY** include S_IFMT bits.
- `new_symlink` writes 0o777 (`inode.rs:496-514`).

Readers see the mode as follows:
- The Rust reader exposes `mode & 0o7777` (`fuse_fs.rs:188`).
- The kernel forces `S_IFLNK|0777` for symlinks.

#### 2.2.4 Inode v3 record (legacy, read-only)

v3 is identical to v4 for bytes 0..80, with these differences:
- Byte 10 is padding (0).
- There is no CRC field.
- The extent area (inline extents or the overflow pointer) begins at **@80** (`inode.rs:1102`).

Writers **MUST NOT** emit v3.

#### 2.2.5 Inode flags (byte @9)

Source: `inode.rs:350-354`.

| Bit | Name | Meaning | Rule |
|---|---|---|---|
| 0x01 | COMPRESSED | Data is reached through the `engram.compression` table (§2.6), not through the extents | Only valid on File. Writers MUST NOT set it elsewhere; readers SHOULD reject it elsewhere. An inode with this flag but without the xattr is corrupt (`fsck` "compress" errors) |
| 0x02 | EXTERNAL_TABLE | Reserved; never set | Readers MUST reject a compressed inode with this bit set (TABLE_EXTERNAL is unsupported, `compress.rs:205-207`) |
| 0x04 | ENCRYPTED | Per-file encryption. Requires the xattr `engram.fek_id` with a value of exactly 16 bytes (`crypto.rs:492-495`; `volume.rs:1713-1731`). Key derivation is in Part 3 | fsck warns when the flag and the xattr disagree (`fsck.rs:1491-1495`) |
| 0x08 | CLONE_HINT | Reserved; never set | Ignore |
| 0x10 | SPARSE | File has at least one hole extent | For File, writers MUST keep `flag == (any hole extent)` (`inode.rs:491-493`). A hole without the flag is an fsck **Error**; the flag without a hole is a **Warning** (`fsck.rs:1501-1516`) |

---

### 2.3 Extents

#### 2.3.1 Extent (16 bytes)

Source: `inode.rs:67-81`; serialization `inode.rs:1036-1039`.

| Offset | Size | Type | LE | Name | Meaning | Validation |
|---|---|---|---|---|---|---|
| 0 | 8 | u64 | LE | `start` | First physical block. **0 = hole** (block 0 is never data) | If ≠ 0: MUST reject when `start + count` overflows u64, or when `start + count > sb.block_count` (`inode.rs:95-129, 1130-1134`) |
| 8 | 8 | u64 | LE | `count` | Number of blocks. For a hole, a logical length with no upper bound | Writers MUST NOT write 0 |

**Mapping rules (File and Symlink, uncompressed):**
- Extents are concatenated in order. Logical block `L` falls in extent `k` where `Σ count[0..k) ≤ L < Σ count[0..=k)`. Its physical block is `start_k + (L − Σ count[0..k))` (`inode.rs:531-565`).
- A hole reads as zeros.
- Bytes from the end of the last extent up to `size` read as zeros (`volume.rs` `read_data_bulk`, "sparse tail" zero-fill).
- Bytes at or beyond `size` are never returned.
- The sum of counts may exceed `ceil(size/4096)`; readers **MUST** clamp to `size`.
- The same physical block may appear in more than one extent or inode (reflinks). Readers **MUST NOT** reject duplicates (`inode.rs:119-123`).
- Consecutive extents are not required to be merged.
- The validation bounds apply only to File and Symlink. For a Directory, `extents[0].start` is an OID (§2.4) and **MUST NOT** be bounds-checked as a block address (`inode.rs:92-101`).

**Example (confirmed).** A sparse file written at offsets 0 and 1 MiB + 5 has `size = 1048584`, flags = 0x10, and extents `[(145,1), (0,255), (147,1)]`.

#### 2.3.2 Inline extent list

- OVERFLOW clear: `count = num_extents` (bits 0-30). There are `count` extents starting at the extent-area offset.
- A reader **MUST** reject the record if `count × 16` bytes are not present (`inode.rs:1120-1122`).
- The record **SHOULD** be exactly that long.
- **Threshold:** a writer **MUST** use inline storage iff the inode has **≤ 200** extents (`MAX_INLINE_EXTENTS`, `inode.rs:135`; `needs_overflow` `inode.rs:1045-1047`). The largest inline value is 84 + 3200 = 3284 bytes.
- Readers **MUST** accept any inline count that fits the value.

#### 2.3.3 Extent-overflow chain

Used when there are more than 200 extents:
- `num_extents = 0x8000_0000 | total_count`, where `total_count` is the number of extents across the whole chain.
- The u64 at the extent-area offset is the **physical** address of the first overflow block (`inode.rs:1020-1022, 1033-1034, 1104-1112`).

Overflow blocks:
- are whole 4096-byte blocks, allocated from the data pool and refcounted;
- are not omap-routed and carry no B-tree trailer;
- have no checksum-tree entry (confirmed);
- are stored under the volume's key slot, so they are encrypted on volume-wide encrypted volumes (`inode.rs:186,212`).

**Overflow block layout** (`inode.rs:144-191`):

| Offset | Size | Type | LE | Name | Meaning | Validation |
|---|---|---|---|---|---|---|
| 0 | 4 | u32 | LE | `magic` | 0x4558544F (on disk `4F 54 58 45`) | MUST reject a mismatch (`inode.rs:215-218`) |
| 4 | 8 | u64 | LE | `next` | Physical address of the next overflow block; **0 = last** | MUST reject a loop (an address seen twice) (`inode.rs:205-210`) |
| 12 | 4 | u32 | LE | `count` | Extents in this block | MUST reject count > **254** (`inode.rs:151, 232-235`) |
| 16 | 16 × count | Extent[] | LE | `extents` | §2.3.1 | Every extent validated as in §2.3.1 (`inode.rs:247`) |
| 16 + 16 × count | … | – | – | padding | Zero | Covered by the checksum |
| 4088 | 8 | u64 | LE | `fletcher64` | Fletcher-64 over bytes [0..4088) | MUST match (`inode.rs:219-228`) |

**Linking and limits:**
- The writer splits the extent list into 254-extent chunks in order, allocates all blocks first, and links block i to block i+1 (`inode.rs:161-190`).
- The chain is rewritten completely on every inode update, and the old chain is freed (`volume.rs:1842-1858`).
- The file's extent list is the concatenation of all blocks' extents in chain order.
- The Rust reader ignores `total_count` and walks the chain to `next == 0`. Readers **SHOULD** check that the sum of per-block counts equals `total_count`; Rust writers always make them equal.
- **Example (confirmed):** a 600-extent file has `num_extents = 0x80000258`, a 92-byte value, and 3 blocks holding 254 + 254 + 92 extents.

---

### 2.4 Directories

#### 2.4.1 Directory inode

`type = 2`, `size = 0`. The directory's entries live in their own B-tree (`volume.rs:651-657, 1948-1969`):
- `num_extents == 0` means an empty directory with no tree.
- Otherwise `extents[0] = { start: dir_tree_root_OID, count: 1 }`, and `start` resolves through the volume omap.
- Only `extents[0]` has meaning. Writers **MUST** write exactly one extent or none.
- If the volume has `omap_root == 0` (pre-omap legacy), `start` is a physical address (`fsck.rs:1914-1921`).

The **root directory is inode 1**. No entry for "." or ".." is stored, and no parent pointer exists anywhere in the format.

#### 2.4.2 Directory entry B-tree

Source: `directory.rs:1-48, 95-100, 119-130`.

| Item | Value |
|---|---|
| Node type | 3 (V2 nodes with trailer in current images; confirmed) |
| Key | The entry name as raw bytes, UTF-8. No length prefix, no terminator, no hashing, no case folding, no Unicode normalization. Lookup is an exact byte match |
| Order | Byte-lexicographic on disk (B-tree key order). The Rust reader lists a directory in key order (t-2153; before that, its tolerant walk visited a multi-leaf directory last child first). A reader that resumes a listing by name (WinFsp) relies on key order. Other readers SHOULD NOT rely on listing order, because older Rust builds and the C driver make no such promise. |

**Name rules.** Writers **MUST** reject names that:
- are empty;
- contain `/` or NUL;
- are exactly `.` or `..`.

Readers **MUST** reject keys that are not valid UTF-8. `DirEntry::from_kv` errors on them; the listing path skips them silently (`directory.rs:44-45, 191`).

**Name length.** The core sets **no limit**. FUSE advertises 255 (`fuse_fs.rs:1406`), but 256- and 1000-byte names were stored and read back (confirmed).
- The hard limit is node capacity: 4 + k + 9 ≤ 4048 bytes, so k ≤ 4035 in a V2 node.
- Writers **SHOULD** limit names to 255 bytes.
- Readers **MUST** accept any key that fits in a node, up to 4035 bytes.

**Directory entry value (9 bytes):**

| Offset | Size | Type | LE | Name | Meaning | Validation |
|---|---|---|---|---|---|---|
| 0 | 8 | u64 | LE | `inode_id` | Child inode number | MUST exist in the same volume's inode tree |
| 8 | 1 | u8 | – | `entry_type` | 1 = File, 2 = Directory, 3 = Symlink | MUST reject any other value (`directory.rs:42-43`); SHOULD equal the child's `type` |

- Writers emit exactly 9 bytes (`directory.rs:26-31`).
- Readers **MUST** reject values shorter than 9 bytes. The Rust reader ignores extra bytes.

**Hard links** are several entries with the same `inode_id` (File or Symlink only).

**Symlinks** are `type = 3` inodes:
- The target bytes are stored as ordinary file data through extents: no terminating NUL, and never stored inside the inode.
- `size` is the target length, which is never 0 (`fuse_fs.rs:2249-2253, 2271`).

#### 2.4.3 lost+found

- `lost+found` is **not** created by mkfs.
- fsck repair (`relink.rs`) creates it on demand as an ordinary directory named `lost+found` in the root (`relink.rs:32, 227-247`).
- Unreachable inodes are linked into it under the name `inode-%012u` (the inode number, zero-padded to 12 digits) (`relink.rs:216`).
- If a non-directory already has that name, repair stops.

---

### 2.5 Extended attributes

Every xattr is stored in a per-inode B-tree; no xattr is stored inline in the inode record.

| Item | Value | Source |
|---|---|---|
| Root | `inode.xattr_tree_root` (@72), an OID in the volume omap; 0 = no xattrs | `xattr.rs:1-7`; `volume.rs:2487-2502` |
| Node type | None. The tree is untyped, so its nodes are **V1 (no trailer, magic 0x42545245)** even in current images. Type 4 is defined but never used (confirmed) | `xattr.rs:77-84`; `btree.rs:760-766` |
| Key | Full attribute name as raw bytes, including the namespace prefix (for example `user.demo`, `security.selinux`, `engram.compression`) | `xattr.rs:164` |
| Value | Raw attribute bytes | – |

**Name and value limits:**

| Limit | Value | Source / rule |
|---|---|---|
| Name length | 1..=255 bytes (`XATTR_NAME_MAX`) | `xattr.rs:20, 102-115`. Readers SHOULD reject names longer than 255; the kernel does (`inode.c:812`) |
| Name content | No NUL; UTF-8 | Listing skips non-UTF-8 keys (`xattr.rs:175`) |
| Value, API limit | ≤ 65536 bytes (`XATTR_VALUE_MAX`) | `xattr.rs:23, 117-122` |
| Value, on-disk ceiling | ≤ 65535 bytes | u16 `val_len` |
| Value, practical limit | 4 + name + value ≤ 4072 bytes | One entry must fit one V1 node. A 4050-byte value was stored; 4030 could fail after a split; 65535 and 65536 always fail (confirmed) |

Readers **MUST** accept any value that fits its node.

**Reserved names.** The whole `engram.` namespace belongs to the filesystem; FUSE refuses `setxattr` and `removexattr` there (`fuse_fs.rs:2555-2562, 2643-2646`). Two stored names are defined:
- `engram.compression`: the block table (§2.6);
- `engram.fek_id`: the 16-byte per-file encryption id (Part 3).

The names `engram.shared_blocks`, `engram.defrag_trigger`, `engram.defrag_status`, `engram.fsck_trigger` and `engram.fsck_status` are virtual and **never** stored (`fuse_fs.rs:58-86`).

---

### 2.6 Compression

#### 2.6.1 Model

Compression is done offline and per file (`compress.rs:1-9, 521-752`):
- The file is split into **64 KiB chunks** (`COMPRESSION_CHUNK_SIZE` = 65536, `compress.rs:17`). Each chunk is compressed on its own.
- The table lives in the xattr `engram.compression` (`compress.rs:23`), and the inode has the COMPRESSED flag.
- Encrypted files cannot be compressed (`compress.rs:544-548`).
- Any write or truncate first decompresses the whole file (`volume.rs:2206-2212`).

So a compressed inode is never ENCRYPTED or SPARSE.

**Algorithm ids:**
- `1 = zstd` (`ALGO_ZSTD`, `compress.rs:26`). It is the only defined id.
- The compression level (default 3, `compress.rs:29`) is not recorded.
- Readers **MUST** reject any other algorithm id (`compress.rs:202-204`).

#### 2.6.2 Block table (value of `engram.compression`)

**Header (14 bytes)** (`compress.rs:113-130, 168-186`):

| Offset | Size | Type | LE | Name | Meaning | Validation |
|---|---|---|---|---|---|---|
| 0 | 1 | u8 | – | `algo` | 1 = zstd | MUST reject ≠ 1 |
| 1 | 1 | u8 | – | `table_mode` | 0x00 = INLINE; 0x01 = EXTERNAL (reserved) | MUST reject ≠ 0. Rust rejects only 0x01, see §2.10 |
| 2 | 8 | u64 | LE | `uncompressed_size` | Original file size in bytes | MUST equal `ceil`-consistent `chunk_count` (next row). SHOULD equal `inode.size` (fsck warning) |
| 10 | 4 | u32 | LE | `chunk_count` | Number of chunk entries | MUST equal `ceil(uncompressed_size / 65536)`, computed in u64 (`compress.rs:227-233, 325-329`). MUST reject if `len < 14 + 16 × chunk_count` |

**ChunkEntry (16 bytes, one per chunk, chunk order)** (`compress.rs:132-146`):

| Offset | Size | Type | LE | Name | Meaning | Validation |
|---|---|---|---|---|---|---|
| 0 | 8 | u64 | LE | `physical_start` | First physical block of the stored chunk | Blocks `[start, start + ceil(csize/4096))` MUST lie in the container |
| 8 | 4 | u32 | LE | `compressed_size` | Stored bytes (csize) | MUST reject > 65536 (`compress.rs:246-251`). 0 is only valid for an empty chunk; fsck reports it as an Error |
| 12 | 4 | u32 | LE | `uncompressed_crc32c` | CRC32C of the chunk's **uncompressed** bytes | MUST match after decoding |

**Per-chunk framing.** Chunk `i` covers file bytes `[i·65536, min(size, (i+1)·65536))`; call its length `clen` (`compress.rs:401-406`).
- The stored form occupies **contiguous** blocks starting at `physical_start` (writers check this, `compress.rs:641-676`).
- The stored bytes are the first `csize` bytes of those blocks; the tail of the last block is zero.
- If `csize == clen`, the chunk is stored **raw**, because compression did not make it smaller (`compress.rs:277-286, 422-427`).
- Otherwise the stored bytes are one zstd frame (magic `28 B5 2F FD`, confirmed) that **MUST** decode to exactly `clen` bytes.
- Readers **MUST** verify `uncompressed_crc32c`.

**Inode extents of a compressed file.** There is one extent `{physical_start, ceil(csize/4096)}` per non-empty chunk, in chunk order (`compress.rs:706-716`). These extents are for ownership and refcounting only; **readers MUST read data through the table**, not the extents. An empty compressed file has `chunk_count = 0`, a 14-byte table and no extents (`compress.rs:553-579`).

**Confirmed example.** A 200000-byte text file compressed to 4 chunks of 64 bytes each. Each chunk occupies one block, the table is 78 bytes, and there are 4 extents.

**Size cap.** The table must fit one xattr entry in one V1 node: 4 + 18 (name) + 14 + 16·N ≤ 4072, so **N ≤ 252 chunks, or 16,515,072 bytes**. Confirmed: a file of 252 × 65536 bytes compressed; one more byte failed. Writers **MUST NOT** produce larger tables.

---

### 2.7 Data block checksums (checksum tree)

#### 2.7.1 Placement

| Item | Value | Source |
|---|---|---|
| Scope | **One container-wide tree** covering all volumes | `allocator.rs:187-197` |
| Root | **Physical** address in `sb.checksum_tree_root` (Part 1, @460). 0 or u64::MAX = no tree. Images before sub_version 8 ("8h") read 0 here | `superblock.rs:67-68, 369` |
| Nodes | Node type 6, physical (children are block addresses; trailer `oid` = own address), always plaintext | `allocator.rs:260, 659-669` |
| Key | 8 bytes: physical block address, u64 LE | `allocator.rs:457-458` |
| Value | 4 bytes: CRC32C, u32 LE | `allocator.rs:462` |

Readers **MUST** reject a key that is not 8 bytes or a value that is not 4 bytes. The Rust mirror ignores such entries (`allocator.rs:711`).

#### 2.7.2 Which blocks get an entry

The sampling factor is `sb.sampling_factor` (Part 1 @120):
- mkfs writes 64 by default (`integrity.rs:20`), or 1 with `--checksum-all`.
- 0 disables sampling.

A block written at address `a` is sampled iff `sf > 0 && a % sf == 0` (`integrity.rs:29-31`), where `sf` is the **effective** factor at write time. The runtime integrity level (persisted at sb @200) can raise the factor to 8 or 1 (`integrity.rs:171-177`).

Consequences:
- Entries **MAY** exist for addresses that are not multiples of the superblock factor. Readers **MUST NOT** require `a % sf == 0`.
- A missing entry is not an error.
- When a block is rewritten unsampled or freed, its entry is deleted (`cow.rs:34-42`; `allocator.rs:780, 1024`).

Entries are recorded only for **data blocks** written through the CoW engine: file data, symlink targets, and compressed-chunk blocks. B-tree nodes, overflow blocks and keybags never get entries. Confirmed: with sf = 1, 1209 entries matched the 1209 data blocks exactly.

**No in-block footer exists.** All 4096 bytes of a data block are user data (`cow.rs:18-21`).

#### 2.7.3 What the CRC covers

`value == crc32c(all 4096 bytes of the block as stored on disk)` (`block.rs:451-461`; `cow.rs:36`):
- For volume-wide encrypted volumes, the covered bytes are the AES-XTS ciphertext.
- For per-file-encrypted inodes, they are the FEK ciphertext (`cow.rs:204-218`).
- Otherwise they are the plaintext.

A reader **MUST** verify against the raw disk bytes before any decryption; no key is needed (`volume.rs` `read_data_bulk`; `main.rs:1537-1565`). On a mismatch, the block **MUST** be reported as corrupt (EIO), not returned. Confirmed: an independent parser recomputed every entry and found 0 mismatches.

**Version rule.** Images with `sub_version < 11` (before "8k") recorded **plaintext** CRCs for volume-wide encrypted volumes:
- A reader **MUST NOT** compare those entries against stored bytes. It **SHOULD** skip them, as Rust does (`main.rs:1551-1558, 1568-1574`), or verify them against decrypted bytes.
- `scrub --rebuild-checksums` converts such entries and sets `sub_version = 12` (`main.rs:1455-1533`).
- For unencrypted images, every sub_version's entries cover stored bytes.

**Sprint 8b images.** Images from that era (before 8h, so no tree) may hold legacy CRC footers in bytes [4092..4096) of sampled blocks, overwriting user data. Current code treats those bytes as data and cannot recover what was overwritten.

---

### 2.8 Walk procedure for a checker (informative, confirmed)

1. Recover the superblock (Part 1).
2. Load the container omap and walk the volume catalog; each value is parsed per §2.1.2.
3. Load the volume omap from `omap_root`.
4. Walk the inode tree through it (OIDs → physical).
5. Parse each value per §2.2, verifying the v4 CRC.
6. Load the overflow chain when bit 31 is set.
7. Starting at inode 1, use `extents[0].start` as the directory-tree OID and parse the 9-byte values.
8. Read files through their extents, or through `engram.compression` when flag 0x01 is set.
9. Verify checksum-tree entries against raw blocks.

An independent Python parser written only from this text read a fresh image (made by mkfs plus files) and passed fsck `CLEAN`. The image contained a small file with xattrs, a subdirectory, names of 255/256/1000 bytes and a Unicode name, a sparse file, a symlink, two 600-extent overflow files and a compressed file. All contents, CRCs and zstd chunks checked out. The maintained checker is `filesystem-code/tools/engram-format-check.py`.

---

### 2.9 Writer hazards seen by execution (informative)

- A directory insert that fails because the name is too big for a node leaves the tree damaged. A failed 4000-byte name insert made `readme.txt` and a 1000-byte entry vanish from `/docs`, and both Rust (`engramctl file list`) and the independent parser agreed. Writers **MUST** check entry size before mutating.
- Failed xattr and compression attempts leak blocks; fsck reports orphans.

---

### 2.10 Discrepancies (Rust HEAD vs kernel C vs docs)

**Volume catalog and records**

1. **Volume record minimum length.** C requires group A (`omap_root`/`next_oid`) as mandatory: 72 bytes of u64 after the name (`engram-driver/engram_parse.h:499-511`). Rust treats group A as optional, requiring only 56 bytes (`volume.rs:257, 273-279`).
2. **Volume record groups B and C.** C reads `encrypted` if 1 byte remains and `keybag_block` if 8 bytes remain, each on its own (`engram_parse.h:514-524`). Rust reads both only if 9 bytes remain (`volume.rs:283-289`). A truncated record therefore decodes differently.
3. **Volume record v8l fields and modes.** C does not parse `volume_uuid` or `vkb_mirror` and knows only modes 0-2 (`engram_parse.h:230, 235-256`). Its comment gives the total as "100 + name_len". Rust writes 116 + N bytes and modes 0-4 (`volume.rs:145-149, 169-173, 221`). C's mount refusal (`engram-driver/super.c:328`) still catches modes 3/4 through the `encrypted` byte.
4. **Volume name length.** C rejects `name_len > 255` (`engram_parse.h:491`). Rust `from_bytes` accepts any length; only format enforces it (`volume.rs:256-261` vs `410`).
5. **Unparsable catalog records.** Rust `VolumeCatalog::list` and `lookup_by_name` silently skip records they cannot parse, so a corrupt record hides a volume (`volume.rs:2752, 2773`). C fails the lookup (`engram-driver/super.c:277`).
6. **Encryption mode names.** docs/ENGRAMCTL.md:1036 lists `none|volume|per-file`, which folds the five on-disk values together (1/3 → volume, 2/4 → per-file; `ctl/key.rs:447`).

**Inodes**

7. **v3 inodes misread by the kernel.** C requires `len ≥ 84` and always reads extents at @84 (`engram_parse.h:388`; `engram-driver/inode.c:278-301`), so v3 records (extents at @80, length ≥ 80) are rejected or shifted. Rust handles both (`inode.rs:1057, 1070, 1100-1102`). 
8. **Truncated inline extents.** C silently clamps an inline count that overruns the value (`engram-driver/inode.c:288-292`). Rust rejects it (`inode.rs:1120-1122`).
9. **Kernel `i_blocks`.** C derives `i_blocks` from `size` (`engram-driver/inode.c:342`). Rust counts physical non-hole blocks (`fuse_fs.rs:182`). This is presentation, not format.
10. **Stale inline-size comment.** `inode.rs:134` says "3200 + 72 fixed = 3272"; the header is 84 bytes, so the maximum is 3284.

**Extent-overflow chain**

11. **Chain walking.** C trusts the low 31 bits of `num_extents` as the total: it stops when that many extents are loaded, rejects 0 or values above `block_count`, refuses more than 2¹⁸ extents (`engram-driver/inode.c:126-146`; `engram-driver/engram.h:38`), and silently truncates a block count above 254 at the checksum boundary (`inode.c:185-190`). Rust ignores the total, walks to `next == 0`, and rejects a per-block count above 254 (`inode.rs:207-243`). Rust's walk also never adds up the per-block counts to compare with `total_count` (`inode.rs:1104-1112`); §2.3.3 asks readers to do so (SHOULD).

**Data block checksums**

12. **In-block CRC footer.**
    - These sources describe a 4-byte CRC32C at [4092..4096) of sampled blocks: C `engram_parse.h:320-327`, CHANGELOG.md:205/210, old-handoffs/SPRINT8b-HANDOFF.md:33/124, and old-handoffs/SPRINT10-HANDOFF.md:148.
    - Rust HEAD has no footer and uses the checksum tree (`cow.rs:18-21, 34-42`).
    - The helpers `integrity::stamp_crc32c`/`verify_crc32c` (`integrity.rs:35-62`) and `checksum::DATA_CHECKSUM_OFFSET` (`checksum.rs:98`) survive in the code but nothing calls them.
    - The doc comment at `cow.rs:84-85` still says a footer is stamped.
13. **Kernel ignores the checksum tree.** The kernel never reads `checksum_tree_root`, so it serves rotted blocks (no reference in `engram-driver/*.c`).
14. **Scope of data checksums.** DESIGN.md:62 says they are "optional per volume". Code has one container-wide `sampling_factor` and one container-wide tree (`fuse_fs.rs:3011`; `allocator.rs:187`).

**Xattrs and compression**

15. **Unused xattr node type.** `btree.rs:100` defines `NodeType::Xattr = 4`, but `XattrStore` never sets a type (`xattr.rs:77-84`), so xattr nodes are never stamped and carry no identity or staleness protection (`btree.rs:760-766`). C does not check node types at all.
16. **65536-byte xattr value.** `xattr.rs:23` and old-handoffs/SPRINT8a-HANDOFF.md:81 allow 65536 bytes. That cannot be encoded (u16 `val_len`, `btree.rs:319`) and cannot fit a node (the practical limit is ~4072 − name bytes; confirmed).
17. **Compression size cap.** `compress.rs:355-362` (`max_inline_file_size`) claims 268,369,920 bytes. The real cap is 252 chunks, 16,515,072 bytes (confirmed: 20 MB failed at the xattr insert).
18. **`table_mode` validation.** Rust rejects only `table_mode == 0x01` and accepts any other non-zero value as inline (`compress.rs:205-207`). This spec requires rejecting any non-zero value.
19. **Compressed reads use a fixed key slot.** They use `dev.read_block`, which is always key slot 1 (`compress.rs:414, 479`; `block.rs:582-585`), while compressed writes use the volume's own slot (`compress.rs:656-659`). A plaintext volume's compressed file in a container with a volume-wide-encrypted sibling would be read under the wrong key.
20. **Compressed reads skip the checksum tree.** `read_compressed_range` never consults the tree, unlike `read_data_bulk` (`compress.rs:408-417` vs `volume.rs` `read_data_bulk`); only the per-chunk CRC protects those blocks.

**Kernel readers: directory, xattr, symlink behavior**

21. **Readdir entry types.** C readdir maps an unknown `entry_type` to DT_REG (`engram-driver/inode.c:741-743`). Rust rejects the entry, and its listing silently drops it (`directory.rs:42-43, 191`). C also never checks names for UTF-8.
22. **Name-length limits.** The Rust core stores names longer than 255 bytes (`directory.rs:119-130`; confirmed with 256 and 1000 bytes) while FUSE advertises 255 (`fuse_fs.rs:1406`). The kernel's xattr path caps names at 255 (`engram-driver/inode.c:812`), but its directory path has no cap.
23. **Kernel xattr listing.** Kernel listxattr shows only `user.*` (`engram-driver/inode.c:872-879`). This is presentation only; all namespaces are stored.
24. **Symlink target length.** Kernel readlink rejects targets longer than PATH_MAX (`engram-driver/inode.c:593`). Rust has no limit.

**Design documents**

25. **Extent maps.** DESIGN.md:38 says extent maps are stored in B-trees. They are inline lists plus EXTO chains (`inode.rs:131-191`).
26. **Encryption and compression status.** DESIGN.md:63-64 lists both as "Deferred"; both are implemented (`compress.rs`, `crypto.rs`).
27. **Metadata checksums.** CONTRACT.md:97 says all metadata structures carry checksums. v3 inodes carry none (`inode.rs:1102`), and the compression table and directory values are covered only by their node's Fletcher-64.
## Part 3: Encryption, Keybags, Snapshots, Send/Receive Stream

**Scope and authority.** This part is derived from the Rust sources at `filesystem-code/` commit `972580c`. Where the code disagrees with comments, the kernel driver (`engram-driver/`) or documents (`filesystem-code/*.md`, `filesystem-code/docs/*.md`), the code wins and the mismatch is listed in §3.9. Paths are relative to `filesystem-code/src/` unless they begin with `engram-driver/` or `docs/`.

Part 1 covers the superblock, checkpoint ring, space maps, refcounts, B-tree node format and the omap. Part 2 covers the catalog, the VolumeRecord as a whole, inodes, extents, directories, xattrs, compression and data checksums. This part cites their fields without re-specifying them.

Conventions:
- All integers are little-endian unless marked **BE**.
- `BLOCK_SIZE` = 4096.
- `BLOCK_ADDR_INVALID` is the all-ones u64 (Part 1).
- `‖` means byte concatenation.
- CRC32C is the Castagnoli polynomial (`checksum.rs`).
- "Writer" means any implementation that modifies an image. "Reader" means any implementation that interprets one.

**How this was checked.** Besides reading the code, I built images with the release binaries (`mkfs --encrypt`, `volume create --passphrase`, `engramctl key slot-add`, `key recovery`, `send`) and parsed them with an independent Python decoder. That decoder uses `cryptography` for AES-KW and XTS, plus a standalone `argon2` 0.5 crate built separately.

It reproduced:
- the salt construction, the Argon2id slot key, both AES-KW unwraps and the `vek_id` receipt;
- AES-XTS decryption of B-tree nodes at their physical addresses;
- separate VEKs for two volumes in one container;
- every CRC, copy index and reserved-zero claim below;
- the stream footer hash.

Only passphrases I chose were used, and no key bytes were printed.

---

### 3.1 Encryption model

#### 3.1.1 Cipher and tweak (all modes)

| Property | Value | Source |
|---|---|---|
| Cipher | AES-256-XTS (IEEE 1619), `xts_mode::Xts128<Aes256>` | crypto.rs:422-439 |
| Key | 64 bytes. `key[0..32]` is the data key (K1); `key[32..64]` is the tweak key (K2) | crypto.rs:94-101, 423-425 |
| Data unit | One whole 4096-byte block, i.e. 256 AES blocks, no ciphertext stealing | crypto.rs:427-429 |
| Tweak | The **physical block address** as a u128, serialised little-endian into 16 bytes (`get_tweak_default` = `to_le_bytes`) and encrypted under K2 | crypto.rs:429; xts-mode 0.5.1 lib.rs:368-370 |
| Nonce / IV / MAC | None. Encryption is deterministic per (key, address, plaintext) | crypto.rs:3-15, 415-421 |

Rules:
- A writer MUST encrypt every block of an encrypted class with the tweak equal to the address the block is *stored at*.
- A writer that relocates a ciphertext block (CoW, defrag, clone, relink) MUST decrypt it under the source address and re-encrypt it under the destination address (cow.rs:195-255). Volume-wide modes get this automatically, because the device layer encrypts at flush time under the target address (block.rs:853-855).
- A reader MUST NOT treat successful XTS decryption as evidence of integrity. Every input decrypts to something (crypto.rs:12-15).
- Data checksums (Part 2) cover the **stored** bytes, which are ciphertext for encrypted blocks (block.rs:443-460, cow.rs:195-200). This has been true since sub_version 11 ("8k"; main.rs:1544-1568).

#### 3.1.2 `encryption_mode` byte and `encrypted` flag (VolumeRecord)

These fields belong to the VolumeRecord (Part 2). Their encryption semantics are normative here:

| `encrypted` (u8, nonzero = true) | `encryption_mode` (u8) | Meaning | Key hierarchy | Where encryption happens | Produced by current code? |
|---|---|---|---|---|---|
| 0 | any | Unencrypted. `unlock_volume` returns immediately (fuse_fs.rs:3344-3346) | none | none | yes, mode 0 |
| ≠0 | 0 | Legacy volume-wide v1. Old `mkfs --encrypt` left the byte at 0 (main.rs:1349-1352) | v1 (§3.3) | device / block layer | no |
| ≠0 | 1 | Volume-wide v1 | v1 | device | no |
| ≠0 | 2 | Per-file v1 | v1 | volume layer, file data only | library/tests only (`mkfs_per_file_encrypted`, fuse_fs.rs:3223-3323; no CLI verb) |
| ≠0 | 3 | Volume-wide v2 | v2 (§3.2) | device | yes: `mkfs --encrypt` (fuse_fs.rs:3160), `volume create --passphrase` (fuse_fs.rs:4359), `migrate` (main.rs:2932) |
| ≠0 | 4 | Per-file v2 | v2 | volume layer | **no producer.** Consumers are partial (§3.9 D-R6) |
| ≠0 | ≥5 | Undefined | — | — | never |

If the mode byte is absent (a shorter legacy record), it defaults to `encrypted ? 1 : 0` (volume.rs:291-300).

The volume-wide predicate is `encrypted && mode ∉ {2,4}` (volume.rs:195-197). v2 handling is selected by `mode >= 3` (fuse_fs.rs:3348).

Validation:
- Writers MUST write only values 0–3 today; 4 is reserved for per-file v2.
- The current reader routes any mode ≥ 5 to the v2 volume-wide path (fuse_fs.rs:3348, volume.rs:196). A conforming reader SHOULD refuse mode ≥ 5 instead (see D-R7).
- A reader MUST refuse to treat a volume as unencrypted merely because `keybag_block == 0` while `encrypted ≠ 0`. The Rust reader does treat it as unencrypted (fuse_fs.rs:3344), so this spec is stricter than the code; see D-R8.

#### 3.1.3 What is encrypted and what stays plaintext

Encryption class is a property of the **owning structure**, not of the block's position. There is no per-block marker on disk. A reader derives the class from the tree it is walking (block.rs:111-141, btree.rs:607-614, 654-699).

The positional `encrypt_start` boundary is advisory only: "No I/O decision reads it" (block.rs:211-215). For v1 it is `keybag_block + 1` (fuse_fs.rs:3376). For v2 it is the container data frontier `FIRST_DATA_BLOCK + bitmap + CIB + CAB + refcount` (fuse_fs.rs:3481-3488).

| Structure | Volume-wide modes (0*/1/3) | Per-file modes (2/4) | Source |
|---|---|---|---|
| Superblock / checkpoint ring | plaintext | plaintext | block.rs:111-115; fuse_fs.rs:3208-3210 |
| Allocation bitmap, CIB, CAB | plaintext | plaintext | block.rs:111-115 |
| Refcount B-tree, data-checksum B-tree | plaintext (`.plain()`) | plaintext | allocator.rs:256, 260, 323, 345, 384, 665 |
| Container omap | plaintext | plaintext | fuse_fs.rs:3575-3583 |
| Volume catalog | plaintext | plaintext | volume.rs:2694-2699 |
| Snapshot catalog | plaintext (readers MUST also accept legacy ciphertext nodes, §3.5.1) | plaintext | snapshot.rs:75-86 |
| v1 keybag, VKB pair, CKB pair | plaintext (written via `write_block_plain`) | plaintext | fuse_fs.rs:3103-3126, 3260-3264 |
| Per-volume omap nodes | **ciphertext**, volume VEK | plaintext | fuse_fs.rs:3663-3667 (`keyed(record.key_slot())`) |
| Inode-tree nodes, inode overflow blocks | **ciphertext** | plaintext | volume.rs:512, 522; inode.rs:186, 212 |
| Directory B-tree nodes, xattr B-tree nodes (including `engram.fek_id`) | **ciphertext** | plaintext | volume.rs:653-655, 1084, 2376-2378 |
| File data blocks | **ciphertext**, VEK | **ciphertext under the FEK** for inodes with `INODE_FLAG_ENCRYPTED` (0x04); plaintext otherwise | block.rs:853-855; volume.rs:1016-1018, 1419-1440 |
| Symlink target data | ciphertext, VEK | plaintext (symlinks are never marked encrypted; only regular-file creation calls `encrypt_inode_with_omap`) | fuse_fs.rs:1568-1570; sendrecv.rs:903-905 |

In a multi-volume container, each v2 volume-wide volume is encrypted under its **own** VEK. I confirmed this on an image: the `root` VEK does not decrypt the second volume's nodes, and that volume's VEK does (fuse_fs.rs:4306-4340).

Per-file constraints:
- The FEK tweak is also the physical address (cow.rs:202-217).
- Encrypted files MUST NOT be compressed: the two are not composable, and the tools refuse (compress.rs:540-547, 773-775).
- Defrag skips encrypted files (defrag.rs:303-313).

#### 3.1.4 Per-file key derivation (modes 2/4)

| Item | Definition | Source |
|---|---|---|
| `encryption_id` | 16 random bytes, stored as xattr `engram.fek_id` (value length MUST be 16) in the inode's xattr tree | crypto.rs:492-505; volume.rs:1754-1772 |
| Inode flag | `INODE_FLAG_ENCRYPTED = 0x04` (Part 2) | inode.rs:352, 462-470 |
| FEK | `SHA-512("engram-fek" ‖ VEK[64] ‖ encryption_id[16])`. The tag is 10 ASCII bytes with no NUL. All 64 output bytes are the XTS key pair | crypto.rs:498, 525-535 |

Rules:
- A reader MUST treat an inode that has the flag but lacks a 16-byte `engram.fek_id` as undecryptable. `resolve_fek` returns None (volume.rs:1718-1730) and fsck flags it (fsck.rs:1451-1495).
- Reflink clones MUST copy `engram.fek_id` so that shared ciphertext resolves to the same FEK (clone.rs:98-102, 156-161, 222-227).

#### 3.1.5 Key hierarchy

```
v1 (modes 0*/1/2):  passphrase ─Argon2id(64 B out)─▶ W ─XOR─▶ VEK ─▶ XTS key pair | FEK derivation
v2 (modes 3/4):     credential ─KDF─▶ slot key (32) ─AES-KW⁻¹─▶ KEK (32, random per slot)
                                                    ─AES-KW⁻¹─▶ VEK (64, random per volume) ─▶ XTS | FEK
```

- **VEK**: 64 random bytes from the OS RNG, generated once per volume and never rotated (crypto.rs:128-135). Rekey, migrate and slot operations MUST preserve it (main.rs:2821-2823).
- **AES-KW**: RFC 3394 over AES-256 with the default IV `A6A6A6A6A6A6A6A6`. The IV and the `A` register are serialised **big-endian**. Output length is plaintext length + 8 (keywrap.rs:18-88).
- **Key ring (block.rs:102-161) is NOT an on-disk structure.** `KeyId` is a session-local dense u16: 0 = container/plaintext, 1 = default volume slot, `u16::MAX` = undeclared. `KeyPolicy ∈ {Whole(Vek), Locked}`. Its invariants are runtime writer obligations, not format:
  - a flush that includes a block of a Locked volume MUST be refused as a whole batch (block.rs:811-824);
  - the cache always holds plaintext.
  - An implementation MUST NOT persist KeyIds. They are explicitly not `volume_id` (block.rs:104-109).
- **`vek_id` receipt**: `SHA-256("engram/vekid/v2\0" ‖ volume_uuid[16] ‖ VEK[64])`. The tag is 16 bytes including the NUL (crypto.rs:578, 607-613). It is stored in clear in the VKB header and in the CKB entry. It is also used at runtime to find which installed key belongs to which volume (block.rs:395-409).

---

### 3.2 v2 keybags (sub_version 12, "8l")

#### 3.2.1 Locators

| Where | Field | Meaning | Source |
|---|---|---|---|
| Superblock @472 | `ckb_block` u64 | Primary CKB block (0 = no CKB) | superblock.rs:75-80, 155-165, 291-298, 372-377 |
| Superblock @480 | `ckb_mirror` u64 | Mirror CKB block (0 = none) | same |
| Superblock @488 | `ckb_generation` u64 | CKB generation vouched for by this checkpoint | same |
| Superblock @496 | `ckb_crc32c` u32 | CRC32C of the full 4096-byte **primary** CKB block as stored; recomputed from raw bytes at every commit; 0 = not recorded | checkpoint.rs:222-226 |
| VolumeRecord | `keybag_block` u64 | VKB primary | volume.rs:167-168 |
| VolumeRecord | `volume_uuid` [16] | Random per volume; all-zero means not v2 | volume.rs:174-177, 302-311 |
| VolumeRecord | `vkb_mirror` u64 | VKB mirror | volume.rs:178-180 |

All four keybag blocks are ordinary pool blocks (refcount 1, Part 1) allocated from the free pool (fuse_fs.rs:3098-3101). They are referenced only by the records and the CKB. Orphan recovery and fsck MUST treat them as reachable:
- through each record's `keybag_block` and `vkb_mirror` (checkpoint.rs:852-858; fsck.rs:911-952);
- and through the CKB chain (checkpoint.rs:491-555; fsck.rs:1219-1227).

The record is the **authoritative** locator. Unlock MUST use the record, not the CKB entry (fuse_fs.rs:3528).

#### 3.2.2 Volume keybag (VKB) block

One 4096-byte block holds two copies, at offsets 0 and 2048 (crypto.rs:907-909). Each copy is 1988 bytes.

Bytes 1988–2047 and 4036–4095 MUST be written as zero (to_block starts from a zero block, crypto.rs:977). Readers MUST ignore them.

Within one block the two copies are identical except for `copy_index`, and each carries its own CRC.

| Off | Size | Type | Name | Meaning | Validation |
|---|---|---|---|---|---|
| 0 | 4 | u32 | `magic` | `0x424B5645` (bytes `45 56 4B 42`, "EVKB") | MUST equal; otherwise skip this copy (crypto.rs:1006-1010) |
| 4 | 2 | u16 | `format_ver` | 2 | MUST equal 2; otherwise skip the copy (crypto.rs:1011-1013) |
| 6 | 1 | u8 | `slot_count` | Number of slots with `state ≠ 0` | Writers MUST set it correctly (crypto.rs:969-971). Not checked by the Rust reader; a reader SHOULD warn on mismatch |
| 7 | 1 | u8 | `copy_index` | 0 or 1, the copy's position | Writers MUST set it. Not checked by the reader |
| 8 | 8 | u64 | `generation` | Starts at 1 and is incremented by every mutation (fuse_fs.rs:3091; ctl/key.rs:845, 1003; main.rs:2758) | — |
| 16 | 16 | [u8] | `volume_uuid` | Owning volume | If the record's uuid is nonzero, MUST equal the record's uuid, else refuse (fuse_fs.rs:3530-3534) |
| 32 | 32 | [u8] | `vek_id` | Receipt (§3.1.5) | Checked after unwrap (§3.2.5) |
| 64 | 1920 | 8 × KeySlot | `slots` | §3.2.3 | — |
| 1984 | 4 | u32 | `crc32c` | CRC32C over bytes [0, 1984) of this copy | MUST match; otherwise skip the copy (crypto.rs:1014-1021) |

**Copy selection.** Within a block, among all copies that pass magic, version and CRC, the one with the **highest generation** wins. Ties go to the earlier offset. First-valid-wins is forbidden (crypto.rs:996-1048).

Across the primary and mirror blocks, the same rule applies: highest generation wins, ties go to the primary (fuse_fs.rs:3382-3421).

If no copy in either block is valid, the keybag is malformed.

#### 3.2.3 KeySlot (240 bytes, at VKB copy offset `64 + 240·i`, i ∈ 0..8)

| Off | Size | Type | Name | Meaning | Validation |
|---|---|---|---|---|---|
| 0 | 1 | u8 | `state` | 0 = empty, 1 = active | Only `state == 1` is tried at unlock (crypto.rs:1059). Other values MUST be treated as not active. An empty slot SHOULD be all zero (`KeySlot::empty`, crypto.rs:678-692; slot-remove writes an empty slot, ctl/key.rs:1002) |
| 1 | 1 | u8 | `kind` | 1 = passphrase, 2 = recovery, 3 = keyfile | Any other value: `derive_slot_key` fails with MalformedKeybag (crypto.rs:807) |
| 2 | 2 | — | reserved | — | MUST be zero on write. Ignored on read |
| 4 | 4 | u32 | `argon2_t` | Argon2id passes | Kinds 1/3: MUST satisfy 1 ≤ t ≤ 16, checked **before** the KDF runs (crypto.rs:583-585, 777-782) |
| 8 | 4 | u32 | `argon2_m` | Memory in KiB | Kinds 1/3: 1 ≤ m ≤ 1,048,576 (1 GiB). The argon2 crate additionally requires m ≥ 8·p, else a Kdf error (crypto.rs:795-796) |
| 12 | 4 | u32 | `argon2_p` | Lanes | Kinds 1/3: 1 ≤ p ≤ 16 |
| 16 | 16 | [u8] | `slot_uuid` | Random per fill | — |
| 32 | 32 | [u8] | `slot_random` | Random per fill | — |
| 64 | 40 | [u8] | `wrapped_kek` | `AES-KW(slot_key, KEK[32])` | Unwrap MUST verify the IV |
| 104 | 72 | [u8] | `wrapped_vek` | `AES-KW(KEK, VEK[64])` | Unwrap MUST verify the IV |
| 176 | 8 | u64 | `created` | ns since Unix epoch (informational) | — |
| 184 | 48 | [u8] | `label` | UTF-8, NUL-padded, operator aid only | Tools refuse labels over 48 bytes (ctl/key.rs:790-803). Readers MUST NOT rely on it. It is plaintext |
| 232 | 8 | — | reserved | — | MUST be zero |

Every producer writes `(t, m, p) = (3, 65536, 4)` (crypto.rs:60-62, 849-851). That includes recovery slots, whose parameters are stored and salted but not used.

**Salt (not stored; derived).**

`salt = SHA-256(TAG_SLOT_SALT ‖ volume_uuid ‖ slot_uuid ‖ slot_random ‖ [kind] ‖ t.le32 ‖ m.le32 ‖ p.le32)`

`TAG_SLOT_SALT` = `"engram/kbslot/v2\0"` (17 bytes) (crypto.rs:574, 729-748).

The volume uuid is deliberately an input, and label, state and volume_id are deliberately not (crypto.rs:733-736).

**Slot key (32 bytes)** (crypto.rs:750-809):
- `kind 1`: `Argon2id v0x13(password = credential, salt, t, m, p, out = 32)`. No secret, no associated data.
- `kind 3`: the same, with `password = SHA-512(keyfile bytes)` (64 bytes).
- `kind 2`: `SHA-256("engram/kbrecovery/v2\0" ‖ salt ‖ credential)`. The tag is 21 bytes. There is no Argon2, and t/m/p are not range-checked.
  - The recovery credential is the exact ASCII string of 8 dash-separated groups of 8 uppercase hex digits, 71 bytes, with no normalisation (ctl/key.rs:908-914). I confirmed the 71-byte length on an image.

**Fill rule.** Every (re)fill MUST draw a fresh `slot_uuid`, a fresh `slot_random` and a fresh random KEK. It MUST set `state = 1` only after the slot key has been derived successfully (crypto.rs:855-897). A rekey refills the same slot index and keeps its `kind`, `label` and `created` (main.rs:2759-2770).

#### 3.2.4 Container keybag (CKB) block

One 4096-byte block holds three copies, at offsets 0, 1344 and 2688. Each copy is 1344 bytes, and bytes 4032–4095 MUST be zero (crypto.rs:1080-1088). Within one block the copies are identical except for `copy_index`.

The CKB holds **no key material**.

| Off | Size | Type | Name | Meaning | Validation |
|---|---|---|---|---|---|
| 0 | 4 | u32 | `magic` | `0x424B4345` ("ECKB") | MUST equal, else skip the copy |
| 4 | 2 | u16 | `format_ver` | 2 | MUST equal 2, else skip |
| 6 | 2 | u16 | `entry_count` | Number of non-empty entries | Writers MUST set it (crypto.rs:1203-1205). Not read back |
| 8 | 8 | u64 | `generation` | Starts at 1 and is incremented by every CKB rewrite | — |
| 16 | 8 | u64 | `next_ckb` | Next CKB block in a chain (0 = none) | Writers MUST write 0: more than 16 v2 volumes is refused (fuse_fs.rs:4264-4274). Readers used for pinning MAY follow it, with the mirror assumed at `next_ckb + 1`, for at most 64 hops (checkpoint.rs:493-552). The unlock path ignores it (fuse_fs.rs:3427-3456) |
| 24 | 1 | u8 | `copy_index` | 0, 1 or 2 | Writers MUST set it |
| 25 | 35 | — | reserved | — | MUST be zero |
| 60 | 4 | u32 | `crc32c` | `crc32c(copy[0..60])` continued over `copy[64..1344]`, so the CRC field skips itself | MUST match, else skip (crypto.rs:1243-1247, 1287-1294) |
| 64 | 1280 | 16 × CkbEntry | `entries` | — | — |

**CkbEntry (80 bytes)** (crypto.rs:1090-1155):

| Off | Size | Type | Name | Meaning | Validation |
|---|---|---|---|---|---|
| 0 | 16 | [u8] | `volume_uuid` | All-zero means the entry is free | Lookup is by uuid, skipping free entries. Uuids MUST be unique within a CKB |
| 16 | 8 | u64 | `vkb_block` | Copy of the record's `keybag_block` | Used for pinning only |
| 24 | 8 | u64 | `vkb_mirror` | Copy of the record's `vkb_mirror` | Used for pinning only |
| 32 | 8 | u64 | `vkb_generation` | Rollback watermark | At unlock, `VKB.generation ≥ vkb_generation` MUST hold, else refuse (fuse_fs.rs:3536-3553) |
| 40 | 32 | [u8] | `vek_id` | Expected receipt | MUST equal the VKB's `vek_id` when a keybag header is imported (ctl/key.rs:1114-1121). Not checked at unlock (D-R9) |
| 72 | 2 | u16 | `flags` | No bits defined | Writers MUST write 0 (fuse_fs.rs:3120, 4417). Readers MUST ignore it |
| 74 | 6 | — | reserved | — | MUST be zero |

**CKB selection.** Among the primary and mirror blocks, and within each block among CRC-valid copies, the highest generation wins (crypto.rs:1271-1318; fuse_fs.rs:3423-3456).

If the CKB is unreadable, or has no entry for the volume, the watermark check is **skipped**. The volume still opens through its record (fuse_fs.rs:3496-3502).

**fsck audit** (fsck.rs:3750-3838):
- An unreadable primary is an Error, and the message says whether the mirror survives.
- If `ckb_crc32c ≠ 0` and the primary's CRC differs: this is a **Warning** if the primary parses with generation > `sb.ckb_generation` (a torn rekey), otherwise an Error.
- Both the primary and the mirror failing to parse is an Error.

#### 3.2.5 Unlock procedure (normative reader algorithm, mode ≥ 3)

This is `unlock_v2` (fuse_fs.rs:3506-3568):

1. Recover the committed superblock (Part 1).
2. For modes ≠ 4, the implementation MUST register the volume as locked before attempting unlock, so that a failed unlock cannot lead to plaintext writes.
3. Read the VKB from (`keybag_block`, `vkb_mirror`) using the §3.2.2 selection rule.
4. If `record.volume_uuid ≠ 0` and it differs from `VKB.volume_uuid`, refuse.
5. If `record.volume_uuid ≠ 0` and the CKB yields an entry for that uuid with `VKB.generation < entry.vkb_generation`, refuse as **rolled back**. This is not a wrong-passphrase error.
6. Try slots 0..7 in order, considering only `state == 1`. For each: derive the slot key, unwrap the KEK, unwrap the VEK.
   - At the **first** slot that unwraps, compute `vek_id(VKB.volume_uuid, VEK)`. If it differs from `VKB.vek_id`, fail with MalformedKeybag and do **not** try further slots (crypto.rs:1057-1070).
   - If no slot unwraps, fail with InvalidPassphrase.
7. Mode 3: install the VEK as a device key. Mode 4: hand it to the volume layer for FEK derivation.

#### 3.2.6 Writer obligations (mutations)

These apply to rekey, slot-add, recovery, slot-remove and import-header:
- A writer MUST first prove an existing credential by unlocking (main.rs:2754-2756; ctl/key.rs:824-829, 978-983).
- It MUST bump the VKB generation and write **both** VKB blocks, then `sync`.
- It MUST then update the CKB entry (`vkb_generation` = the new VKB generation, `vek_id` refreshed), bump the CKB generation, write both CKB blocks, then `sync`.
- Only then may it commit a checkpoint with the updated `ckb_generation` and `ckb_crc32c` (main.rs:2700-2721, 2771-2815; ctl/key.rs:567-651).
- The ordering VKB → barrier → CKB → barrier → checkpoint is REQUIRED. Reversing it can leave the watermark above every durable VKB generation and lock out every credential.

Two further rules:
- A writer MUST refuse to rewrite the VKB if `vkb_mirror` is 0 or INVALID. Otherwise block 0 would be overwritten (main.rs:2733-2743; ctl/key.rs:594-603).
- Removing the last active slot MUST be refused (ctl/key.rs:990-995).

**CKB placement differs by operation:**
- Volume create, volume delete and migrate write the new CKB to a **fresh** block pair, commit, and then free the old pair (fuse_fs.rs:4383-4466, 4683-4731; main.rs:2899-2976).
- Rekey and the slot operations overwrite the CKB **in place** (main.rs:2800-2803; ctl/key.rs:639-643). I confirmed this on an image: blocks 84/85 went from generation 2 to 4 after slot-add plus recovery.
- Both are permitted. In-place writers rely on the fsck warning path in §3.2.4.

Adding a v2 volume to a container that still holds any v1 volume-wide volume (mode < 2 with a keybag) MUST be refused. Without that guard, `migrate` would later see `ckb_block ≠ 0` and refuse forever (fuse_fs.rs:4244-4258).

---

### 3.3 v1 keybag (modes 0*/1/2; frozen)

The block is at `record.keybag_block`. It holds **three** 145-byte units at offsets 0, 1024 and 2048. Each unit is 141 bytes of keybag followed by a 4-byte CRC32C of those 141 bytes (crypto.rs:170-175, 365-381).

Legacy images have one bare 141-byte keybag at offset 0 with zeros where the CRC would be.

| Off (in unit) | Size | Type | Name | Meaning | Validation |
|---|---|---|---|---|---|
| 0 | 1 | u8 | `version` | 1 | MUST equal 1 at unlock, else UnsupportedVersion (crypto.rs:222-224) |
| 1 | 32 | [u8] | `salt` | Random; the Argon2 salt directly | — |
| 33 | 4 | u32 | `argon2_time` | Passes | 1..=64 (crypto.rs:229-232) |
| 37 | 4 | u32 | `argon2_mem` | KiB | 1..=4,194,304 (4 GiB) |
| 41 | 4 | u32 | `argon2_par` | Lanes | 1..=64 |
| 45 | 64 | [u8] | `encrypted_vek` | `VEK XOR Argon2id(passphrase, salt, t, m, p, out = 64)` | — |
| 109 | 32 | [u8] | `verify_hash` | `SHA-256(VEK)`, unkeyed | MUST equal SHA-256 of the recovered VEK, else InvalidPassphrase (crypto.rs:244-248) |
| 141 | 4 | u32 | `crc32c` | CRC of [0,141) of this unit; 0 = absent (legacy) | — |

**Copy selection is first-valid-wins.** v1 has no generation. The reader takes the first unit whose stored CRC is nonzero and matches. If none qualifies, it parses offset 0 bare, without version gating at parse time (crypto.rs:383-405).

v1 rekey rewrites the same block in place with a new salt and the default parameters, keeping `verify_hash` (crypto.rs:262-292; main.rs:2663-2684).

#### 3.3.1 `migrate` (v1 → v2)

Preconditions (main.rs:2841-2869):
- `sb.ckb_block == 0`;
- the `root` volume has `encrypted` set and a keybag;
- its mode is 0 or 1. Mode 2 is refused: there is no 2→4 path.

Procedure:
1. Unlock the v1 keybag. This proves the passphrase before anything is written.
2. Generate a fresh `volume_uuid`.
3. Build a VKB at generation 1 with slot 0 = passphrase, wrapping the **same** VEK, and set its `vek_id`.
4. Allocate four **fresh** blocks and write the VKB pair and the CKB pair (generation 1, one entry, flags 0). Then `sync`.
5. In one commit, update the record (`encryption_mode = 3`, `volume_uuid`, `keybag_block = VKB`, `vkb_mirror`) and the superblock `ckb_*` quad. This commit is the only point of no return.
6. Then unref the old v1 keybag block and commit again (main.rs:2871-2976).

Every crash state is a valid v1 image or a valid v2 image.

`migrate` does **not** change `sub_version` (D-R3).

---

### 3.4 Encryption compatibility rules

- There are no feature or incompat bits. `sub_version` (superblock @201, Part 1) is informational:
  - the Rust reader rejects only values > 26 (superblock.rs:491-493);
  - engramctl warns when the value exceeds `CURRENT_SUB_VERSION = 12` (ctl/image.rs:105-116; superblock.rs:34);
  - the kernel rejects only > 26 (engram-driver/super.c:130-131).
- Readers MUST detect v2 from `encryption_mode ≥ 3` and `sb.ckb_block ≠ 0`, **never** from `sub_version`, because migrated images keep their old sub_version.

What sub_version 12 ("8l") introduced:
- modes 3 and 4;
- the VKB and CKB formats;
- `volume_uuid` and `vkb_mirror` in the record (absent means zero; volume.rs:302-311);
- the superblock CKB quad at 472..500 (pre-8l images read zeros; superblock.rs:75-80).

What sub_version 11 ("8k") introduced: data checksums over stored ciphertext. Images older than 8k with encryption report stale checksums rather than corruption (main.rs:1544-1570).

The `encryption_mode` byte is tagged "v8b+" in a code comment (volume.rs:147). That tag cannot be mapped reliably to a sub_version value (D-D9).

**Older readers meeting v2.** A pre-8l Rust reader treats modes 3 and 4 as v1 volume-wide and parses the VKB as a v1 keybag. Its version byte is `0x45` ('E'), so the reader fails closed with `UnsupportedVersion{69}`. A test pins this behaviour (crypto.rs:1538-1563).

**Older writers.** A writer unaware of 8l re-serialises the superblock with zeros at 472..500. That silently drops the CKB locator, and with it the rollback watermark and CKB pinning. The volumes still open through their records.
- Such writers MUST NOT commit to an image with `ckb_block ≠ 0`.
- Nothing in the format enforces this.

---

### 3.5 Snapshots

#### 3.5.1 Snapshot catalog

- The root is `sb.snapshot_catalog_root` (Part 1). When a container omap exists, it is an OID resolved through the container omap; otherwise it is physical (checkpoint.rs:211-219).
- The B-tree (Part 1 node format) is omap-routed and always-CoW (`with_root_versioned`) (snapshot.rs:58-98).
- Key = snapshot name bytes, 1..255 bytes of UTF-8. Value = SnapshotRecord. There is **one namespace for the whole container**, not one per volume (snapshot.rs:101-115).
- Node class is container/plaintext. Older images may hold catalog nodes encrypted under slot 1. A reader MUST first try plaintext and, only if a node fails to parse (magic plus Fletcher-64) and a volume key is installed, retry the ciphertext reading (btree.rs:677-692, 735-750; snapshot.rs:75-86). This is the only legacy-polarity tolerance in the format.
- Writers MUST write plaintext. The catalog heals at its next mutation.

#### 3.5.2 SnapshotRecord

Variable length. N = `2 + name_len`. Total length = `66 + name_len` (snapshot.rs:201-282).

| Off | Size | Type | Name | Meaning | Validation |
|---|---|---|---|---|---|
| 0 | 2 | u16 | `name_len` | — | Creators enforce 1..255 (snapshot.rs:381-385) |
| 2 | name_len | UTF-8 | `name` | MUST equal the B-tree key | MUST be valid UTF-8 (snapshot.rs:256-257). Key equality is not checked by the reader |
| N | 8 | u64 | `created` | ns since epoch | — |
| N+8 | 8 | u64 | `omap_root` | **Physical** root of the frozen per-volume omap | 0 or INVALID means the snapshot holds no blocks (snapshot.rs:657-659) |
| N+16 | 8 | u64 | `volume_root` | Frozen inode-tree root: an **OID**, resolved through the frozen omap | — |
| N+24 | 8 | u64 | `next_oid` | Frozen omap OID counter | — |
| N+32 | 8 | u64 | `next_inode_id` | Frozen inode counter | — |
| N+40 | 8 | u64 | `used_blocks` | Volume usage at creation | — |
| N+48 | 8 | u64 | `volume_id` | Owning volume. Optional; absent means 1 | — |
| N+56 | 8 | u64 | `locked` | Nonzero means pinned against deletion. Optional; absent means 0 | Every delete path MUST refuse when it is nonzero (snapshot.rs:648-655) |

- The record MUST be at least `N + 48` bytes (snapshot.rs:252-254). Fields are appended only.
- The record carries **no** key, uuid or keybag reference. A snapshot's frozen trees are in the encryption class of the owning volume at creation time. A reader MUST decrypt them with the key of the volume identified by `volume_id` (snapshot.rs:309-350).
- `volume_id` values are reused after a volume is deleted. Before acting on a snapshot, a reader SHOULD confirm that its omap root decrypts and verifies under the candidate key (snapshot.rs:277-302).

#### 3.5.3 How a snapshot references blocks

There is no separate reference list on disk. Creation increments the Part 1 refcount by exactly one for every block reachable from the volume's current state (snapshot.rs:356-555):
- per-volume omap nodes;
- inode-tree nodes;
- for File and Symlink inodes, every non-hole extent block;
- for directories, the directory B-tree nodes;
- xattr B-tree nodes;
- inode overflow blocks and their extents.

Deletion walks the same set from the frozen record and decrements each (snapshot.rs:640-705).

Invariants:
- For every live snapshot S and every block b reachable from S's record, `refcount(b)` includes one reference attributable to S.
- Writers MUST NOT modify in place a block whose refcount is > 1 (Part 1 CoW rule).

**Exclusive space is computed, never persisted.** It is the number of blocks reachable from the snapshot with `refcount == 1`, times 4096 (snapshot.rs:712-740).

**Deletion markers: none.** Deleting a snapshot removes its catalog record and performs the unrefs in the same transaction (snapshot.rs:657-703). A volume delete cascades to that volume's snapshots in the same transaction and refuses if any of them is locked (fuse_fs.rs:4581-4622). Checkpoint rollback discards snapshots without consulting `locked` (docs/SECURITY.md).

**Reserved name prefixes** (convention, not format):
- `auto-YYYYMMDD-HHMMSS` and `unmount-YYYYMMDD-HHMMSS` are created and pruned by the mount, default maximum 10 per volume;
- `_fsck-…` is used by online fsck (fuse_fs.rs:99-101, 986, 2762-2860).

---

### 3.6 Send/receive stream (persisted interchange format, version 1)

This is a byte stream written to files and used by replication (sendrecv.rs:1-13; ctl/replication.rs:25-44).

It is **plaintext**: encryption is stripped on send and re-applied on receive. Internal xattrs (`engram.fek_id`, `engram.compression`) are never emitted (sendrecv.rs:613-615). A receiver MUST reject any `engram.*` xattr record (sendrecv.rs:935-945).

**Header** (sendrecv.rs:138-187):

| Off | Size | Type | Name | Validation |
|---|---|---|---|---|
| 0 | 8 | bytes | `magic` = `"ENGRMSND"` | MUST equal |
| 8 | 2 | u16 | `version` = 1 | MUST equal 1, else reject |
| 10 | 1 | u8 | `stream_type` | 1 = full, 2 = incremental; others rejected. It must match the receive call |
| 11 | 8 | u64 | `volume_id` | Informational |
| 19 | 2 | u16 | `snap_len` | — |
| 21 | snap_len | UTF-8 | `snap_name` | MUST be valid UTF-8 |
| … | 2 | u16 | `parent_len` | 0 for a full stream |
| … | parent_len | UTF-8 | `parent_name` | — |
| … | 8 | u64 | `timestamp` | ns since epoch |

**Records** are TLV: `type` u8, `len` u32, `payload[len]`, with `len ≤ 69,632` (65,536 + 4,096). Larger lengths MUST be rejected before allocating (sendrecv.rs:295-321).

| Type | Name | Payload |
|---|---|---|
| 0x01 | Mkdir | `inode_id` u64, `mode` u32, `uid` u32, `gid` u32, `name_len` u16, `name` |
| 0x02 | Mkfile | Same as Mkdir |
| 0x03 | Mksymlink | Mkdir fields, then `target_len` u16, `target` |
| 0x04 | DataChunk | `inode_id` u64, `offset` u64, `data_len` u32, `data` (≤ 64 KiB) |
| 0x06 | Xattr | `inode_id` u64, `name_len` u16, `name`, `value_len` u32, `value` |
| 0x07 | DirEntry | `parent_id` u64, `child_id` u64, `type` u8 (1 = file, 2 = dir, 3 = symlink), `name_len` u16, `name` |
| 0x08 | Delete | `parent_id` u64, `name_len` u16, `name`, `type` u8. Incremental streams only |
| 0x09 | ModifyStart | `inode_id` u64, `new_size` u64. Incremental streams only |
| 0x0A | SetAttrs | `inode_id` u64, `modified` u64, `accessed` u64, `changed` u64 |
| 0xFF | Footer | 32-byte SHA-256 |

Source: sendrecv.rs:43-74, 322-456. Type 0x05 is unassigned, and readers MUST reject unknown types.

**Footer.** The hash is SHA-256 over every byte from offset 0 up to, but excluding, the footer record (sendrecv.rs:661-668). A receiver MUST compare it before accepting the stream (sendrecv.rs:876-886). I confirmed this on a generated stream.

A full stream MUST NOT contain 0x08 or 0x09 (sendrecv.rs:983-986). Receivers MUST refuse DirEntry records that would create a directory cycle (sendrecv.rs:403-435, 961-968).

---

### 3.7 Kernel driver behaviour on encrypted and snapshot images

The kernel driver implements no cryptography. It is read-only.

- **Mount-time refusal.** After looking up the requested volume in the catalog, the driver refuses it with `-EOPNOTSUPP` and the message "volume-wide encrypted — not readable by the kernel driver" if `encrypted ≠ 0 || encryption_mode == 1` (engram-driver/super.c:328-331). This refuses **every** encrypted mode, 0 through 4, per-file modes included, under a message that says "volume-wide".
  - A plaintext volume in a container with encrypted siblings mounts normally, because container metadata is plaintext.
  - A record with `encrypted = 0, mode = 1` is refused by the kernel but treated as plaintext by Rust (D-K4).
- **Per-inode refusal.** `readpage` refuses inodes with `ENGRAM_INODE_FLAG_ENCRYPTED` (0x04) or the compressed flag, returning `-EOPNOTSUPP` (engram-driver/inode.c:478-487). For catalog images this cannot be reached, because per-file-encrypted volumes are already refused at mount.
- **What the driver ignores.** It knows only modes 0–2 (engram-driver/engram_parse.h:235-238). Its VolumeRecord parser stops at `encryption_mode` and ignores `volume_uuid` and `vkb_mirror` as trailing bytes (engram-driver/engram_parse.h:211-256, 495-532). It does not parse the superblock CKB quad (engram-driver/engram.h:50-112).
- **Dead code.** A v1-only keybag parser with single-copy offsets exists but is never called (engram-driver/engram_parse.h:284-318, 574-593).
- **No snapshot support.** The record parser exists but is unused and lacks `locked` (engram-driver/engram_parse.h:258-282, 535-572). The driver cannot mount snapshots.

---

### 3.8 Summary of MUSTs for an independent implementation

1. Encryption class is decided by the owning structure as in §3.1.3, never by block position.
2. XTS tweak = the physical address the block is stored at, as a u128 LE, with a 4096-byte data unit.
3. Keybags (v1, VKB, CKB) are always plaintext. Readers choose copies by highest generation (v2) or first valid CRC (v1).
4. Enforce the KDF ceilings before running the KDF.
5. Check the `vek_id` receipt, the volume-uuid match and the CKB watermark at unlock.
6. Writer ordering: VKB pair → barrier → CKB pair → barrier → checkpoint.
7. Snapshots contribute exactly one refcount per reachable block. Snapshot trees use the key of the volume named by `volume_id`. The catalog is plaintext, with legacy ciphertext tolerated on read.
8. Send streams are version 1, plaintext and SHA-256-footed; `engram.*` xattrs are rejected.

---

### 3.9 Discrepancies

**Rust internal (code vs. code, or code vs. its own comments)**

| ID | Issue | Evidence |
|---|---|---|
| D-R1 | The v1 keybag struct doc says `encrypted_vek` is "AES-256-XTS encrypted"; it is XOR | crypto.rs:157 vs crypto.rs:196-198, 481-487 |
| D-R2 | The module header says "no container keybag, no per-file keys" and "checkpoint ring (blocks 1..64)". Both exist, and mkfs writes the ring at blocks 0..63 (an image showed slot 5 at block 5 with block 0 empty) | crypto.rs:25, 31 vs fuse_fs.rs:3208; crypto.rs:1073-1174 |
| D-R3 | `migrate` and `volume create --passphrase` add 8l structures without raising `sub_version` (`checkpoint_commit` never touches it). A migrated image can be v2 at sub_version < 12 | main.rs:2841-2982; checkpoint.rs (no `sub_version`); only main.rs:1524 sets it |
| D-R4 | CKB update discipline is inconsistent: create, delete and migrate use a fresh pair ("never over the old one"), while rekey and slot operations overwrite in place | fuse_fs.rs:4383-4395 vs main.rs:2800-2803; ctl/key.rs:639-643 |
| D-R5 | The flush doc says "blocks at addr ≥ encrypt_start are encrypted"; the actual decision is by key class | block.rs:796-797 vs block.rs:211-215, 840-865 |
| D-R6 | Mode 4 is half-implemented. New-file encryption and receive re-encryption check only `mode == 2`; `rescue` and the plaintext-volume guard exclude only mode 2 | fuse_fs.rs:1569; sendrecv.rs:872, 1159; rescue.rs:1000; fuse_fs.rs:4235 vs volume.rs:195-197 |
| D-R7 | Modes ≥ 5 are silently treated as v2 volume-wide | fuse_fs.rs:3348; volume.rs:196 |
| D-R8 | `encrypted ≠ 0 && keybag_block == 0` is treated as unencrypted by unlock and rekey, but as volume-wide by `is_volume_wide_encrypted` and `load_volume` | fuse_fs.rs:3344; main.rs:2651 vs volume.rs:195-197; fuse_fs.rs:3637-3652 |
| D-R9 | The CKB entry's `vek_id` is checked only at header import, never at unlock | ctl/key.rs:1114-1121 vs fuse_fs.rs:3536-3556 |
| D-R10 | VKB `slot_count`/`copy_index` and CKB `entry_count`/`copy_index` are written but never validated; reserved bytes are never checked | crypto.rs:981-982, 1257-1260 vs 1002-1048, 1275-1318 |
| D-R11 | `next_ckb` is followed for pinning, with a mirror convention of `next_ckb + 1` that is not written anywhere, but it is ignored by unlock and never produced | checkpoint.rs:547-552 vs fuse_fs.rs:3427-3456, 4264-4274 |
| D-R12 | Volume delete frees the keybag blocks only for mode ≥ 3, so a deleted v1 volume's keybag block leaks until fsck | fuse_fs.rs:4662-4669 |
| D-R13 | The key-ring docs say "one entry today" and "Stage 5 adds Clear and PerFile". In practice `add_volume_key` is used by `volume create`, and there is no Clear or PerFile policy | block.rs:128-131, 146 vs fuse_fs.rs:4306-4340 |
| D-R14 | The snapshot module claims "Near-zero cost to create", but creation is O(referenced blocks) refcount increments | snapshot.rs:3 vs snapshot.rs:368-369, 415-555 |
| D-R15 | Exclusive-space accounting always walks on key slot 1, so it is wrong for an encrypted volume unlocked on another slot | snapshot.rs:725-728 |
| D-R16 | Offline `snapshot create` on an encrypted volume has no passphrase option and fails. I observed "fletcher64 mismatch at block 75". Snapshots of encrypted volumes therefore come only from a mount | main.rs:1922-1938; reproduced |

**Rust vs. kernel C**

| ID | Issue | Evidence |
|---|---|---|
| D-K1 | The kernel knows modes 0–2 only; Rust defines 0–4 | engram-driver/engram_parse.h:235-238 vs volume.rs:169-173 |
| D-K2 | The kernel's VolumeRecord layout ends at `encryption_mode` ("100 + name_len, full v8g"); Rust appends `volume_uuid` and `vkb_mirror` (116 + name_len) | engram-driver/engram_parse.h:211-231 vs volume.rs:217-243 |
| D-K3 | The kernel refuses mode 2 (per-file) with a "volume-wide encrypted" message | engram-driver/super.c:328-331 vs volume.rs:187-197 |
| D-K4 | The kernel refuses `encrypted = 0, mode = 1`; Rust treats it as plaintext | engram-driver/super.c:328 vs fuse_fs.rs:3344 |
| D-K5 | The kernel's keybag parser is v1-only, single-copy and unused, with no VKB or CKB support | engram-driver/engram_parse.h:284-318, 574-593 vs crypto.rs:173, 903-1319 |
| D-K6 | The kernel's snapshot record lacks `locked`, and snapshots are unsupported | engram-driver/engram_parse.h:258-282 vs snapshot.rs:190-199, 274-276 |
| D-K7 | The kernel does not read the superblock CKB quad (472..500) | engram-driver/engram.h:50-112 vs superblock.rs:75-80 |

**Rust vs. documents**

| ID | Document claim | Code reality |
|---|---|---|
| D-D1 | docs/SECURITY.md:240-259 (§3.9): the keybag has "no checksum of its own"; "nothing binds a keybag to its volume"; it sits "immediately below encrypt_start" | v1 now has three CRC'd copies (crypto.rs:365-405). v2 binds through `volume_uuid`, `vek_id` and the watermark (fuse_fs.rs:3530-3553). v2 keybags are pool blocks above the frontier (fuse_fs.rs:3128-3138) |
| D-D2 | docs/SECURITY.md:300-301: in mode 1 the checksum tree is XTS-encrypted | The checksum and refcount trees are `.plain()` (allocator.rs:260, 665) |
| D-D3 | docs/SECURITY.md:53-57: blocks at or above `encrypt_start` are encrypted, and below it is plaintext | Class is per structure; container metadata above the boundary is plaintext (block.rs:111-115, 211-215) |
| D-D4 | docs/SECURITY.md:127-131: the CKB "can be rebuilt keylessly from the records" | No keyless rebuild exists. Only a credentialed slot mutation re-creates a missing entry (ctl/key.rs:619-631) |
| D-D5 | docs/SECURITY.md:31-32, 247-250 list only the v1 ceilings (4 GiB / 64 / 64) and a random stored salt | v2 ceilings are 1 GiB / 16 / 16 (crypto.rs:583-585), and the v2 salt is derived, not stored (crypto.rs:737-748) |
| D-D6 | docs/ENGRAMCTL-SPEC.md:367-369: `key rekey` follows the v1 path only | There is a v2 branch (ctl/key.rs:516-559; main.rs:2658-2661) |
| D-D7 | docs/ENGRAMCTL-SPEC.md:654-656: the VolumeRecord field list omits `volume_uuid` and `vkb_mirror` | volume.rs:174-180 |
| D-D8 | docs/ENGRAMCTL.md:13, 213, 536, 979 say sub-version "8h"; docs/ENGRAMCTL-SPEC.md:554, 812 say "8g" | `CURRENT_SUB_VERSION = 12` ("8l") (superblock.rs:34) |
| D-D9 | Code comments tag fields "v8+", "v8b+", "v8l+" (volume.rs:145-149), while "Sprint 8b" elsewhere means the integrity layer (checksum.rs:4; CHANGELOG.md:202) | Only "8k" and "8l" map unambiguously to sub_version 11 and 12 |
| D-D10 | DESIGN.md:62: encryption is "Deferred" | Implemented (§3.1–3.4) |
| D-D11 | CONTRACT.md:83: snapshot creation is "near-zero cost"; CONTRACT.md:85: "no auto-expiry unless configured" | O(n) refcount walk (snapshot.rs:368-369). The mount prunes auto-snapshots by default, maximum 10 (fuse_fs.rs:99-101, 2857) |
| D-D12 | docs/SECURITY.md:2.1 says four physical copies of a volume keybag | Matches: 2 blocks × 2 in-block copies (crypto.rs:907-909). Listed only to confirm agreement |
---

## Discrepancies (summary)

The full lists, each with file:line on both sides, are Part 1 §8 (33 items), Part 2 §2.10 (27 items) and Part 3 §3.9 (D-R1..16, D-K1..7, D-D1..12). These are the ones an implementer or the kernel driver is most likely to trip on:

| # | Area | Rust HEAD (normative) | Kernel C (`engram-driver`) | Docs / comments |
|---|---|---|---|---|
| S1 | Data checksums | Out-of-band container checksum tree at sb@460; **no** in-block footer | `engram_parse.h:320-327` says "CRC32C footer at 4092"; the tree is never read, so rotted blocks are served | CHANGELOG, SPRINT8b/10 handoffs describe the footer; `cow.rs:84-85` and `integrity.rs:35-62` are dead remnants |
| S2 | Inode header | v4 = 80 fixed + CRC @80 (extents @84), marker 0xCC @10; v3 = 80 (extents @80) | Requires len ≥ 84 and reads extents at @84, so v3 is rejected or shifted | `inode.rs:133-134` says "3200 + 72 fixed" |
| S3 | B-tree entry bound | Writers stop at 4064 (V2) / 4088 (V1); the reader bounds at 4096 (`btree.rs:429-466`) | Bounds at 4088 for V2 too | The spec requires 4064/4088 |
| S4 | Node identity | oid/xid checked only on omap-routed trees; physical trees and `node_type` are never checked | Never checks the trailer | `btree.rs:89-92` claims the type prevents misreads |
| S5 | Superblock tail | @460 checksum_tree_root, @468 bitmap_crc32c, @472..500 CKB quad; sub_version 12 ("8l") | Parses none of these | `superblock.rs:31` lists sub_versions only up to "8i"; ENGRAMCTL docs say "8h"/"8g" |
| S6 | Empty-tree sentinel | 0 **and** u64::MAX both mean absent (fresh images store u64::MAX for refcount/checksum roots) | Only 0 | — |
| S7 | Max B-tree depth | 64 | 32 | — |
| S8 | VolumeRecord | 116+N bytes, groups A–D optional; modes 0–4 | Group A mandatory, groups B/C read separately, modes 0–2, stops at mode ("100+N") | ENGRAMCTL-SPEC omits uuid/vkb_mirror |
| S9 | Encrypted volumes | Modes 1–4 | Refuses every encrypted mode with a "volume-wide" message; also refuses `encrypted=0, mode=1`, which Rust treats as plaintext | SECURITY.md describes v1-era keybag facts (no CRC, no binding) that v2 fixed |
| S10 | Overflow chain | Walks to next==0, ignores total_count, per-block count ≤ 254 | Trusts total_count, truncates count > 254 silently | — |
| S11 | Checkpoint slots | Highest valid seq; tie goes to the canonical slot (seq mod 64); root-CRC cross-check | Highest seq, lowest slot wins ties, no root-CRC check | CHANGELOG_v0.6 describes a dual-slot CRC32 design; `superblock.rs:3` says "block 0" |
| S12 | Snapshot record | 2+N+64 bytes including `locked` (8th u64) | Parser lacks `locked`; snapshots are unsupported | CONTRACT says creation is "near-zero cost"; it is O(blocks) |
| S13 | Compression cap | 252 chunks (16,515,072 B), because the table must fit one V1 xattr entry | Refuses compressed inodes | `compress.rs:355-362` claims 268 MB |
| S14 | Xattr value max | ≤ 65535 on disk, about 4072 − name in practice | — | `xattr.rs:23` says 65536 |
| S15 | sub_version on migrate | v2 structures can appear at sub_version < 12 (migrate and volume create do not bump it) | — | — |


**Writer hazards seen while writing this spec** (not format changes): a directory insert that fails on an oversized name damages the directory tree (Part 2 §2.9); offline `snapshot create` on an encrypted volume fails (D-R16); mode ≥ 5 is silently treated as v2 volume-wide (D-R7).

---

## Errata and clarifications from the clean-room checker (normative; they override the text above)

Section numbers: "P1 §x" means Part 1, "P2 §2.x" Part 2, "P3 §3.x" Part 3. Numbers repeat across parts, so always cite the part.

- **E1 (P3 §3.5.3, P1 §5.1): snapshot refcounts are per reference, not per distinct block.** Creating a snapshot adds +1 to a block's refcount for **each** reference reachable from the snapshot's frozen state. A block shared by k extents of the live volume (a reflink) gains k. Observed: on fresh.img, hello.txt and its clone share block 76, which has rc 4 after one snapshot (2 live refs + 2). Deletion removes the same per-reference amounts.
- **E2 (P1 §3.3/§3.4/§4.1): a fallback slot's `bitmap_crc32c` describes a bitmap that has since been overwritten (confirmed by execution).** The bitmap is one region, overwritten in place during each commit, before the new slot is written. After a reader falls back from slot N to slot N-1, that slot's `bitmap_crc32c` usually no longer matches the bitmap on disk. Normative rules:
  1. A reader MUST NOT treat this mismatch by itself as corruption of the checkpoint's trees. The on-disk bitmap is a **superset** of what N-1 needs: frees are deferred past the commit (P1 §3.4), so no block that N-1 references can have been cleared. Observed: 0 referenced-but-free blocks at every crash point of a 26- and a 29-write commit sweep, and after manual tears of the newest slot.
  2. A writer MUST NOT allocate from a bitmap whose digest does not match the selected checkpoint until the bitmap has been rebuilt from reachability. Rust enforces this on its gated read-write entry points (`require_trusted_bitmap`, `fuse_fs.rs:3851`: mount RW, populate, volume create/delete, compress, decompress). They refuse with "bitmap does not match the committed checkpoint … run fsck --repair". The offline commands that open through `main.rs open_image` (clone, etc.) are **not** gated. Thanks to rule 1 they only leak blocks (orphans), and their commit records a fresh digest.
  3. A repair tool MUST rebuild the bitmap and commit a new checkpoint (and so a fresh `bitmap_crc32c`) whenever the digest is stale, **even if the reachability check finds nothing else wrong**. Rust does not do this today: when fsck finds the fallback clean, `fsck --repair` commits nothing, the digest stays stale and every gated entry point stays refused. This is a known open bug.
  4. A read-only reader MAY ignore the stale digest. The leaked blocks appear as orphans.
- **E3 (P2 §2.1.2) `used_blocks`:** counts **distinct** physical data blocks owned by the volume. Reflink clones add nothing. A compressed file counts only its stored chunk blocks. Snapshots do not count. B-tree, omap and overflow blocks are excluded. Observed on all three images.
- **E4 (P1 §4.2) `free_count` of the last CIB chunk:** bitmap bits at or above `block_count` are **not** free and MUST NOT be counted. Observed: 4012 = 4096 − 84.
- **E5 (P2 §2.6.2) `uncompressed_size` row:** replace the garbled rule with: "MUST satisfy `chunk_count == ceil(uncompressed_size / 65536)`; SHOULD equal `inode.size`".
- **E6 (P3 §3.5.1 vs P1 §6.3) snapshot catalog nodes:** these are untyped **V1** nodes in current images, so the trailer identity and staleness checks can never apply to them, just as for xattr trees (P2 §2.10 #15). "omap-routed, always-CoW" describes how the writer behaves; it gives no on-disk protection.
- **E7 (P1 §6.3) node xid freshness:** the spec defines no relation between a node's xid and the selected checkpoint seq, and readers MUST NOT impose one. One-shot commands commit more than one slot. Observed: xids 6 and 8 under seq 9.
- **E8 (P1 §1.1 vs the catalog roots):** for `volume_catalog_root`, `snapshot_catalog_root` and `container_omap_root`, u64::MAX is **not** defined. Only 0 means absent there. A reader SHOULD reject u64::MAX in those fields. The "0 or u64::MAX" sentinel applies to the refcount and checksum tree roots.
- **E9 (P1 §2.1) label ranges:** all byte ranges in the superblock table are half-open `[start, end)` unless a row says "inclusive".
- **E10 (P3 §3.5.2) partial optional fields:** as with VolumeRecord groups, an optional u64 (`volume_id`, `locked`) is read only if all 8 bytes are present; otherwise the default applies.
- **E11 (P2 §2.1.1) superblock legacy mirror fields:** on catalog images, `volume_root`, `next_inode_id`, `used_blocks`, `omap_root`, `next_oid` and `omap_root_crc32c` in the superblock mirror whichever volume the last mounted session committed, not necessarily volume 1. Observed: after mounting volume `work`, they held `work`'s roots. Readers MUST ignore them on catalog images and MUST NOT report a mismatch with volume 1 as an error. Writers SHOULD keep them equal to volume 1 for older readers.
- **Not exercised by execution:** v3 inodes, the CAB (it needs more than 16 CIB blocks), raw (incompressible) chunks, and any encrypted image in the checker. Part 3 was verified separately by its own decoder.
