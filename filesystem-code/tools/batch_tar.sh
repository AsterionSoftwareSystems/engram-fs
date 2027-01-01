#!/bin/bash
MOUNT="/mnt/engram"
LOCAL="/home/neindev8/engram_backup.tar"
BATCH=10

rm -f "$LOCAL" "${LOCAL}.gz"

# Get real dirs (exclude tmp)
mapfile -t DIRS < <(find "$MOUNT" -maxdepth 1 -type d ! -name tmp ! -path "$MOUNT" | sort)
TOTAL=${#DIRS[@]}
echo "=== Batch tar+delete: $TOTAL dirs, $BATCH at a time ==="

DONE=0
while [ $DONE -lt $TOTAL ]; do
    END=$((DONE + BATCH))
    [ $END -gt $TOTAL ] && END=$TOTAL
    
    BATCH_DIRS=()
    for ((i=DONE; i<END; i++)); do
        BATCH_DIRS+=("${DIRS[$i]}")
    done
    
    # Append to tar (create if first, append if exists)
    if [ -f "$LOCAL" ]; then
        tar rf "$LOCAL" --ignore-failed-read "${BATCH_DIRS[@]}" 2>/dev/null || true
    else
        tar cf "$LOCAL" --ignore-failed-read "${BATCH_DIRS[@]}" 2>/dev/null || true
    fi
    
    # Delete from engram
    for d in "${BATCH_DIRS[@]}"; do
        rm -rf "$d" 2>/dev/null || true
    done
    
    DONE=$END
    TSZ=$(du -sh "$LOCAL" 2>/dev/null | cut -f1)
    echo "  [$DONE/$TOTAL] deleted | tar=$TSZ"
done

echo ""
echo "=== Compressing ==="
gzip -1 "$LOCAL"
LSZ=$(du -h "${LOCAL}.gz" | cut -f1)
echo "Compressed: ${LOCAL}.gz ($LSZ)"

echo ""
echo "=== Moving to engram/tmp ==="
mkdir -p "$MOUNT/tmp"
cp "${LOCAL}.gz" "$MOUNT/tmp/backup.tar.gz"
rm -f "${LOCAL}.gz"

echo ""
echo "=== Checksum ==="
sha256sum "$MOUNT/tmp/backup.tar.gz" | tee "$MOUNT/tmp/mda.txt"

echo ""
echo "=== Result ==="
ls -lh "$MOUNT/tmp/"
df -h "$MOUNT"
echo "DONE"
