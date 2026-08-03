#!/usr/bin/env bash
# Tear one directory B-tree leaf in a live image and report what the
# filesystem does about it — the H13 scenario, where every inode and every
# data block survives and the only thing lost is the names.
#
#   tools/torn_dir.sh [workdir] [files]
#
# Leaves the damaged image at <workdir>/torn.img with <workdir>/manifest.txt
# recording what was in it beforehand.
set -u

W="${1:-/tmp/torn-dir}"
N="${2:-200}"
B="$(cd "$(dirname "$0")/.." && pwd)/target/release"
ENGRAM="$B/engram-fs"

[ -x "$ENGRAM" ] || { echo "build first: cargo build --release" >&2; exit 1; }

rm -rf "$W"; mkdir -p "$W/mnt"

$ENGRAM mkfs "$W/torn.img" 60000 > /dev/null

setsid "$ENGRAM" mount "$W/torn.img" "$W/mnt" > "$W/mount.log" 2>&1 < /dev/null &
for _ in $(seq 1 40); do mountpoint -q "$W/mnt" && break; sleep 0.25; done
mountpoint -q "$W/mnt" || { echo "mount never came up" >&2; exit 1; }

# One wide directory: enough entries that the tree has several leaves, so
# tearing one costs a slice of them rather than all or nothing.
mkdir -p "$W/mnt/wide"
for i in $(seq 1 "$N"); do
    printf 'contents of file %s\n' "$i" > "$W/mnt/wide/file-$(printf '%04d' "$i").txt"
done
# A second directory that must survive untouched, to prove the blast radius
# is contained.
mkdir -p "$W/mnt/intact"
printf 'this must survive\n' > "$W/mnt/intact/keep.txt"
sync "$W/mnt"; sleep 2
fusermount -u "$W/mnt" 2>/dev/null || fusermount3 -u "$W/mnt" 2>/dev/null
for _ in $(seq 1 40); do mountpoint -q "$W/mnt" || break; sleep 0.25; done

$ENGRAM fsck "$W/torn.img" 2>&1 | grep -q "Verdict:.*CLEAN" \
    || { echo "image was not clean before damage" >&2; exit 1; }

( cd "$W/mnt" 2>/dev/null || true )
printf '%s files under /wide, 1 under /intact\n' "$N" > "$W/manifest.txt"

# Find a directory-entry leaf: every value exactly 9 bytes with a valid type
# byte. Prefer the one holding the most entries, so the damage is visible.
TORN=$(python3 - "$W/torn.img" <<'PY'
import sys, struct
img, BS = sys.argv[1], 4096
def fletcher64(b):
    s1 = s2 = 0
    for i in range(0, len(b)//4*4, 4):
        s1 = (s1 + struct.unpack_from('<I', b, i)[0]) % 0xFFFFFFFF
        s2 = (s2 + s1) % 0xFFFFFFFF
    c1 = 0xFFFFFFFF - (s1 + s2) % 0xFFFFFFFF
    c2 = 0xFFFFFFFF - (s1 + c1) % 0xFFFFFFFF
    return (c2 << 32) | c1

data = open(img, 'rb').read()
best = None
for addr in range(len(data)//BS):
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
    if ok and (best is None or nkeys > best[1]):
        best = (addr, nkeys)

if best is None:
    print("none 0"); sys.exit(0)
addr, nkeys = best
with open(img, 'r+b') as f:
    f.seek(addr*BS); f.write(b'\x00' * BS)
print(f"{addr} {nkeys}")
PY
)
set -- $TORN
echo "torn leaf: block $1 holding $2 directory entries"
echo "block $1, $2 entries" >> "$W/manifest.txt"

echo
echo "── offline fsck sees:"
$ENGRAM fsck "$W/torn.img" 2>&1 | grep -E "^Verdict|^Errors|^Warnings|dir|Dir" | head -8

echo
echo "── fsck --repair offers:"
$ENGRAM fsck "$W/torn.img" --repair 2>&1 | tail -6

echo
echo "── what the mounted filesystem can still see:"
setsid "$ENGRAM" mount-ro "$W/torn.img" "$W/mnt" > "$W/ro.log" 2>&1 < /dev/null &
for _ in $(seq 1 40); do mountpoint -q "$W/mnt" && break; sleep 0.25; done
if mountpoint -q "$W/mnt"; then
    echo "  /wide:   $(ls "$W/mnt/wide" 2>/dev/null | wc -l) of $N entries"
    echo "  /intact: $(ls "$W/mnt/intact" 2>/dev/null | wc -l) of 1 entries"
    fusermount -u "$W/mnt" 2>/dev/null || fusermount3 -u "$W/mnt" 2>/dev/null
else
    echo "  the image would not even mount read-only"
fi

echo
echo "damaged image: $W/torn.img"
