# QEMU bench for engram.ko (t-2144)

Never loads the module on the host. Boots `/boot/vmlinuz-$(uname -r)` under
QEMU (TCG if there is no /dev/kvm) with a busybox initramfs, the module, and
one virtio disk holding every test image back to back (the guest maps each to
a loop device, `/dev/e/<name>`).

    ENGRAM=<engram-fs binary> ; mkdir -p img
    $ENGRAM mkfs img/base.img 3000 && $ENGRAM populate img/base.img
    $ENGRAM volume create img/base.img vol2 && $ENGRAM snapshot create img/base.img snap1
    cp img/base.img img/comp.img && $ENGRAM compress img/comp.img /multiblock.bin
    $ENGRAM rescue img/base.img ref        # Rust-side reference for the walk
    python3 gen.py 20                      # targeted hostile images + 20 fuzz images
    gcc -O2 -static -o xa xa.c             # guest helper: xattr, statfs, readlink, readdir errno
    ./all.sh <baseline engram.ko> <new engram.ko>

- `engimg.py` resolves the live trees (superblock → catalog → volume omap) and
  rewrites blocks with Fletcher-64 and inode CRC32C recomputed, so only the
  driver's semantic checks can catch a mutation.
- `tests/targeted.sh`: one line per finding (`T f<N>-...`), plus the
  differential walk (`W` lines; compare hashes with `ref/`).
- `tests/cyclefuzz.sh`: a self-referencing directory tree (soft lockup,
  finding 8) and random metadata byte flips (no oops, guest has
  panic_on_oops=1).
- Limits: the stock Ubuntu mainline kernel has no KASAN/UBSAN; a sanitizer
  run needs a kernel built from source with those options (see the report).
