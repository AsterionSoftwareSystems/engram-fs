i=0; for d in /dev/e/fuzz*; do
  if mount -t engram -o ro $d /mnt 2>/dev/null; then find /mnt >/dev/null 2>&1; for f in $(find /mnt -type f 2>/dev/null); do cat $f >/dev/null 2>&1; xa list $f >/dev/null; done; ls -laR /mnt >/dev/null 2>&1; umount /mnt; echo "T fuzz $d: mounted+walked"; else echo "T fuzz $d: refused"; fi
done
echo "T f8-cycle: start $(cat /proc/uptime)"; mount -t engram -o ro /dev/e/cycle /mnt && { ls /mnt >/dev/null 2>&1; echo "T f8-cycle: ls rc=$? end $(cat /proc/uptime)"; umount /mnt; }
dmesg | grep -q "soft lockup" && echo "T f8-cycle: SOFT LOCKUP reported" || echo "T f8-cycle: no soft lockup"
