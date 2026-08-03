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

# ── F5: ring intact, one directory B-tree leaf torn (H13) ────────────
cp "$W/f1-healthy.img" "$W/f5-torn-dir.img"
report f5-torn-dir.img "placeholder — damaged by the caller, needs a located leaf"

# ── F6: an image with per-file encryption, which v1 must REFUSE ──────
"$ENGRAM" mkfs "$W/f6-encrypted.img" 60000 --encrypt hunter2 > /dev/null 2>&1 \
  && report f6-encrypted.img "encrypted: rescue must refuse, not emit garbage" \
  || report f6-encrypted.img "SKIPPED (mkfs --encrypt rejected these args)"

echo
echo "fixtures in $W"
echo "manifest:   $W/manifest.txt"
ls -1 "$W"/*.img
