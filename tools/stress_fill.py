#!/usr/bin/env python3
"""ENGRAM-fs stress test: fill with small files until ENOSPC."""

import os
import sys
import time
import random
import string

MOUNT = "/mnt/engram"
FILE_SIZE = 1024          # 1KB per file
FILES_PER_DIR = 500       # subdirectory batching
REPETITION_RATE = 0.10    # 10% content reuse
POOL_SIZE = 200           # unique contents in reuse pool
EXTENSIONS = [
    "txt", "log", "csv", "dat", "bin", "cfg", "xml", "json",
    "ini", "md", "yml", "toml", "bak", "tmp", "raw", "hex",
]
PROGRESS_EVERY = 100


def random_name():
    return ''.join(random.choices(string.ascii_lowercase + string.digits, k=8))


def random_ext():
    return random.choice(EXTENSIONS)


def generate_content():
    return os.urandom(FILE_SIZE)


def main():
    if not os.path.ismount(MOUNT):
        print(f"ERROR: {MOUNT} is not mounted")
        sys.exit(1)

    pool = [generate_content() for _ in range(POOL_SIZE)]

    total_files = 0
    total_bytes = 0
    total_dirs = 0
    reused = 0
    errors = 0
    start = time.time()
    dir_idx = 0
    files_in_dir = 0

    current_dir = os.path.join(MOUNT, f"d{dir_idx:05d}")
    os.makedirs(current_dir, exist_ok=True)
    total_dirs += 1

    print(f"Stress test: filling {MOUNT} with 1KB files")
    print(f"  Pool: {POOL_SIZE} unique contents, {REPETITION_RATE*100:.0f}% reuse rate")
    print(f"  Dirs: {FILES_PER_DIR} files each")
    print(f"  Press Ctrl+C to stop early\n")

    try:
        while True:
            if files_in_dir >= FILES_PER_DIR:
                dir_idx += 1
                current_dir = os.path.join(MOUNT, f"d{dir_idx:05d}")
                try:
                    os.makedirs(current_dir, exist_ok=True)
                    total_dirs += 1
                except OSError as e:
                    if e.errno == 28:
                        break
                    raise
                files_in_dir = 0

            if random.random() < REPETITION_RATE:
                data = random.choice(pool)
                reused += 1
            else:
                data = generate_content()

            fname = f"{random_name()}.{random_ext()}"
            fpath = os.path.join(current_dir, fname)
            try:
                with open(fpath, 'wb') as f:
                    f.write(data)
                total_files += 1
                total_bytes += len(data)
                files_in_dir += 1
            except OSError as e:
                if e.errno == 28:
                    break
                elif e.errno == 17:
                    continue
                else:
                    errors += 1
                    if errors > 50:
                        print(f"\nToo many errors. Last: {e}")
                        break
                    continue

            if total_files % PROGRESS_EVERY == 0:
                elapsed = time.time() - start
                rate = total_files / elapsed if elapsed > 0 else 0
                mb = total_bytes / (1024 * 1024)
                print(f"  {total_files:>8} files | {mb:>7.1f} MB | "
                      f"{total_dirs:>4} dirs | {rate:>6.0f} files/s | "
                      f"{reused:>6} reused | {errors} err",
                      end='\r', flush=True)

    except KeyboardInterrupt:
        print("\n\nInterrupted by user.")

    elapsed = time.time() - start
    rate = total_files / elapsed if elapsed > 0 else 0
    mb = total_bytes / (1024 * 1024)

    print(f"\n")
    print(f"=== STRESS TEST COMPLETE ===")
    print(f"  Files created:  {total_files:,}")
    print(f"  Data written:   {mb:,.1f} MB ({total_bytes:,} bytes)")
    print(f"  Directories:    {total_dirs:,}")
    print(f"  Reused content: {reused:,} ({reused/max(total_files,1)*100:.1f}%)")
    print(f"  Errors:         {errors}")
    print(f"  Time:           {elapsed:.1f}s")
    print(f"  Rate:           {rate:.0f} files/s")

    st = os.statvfs(MOUNT)
    total_gb = (st.f_blocks * st.f_frsize) / (1024**3)
    used_gb = ((st.f_blocks - st.f_bfree) * st.f_frsize) / (1024**3)
    free_gb = (st.f_bfree * st.f_frsize) / (1024**3)
    print(f"  Disk: {used_gb:.2f} GB used / {total_gb:.2f} GB total / {free_gb:.2f} GB free")


if __name__ == "__main__":
    main()
