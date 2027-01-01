#!/usr/bin/env bash
# Build damaged images with known contents, so a rescue run can be graded
# rather than eyeballed. Each fixture writes a manifest of path -> md5 taken
# from the source files BEFORE any damage.
#
#   tools/rescue_fixtures.sh [workdir]     # default /tmp/rescue-fixtures
set -u

W="${1:-/tmp/rescue-fixtures}"
B="$(cd "$(dirname "$0")/.." && pwd)/target/release"
ENGRAM="$B/engram-fs"

[ -x "$ENGRAM" ] || { echo "build first: cargo build --release" >&2; exit 1; }

rm -rf "$W"; mkdir -p "$W/src" "$W/mnt"

# ── Source tree: enough shapes to catch a scavenger cutting corners ──
mkdir -p "$W/src/docs/deep/deeper" "$W/src/empty"
head -c 3000        /dev/urandom > "$W/src/small.bin"          # sub-block
head -c 4096        /dev/urandom > "$W/src/exact.bin"          # exactly one block
head -c 1000000     /dev/urandom > "$W/src/big.bin"            # many extents
head -c 70000       /dev/urandom > "$W/src/docs/report.bin"
head -c 12000       /dev/urandom > "$W/src/docs/deep/nested.bin"
head -c 200         /dev/urandom > "$W/src/docs/deep/deeper/tiny.bin"
printf 'hello rescue\n'          > "$W/src/hello.txt"
: > "$W/src/zero.bin"                                          # empty file

mount_image() {
  setsid "$ENGRAM" mount "$1" "$W/mnt" > "$W/mount.log" 2>&1 < /dev/null &
  for _ in $(seq 1 40); do
    mountpoint -q "$W/mnt" && return 0
    sleep 0.25
  done
  echo "mount of $1 never came up" >&2; return 1
}

unmount_image() {
  fusermount -u "$W/mnt" 2>/dev/null || fusermount3 -u "$W/mnt" 2>/dev/null
  for _ in $(seq 1 40); do
    mountpoint -q "$W/mnt" || return 0
    sleep 0.25
  done
  return 1
}

# Populate a fresh image from the source tree and leave it cleanly unmounted.
build_image() {
  local img="$1"; shift
  "$ENGRAM" mkfs "$img" 60000 "$@" > /dev/null || return 1
  mount_image "$img" || return 1
  cp -r "$W/src/." "$W/mnt/" || return 1
  sync "$W/mnt"
  sleep 2                      # let the committer catch up
  unmount_image || return 1
  "$ENGRAM" fsck "$img" 2>&1 | grep -q "Verdict:.*CLEAN" || {
    echo "fixture image $img is not clean before damage" >&2; return 1; }
}

# path -> md5, relative to the source tree. Directories appear as a bare path.
manifest() {
  ( cd "$W/src" && find . -type f -printf '%P\n' | sort | while read -r p; do
      printf '%s  %s\n' "$(md5sum < "$p" | cut -d' ' -f1)" "$p"
    done )
}

zero_range() {   # image, first block, count
  python3 - "$1" "$2" "$3" <<'PY'
import sys
img, start, count = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
with open(img, 'r+b') as f:
    f.seek(start * 4096)
    f.write(b'\x00' * (count * 4096))
PY
}

report() { printf '%-28s %s\n' "$1" "$2"; }

manifest > "$W/manifest.txt"
echo "source manifest: $(wc -l < "$W/manifest.txt") files"

# ── F1: healthy control. Rescue must recover everything. ─────────────
build_image "$W/f1-healthy.img" || exit 1
report f1-healthy.img "undamaged control"

# ── F2: the whole checkpoint ring destroyed (H14). ───────────────────
cp "$W/f1-healthy.img" "$W/f2-ring-gone.img"
zero_range "$W/f2-ring-gone.img" 0 64
report f2-ring-gone.img "all 64 ring slots zeroed"

# ── F3: ring gone AND the bitmap gone — nothing left to trust ────────
cp "$W/f1-healthy.img" "$W/f3-ring-and-bitmap.img"
BITMAP_START=$("$ENGRAM" info "$W/f1-healthy.img" 2>&1 | awk '/bitmap_start:/{print $2}')
BITMAP_N=$("$ENGRAM" info "$W/f1-healthy.img" 2>&1 | awk '/bitmap_blocks:/{print $2}')
zero_range "$W/f3-ring-and-bitmap.img" 0 64
zero_range "$W/f3-ring-and-bitmap.img" "$BITMAP_START" "$BITMAP_N"
report f3-ring-and-bitmap.img "ring + bitmap (blocks $BITMAP_START..+$BITMAP_N) zeroed"

# ── F4: first megabyte wiped, the realistic malware shape ────────────
cp "$W/f1-healthy.img" "$W/f4-first-mib.img"
zero_range "$W/f4-first-mib.img" 0 256
report f4-first-mib.img "first 1 MiB zeroed"

# ── F5: ring gone AND one directory B-tree leaf torn (H13 + H14) ─────
# Locate a live leaf whose values are all 9 bytes with a valid type byte —
# the directory-entry shape — and zero it. Everything else stays intact, so
# what a rescue loses is exactly the subtree that leaf named.
cp "$W/f1-healthy.img" "$W/f5-torn-dir.img"
TORN=$(python3 - "$W/f5-torn-dir.img" <<'PY2'
import sys, struct
img = sys.argv[1]
BS = 4096
def fletcher64(b):
    s1 = s2 = 0
    for i in range(0, len(b) // 4 * 4, 4):
        s1 = (s1 + struct.unpack_from('<I', b, i)[0]) % 0xFFFFFFFF
        s2 = (s2 + s1) % 0xFFFFFFFF
    c1 = 0xFFFFFFFF - (s1 + s2) % 0xFFFFFFFF
    c2 = 0xFFFFFFFF - (s1 + c1) % 0xFFFFFFFF
    return (c2 << 32) | c1
data = open(img, 'rb').read()
victim = None
for addr in range(len(data) // BS):
    b = data[addr*BS:(addr+1)*BS]
    if struct.unpack_from('<I', b, 0)[0] != 0x42545245:
        continue
    if struct.unpack_from('<Q', b, BS-8)[0] != fletcher64(b[:BS-8]):
        continue
    flags, nkeys = struct.unpack_from('<II', b, 4)
    if not (flags & 1) or nkeys == 0:
        continue
    pos, ok = 16, True
    for _ in range(nkeys):
        kl, vl = struct.unpack_from('<HH', b, pos); pos += 4 + kl
        val = b[pos:pos+vl]; pos += vl
        if vl != 9 or val[8] not in (1, 2, 3):
            ok = False; break
    if ok:
        victim = addr
        break
if victim is None:
    print(""); sys.exit(0)
with open(img, 'r+b') as f:
    f.seek(victim * BS); f.write(b'\x00' * BS)
print(victim)
PY2
)
zero_range "$W/f5-torn-dir.img" 0 64
if [ -n "$TORN" ]; then
  report f5-torn-dir.img "ring gone + directory leaf at block $TORN zeroed"
else
  report f5-torn-dir.img "ring gone (no directory leaf located to tear)"
fi

# ── F6: a populated ENCRYPTED image, which rescue must REFUSE ────────
# The flag precedes the image path; getting that wrong silently formats a
# PLAIN image and the fixture then proves nothing.
if "$ENGRAM" mkfs --encrypt "$W/f6-encrypted.img" 60000 hunter2 > /dev/null 2>&1; then
  setsid "$ENGRAM" mount "$W/f6-encrypted.img" "$W/mnt" --passphrase hunter2 \
      > "$W/mount-enc.log" 2>&1 < /dev/null &
  ok=0
  for _ in $(seq 1 40); do mountpoint -q "$W/mnt" && { ok=1; break; }; sleep 0.25; done
  if [ "$ok" = 1 ]; then
    cp -r "$W/src/." "$W/mnt/"; sync "$W/mnt"; sleep 2; unmount_image
    zero_range "$W/f6-encrypted.img" 0 64
    report f6-encrypted.img "encrypted + ring gone: rescue must refuse, not emit garbage"
  else
    report f6-encrypted.img "SKIPPED (encrypted mount never came up)"
  fi
else
  report f6-encrypted.img "SKIPPED (mkfs --encrypt failed)"
fi

echo
echo "fixtures in $W"
echo "manifest:   $W/manifest.txt"
ls -1 "$W"/*.img
