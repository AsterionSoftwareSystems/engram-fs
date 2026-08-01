#!/bin/bash
set -e
MOUNT="/mnt/engram"
LOCAL_ZIP="/home/neindev8/engram_backup.zip"
BATCH=10

rm -f "$LOCAL_ZIP"

# Collect all content dirs (not tmp)
DIRS=( $(ls -d "$MOUNT"/d* "$MOUNT"/mix* 2>/dev/null || true) )
TOTAL=${#DIRS[@]}
echo "=== Batch zip+delete: $TOTAL dirs in batches of $BATCH ==="
echo "=== Writing zip to local disk, move to engram at end ==="

DONE=0
while [ $DONE -lt $TOTAL ]; do
    END=$((DONE + BATCH))
    [ $END -gt $TOTAL ] && END=$TOTAL
    
    BATCH_DIRS=("${DIRS[@]:$DONE:$BATCH}")
    
    if [ -f "$LOCAL_ZIP" ]; then
        zip -r -1 -g -q "$LOCAL_ZIP" "${BATCH_DIRS[@]}" 2>&1
    else
        zip -r -1 -q "$LOCAL_ZIP" "${BATCH_DIRS[@]}" 2>&1
    fi
    
    # Delete the batch from engram
    rm -rf "${BATCH_DIRS[@]}"
    
    DONE=$END
    ZIPSZ=$(du -h "$LOCAL_ZIP" 2>/dev/null | cut -f1)
    echo "  [$DONE/$TOTAL] zipped+deleted | zip=$ZIPSZ"
done

echo ""
echo "=== Moving zip to engram/tmp ==="
mkdir -p "$MOUNT/tmp"
cp "$LOCAL_ZIP" "$MOUNT/tmp/backup.zip"
rm -f "$LOCAL_ZIP"
echo "Moved."

echo ""
echo "=== Generating checksum ==="
sha256sum "$MOUNT/tmp/backup.zip" > "$MOUNT/tmp/mda.txt"
cat "$MOUNT/tmp/mda.txt"

echo ""
echo "=== Final state ==="
ls -lh "$MOUNT/tmp/"
df -h "$MOUNT"
echo "DONE"
