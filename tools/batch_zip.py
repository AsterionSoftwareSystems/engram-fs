#!/usr/bin/env python3
"""Batch tar+delete: 5 dirs at a time into /mnt/engram/tmp/"""

import os
import subprocess
import hashlib
import time
import shutil

MOUNT = "/mnt/engram"
TMP = os.path.join(MOUNT, "tmp")
BATCH = 5

def main():
    # Clean previous tmp
    if os.path.exists(TMP):
        shutil.rmtree(TMP, ignore_errors=True)
    os.makedirs(TMP, exist_ok=True)

    dirs = sorted([
        d for d in os.listdir(MOUNT)
        if os.path.isdir(os.path.join(MOUNT, d)) and d != "tmp"
    ])
    total = len(dirs)
    print(f"Total dirs: {total}, batches of {BATCH}")
    print(f"Output: {TMP}\n")

    batch_num = 0
    processed = 0
    errors = 0
    start = time.time()

    while dirs:
        batch = dirs[:BATCH]
        dirs = dirs[BATCH:]
        batch_num += 1

        arcname = f"batch_{batch_num:04d}.tar.gz"
        arcpath = os.path.join(TMP, arcname)

        print(f"  B{batch_num:>3}: {batch[0]}..{batch[-1]} ", end="", flush=True)

        # tar from MOUNT
        cmd = ["tar", "czf", arcpath] + batch
        r = subprocess.run(cmd, cwd=MOUNT, capture_output=True, timeout=600)
        if r.returncode != 0:
            err = r.stderr.decode().strip()[:120]
            print(f"FAIL({r.returncode}): {err}")
            errors += 1
            continue

        sz = os.path.getsize(arcpath)

        # rm -rf each dir
        for d in batch:
            dpath = os.path.join(MOUNT, d)
            shutil.rmtree(dpath, ignore_errors=True)

        processed += len(batch)
        elapsed = time.time() - start
        rate = processed / elapsed if elapsed > 0 else 0
        remain = total - processed
        eta = remain / rate if rate > 0 else 0
        print(f"OK {sz//1024:>5}KB | {processed}/{total} | {rate:.1f}d/s | ~{eta:.0f}s left")

    elapsed = time.time() - start
    print(f"\n=== Phase 1 done: {batch_num} batches, {processed} dirs, {errors} errors, {elapsed:.0f}s ===\n")

    # Checksum
    print("Computing checksums...")
    arcs = sorted([f for f in os.listdir(TMP) if f.endswith(".tar.gz")])
    combined_sha = hashlib.sha256()
    total_size = 0
    per_file = []

    for a in arcs:
        apath = os.path.join(TMP, a)
        h = hashlib.sha256()
        with open(apath, "rb") as f:
            while True:
                chunk = f.read(65536)
                if not chunk:
                    break
                h.update(chunk)
                combined_sha.update(chunk)
        sz = os.path.getsize(apath)
        total_size += sz
        per_file.append((a, h.hexdigest(), sz))

    digest = combined_sha.hexdigest()

    mda = os.path.join(TMP, "mda.txt")
    with open(mda, "w") as f:
        f.write(f"ENGRAM-fs Backup Manifest\n")
        f.write(f"========================\n")
        f.write(f"Date: {time.strftime('%Y-%m-%d %H:%M:%S')}\n")
        f.write(f"Dirs processed: {processed}\n")
        f.write(f"Archives: {len(arcs)}\n")
        f.write(f"Total size: {total_size:,} bytes ({total_size/1024/1024:.1f} MB)\n")
        f.write(f"SHA256(combined): {digest}\n")
        f.write(f"\nPer-archive checksums:\n")
        for name, h, sz in per_file:
            f.write(f"  {h}  {name}  ({sz:,} bytes)\n")

    print(f"\nSHA256 combined: {digest}")
    print(f"Total archives:  {total_size/1024/1024:.1f} MB in {len(arcs)} files")
    print(f"Manifest: {mda}")

    # Final state
    print(f"\n=== Final engram state ===")
    remaining = [d for d in os.listdir(MOUNT) if d != "tmp"]
    print(f"  Remaining top-level items: {len(remaining)}")
    st = os.statvfs(MOUNT)
    used = ((st.f_blocks - st.f_bfree) * st.f_frsize) / (1024**3)
    free = (st.f_bfree * st.f_frsize) / (1024**3)
    print(f"  Disk: {used:.2f} GB used / {free:.2f} GB free")

if __name__ == "__main__":
    main()
