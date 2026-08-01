#!/usr/bin/env python3
"""Random copy/move/duplicate operations on ENGRAM-fs."""

import os
import random
import shutil
import time

MOUNT = "/mnt/engram"
TARGET_MB = 100
OPS_LOG = []

def get_all_files():
    files = []
    for root, _, fnames in os.walk(MOUNT):
        for f in fnames:
            files.append(os.path.join(root, f))
    return files

def get_all_dirs():
    dirs = []
    for root, dnames, _ in os.walk(MOUNT):
        for d in dnames:
            dirs.append(os.path.join(root, d))
    return dirs

def random_name(prefix, ext):
    return f"{prefix}_{random.randint(10000,99999)}.{ext}"

def main():
    print("Scanning filesystem...")
    all_files = get_all_files()
    all_dirs = get_all_dirs()
    print(f"  Found {len(all_files)} files in {len(all_dirs)} dirs\n")

    # Create target dirs for reorganization
    mix_dirs = []
    for i in range(5):
        d = os.path.join(MOUNT, f"mix_{i:02d}")
        os.makedirs(d, exist_ok=True)
        mix_dirs.append(d)
    print(f"  Created 5 mix dirs\n")

    copied_bytes = 0
    moved_bytes = 0
    duped_bytes = 0
    copies = 0
    moves = 0
    dupes = 0
    errors = 0
    start = time.time()

    target_bytes = TARGET_MB * 1024 * 1024
    total_bytes = 0

    while total_bytes < target_bytes:
        op = random.choices(["copy", "move", "dup"], weights=[50, 30, 20])[0]
        src = random.choice(all_files)

        try:
            sz = os.path.getsize(src)
        except OSError:
            continue

        if op == "copy":
            # Copy file to a random mix dir
            dst_dir = random.choice(mix_dirs)
            _, ext = os.path.splitext(src)
            dst = os.path.join(dst_dir, random_name("cp", ext.lstrip('.') or "bin"))
            try:
                shutil.copy2(src, dst)
                copied_bytes += sz
                copies += 1
                total_bytes += sz
                all_files.append(dst)
            except OSError as e:
                errors += 1

        elif op == "move":
            # Move file to a different dir
            src_dir = os.path.dirname(src)
            dst_dir = random.choice(mix_dirs + all_dirs[:50])
            if dst_dir == src_dir:
                continue
            base = os.path.basename(src)
            dst = os.path.join(dst_dir, f"mv_{base}")
            try:
                shutil.move(src, dst)
                moved_bytes += sz
                moves += 1
                total_bytes += sz
                all_files.remove(src)
                all_files.append(dst)
            except OSError:
                errors += 1

        elif op == "dup":
            # Duplicate file in same dir with new name
            src_dir = os.path.dirname(src)
            _, ext = os.path.splitext(src)
            dst = os.path.join(src_dir, random_name("dup", ext.lstrip('.') or "bin"))
            try:
                shutil.copy2(src, dst)
                duped_bytes += sz
                dupes += 1
                total_bytes += sz
                all_files.append(dst)
            except OSError:
                errors += 1

        done_mb = total_bytes / (1024 * 1024)
        if (copies + moves + dupes) % 50 == 0:
            elapsed = time.time() - start
            print(f"  {done_mb:>6.1f} MB | {copies} copies | {moves} moves | "
                  f"{dupes} dupes | {errors} err | {elapsed:.0f}s",
                  end='\r', flush=True)

    elapsed = time.time() - start
    print(f"\n")
    print(f"=== SHUFFLE COMPLETE ===")
    print(f"  Copies:     {copies:>6} ({copied_bytes/1024/1024:.1f} MB)")
    print(f"  Moves:      {moves:>6} ({moved_bytes/1024/1024:.1f} MB)")
    print(f"  Duplicates: {dupes:>6} ({duped_bytes/1024/1024:.1f} MB)")
    print(f"  Errors:     {errors:>6}")
    print(f"  Total:      {total_bytes/1024/1024:.1f} MB in {elapsed:.1f}s")
    print(f"  Rate:       {(copies+moves+dupes)/elapsed:.0f} ops/s")

    st = os.statvfs(MOUNT)
    used = ((st.f_blocks - st.f_bfree) * st.f_frsize) / (1024**3)
    free = (st.f_bfree * st.f_frsize) / (1024**3)
    total_files_now = sum(1 for _ in os.scandir(MOUNT) if True)
    print(f"\n  Disk: {used:.2f} GB used / {free:.2f} GB free")
    print(f"  Files now: {len(get_all_files())}")

if __name__ == "__main__":
    main()
