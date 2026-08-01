#!/bin/bash
# Concurrency stress for the FUSE mount: many workers hammering the RwLock at
# once, online fsck/defrag running against them, then an offline fsck that must
# come back CLEAN. Data written is verified byte-for-byte after remount.
#
# Usage: bash tools/stress.sh [workers] [seconds]
#   ONLINE_FSCK=0 ONLINE_DEFRAG=0   disable the online-maintenance triggers
#   NOSNAP=1                        mount without auto-snapshots
#   WORK=/path                      scratch directory (default /tmp/engram-stress)
#
# Needs an unprivileged FUSE mount (setuid fusermount3) and a release build.
set -u

BIN=${BIN:-$(dirname "$0")/../target/release/engram-fs}
WORK=${WORK:-/tmp/engram-stress}
IMG=$WORK/stress.img
MNT=$WORK/mnt
WORKERS=${1:-8}
DURATION=${2:-25}
ONLINE_FSCK=${ONLINE_FSCK:-1}
ONLINE_DEFRAG=${ONLINE_DEFRAG:-1}
NOSNAP=${NOSNAP:-0}
MOUNT_ARGS=""
[ "$NOSNAP" = 1 ] && MOUNT_ARGS="--no-auto-snapshot"

PASS=0; FAIL=0
ok()   { echo "  [PASS] $1"; PASS=$((PASS+1)); }
fail() { echo "  [FAIL] $1"; FAIL=$((FAIL+1)); }

cleanup() {
    fusermount3 -u "$MNT" 2>/dev/null
    sleep 0.3
}
trap cleanup EXIT

rm -rf "$WORK"; mkdir -p "$MNT"

echo "=== engram-fs concurrency stress: $WORKERS workers, ${DURATION}s, fsck=$ONLINE_FSCK defrag=$ONLINE_DEFRAG ==="
"$BIN" mkfs "$IMG" 200000 >/dev/null || { echo "mkfs failed"; exit 1; }

RUST_LOG=${RUST_LOG:-warn} "$BIN" mount "$IMG" "$MNT" $MOUNT_ARGS >"$WORK/mount.log" 2>&1 &
MOUNT_PID=$!
for i in $(seq 50); do
    mountpoint -q "$MNT" && break
    sleep 0.2
done
mountpoint -q "$MNT" || { echo "mount failed"; cat "$WORK/mount.log"; exit 1; }
ok "mounted"

END=$(( $(date +%s) + DURATION ))

# ── Worker: files, dirs, renames, xattrs, links, truncate, reflink ──
worker() {
    local id=$1 n=0
    local d="$MNT/w$id"
    mkdir -p "$d" || return
    while [ "$(date +%s)" -lt "$END" ]; do
        n=$((n+1))
        local f="$d/f$n"
        # Deterministic content so a later read can verify it.
        seq 1 200 | sed "s/^/w$id-$n /" > "$f" 2>/dev/null || continue
        cp "$f" "$f.copy" 2>/dev/null                 # reflink path (copy_file_range)
        cmp -s "$f" "$f.copy" || echo "MISMATCH copy $f" >> "$WORK/errors.log"
        setfattr -n user.tag -v "w$id-$n" "$f" 2>/dev/null
        ln "$f" "$f.link" 2>/dev/null                 # hard link
        mv "$f.copy" "$f.moved" 2>/dev/null           # rename
        truncate -s 100000 "$f.moved" 2>/dev/null     # sparse extend
        dd if=/dev/zero of="$f.moved" bs=4096 count=1 seek=20 conv=notrunc status=none 2>/dev/null
        cat "$f" > /dev/null 2>&1
        ls "$d" > /dev/null 2>&1
        # Keep a few files behind as survivors; delete the rest.
        if [ $((n % 5)) -ne 0 ]; then
            rm -f "$f.link" "$f.moved" 2>/dev/null
        fi
    done
    echo "worker $id: $n rounds" >> "$WORK/rounds.log"
}

# ── Survivor files with known content, written once and verified later ──
mkdir -p "$MNT/keep"
for i in $(seq 20); do
    seq 1 500 | sed "s/^/keep-$i /" > "$MNT/keep/k$i"
    sha256sum "$MNT/keep/k$i" | awk '{print $1}' > "$WORK/k$i.sha"
done
ok "survivor files written"

JOBS=""
for i in $(seq "$WORKERS"); do worker "$i" & JOBS="$JOBS $!"; done

# ── Online fsck + defrag while the workers hammer the same lock ──
if [ "$ONLINE_FSCK" = 1 ]; then
(
    while [ "$(date +%s)" -lt "$END" ]; do
        setfattr -n engram.fsck_trigger -v "verify" "$MNT" 2>/dev/null
        sleep 3
        getfattr --only-values -n engram.fsck_status "$MNT" 2>/dev/null >> "$WORK/fsck.log"
        echo >> "$WORK/fsck.log"
    done
) &
JOBS="$JOBS $!"
fi
if [ "$ONLINE_DEFRAG" = 1 ]; then
(
    while [ "$(date +%s)" -lt "$END" ]; do
        setfattr -n engram.defrag_trigger -v "run" "$MNT" 2>/dev/null
        sleep 4
        getfattr --only-values -n engram.defrag_status "$MNT" 2>/dev/null >> "$WORK/defrag.log"
        echo >> "$WORK/defrag.log"
    done
) &
JOBS="$JOBS $!"
fi

# Only the workers — `wait` with no args would also wait on the mount process,
# which lives until unmount.
wait $JOBS
echo "  workers finished"

# The mount must still be responsive — a deadlock shows up here as a hang.
timeout 20 ls "$MNT" >/dev/null 2>&1 && ok "mount still responsive" || fail "mount hung or died"
timeout 20 df "$MNT" >/dev/null 2>&1 && ok "statfs works" || fail "statfs hung"

fusermount3 -u "$MNT" 2>/dev/null
wait $MOUNT_PID 2>/dev/null
sleep 0.5
mountpoint -q "$MNT" && fail "unmount failed" || ok "unmounted cleanly"

if [ -s "$WORK/errors.log" ]; then
    fail "data mismatches during run:"; head -5 "$WORK/errors.log"
else
    ok "no data mismatches during run"
fi

# ── Offline verification ──
FSCK_OUT=$("$BIN" fsck "$IMG" 2>&1)
if echo "$FSCK_OUT" | grep -qiE "^0 error|no errors|CLEAN|clean"; then
    ok "offline fsck clean"
else
    fail "offline fsck reported problems:"; echo "$FSCK_OUT" | tail -20
fi

SCRUB_OUT=$("$BIN" scrub --full "$IMG" 2>&1)
# Match the verdict line, not the word "errors" (which appears in "Checksum errors: 0").
echo "$SCRUB_OUT" | grep -qE "Verdict: *CLEAN" && ok "scrub clean" || { fail "scrub found problems"; echo "$SCRUB_OUT" | tail -8; }

# ── Remount and verify survivor content survived the storm ──
"$BIN" mount "$IMG" "$MNT" >"$WORK/mount2.log" 2>&1 &
for i in $(seq 50); do mountpoint -q "$MNT" && break; sleep 0.2; done
if mountpoint -q "$MNT"; then
    BAD=0
    for i in $(seq 20); do
        got=$(sha256sum "$MNT/keep/k$i" 2>/dev/null | awk '{print $1}')
        [ "$got" = "$(cat "$WORK/k$i.sha")" ] || BAD=$((BAD+1))
    done
    [ "$BAD" -eq 0 ] && ok "all 20 survivor files intact after remount" || fail "$BAD survivor files corrupted"
    fusermount3 -u "$MNT" 2>/dev/null
else
    fail "remount failed"
fi

echo
echo "=== rounds ==="; cat "$WORK/rounds.log" 2>/dev/null
echo "=== online fsck results ==="; sort -u "$WORK/fsck.log" 2>/dev/null | head
echo
echo "=== Results: $PASS passed, $FAIL failed ==="
[ "$FAIL" -eq 0 ]
