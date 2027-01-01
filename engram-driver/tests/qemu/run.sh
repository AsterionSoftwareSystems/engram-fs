#!/bin/bash
# QEMU bench for engram.ko — never touches the host kernel.
# usage: run.sh <engram.ko> <guest-script> <log> [img...]
set -e
B=$(cd "$(dirname "$0")" && pwd)
KO=$1; SCRIPT=$2; LOG=$3; shift 3
W=$(mktemp -d "${TMPDIR:-/tmp}/engbench.XXXX")
mkdir -p $W/root/{bin,proc,sys,dev,mnt,mnt2}
cp /usr/bin/busybox $W/root/bin/
for a in losetup mknod ln sort cut tr timeout sh mount umount insmod rmmod cat ls find sha256sum dmesg poweroff echo stat readlink getfattr grep head wc dd sleep; do ln -s busybox $W/root/bin/$a; done
cp "$KO" $W/root/engram.ko; cp $B/xa $W/root/bin/xa
cp "$SCRIPT" $W/root/t.sh
cat > $W/root/init <<'IN'
#!/bin/sh
mount -t proc p /proc; mount -t sysfs s /sys; mount -t devtmpfs d /dev
echo 1 > /proc/sys/kernel/panic_on_oops 2>/dev/null
mkdir -p /dev/e; k=0; while read n o z; do losetup -r -o $o /dev/loop$k /dev/vda 2>/dev/null || { mknod /dev/loop$k b 7 $k; losetup -r -o $o /dev/loop$k /dev/vda; }; ln -s /dev/loop$k /dev/e/$n; k=$((k+1)); done < /offsets
insmod /engram.ko && echo BENCH: insmod ok || echo BENCH: insmod FAIL
sh /t.sh
echo BENCH: dmesg-engram; dmesg | grep -iE "engram|BUG|WARN|Oops|soft lockup|general protection" 
echo BENCH: END
poweroff -f
IN
chmod +x $W/root/init
# One virtio disk holding every image back to back; the guest maps each to a
# loop device at its offset (/dev/e/<name>). Many virtio-PCI disks under TCG
# stall in ACPI _PRT evaluation.
: > $W/pack.img; off=0; : > $W/root/offsets
for i in "$@"; do n=$(basename $i .img); sz=$(stat -c %s $i); cat $i >> $W/pack.img; echo "$n $off $sz" >> $W/root/offsets; off=$((off+sz)); done
(cd $W/root && find . | cpio -o -H newc 2>/dev/null) > $W/initrd
D="-drive file=$W/pack.img,if=virtio,format=raw,readonly=on"
timeout 600 qemu-system-x86_64 -m 1024 -smp 2 -nographic -no-reboot \
  -kernel /boot/vmlinuz-7.1.5-070105-generic -initrd $W/initrd \
  -append "console=ttyS0 panic=-1 quiet loglevel=4" $D > "$LOG" 2>&1 || true
rm -rf $W
grep -q "BENCH: END" "$LOG" && echo "bench: completed" || echo "bench: DID NOT COMPLETE (see $LOG)"
