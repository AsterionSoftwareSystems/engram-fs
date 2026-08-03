#!/usr/bin/env bash
# Kill a live mount over and over and check the promise it makes.
#
#   tools/crash_loop.sh [iterations] [workdir]
#
# The promise: a file that returned from fsync(2) is on disk, byte for byte,
# after the process is destroyed. Everything written without fsync may be lost —
# that is POSIX — but nothing that was fsynced may be wrong, and the image must
# come back consistent.
#
# This is the half of crash testing that fault injection cannot reach. The
# in-process matrix (src/faultdev.rs) can tear an individual write, which a
# SIGKILL never does; a SIGKILL destroys the process with its caches, locks and
# background committer mid-flight, which no in-process test can simulate.
# Neither one subsumes the other.
set -u
set +m          # no job-control chatter when the mount is killed

ITERS="${1:-50}"
W="${2:-/tmp/engram-crashloop}"
B="$(cd "$(dirname "$0")/.." && pwd)/target/release"
ENGRAM="$B/engram-fs"

[ -x "$ENGRAM" ] || { echo "build first: cargo build --release" >&2; exit 1; }

PASS=0; FAIL=0
rm -rf "$W"; mkdir -p "$W/mnt"

cleanup() {
    pkill -9 -f "engram-fs mount $W/img" 2>/dev/null
    fusermount -u "$W/mnt" 2>/dev/null || fusermount3 -u "$W/mnt" 2>/dev/null
}
trap cleanup EXIT

fail() { echo "  [FAIL] iteration $1: $2"; FAIL=$((FAIL + 1)); }

for i in $(seq 1 "$ITERS"); do
    rm -f "$W/img" "$W/expected.md5"
    "$ENGRAM" mkfs "$W/img" 20000 > /dev/null 2>&1 || { fail "$i" "mkfs"; continue; }

    setsid "$ENGRAM" mount "$W/img" "$W/mnt" > "$W/mount.log" 2>&1 < /dev/null &
    ok=0
    for _ in $(seq 1 40); do mountpoint -q "$W/mnt" && { ok=1; break; }; sleep 0.25; done
    [ "$ok" = 1 ] || { fail "$i" "mount never came up"; cleanup; continue; }

    # Durable files: written, fsynced, and their digest recorded. These are the
    # ones the filesystem has promised. `dd conv=fsync` returns only after the
    # data is durable, so anything recorded here must survive.
    : > "$W/expected.md5"
    for n in $(seq 1 6); do
        f="$W/mnt/durable-$n.bin"
        head -c $((n * 8192)) /dev/urandom > "$f.tmp" 2>/dev/null
        dd if="$f.tmp" of="$f" bs=4096 conv=fsync status=none 2>/dev/null || continue
        printf '%s  %s\n' "$(md5sum < "$f" | cut -d' ' -f1)" "durable-$n.bin" >> "$W/expected.md5"
        rm -f "$f.tmp"
    done

    # In-flight work with no fsync behind it, so the kill lands mid-burst and
    # the committer is doing something when it dies.
    ( for n in $(seq 1 200); do
        head -c 20000 /dev/urandom > "$W/mnt/loose-$n.bin" 2>/dev/null
      done ) &
    burst=$!
    sleep 0.$((RANDOM % 6 + 2))

    kill -9 "$burst" 2>/dev/null
    pkill -9 -f "engram-fs mount $W/img" 2>/dev/null
    wait "$burst" 2>/dev/null || true
    sleep 0.5
    fusermount -u "$W/mnt" 2>/dev/null || fusermount3 -u "$W/mnt" 2>/dev/null
    sleep 0.3

    # 1. The image must open and verify.
    if ! "$ENGRAM" fsck "$W/img" 2>&1 | grep -q "Verdict:.*CLEAN"; then
        fail "$i" "fsck not clean after kill"
        "$ENGRAM" fsck "$W/img" 2>&1 | grep -E "^\[CRIT|^\[Error" | head -3 | sed 's/^/        /'
        continue
    fi

    # 2. Every fsynced file must be byte-exact.
    setsid "$ENGRAM" mount-ro "$W/img" "$W/mnt" > "$W/ro.log" 2>&1 < /dev/null &
    ok=0
    for _ in $(seq 1 40); do mountpoint -q "$W/mnt" && { ok=1; break; }; sleep 0.25; done
    [ "$ok" = 1 ] || { fail "$i" "image would not remount"; cleanup; continue; }

    bad=0
    while read -r want name; do
        if [ ! -f "$W/mnt/$name" ]; then
            fail "$i" "fsynced file $name is gone"; bad=1; break
        fi
        got=$(md5sum < "$W/mnt/$name" | cut -d' ' -f1)
        if [ "$got" != "$want" ]; then
            fail "$i" "fsynced file $name came back with different bytes"; bad=1; break
        fi
    done < "$W/expected.md5"

    fusermount -u "$W/mnt" 2>/dev/null || fusermount3 -u "$W/mnt" 2>/dev/null
    sleep 0.2
    [ "$bad" = 0 ] || continue

    PASS=$((PASS + 1))
    printf '\r  %d/%d passed' "$PASS" "$i"
done

echo
echo "=== crash loop: $PASS passed, $FAIL failed (of $ITERS) ==="
[ "$FAIL" -eq 0 ]
