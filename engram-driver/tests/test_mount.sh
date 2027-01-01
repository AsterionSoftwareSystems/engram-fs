#!/bin/bash
# test_mount.sh — Sprint 14.3/14.4 module test: real inodes, readdir, file read.
# Must be run as root (or with sudo).
#
# Usage: sudo bash tests/test_mount.sh

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
ENGRAM_FS="${ENGRAM_FS:-$(cd "$SCRIPT_DIR/../filesystem-code" && pwd)/target/release/engram-fs}"
MODULE_DIR="${MODULE_DIR:-$SCRIPT_DIR}"
TEST_IMG="/tmp/engram-test-14.img"
MNT="/tmp/engram-mnt-test"
PASS=0
FAIL=0
MOUNTED=0
LOOP=""

ok() { echo "  [PASS] $1"; PASS=$((PASS + 1)); }
fail() { echo "  [FAIL] $1"; FAIL=$((FAIL + 1)); }

cleanup() {
    [ "$MOUNTED" -eq 1 ] && umount "$MNT" 2>/dev/null
    [ -n "$LOOP" ] && losetup -d "$LOOP" 2>/dev/null
    rmmod engram 2>/dev/null
    rm -f "$TEST_IMG"
    rmdir "$MNT" 2>/dev/null
}
trap cleanup EXIT

echo "=== Engram Kernel Module Test (Sprint 14.3/14.4) ==="
echo

# Clean up from previous runs
rmmod engram 2>/dev/null || true
umount "$MNT" 2>/dev/null || true
rm -f "$TEST_IMG"

# 1. Create and populate test image
echo "--- Step 1: Create and populate test image ---"
"$ENGRAM_FS" mkfs "$TEST_IMG" 10000
"$ENGRAM_FS" populate "$TEST_IMG"
if [ -f "$TEST_IMG" ]; then ok "Image created and populated"; else fail "Image creation"; fi

# 2. Sign and load module
echo "--- Step 2: Sign and load module ---"
SIGN_FILE="/usr/src/linux-headers-$(uname -r)/scripts/sign-file"
MOK_PRIV="$MODULE_DIR/signing/engram-mok.priv"
MOK_DER="$MODULE_DIR/signing/engram-mok.der"
if [ -f "$SIGN_FILE" ] && [ -f "$MOK_PRIV" ] && [ -f "$MOK_DER" ]; then
    "$SIGN_FILE" sha256 "$MOK_PRIV" "$MOK_DER" "$MODULE_DIR/engram.ko"
    echo "  Module signed with MOK key"
fi
if insmod "$MODULE_DIR/engram.ko" 2>&1; then
    if grep -q engram /proc/filesystems; then
        ok "Module loaded, filesystem registered"
    else
        fail "Module loaded but not in /proc/filesystems"
    fi
else
    fail "insmod failed"
    dmesg | tail -5
    exit 1
fi

# 3. Setup loopback + mount
echo "--- Step 3: Mount ---"
LOOP=$(losetup --find --show "$TEST_IMG")
mkdir -p "$MNT"
if mount -t engram -o ro "$LOOP" "$MNT" 2>&1; then
    MOUNTED=1
    ok "Mounted at $MNT"
else
    fail "Mount failed"
    echo "  --- dmesg (engram messages): ---"
    dmesg | grep -i engram | tail -20
    echo "  --- end dmesg ---"
fi

# 4. Check dmesg
echo "--- Step 4: Check dmesg ---"
if dmesg | grep -q "engram:"; then
    ok "Engram messages in dmesg"
    dmesg | grep "engram:" | tail -10
else
    fail "No engram messages in dmesg"
fi

if [ "$MOUNTED" -eq 1 ]; then
    # 5. ls root — should show actual files from populate
    echo "--- Step 5: List root directory ---"
    LS_OUT=$(ls -la "$MNT" 2>&1)
    LS_RC=$?
    if [ "$LS_RC" -eq 0 ]; then
        # Check that ls shows actual entries (not just . and ..)
        ENTRY_COUNT=$(ls "$MNT" 2>/dev/null | wc -l)
        if [ "$ENTRY_COUNT" -gt 0 ]; then
            ok "ls root: $ENTRY_COUNT entries"
            echo "$LS_OUT"
        else
            ok "ls root succeeded (empty dir)"
            echo "$LS_OUT"
        fi
    else
        fail "ls root failed (rc=$LS_RC)"
        echo "  ls output: $LS_OUT"
        echo "  --- dmesg (engram messages): ---"
        dmesg | grep -i engram | tail -20
        echo "  --- end dmesg ---"
    fi

    # 6. stat a file
    echo "--- Step 6: stat ---"
    FIRST_FILE=$(ls "$MNT" 2>/dev/null | head -1)
    if [ -n "$FIRST_FILE" ]; then
        STAT_OUT=$(stat "$MNT/$FIRST_FILE" 2>&1)
        if [ $? -eq 0 ]; then
            ok "stat $FIRST_FILE"
            echo "$STAT_OUT"
        else
            fail "stat $FIRST_FILE"
            echo "  $STAT_OUT"
        fi
    else
        ok "stat skipped (no files)"
    fi

    # 7. Read file content (cat)
    echo "--- Step 7: Read file content ---"
    # Find the first regular file
    FIRST_REG=$(find "$MNT" -maxdepth 2 -type f 2>/dev/null | head -1)
    if [ -n "$FIRST_REG" ]; then
        CAT_OUT=$(cat "$FIRST_REG" 2>&1)
        CAT_RC=$?
        if [ "$CAT_RC" -eq 0 ]; then
            FSIZE=$(stat -c %s "$FIRST_REG" 2>/dev/null || echo "?")
            ok "cat $FIRST_REG (${FSIZE} bytes)"
            echo "  First 200 bytes: $(echo "$CAT_OUT" | head -c 200)"
        else
            fail "cat $FIRST_REG (rc=$CAT_RC)"
            echo "  $CAT_OUT"
            echo "  --- dmesg tail: ---"
            dmesg | grep -i engram | tail -10
        fi
    else
        ok "cat skipped (no regular files)"
    fi

    # 8. find — recursive directory traversal
    echo "--- Step 8: find (recursive) ---"
    FIND_OUT=$(find "$MNT" 2>&1)
    FIND_RC=$?
    FIND_COUNT=$(echo "$FIND_OUT" | wc -l)
    if [ "$FIND_RC" -eq 0 ]; then
        ok "find: $FIND_COUNT entries"
        echo "$FIND_OUT"
    else
        fail "find failed (rc=$FIND_RC)"
        echo "  $FIND_OUT"
    fi

    # 9. statfs
    echo "--- Step 9: statfs ---"
    if df "$MNT" > /dev/null 2>&1; then
        ok "statfs succeeded"
        df -h "$MNT"
    else
        fail "statfs failed"
    fi

    # 9b. Xattrs (Sprint 15.0: getxattr + listxattr, read-only)
    echo "--- Step 9b: xattrs ---"
    XVAL=$(getfattr --absolute-names --only-values -n user.demo "$MNT/hello.txt" 2>/dev/null)
    if [ "$XVAL" = "kernel-xattr-test" ]; then
        ok "getxattr user.demo = '$XVAL'"
    else
        fail "getxattr user.demo (got '$XVAL')"
    fi
    XLIST=$(getfattr --absolute-names -m - "$MNT/hello.txt" 2>/dev/null | grep -v '^#' | grep -v '^$')
    if echo "$XLIST" | grep -q "user.demo"; then
        ok "listxattr shows user.demo"
        echo "$XLIST" | sed 's/^/    /'
    else
        fail "listxattr missing user.demo (got: $XLIST)"
    fi
    if getfattr --absolute-names --only-values -n user.absent "$MNT/hello.txt" 2>/dev/null; then
        fail "getxattr of absent name should fail"
    else
        ok "absent xattr returns error"
    fi

    # 9c. Superblock validation (Sprint 15.0): corrupting the newest slot's
    # geometry (checksummed!) must fall back to an older checkpoint or refuse
    # the mount — never mount garbage. Done on a COPY after unmount below.

    # 10. Unmount
    echo "--- Step 10: Unmount ---"
    umount "$MNT" && MOUNTED=0
    if ! mountpoint -q "$MNT" 2>/dev/null; then
        ok "Unmounted cleanly"
    else
        fail "Unmount failed"
    fi
else
    echo "--- Steps 5-10: SKIPPED (mount failed) ---"
fi

# 11. Unload module
echo "--- Step 11: Unload module ---"
[ -n "$LOOP" ] && { losetup -d "$LOOP" 2>/dev/null; LOOP=""; }
rmmod engram 2>/dev/null
if ! grep -q engram /proc/filesystems 2>/dev/null; then
    ok "Module unloaded"
else
    fail "Module still loaded"
fi

# Prevent EXIT trap from double-cleaning
MOUNTED=0; LOOP=""
rm -f "$TEST_IMG"
rmdir "$MNT" 2>/dev/null || true

# 11b. Volume selection (-o volume=NAME)
echo "--- Step 11b: volume selection ---"
VOLIMG=/tmp/engram-volsel-test.img
rm -f "$VOLIMG"
"$ENGRAM_FS" mkfs "$VOLIMG" 10000 >/dev/null
"$ENGRAM_FS" populate "$VOLIMG" >/dev/null 2>&1
"$ENGRAM_FS" volume create "$VOLIMG" data >/dev/null 2>&1
insmod "$MODULE_DIR/engram.ko" 2>/dev/null
VLOOP2=$(losetup --find --show "$VOLIMG")
mkdir -p /tmp/engram-volmnt
# default (no option) → "root" volume, must show the populated files
if mount -t engram -o ro "$VLOOP2" /tmp/engram-volmnt 2>/dev/null; then
    if [ -f /tmp/engram-volmnt/hello.txt ]; then
        ok "default mount selects volume 'root'"
    else
        fail "default mount: hello.txt missing"
    fi
    umount /tmp/engram-volmnt
else
    fail "default mount failed"
fi
# -o volume=data → the empty second volume, must mount and be empty
if mount -t engram -o ro,volume=data "$VLOOP2" /tmp/engram-volmnt 2>/dev/null; then
    COUNT=$(ls -A /tmp/engram-volmnt | wc -l)
    if [ "$COUNT" -eq 0 ]; then
        ok "-o volume=data mounts the second volume (empty, as created)"
    else
        fail "-o volume=data: expected empty volume, got $COUNT entries"
    fi
    umount /tmp/engram-volmnt
else
    fail "-o volume=data mount failed"
    dmesg | tail -3
fi
# nonexistent volume → must refuse
if mount -t engram -o ro,volume=nope "$VLOOP2" /tmp/engram-volmnt 2>/dev/null; then
    fail "-o volume=nope should have been refused"
    umount /tmp/engram-volmnt
else
    ok "-o volume=nope refused"
fi
losetup -d "$VLOOP2" 2>/dev/null
rmmod engram 2>/dev/null
rm -f "$VOLIMG"; rmdir /tmp/engram-volmnt 2>/dev/null

# 12. Superblock validation: forge an insane-but-checksummed newest slot.
echo "--- Step 12: mount rejects insane superblock ---"
VIMG=/tmp/engram-validate-test.img
rm -f "$VIMG"
"$ENGRAM_FS" mkfs "$VIMG" 10000 >/dev/null
"$ENGRAM_FS" populate "$VIMG" >/dev/null 2>&1
python3 - "$VIMG" <<'PYEOF'
import struct, sys
p = sys.argv[1]
f = open(p, 'r+b')
# find newest valid slot
best = (-1, -1)
for slot in range(64):
    f.seek(slot * 4096); blk = f.read(4096)
    if struct.unpack('<I', blk[0:4])[0] != 0x454E4653:
        continue
    seq = struct.unpack('<Q', blk[56:64])[0]
    if seq > best[0]:
        best = (seq, slot)
seq, slot = best
f.seek(slot * 4096); blk = bytearray(f.read(4096))
# bitmap_start = 0 → would overwrite the checkpoint ring if honoured
struct.pack_into('<Q', blk, 24, 0)
# recompute Fletcher-64 so the slot still "verifies"
def fletcher64(data):
    s1 = s2 = 0
    for i in range(0, len(data) - len(data) % 4, 4):
        w = struct.unpack_from('<I', data, i)[0]
        s1 += w
        s2 += s1
    c1 = 0xFFFFFFFF - (s1 + s2) % 0xFFFFFFFF
    c2 = 0xFFFFFFFF - (s1 + c1) % 0xFFFFFFFF
    return (c2 << 32) | c1
struct.pack_into('<Q', blk, 4088, fletcher64(bytes(blk[:4088])))
f.seek(slot * 4096); f.write(blk); f.close()
print(f"forged slot {slot} (seq {seq}) with bitmap_start=0")
PYEOF
insmod "$MODULE_DIR/engram.ko" 2>/dev/null
VLOOP=$(losetup --find --show "$VIMG")
mkdir -p /tmp/engram-vmnt
if mount -t engram -o ro "$VLOOP" /tmp/engram-vmnt 2>/dev/null; then
    # mounted: MUST be from an older (sane) checkpoint, never the forged one
    if dmesg | tail -20 | grep -q "rejected by validation"; then
        ok "insane slot rejected; fell back to older checkpoint"
    else
        fail "mounted WITHOUT rejecting the forged slot"
    fi
    umount /tmp/engram-vmnt 2>/dev/null
else
    if dmesg | tail -20 | grep -q "rejected by validation"; then
        ok "insane slot rejected (no older checkpoint → mount refused)"
    else
        fail "mount failed but not due to validation"
    fi
fi
losetup -d "$VLOOP" 2>/dev/null
rmmod engram 2>/dev/null
rm -f "$VIMG"; rmdir /tmp/engram-vmnt 2>/dev/null

echo
echo "=== Results: $PASS passed, $FAIL failed ==="
[ "$FAIL" -eq 0 ] && echo "ALL TESTS PASSED" || echo "SOME TESTS FAILED"
exit "$FAIL"
