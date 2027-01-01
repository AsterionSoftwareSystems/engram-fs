#!/bin/bash
# usage: all.sh <before-engram.ko> <after-engram.ko>   (from tests/qemu, after gen.py)
# Boots the stock host kernel image in QEMU (never insmod on the host).
cd "$(dirname "$0")"; I=img; B=$1; A=$2
L="$I/base.img $I/comp.img $I/stale.img $I/misdir.img $I/legacy.img $I/truncleaf.img $I/ovf.img $I/oob.img $I/v3.img $I/id.img $I/symlink.img $I/statfs.img $I/overlap.img $I/shortdirent.img $I/dtype.img $I/badtype.img"
F="$I/cycle.img $(ls $I/fuzz*.img | tr '\n' ' ')"
for w in before:$B after:$A; do n=${w%%:*}; k=${w#*:}
  ./run.sh $k tests/targeted.sh out-t-$n.log $L
  ./run.sh $k tests/cyclefuzz.sh out-cf-$n.log $F
  grep -aE "^T |^W " out-t-$n.log out-cf-$n.log > out-$n.txt
done
diff out-before.txt out-after.txt
