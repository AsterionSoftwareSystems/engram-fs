#!/usr/bin/env bash
# Every image shape crossed with every operation, three assertions per row.
#
#   tools/encryption-matrix.sh [workdir]
#
# This is the gate from docs/DATA-LOSS-REPORT.md ("re-run the full matrix ...
# with repair a bit-exact no-op on every healthy image") turned into a command,
# so "the matrix is green" is something a build can prove rather than a
# sentence a hand-off can assert.
#
# Per row:
#   1. fsck is CLEAN (with the credential where one exists);
#   2. `fsck --repair --yes` is a bit-exact no-op on the healthy image —
#      sha256 before and after, ignoring only the checkpoint ring (blocks
#      [0..64), which repair legitimately advances);
#   3. every file written reads back byte-identical after a remount.
#
# Volume-wide (mode 0) rows verify with the passphrase, and additionally get
# a KEYLESS scrub: recorded checksums cover stored bytes, so rot is
# detectable with no credential at all. That capability is stage 3 of the
# per-volume-key plan and this is its regression gate.
set -u

W="${1:-/tmp/engram-matrix}"
B="$(cd "$(dirname "$0")/.." && pwd)/target/release"
E="$B/engram-fs"
P="matrix-passphrase-42"

[ -x "$E" ] || { echo "build first: cargo build --release" >&2; exit 1; }
rm -rf "$W"; mkdir -p "$W/mnt"

PASS=0; FAIL=0; XFAIL=0

say()  { printf '%-46s %s\n' "$1" "$2"; }
ok()   { PASS=$((PASS+1)); say "$1" "ok"; }
bad()  { FAIL=$((FAIL+1)); say "$1" "FAIL: $2"; }
xfail(){ XFAIL=$((XFAIL+1)); say "$1" "xfail (mode-0 verification refused)"; }

# Image hash, checkpoint ring excluded: repair may advance a slot and that is
# not damage. 64 blocks * 4096 bytes = 262144.
img_hash() { tail -c +262145 "$1" | sha256sum | cut -d' ' -f1; }

# Unmounting is not finished when fusermount returns: the daemon's destroy()
# still writes the final checkpoint. Every check after an unmount (fsck, the
# hash before --repair) must see the image after that write, so wait for the
# daemon itself to exit. A fixed sleep here let a late checkpoint land between
# the pre-repair hash and the post-repair one on a loaded machine, and the
# matrix blamed repair for it (t-2156). A daemon that does not exit in
# $EXIT_WAIT seconds is a failure, reported, not waited past.
EXIT_WAIT=60
MOUNT_PID=
unmount_now() {
    fusermount3 -u "$W/mnt" 2>/dev/null || fusermount -u "$W/mnt" 2>/dev/null
    [ -n "$MOUNT_PID" ] || return 0
    local i
    for i in $(seq 1 $((EXIT_WAIT * 10))); do
        kill -0 "$MOUNT_PID" 2>/dev/null || break
        sleep 0.1
    done
    if kill -0 "$MOUNT_PID" 2>/dev/null; then
        echo "daemon $MOUNT_PID still running ${EXIT_WAIT}s after unmount" >&2
        MOUNT_PID=; return 1
    fi
    wait "$MOUNT_PID" 2>/dev/null
    MOUNT_PID=
}

do_mount() { # img [extra args...]
    local img="$1"; shift
    setsid "$E" mount "$img" "$W/mnt" "$@" >"$W/mount.log" 2>&1 </dev/null &
    MOUNT_PID=$!
    for _ in $(seq 1 40); do mountpoint -q "$W/mnt" && return 0; sleep 0.25; done
    return 1
}

# The workload every row runs: write, verify, churn, snapshot where possible.
workload() { # mountpoint seed
    local m="$1" seed="$2"
    mkdir -p "$m/d1/d2" || return 1
    for n in 1 2 3; do
        head -c $((seed * 7000 + n * 3000)) /dev/urandom > "$W/ref-$n.bin"
        cp "$W/ref-$n.bin" "$m/d1/f$n.bin" || return 1
    done
    cp "$W/ref-2.bin" "$m/d1/d2/nested.bin" || return 1
    # churn: delete and rewrite so blocks are freed and reallocated
    rm "$m/d1/f1.bin"
    cp "$W/ref-3.bin" "$m/d1/f1.bin" || return 1
    sync
}

verify_files() { # mountpoint
    local m="$1"
    cmp -s "$W/ref-3.bin" "$m/d1/f1.bin" || return 1
    cmp -s "$W/ref-2.bin" "$m/d1/f2.bin" || return 1
    cmp -s "$W/ref-3.bin" "$m/d1/f3.bin" || return 1
    cmp -s "$W/ref-2.bin" "$m/d1/d2/nested.bin" || return 1
}

row() { # name mkfs-cmd... -- mount-args... -- fsck-args...
    local name="$1"; shift
    local img="$W/$name.img"
    local mkfs=() mount_args=() fsck_args=()
    local cur=mkfs
    for a in "$@"; do
        if [ "$a" = "--" ]; then
            if [ "$cur" = mkfs ]; then cur=mount; else cur=fsck; fi
            continue
        fi
        case $cur in
            mkfs)  mkfs+=("$a");;
            mount) mount_args+=("$a");;
            fsck)  fsck_args+=("$a");;
        esac
    done

    rm -f "$img"
    "${mkfs[@]/IMG/$img}" >/dev/null 2>&1 || { bad "$name" "mkfs"; return; }

    # write + churn
    do_mount "$img" "${mount_args[@]}" || { bad "$name" "mount"; return; }
    workload "$W/mnt" 3 || { unmount_now; bad "$name" "workload"; return; }
    unmount_now || { bad "$name" "daemon did not exit after unmount"; return; }

    # remount: bytes identical
    do_mount "$img" "${mount_args[@]}" || { bad "$name" "remount"; return; }
    verify_files "$W/mnt" || { unmount_now; bad "$name" "files changed across remount"; return; }
    unmount_now || { bad "$name" "daemon did not exit after unmount"; return; }

    # fsck clean?
    local out; out="$("$E" fsck "$img" "${fsck_args[@]}" 2>&1)"
    echo "$out" | grep -q "Verdict:.*CLEAN" || { bad "$name" "fsck not clean"; return; }

    # Encrypted rows: scrub must verify WITHOUT the credential.
    if [ ${#fsck_args[@]} -gt 0 ]; then
        "$E" scrub "$img" 2>&1 | grep -q "Verdict:.*CLEAN" \
            || { bad "$name" "keyless scrub not clean"; return; }
    fi

    # repair: bit-exact no-op
    local h0 h1
    h0="$(img_hash "$img")"
    "$E" fsck "$img" --repair --yes "${fsck_args[@]}" >/dev/null 2>&1
    h1="$(img_hash "$img")"
    [ "$h0" = "$h1" ] || { bad "$name" "repair touched a healthy image"; return; }
    "$E" fsck "$img" "${fsck_args[@]}" 2>&1 | grep -q "Verdict:.*CLEAN" \
        || { bad "$name" "not clean after no-op repair"; return; }

    # files still intact after repair
    do_mount "$img" "${mount_args[@]}" || { bad "$name" "mount after repair"; return; }
    verify_files "$W/mnt" || { unmount_now; bad "$name" "files changed by repair"; return; }
    unmount_now
    ok "$name"
}

trap 'unmount_now; pkill -9 -f "engram-fs mount $W" 2>/dev/null' EXIT

CTL="$B/engramctl"
# engramctl exits non-zero on the passphrase-visible-in-ps warning; the file
# form is both quiet and what the tool itself recommends.
PFILE="$W/pass.txt"
printf '%s' "$P" > "$PFILE"

mkfs_plain()   { "$E" mkfs "$1" 20000; }
mkfs_mode0()   { "$E" mkfs --encrypt "$1" 20000 "$P"; }
mkfs_mode2()   { "$CTL" container create "$1" --blocks 20000 --encrypt per-file --passphrase-file "$PFILE" --yes; }
mkfs_multivol(){ "$E" mkfs "$1" 20000 && "$E" volume create "$1" second; }

echo "=== encryption matrix ==="
row unencrypted            mkfs_plain IMG -- --no-auto-snapshot --
row unencrypted-multivol   mkfs_multivol IMG -- --no-auto-snapshot --
row mode2-perfile          mkfs_mode2 IMG -- --passphrase "$P" --no-auto-snapshot -- --passphrase "$P"
row mode0-volume-wide      mkfs_mode0 IMG -- --passphrase "$P" --no-auto-snapshot -- --passphrase "$P"

# The multivol row again, but writing into the SECOND volume — the catalog and
# container omap get real churn from a non-root volume.
row_second() {
    local name="multivol-second-volume" img="$W/mv2.img"
    rm -f "$img"
    mkfs_multivol "$img" >/dev/null 2>&1 || { bad "$name" "mkfs"; return; }
    do_mount "$img" --volume second --no-auto-snapshot || { bad "$name" "mount"; return; }
    workload "$W/mnt" 5 || { unmount_now; bad "$name" "workload"; return; }
    unmount_now
    do_mount "$img" --volume second --no-auto-snapshot || { bad "$name" "remount"; return; }
    verify_files "$W/mnt" || { unmount_now; bad "$name" "files changed"; return; }
    unmount_now
    "$E" fsck "$img" 2>&1 | grep -q "Verdict:.*CLEAN" || { bad "$name" "fsck"; return; }
    local h0 h1
    h0="$(img_hash "$img")"
    "$E" fsck "$img" --repair --yes >/dev/null 2>&1
    h1="$(img_hash "$img")"
    [ "$h0" = "$h1" ] || { bad "$name" "repair touched a healthy image"; return; }
    ok "$name"
}
row_second

# The harness itself: a daemon whose unmount checkpoint is late. It is
# paused across the unmount and resumed 2 s later, far past any fixed sleep;
# the image must not change after unmount_now has returned. This is the
# mode2-perfile "repair touched a healthy image" of t-2156, made
# deterministic; no repair runs here, so only the harness can fail it.
row_late_checkpoint() {
    local name="harness-late-unmount-checkpoint" img="$W/late.img"
    rm -f "$img"
    mkfs_mode2 "$img" >/dev/null 2>&1 || { bad "$name" "mkfs"; return; }
    do_mount "$img" --passphrase "$P" --no-auto-snapshot || { bad "$name" "mount"; return; }
    workload "$W/mnt" 2 || { unmount_now; bad "$name" "workload"; return; }
    local pid="$MOUNT_PID"
    kill -STOP "$pid"
    ( sleep 2; kill -CONT "$pid" 2>/dev/null ) &
    local resumer=$!
    unmount_now || { kill -CONT "$pid" 2>/dev/null; bad "$name" "daemon did not exit after unmount"; return; }
    local h0 h1
    h0="$(img_hash "$img")"
    wait "$resumer" 2>/dev/null
    while kill -0 "$pid" 2>/dev/null; do sleep 0.1; done
    h1="$(img_hash "$img")"
    [ "$h0" = "$h1" ] || { bad "$name" "image changed after unmount returned (late daemon checkpoint)"; return; }
    "$E" fsck "$img" --passphrase "$P" 2>&1 | grep -q "Verdict:.*CLEAN" || { bad "$name" "fsck not clean"; return; }
    ok "$name"
}
row_late_checkpoint

echo
echo "=== matrix: $PASS passed, $XFAIL expected-fail, $FAIL failed ==="
[ "$FAIL" -eq 0 ]
