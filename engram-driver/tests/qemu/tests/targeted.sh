# Guest: one line per check, "T <name>: <observation>"
m() { mount -t engram -o ro${2:+,$2} $1 /mnt 2>/dev/null; }
walk() { cd /mnt && find . | sort | while read f; do if [ -f "$f" ]; then echo "W $f $(stat -c '%s %a' "$f") $(sha256sum "$f" | cut -d' ' -f1)"; else echo "W $f $(stat -c '%F %a' "$f")"; fi; done; cd /; }
echo "T diff-root:"; m /dev/e/base && { walk; umount /mnt; }
echo "T diff-vol2:"; m /dev/e/base volume=vol2 && { walk; umount /mnt; }
echo "T f1-reuse:"; m /dev/e/base && { mount -t engram -o ro,volume=vol2 /dev/e/base /mnt2 2>/dev/null && echo "T f1-reuse: second mount ACCEPTED, lists: $(ls /mnt2 | tr '\n' ' ')" && umount /mnt2 || echo "T f1-reuse: second mount refused"; umount /mnt; }
echo "T f1-same: $(m /dev/e/base && mount -t engram -o ro /dev/e/base /mnt2 2>/dev/null && echo same-volume-ok && umount /mnt2; umount /mnt)"
echo "T comp: $(m /dev/e/comp && { cat /mnt/multiblock.bin >/dev/null 2>&1 && echo read-ok || echo read-refused; umount /mnt; })"
for n in stale misdir legacy; do if m /dev/e/$n; then echo "T f2-$n: mounted, hello=$(sha256sum /mnt/hello.txt 2>&1 | cut -c1-16)"; umount /mnt; else echo "T f2-$n: mount refused"; fi; done
echo "T f4-truncleaf: $(m /dev/e/truncleaf && { xa dir /mnt; umount /mnt; })"
echo "T f3-ovf: $(m /dev/e/ovf && { sha256sum /mnt/multiblock.bin 2>&1 | cut -c1-16; umount /mnt; })"
echo "T f5-oob: $(m /dev/e/oob && { head -c 8 /mnt/hello.txt 2>&1; echo; umount /mnt; })"
echo "T v3: $(m /dev/e/v3 && { sha256sum /mnt/hello.txt 2>&1 | cut -c1-16; umount /mnt; })"
echo "T f12-id: $(m /dev/e/id && { sha256sum /mnt/hello.txt 2>&1 | cut -c1-16; umount /mnt; })"
echo "T f10-symlink: $(m /dev/e/symlink && { xa link /mnt/hello.txt; umount /mnt; })"
echo "T f7-statfs: $(m /dev/e/statfs && { xa free /mnt; umount /mnt; })"
echo "T f9-overlap: $(m /dev/e/overlap && { ls /mnt 2>&1 | tr '\n' ' '; xa dir /mnt; umount /mnt; })"
echo "T f6-xattr: $(m /dev/e/comp && { xa list /mnt/multiblock.bin | tr '\n' ' '; xa get /mnt/multiblock.bin engram.compression; umount /mnt; })"
echo "T r2-shortdirent: $(m /dev/e/shortdirent && { xa dir /mnt; stat -c %F /mnt/hello.txt 2>&1 | tail -c 40; umount /mnt; })"
echo "T r5-dtype: $(m /dev/e/dtype && { stat -c %F /mnt/hello.txt 2>&1 | tail -c 40; xa dir /mnt; umount /mnt; })"
echo "T r5-badtype: $(m /dev/e/badtype && { xa dir /mnt; stat -c %F /mnt/hello.txt 2>&1 | tail -c 40; umount /mnt; })"
echo "T clean-dir: $(m /dev/e/base && { xa dir /mnt; umount /mnt; })"
