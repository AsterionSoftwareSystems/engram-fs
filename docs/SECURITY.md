# ENGRAM-fs — Encryption Threat Model

**Status:** assessment of the shipped implementation, as of sub-version `8l`.
**Scope:** the at-rest encryption in `src/crypto.rs`, `src/block.rs` and `src/cow.rs`.
**Audience:** operators deciding whether to put data on this filesystem.

> **This code has not been independently audited.** It is a hobby filesystem.
> Nothing below should be read as a claim that the implementation is free of
> ordinary bugs. It describes what the *design* provides even when the code is
> working exactly as intended.

---

## 1. The one-sentence version

ENGRAM-fs encryption provides **confidentiality only**. It hides file contents
from someone who reads the raw image. It does **not** detect or prevent
modification of the image, and in the recommended per-file mode it does not hide
filenames, directory structure, sizes, ownership or timestamps.

If your threat is *"someone steals the drive and reads it"* — this helps.
If your threat is *"someone can write to the storage and I keep mounting it"* —
this does not help, and the checksums will not tell you.

---

## 2. What is actually built

| Element | Construction | Authenticated? |
|---|---|---|
| Block encryption | AES-256-XTS, tweak = **physical block address**, sector = whole 4096-byte block | **No** |
| Key derivation | Argon2id, `t=3, m=64 MiB, p=4`, 32-byte random salt, `V0x13` | n/a |
| VEK wrapping (v1, modes 1/2) | **XOR** with the 64-byte Argon2 output | **No** |
| Passphrase check (v1) | `SHA-256(plaintext VEK)` stored beside the wrap | **No** (unkeyed) |
| VEK wrapping (v2, modes 3/4) | **AES-KW** (RFC 3394), credential → slot key → KEK → VEK | **Each hop, 2⁻⁶⁴** |
| Per-file keys | `FEK = SHA-512("engram-fek" ‖ VEK ‖ encryption_id)` | **No** |
| Metadata checksums | Fletcher-64 footer inside each metadata block | **No** (unkeyed) |
| Inode checksums | CRC32C over the 80-byte header | **No** (unkeyed) |
| Data checksums | CRC32C in an out-of-band B-tree, **sampled** (default 1 block in 64) | **No** (unkeyed) |
| Checkpoint ring | 64 slots, Fletcher-64, **never encrypted** | **No** (unkeyed) |

There is no MAC over **file or metadata blocks** in any mode. There is no nonce
and no generation counter for block encryption. There is no authenticated root
in the checkpoint.

AES-KW's integrity check (v2 only) covers **key material as it is stored**, not
the filesystem. It rejects a wrong credential, a tampered slot, or a wrapped
blob lifted from another volume — and nothing else. Every attack in section 3
is unaffected by it.

### Encryption modes, with very different exposure

- **`encryption_mode = 1` (volume-wide).** The VEK is installed in the
  `BlockDevice`; every block at or above `encrypt_start` (`keybag_block + 1`) is
  encrypted on the way to disk. Metadata above that boundary is therefore
  encrypted too. Below it — superblock, checkpoint ring, allocation bitmap, CIB,
  refcount tree, volume catalog, keybag — is plaintext. `fsck` and `scrub`
  **require the passphrase** for these images: a verdict reached without the
  volume's own trees would be a verdict about half the image. `scrub` also runs
  **with no credential at all** against the recorded data checksums, which cover
  the bytes as stored (ciphertext), so rot is detectable on an image nobody can
  unlock — what a keyless pass cannot do is say which file owns a bad block.
- **`encryption_mode = 2` (per-file, the mode the project steers you toward).**
  No device-level encryption at all. Encryption happens at the Volume layer on
  file data only. **All filesystem metadata is plaintext on disk**: inodes,
  extent lists, directory entries, xattr names *and values*, B-tree nodes, the
  bitmap, the checksum tree, and the volume catalog.

- **`encryption_mode = 3` (volume-wide, v2 keybag)** and **`= 4` (per-file, v2
  keybag).** What each mode ENCRYPTS is unchanged from 1 and 2 respectively —
  the v2 number changes only how the key is stored and unlocked. See §2.1.

Most of what follows is worse in the per-file modes (2 and 4), and those are the
modes whose metadata is entirely readable. That trade-off should be explicit to
anyone choosing a mode.

---

## 2.1 The v2 key hierarchy (modes 3 and 4, sub-version 8l)

**Read this first if you are choosing between one image and several.**

> **Volumes inside one container are NOT isolated from each other.** A credential
> that opens a volume yields that volume's key and nothing more — but a volume is
> an administrative boundary (quota, snapshots, namespace), never a security
> one, and every volume shares one allocator, one free-space pool, one checkpoint
> ring and one mount lock. **If two parties must not read each other's data, give
> them two images.**

What v2 changes, and it is worth having:

```
credential ──► slot key ──► KEK ──► VEK ──► blocks
              (Argon2id)   (AES-KW)  (AES-KW)
```

- **One random VEK per volume**, never derived from anything, never rotated.
  The same passphrase across two volumes yields **different** VEKs: the volume's
  random uuid is an input to the slot salt, so the separation holds at the
  derivation layer rather than by salt luck.
- **One KEK per keyslot**, random, never derived from the credential. This is
  what makes revocation real: removing slot *i* destroys the only blob KEK_i can
  open, with no other credential present.
- **Eight keyslots per volume** (LUKS-shaped): several credentials can open one
  volume, and changing one re-wraps the VEK without re-encrypting a byte.
- **AES-KW replaces the XOR wrap** and, with it, the `SHA-256(VEK)` passphrase
  check — which was a **credential-free VEK-equality oracle across volumes**.
  Two hops, each rejecting at 2⁻⁶⁴, indistinguishably (a wrong credential and a
  tampered slot look identical, by design).

What v2 does **not** change:

- **It buys key-material separation and blast radius, not integrity.** Before:
  one weak passphrase compromised the container. After: it compromises one
  volume. Nothing else in section 3 moves.
- **The catalog → identity → key chain is unauthenticated and cannot be
  authenticated here.** The volume catalog must stay readable with no credential
  (the mount enumerates volumes before it can unlock any), and every digest over
  it terminates in an unkeyed CRC32C inside an unkeyed Fletcher-64. An attacker
  who can WRITE can consistently relabel a volume record — uuid, keybag pointer
  and all — so the mount applies volume B's key to volume A's tree. The `vek_id`
  receipt catches the naive one-field edit, not the consistent one. Retargeting
  goes from a one-field edit to a four-field edit; it does not become impossible.
- **Keybags are plaintext by design**, so slot count, kind, label and KDF
  parameters are readable with no credential. Do not put anything sensitive in a
  slot label.
- **Losing both copies of a volume keybag destroys that volume's VEK
  permanently.** The data is intact and unreadable forever. There are four
  physical copies (primary + mirror, two in-block copies each) and the container
  keybag can be rebuilt keylessly from the records — but nothing reconstructs a
  VEK whose every wrap is gone. **Back up the image, not just the passphrase.**
- One honest crash caveat: a crash after a rekey's keybag barrier but before the
  checkpoint slot write can leave the **new** passphrase in effect although rekey
  reported failure — never the reverse. `fsck` names exactly that state.

---

## 3. What an attacker with raw image access can do TODAY

Assume the attacker can read **and write** the image file or block device, and
that you subsequently mount it. They do **not** have the passphrase.

### 3.1 Reordering a file's contents — YES (mode 2)

The naive attack — moving a ciphertext block to a different address — does *not*
work: the XTS tweak is the physical address, so relocated ciphertext decrypts to
garbage. That is the one thing the address-tweak buys.

It is also irrelevant, because the attacker does not need to move the ciphertext.
In mode 2 the **extent list is plaintext**. Permuting the extent entries changes
which logical offset each physical block serves while leaving every physical
address — and therefore every tweak — untouched. Every block still decrypts
correctly, to the wrong place in the file. Arbitrary reordering of a file's
plaintext, at block granularity, with no detectable trace.

### 3.2 Replaying an old block at the same address — YES

Encryption is deterministic: no nonce, no generation counter. The same plaintext
at the same address always produces the same ciphertext. An attacker holding an
earlier copy of the image can write back any block **at its original address**
and it decrypts cleanly to the old contents. Version rollback at block
granularity.

The out-of-band CRC32C would catch this for the ~1.5% of blocks that are sampled
— except the checksum tree is plaintext in mode 2, so the attacker replays the
matching tree entry too. See §4.

### 3.3 Whole-filesystem rollback — YES, without even needing an old copy

The superblock and the 64-slot checkpoint ring are **never encrypted** and are
protected only by Fletcher-64, an unkeyed public checksum the attacker can
recompute. Up to 64 previous checkpoints are sitting in the image itself. An
attacker can bump the sequence number of an older slot, re-stamp its Fletcher-64,
and the mount path will select it as the newest valid checkpoint.

How clean the result is depends on how much has been recycled: copy-on-write
frees old metadata blocks, so a *recent* checkpoint typically rolls back cleanly
while a distant one degrades into corruption. An attacker holding a full earlier
copy of the image gets a perfect, entirely consistent rollback with no
degradation at all.

This is the single most powerful attack in this document, and neither encryption
mode affects it.

### 3.4 Splicing extents between files — YES, and not just clones

Reflink clones deliberately share a FEK: the clone copies the source's
`engram.fek_id` so both derive the same key and can read the shared ciphertext.
The sharing relationship is stored in a **plaintext, unauthenticated xattr**.

So the attacker chooses who shares a key. They can copy file A's `encryption_id`
onto file B, then graft A's extents into B's extent list. Because the physical
addresses are unchanged, those blocks decrypt correctly under the now-shared FEK.
B's own former blocks become garbage, but the grafted content reads perfectly.
The practical statement: **an attacker can make any encrypted file's contents
appear at any path they choose.** "Only clones share a key" is a property of the
*writer*, not of the format.

### 3.5 Truncation — YES

In mode 2, dropping extents and lowering `size` in the plaintext inode is a
direct edit. Silent, no trace.

### 3.6 Metadata forgery — YES in mode 2, mostly NO in mode 1

Mode 2: metadata is plaintext, so everything is forgeable — permissions, uid/gid,
timestamps, filenames, directory topology, xattrs, link counts, the free-space
bitmap. The Fletcher-64 and inode CRC32C are unkeyed and recomputed by the
attacker along with the forgery.

Mode 1: metadata above `encrypt_start` is XTS-encrypted, and the attacker cannot
*author* meaningful ciphertext without the key. What they can still do is
**replay** whole encrypted metadata blocks at their own addresses from an earlier
image copy, and **destroy** metadata at 16-byte granularity (see §3.7). Container
metadata below `encrypt_start` — including the volume catalog — is plaintext and
forgeable in both modes.

### 3.7 Targeted destruction at 16-byte granularity — YES

XTS is not bit-flip malleable like CTR: a modified ciphertext unit decrypts to
unpredictable garbage rather than to attacker-chosen plaintext. But the damage is
*confined* to the 16-byte units touched; the rest of the block decrypts normally.
Against a file whose layout the attacker knows, this is a precise "destroy
exactly these 16 bytes and nothing else" primitive. Destructive, not forgery.

### 3.8 Downgrading a volume or file to plaintext — YES

`VolumeRecord.encrypted` and `VolumeRecord.encryption_mode` live in the volume
catalog, which is plaintext in both modes. Clearing the `encrypted` flag makes
`unlock_volume()` return without installing a key. Existing data then reads as
garbage — loud, and the user would notice — but **data written after that point
goes to disk in the clear**. The same applies per-file by clearing an inode's
encrypted flag or deleting its `engram.fek_id` xattr.

Nothing in the format records "this volume must be encrypted", so there is no
signal that a downgrade happened other than the resulting garbage.

### 3.9 Keybag tampering — DoS, and worse on a fresh volume

The keybag block is plaintext (it sits at `keybag_block`, immediately *below*
`encrypt_start`) and is covered by no checksum or MAC of its own.

- **Flipping bits in the wrapped VEK**: the XOR wrap is bit-for-bit malleable, so
  this flips the same bits in the VEK — but `verify_hash` then fails and unlock
  returns `InvalidPassphrase`. Denial of service, not silent key corruption. This
  is the one place the unkeyed hash does real work.
- **Corrupting the Argon2 parameters**: these are fed to the KDF *before*
  `verify_hash` can say anything, so a flipped bit used to request terabytes of
  memory or hang forever. **Now bounded** (≤4 GiB, ≤64 passes, ≤64 lanes, all
  non-zero) — a hardening fix already landed. The parameters remain
  unauthenticated; the bounds just make the failure a clean error.
- **Substituting a whole keybag**: nothing binds a keybag to its volume. An
  attacker can install a keybag they created. Your passphrase then fails (DoS).
  But on a **freshly provisioned or mostly-empty volume**, the victim may simply
  accept the "new" passphrase prompt and proceed — and every byte written from
  then on is encrypted under a key the attacker generated. This is the classic
  consequence of unauthenticated key wrapping and the strongest confidentiality
  break available without the passphrase.
- **Repointing `record.keybag_block`**: plaintext catalog field, same outcomes.

### 3.10 Offline passphrase cracking — YES (inherent, but note the cost)

`verify_hash = SHA-256(VEK)` gives an offline attacker an exact oracle: for each
candidate passphrase, run Argon2id, XOR, SHA-256, compare. Any passphrase-wrapped
key has an equivalent oracle, so this is not a design defect — but it means **the
passphrase is the entire security boundary.** The cost per guess is one Argon2id
at `t=3, m=64 MiB, p=4`, which is a reasonable but not extraordinary work factor.
A weak or reused passphrase is fully equivalent to no encryption. Use a
high-entropy passphrase.

A secondary point: because the verifier is a hash of the key rather than a MAC
over the keybag, a VEK recovered from memory, swap or a core dump can be
confirmed against — and linked to — a specific image.

---

## 4. What the checksum tree actually buys

Be precise about this, because "we have checksums" is routinely mistaken for
tamper-evidence.

The checksum layers are:
- **Fletcher-64**, 8 bytes at the end of every metadata block and extent overflow
  block, *inside the block it protects*.
- **CRC32C** over each inode's 80-byte header, *inside the inode*.
- **CRC32C** over data blocks, stored **out-of-band** in a B-tree keyed by
  physical address (rooted at `sb.checksum_tree_root`), and **sampled**: by
  default only blocks where `addr % 64 == 0`, about 1.5% of data.

All three are **unkeyed public functions**. Whoever can forge the bytes can
forge the checksum. Against an adversary they are worth essentially nothing.

What they *do* buy, and it is genuinely valuable, is **detection of accidental
corruption**: bit rot, a failing drive, a torn write, a misdirected write, a bug
in this filesystem. The out-of-band placement of the data checksum tree is the
right design — a checksum inside the block it protects cannot detect a lost or
misdirected write of that whole block, which is exactly why the data checksums
were moved out of band. That is a real integrity win against hardware.

The one narrow adversarial benefit: in **mode 1**, the checksum tree is itself
XTS-encrypted, so an attacker cannot rewrite a tree entry to match forged
ciphertext. Tampering with a *sampled* data block would then be caught. Do not
lean on this — it covers ~1.5% of blocks, only surfaces when a scrub runs, and is
bypassed entirely by the checkpoint rollback in §3.3, which restores a
self-consistent old tree along with the old data.

**Summary: the checksum tree is an error-detection mechanism against disks, not
an integrity mechanism against people.**

---

## 5. What an attacker CANNOT do

Stated plainly, because the confidentiality property is real and worth having.

- **Recover plaintext without the passphrase.** AES-256-XTS with a 512-bit key
  has no known practical break. Reading a stolen image yields nothing about file
  *contents*.
- **Produce ciphertext that decrypts to a plaintext of their choosing.** Without
  the key, every edit lands as unpredictable garbage. Every attack in §3 is
  *rearrangement, replay, deletion or destruction of existing ciphertext* — never
  authorship of new content. This is a meaningful limit: an attacker cannot write
  a chosen line into your encrypted config file. They can only replay a block
  that already held one, or destroy it.
- **Recover the VEK from the keybag** without the passphrase, beyond brute force
  at the Argon2 work factor (§3.10).
- **Learn the FEK of a file they cannot already decrypt.** FEK derivation is a
  one-way SHA-512 over the VEK; knowing the plaintext `encryption_id` is useless
  on its own.
- **Distinguish file contents from the ciphertext** beyond the equality leakage
  noted below.

**Leakage that remains even in mode 1:** deterministic encryption means an
attacker comparing two snapshots of the image sees exactly which blocks changed,
which blocks are byte-identical to each other, and when a block reverts to a
previously observed value. Access and modification patterns leak even when
contents do not.

**Leakage in mode 2 that most operators will not expect:** filenames, full
directory structure, file sizes, timestamps, uid/gid, permissions, xattr names
and xattr values are all stored in the clear. Only file data is encrypted. For
many datasets the filenames *are* the sensitive information.

---

## 6. The design that would close the gap

None of this is implemented. Each entry lists the on-disk format cost, because
that is what makes these expensive.

### 6.1 AEAD per block

Replace AES-256-XTS with AES-256-GCM or XChaCha20-Poly1305, with a per-block
authentication tag and AAD binding the ciphertext to its location and version.

**The hard constraint that shapes this:** copy-on-write and reflink mean one
physical block is legitimately shared by many `(inode, logical offset)` pairs.
AAD therefore **cannot** include the inode or the logical offset without breaking
sharing — which is precisely why the current design settled for an address-only
tweak. The workable AAD is `(volume_id, physical_addr, generation)`, where
`generation` is a per-block counter bumped on every rewrite. The `(inode, offset)`
binding — the thing that stops §3.1 and §3.4 — has to come from authenticating
the **metadata tree** instead, not from the data block's AAD.

**Format cost:** 16-byte tag + 12-byte nonce per 4096-byte block.
- Store inline → usable payload drops to 4068 bytes, breaking the "one block is
  one block" assumption that pervades this codebase. Very invasive.
- Store out-of-band in a tag tree keyed by address, mirroring the existing
  checksum tree → ~1 tag block per 146 data blocks, **≈0.7% space**, and one
  extra tree lookup per I/O. This is the right shape: the checksum tree already
  proves the pattern works.
- The nonce can be derived from `(addr, generation)` rather than stored, halving
  the cost — but only if `generation` is itself authenticated (see §6.3).

### 6.2 Authenticated keybag — cheap, self-contained, do this first

Derive **two** subkeys from the Argon2 output (a wrap key and a MAC key), encrypt
the VEK properly, and HMAC the **entire serialized keybag** — version, salt, and
Argon2 parameters included. Verify the tag before touching any field.

This closes §3.9 in full (substitution, parameter tampering, and malleability all
become tag failures) and folds the passphrase check into the tag, so
`verify_hash` disappears along with the §3.10 key-confirmation oracle.

**Format cost:** +16-byte tag, −32-byte `verify_hash` = **net −16 bytes.** The
keybag shrinks from 141 to 125 bytes, still trivially inside one block. No other
structure changes. This is the highest value-per-byte change available and the
only one that does not touch the data path — it is a contained piece of work, not
a redesign, and it is the recommended next step.

### 6.3 Merkle root in the checkpoint

Extend the out-of-band checksum tree into a hash tree covering **all** metadata
and data (sampling must go to 1 — full coverage), store the tree root in the
superblock, and MAC each checkpoint slot — root, sequence number and all — with a
key derived from the VEK. Refuse to mount a checkpoint whose sequence number is
lower than the highest one seen.

This is what kills §3.1, §3.2, §3.3, §3.4, §3.5 and §3.6 together: the metadata
tree becomes authenticated, so a forged extent list, a spliced xattr, a truncated
inode or a replayed block all fail at the root.

**Format cost:** 32-byte root + 32-byte tag in the superblock (there is padding
available). The expensive part is full checksum coverage: 4 bytes → 32 bytes per
block, every block, ≈**0.8% space** plus the tree nodes and the write
amplification of updating a hash tree on every write.

**Honest limitation:** a MAC over the checkpoint prevents an attacker from
*forging* a rollback, but a single self-contained image cannot prevent an attacker
from *presenting an older, validly-signed image in its entirety*. True
anti-rollback requires a monotonic counter held outside the image — a TPM, secure
element, or a trusted server. Any design here should say so rather than imply
rollback is fully solved.

---

## 7. Statement of suitability

### Appropriate for

- **Loss and theft of the medium.** A laptop, a USB stick, a decommissioned
  drive. The attacker gets the device once, offline, and never gives it back.
  This is the scenario the design actually covers, and it covers it adequately
  *provided the passphrase has real entropy*.
- **Disposal.** Confidentiality of data on hardware leaving your control.
- **Casual or opportunistic access** to an image file at rest.
- Situations where **integrity is not part of the threat model** and, in mode 2,
  where **filenames and structure are not sensitive**.

### NOT appropriate for

- **Storage you do not control but keep using.** Cloud block devices, shared
  SANs, untrusted hosting, any "evil maid" scenario. The attacker can write, you
  re-mount, and every attack in §3 is available with no detection.
- **Anything where integrity or authenticity matters.** There is no
  authentication. A successful decrypt is not evidence of anything.
- **Anything where tamper-evidence is a requirement.** The checksums will not
  tell you (§4). Neither will `fsck` — it verifies structural consistency, and a
  competent attacker leaves the structure consistent.
- **Multi-tenant or shared-image use.** One VEK per volume, per-file keys all
  derived from it, no per-user separation, no revocation.
- **Regulatory contexts requiring authenticated encryption** (AEAD mandates,
  FIPS-validated modules). Unkeyed XOR wrapping and un-authenticated XTS will not
  satisfy these.
- **Hiding metadata**, in mode 2 — filenames, sizes and structure are plaintext.
- **A replacement for `dm-crypt`/LUKS, `fscrypt`, or LUKS + `dm-verity`.** Those
  are audited, maintained, and — in the `dm-verity` case — actually
  authenticated. If you need at-rest encryption on Linux for anything real, use
  them. Layer ENGRAM-fs *on top of* dm-crypt if you want to use this filesystem;
  do not rely on its own encryption instead.

### Two operational facts that surprise people

- **`rekey` is not revocation.** Changing the passphrase re-wraps the same VEK;
  it does not re-encrypt data. Anyone who learned the old passphrase and kept a
  copy of the image retains access to everything — including data written *after*
  the rekey. Revocation requires a new VEK and a full re-encrypt, which this
  filesystem cannot do.

  In v2 (modes 3/4) removing a keyslot IS a real revocation of that credential —
  its KEK is random and per-slot, so destroying the slot destroys the only blob
  that KEK opens. It still does not revoke a **copy of the image** taken while
  the credential worked: the VEK is unchanged and that copy stays readable.
- **`fsck` and `scrub` require the passphrase** on volume-wide images (modes 1
  and 3). Verification works — it did not, until sub-version 8k — but a verdict
  needs the volume's own trees, so it needs the key. `scrub` alone also runs
  keyless against the recorded checksums (§2). The mode with better metadata
  confidentiality is now checkable; it just is not checkable *blind*.

---

## 8. Related hardening already landed

- Argon2 parameters read from the keybag are bounded before use (§3.9), turning
  a hang or a terabyte allocation request into `MalformedKeybag`.
- `Vek` no longer derives `Debug` — a stray `{:?}` in a log line or panic message
  would otherwise print the volume key. It now renders as `Vek([redacted; 64])`.
- `Vek` zeroizes its key material on drop via `write_volatile`. Best-effort only:
  `Vek` is `Clone`, values are moved and copied, and nothing pins pages against
  swap. It shrinks the exposure window rather than closing it.
- Relocation paths re-encrypt under the destination address
  (`cow::*_encrypted`), since XTS ciphertext is bound to its block address.
- Data checksums were moved out of band, fixing an earlier bug where the CRC32C
  footer overwrote user bytes `[4092..4096]`.

## Snapshot locks are a guard rail, not a control

`engram-fs snapshot lock <image> <name>` sets a flag in the snapshot record
that every deletion path checks. It closes a real gap: a mounted filesystem
prunes its own auto-snapshots oldest-first, with no confirmation and no way to
keep one, and `--yes` with the wrong name deletes immediately.

It is not a defence against an attacker. Clearing the flag requires exactly the
write access that deleting the snapshot requires, and anyone who can write to
the image file can clear it with `dd` — the same as every other structure in
the image, which this document already states carries no MAC. `checkpoint
rollback` also discards snapshots wholesale without consulting the flag.

If the goal is resistance to ransomware rather than to accident, no in-image
flag can supply it. Replicate to a destination the attacker does not control.
