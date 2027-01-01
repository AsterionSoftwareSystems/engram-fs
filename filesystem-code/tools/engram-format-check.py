#!/usr/bin/env python3
"""engram-format-check.py: clean-room ENGRAM-fs image checker.

Written ONLY from docs/ENGRAM-FORMAT-SPEC.md (DRAFT).
SPEC_PROBLEMS below are what the clean-room pass found; the spec's Errata E1-E10 resolve them.  No source code was consulted.
Section references: "P1 §n" = Part 1 section n, "P2 §2.n" = Part 2, "P3 §3.n" = Part 3.
(Part 1 and Part 2 both have a "§2.x" numbering; see SPEC PROBLEMS.)

Usage: engram-format-check.py IMAGE [--quiet] [--problems]
Exit 0 only if every check passes.  Standard library only.
"""
import hashlib
import os
import shutil
import struct
import subprocess
import sys

BS = 4096                       # P1 §1.1
ADDR_INVALID = 0xFFFFFFFFFFFFFFFF
RING = 64                       # P1 §1.1 CHECKPOINT_AREA_BLOCKS
SB_MAGIC = 0x454E4653           # P1 §1.2
BT_V1 = 0x42545245              # P1 §1.2
BT_V2 = 0x32545245
EXTO_MAGIC = 0x4558544F         # P2 §2.3.3
MAX_DEPTH = 64                  # P1 §6.4
T_OMAP, T_INODE, T_DIR, T_XATTR, T_REFC, T_CSUM, T_VCAT, T_SNAP = 1, 2, 3, 4, 5, 6, 7, 8

# --------------------------------------------------------------------------
# Result bookkeeping
# --------------------------------------------------------------------------
RESULTS = []
QUIET = False


def check(cond, sec, name, detail=""):
    RESULTS.append((bool(cond), sec, name, detail))
    if not QUIET or not cond:
        print("[%s] %-10s %s%s" % ("PASS" if cond else "FAIL", sec, name,
                                   (": " + detail) if detail else ""))
    return bool(cond)


def info(sec, msg):
    print("[INFO] %-10s %s" % (sec, msg))


# --------------------------------------------------------------------------
# Checksums (P1 §1.3)
# --------------------------------------------------------------------------
def fletcher64(data):
    # P1 §1.3 Fletcher-64: u32 LE words, no per-step reduction
    n = len(data) // 4
    s1 = s2 = 0
    for (w,) in struct.iter_unpack("<I", data[:n * 4]):
        s1 += w
        s2 += s1
    M = 0xFFFFFFFF
    c1 = M - ((s1 + s2) % M)
    c2 = M - ((s1 + c1) % M)
    return (c2 << 32) | c1


def _crc_table():
    t = []
    for i in range(256):
        c = i
        for _ in range(8):
            c = (c >> 1) ^ 0x82F63B78 if c & 1 else c >> 1
        t.append(c)
    return t


_CRC_T = _crc_table()


def crc32c(data):
    # P1 §1.3 CRC32C, reflected 0x82F63B78, init/xorout 0xFFFFFFFF
    c = 0xFFFFFFFF
    t = _CRC_T
    for b in data:
        c = t[(c ^ b) & 0xFF] ^ (c >> 8)
    return c ^ 0xFFFFFFFF


def selftest():
    # P1 §1.3 test vectors
    ok = fletcher64(struct.pack("<2I", 1, 2)) == 0x00000004FFFFFFF8
    ok &= fletcher64(struct.pack("<4I", 1, 2, 3, 4)) == 0x00000014FFFFFFE1
    ok &= fletcher64(bytes(4088)) == 0xFFFFFFFFFFFFFFFF
    check(ok, "P1 §1.3", "Fletcher-64 test vectors")
    check(crc32c(b"123456789") == 0xE3069283 and crc32c(b"") == 0,
          "P1 §1.3", "CRC32C test vectors")


def u8(b, o): return b[o]
def u16(b, o): return struct.unpack_from("<H", b, o)[0]
def u32(b, o): return struct.unpack_from("<I", b, o)[0]
def u64(b, o): return struct.unpack_from("<Q", b, o)[0]


def absent(p):
    # P1 §1.1 null pointers: 0 and u64::MAX both mean absent
    return p == 0 or p == ADDR_INVALID


def ceil_div(a, b):
    return (a + b - 1) // b


# --------------------------------------------------------------------------
# Image
# --------------------------------------------------------------------------
class Image:
    def __init__(self, path):
        with open(path, "rb") as f:
            self.data = f.read()
        self.dev_blocks = len(self.data) // BS

    def blk(self, a):
        if a < 0 or a >= self.dev_blocks:
            raise ValueError("block %d outside device" % a)
        return self.data[a * BS:(a + 1) * BS]


# --------------------------------------------------------------------------
# Superblock (P1 §2) and checkpoint ring (P1 §3)
# --------------------------------------------------------------------------
SB_FIELDS = [  # P1 §2.1 layout
    ("magic", 0, "I"), ("version", 4, "I"), ("block_size", 8, "I"),
    ("block_count", 16, "Q"), ("bitmap_start", 24, "Q"), ("bitmap_block_count", 32, "Q"),
    ("refcount_start", 40, "Q"), ("refcount_block_count", 48, "Q"),
    ("checkpoint_seq", 56, "Q"), ("volume_root", 64, "Q"), ("next_inode_id", 72, "Q"),
    ("used_blocks", 80, "Q"), ("omap_root", 88, "Q"), ("next_oid", 96, "Q"),
    ("snapshot_catalog_root", 104, "Q"), ("refcount_tree_root", 112, "Q"),
    ("sampling_factor", 120, "Q"), ("omap_root_crc32c", 128, "I"),
    ("refcount_root_crc32c", 132, "I"), ("snapshot_catalog_root_crc32c", 136, "I"),
    ("cib_start", 140, "Q"), ("cib_block_count", 148, "Q"),
    ("volume_catalog_root", 156, "Q"), ("volume_catalog_root_crc32c", 164, "I"),
    ("cab_start", 168, "Q"), ("cab_block_count", 176, "Q"),
    ("container_omap_root", 184, "Q"), ("container_omap_next_oid", 192, "Q"),
    ("integrity_level", 200, "B"), ("sub_version", 201, "B"), ("label_len", 202, "B"),
    ("checksum_tree_root", 460, "Q"), ("bitmap_crc32c", 468, "I"),
    ("ckb_block", 472, "Q"), ("ckb_mirror", 480, "Q"), ("ckb_generation", 488, "Q"),
    ("ckb_crc32c", 496, "I"),
]


def parse_sb(b):
    sb = {}
    for name, off, fmt in SB_FIELDS:
        sb[name] = struct.unpack_from("<" + fmt, b, off)[0]
    # P1 §2.1: label decoded lossily
    sb["label"] = b[203:203 + sb["label_len"]].decode("utf-8", "replace")
    return sb


def sb_validate(sb, dev_blocks):
    """P1 §2.3 rules 1-6.  Returns list of failure strings."""
    errs = []
    if sb["block_size"] != BS:
        errs.append("block_size")                                       # rule 1
    if not (0 < sb["block_count"] <= dev_blocks):
        errs.append("block_count")                                      # rule 2
    if sb["bitmap_block_count"] != ceil_div(sb["block_count"], 32768):
        errs.append("bitmap_block_count")                               # rule 3
    regions = [("bitmap", sb["bitmap_start"], sb["bitmap_block_count"]),
               ("refcount", sb["refcount_start"], sb["refcount_block_count"]),
               ("cib", sb["cib_start"], sb["cib_block_count"]),
               ("cab", sb["cab_start"], sb["cab_block_count"])]
    live = []
    for n, s, c in regions:                                             # rule 4
        if c == 0:
            continue
        if s < RING or s + c > 0xFFFFFFFFFFFFFFFF or s + c > sb["block_count"]:
            errs.append("region " + n)
        live.append((n, s, c))
    for i in range(len(live)):                                          # rule 5
        for j in range(i + 1, len(live)):
            a, b_ = live[i], live[j]
            if a[1] < b_[1] + b_[2] and b_[1] < a[1] + a[2]:
                errs.append("overlap %s/%s" % (a[0], b_[0]))
    if sb["sub_version"] > 26:
        errs.append("sub_version")                                      # rule 6
    return errs


def read_slot(img, i):
    """P1 §3.3 slot validity, steps 1-5. Returns (sb or None, reason)."""
    try:
        b = img.blk(i)                                                   # step 1
    except ValueError:
        return None, "unreadable"
    if u64(b, 4088) != fletcher64(b[:4088]):                             # step 2
        return None, "fletcher"
    sb = parse_sb(b)
    if sb["magic"] != SB_MAGIC or sb["version"] != 8:                    # step 3
        return None, "magic/version"
    errs = sb_validate(sb, img.dev_blocks)                               # step 4
    if errs:
        return None, "validate:" + ",".join(errs)
    for root, crc in (("omap_root", "omap_root_crc32c"),                 # step 5
                      ("refcount_tree_root", "refcount_root_crc32c")):
        a, c = sb[root], sb[crc]
        if c != 0 and not absent(a):
            if a >= sb["block_count"] or a >= img.dev_blocks:
                return None, root + " out of range"
            if crc32c(img.blk(a)) != c:
                return None, crc + " mismatch"
    return sb, "ok"


def select_checkpoint(img):
    # P1 §3.3: scan all 64 slots, highest seq, tie -> canonical, else lowest slot
    valid = []
    for i in range(RING):
        sb, why = read_slot(img, i)
        if sb is not None:
            valid.append((i, sb))
    check(len(valid) > 0, "P1 §3.3", "at least one valid checkpoint slot",
          "valid slots %s" % [(i, s["checkpoint_seq"]) for i, s in valid])
    if not valid:
        return None, None
    top = max(s["checkpoint_seq"] for _, s in valid)
    tied = [(i, s) for i, s in valid if s["checkpoint_seq"] == top]
    chosen = None
    for i, s in tied:
        if i == top % RING:
            chosen = (i, s)
    if chosen is None:
        chosen = tied[0]
    check(True, "P1 §3.3", "selected slot", "slot %d seq %d (canonical=%s)"
          % (chosen[0], top, chosen[0] == top % RING))
    # P1 §3.2: valid sequences are strictly increasing in commit order -> unique
    seqs = [s["checkpoint_seq"] for _, s in valid]
    check(len(seqs) == len(set(seqs)), "P1 §3.2", "valid slot sequence numbers are unique")
    return chosen


# --------------------------------------------------------------------------
# B-tree nodes (P1 §6)
# --------------------------------------------------------------------------
class NodeError(Exception):
    pass


def parse_node(raw, addr):
    """P1 §6: verify Fletcher, magic, then parse.  Raises NodeError."""
    if u64(raw, 4088) != fletcher64(raw[:4088]):                         # §6.2 order: Fletcher first
        raise NodeError("fletcher64 mismatch at block %d" % addr)
    magic = u32(raw, 0)
    if magic == BT_V1:                                                   # §6 table
        v, end = 1, 4088
    elif magic == BT_V2:
        v, end = 2, 4064
    else:
        raise NodeError("bad magic 0x%08x at block %d" % (magic, addr))
    flags, nk = u32(raw, 4), u32(raw, 8)
    if nk > 1018:                                                        # §6.1
        raise NodeError("num_keys %d > 1018" % nk)
    leaf = bool(flags & 1)
    node = {"addr": addr, "v": v, "leaf": leaf, "nk": nk, "flags": flags,
            "reserved": u32(raw, 12), "keys": [], "vals": [], "children": []}
    o = 16
    if leaf:                                                             # §6.2 leaf entry
        for _ in range(nk):
            if o + 4 > end:
                raise NodeError("entry header past %d" % end)
            kl, vl = u16(raw, o), u16(raw, o + 2)
            o += 4
            if o + kl + vl > end:                                        # §6.2 entry bound
                raise NodeError("entry past entry area end %d at block %d" % (end, addr))
            node["keys"].append(raw[o:o + kl])
            node["vals"].append(raw[o + kl:o + kl + vl])
            o += kl + vl
    else:                                                                # §6.2 internal node
        if o + 8 > end:
            raise NodeError("child0 past end")
        node["children"].append(u64(raw, o))
        o += 8
        for _ in range(nk):
            if o + 2 > end:
                raise NodeError("key header past end")
            kl = u16(raw, o)
            o += 2
            if o + kl + 8 > end:
                raise NodeError("internal entry past entry area end %d at block %d" % (end, addr))
            node["keys"].append(raw[o:o + kl])
            node["children"].append(u64(raw, o + kl))
            o += kl + 8
    node["entries_end"] = o
    node["pad_zero"] = raw[o:end] == bytes(end - o)                      # §6.2 zero after last entry
    if v == 2:                                                           # §6.3 trailer
        node["t_oid"] = u64(raw, 4064)
        node["t_xid"] = u64(raw, 4072)
        node["t_type"] = u32(raw, 4080)
        node["t_res"] = u32(raw, 4084)
    # §6.4 strictly ascending keys, bytewise
    node["ascending"] = all(node["keys"][i] < node["keys"][i + 1] for i in range(nk - 1))
    return node


class Tree:
    """Walk one B-tree.  resolve(ptr) -> (phys, mapping_xid) ; physical trees: identity."""

    def __init__(self, img, name, root, resolve, routed, exp_type, sec):
        self.img, self.name, self.root = img, name, root
        self.resolve, self.routed, self.exp_type, self.sec = resolve, routed, exp_type, sec
        self.nodes = []          # parsed nodes
        self.blocks = set()      # physical addresses of nodes
        self.entries = []        # (key, val) leaf order
        self.errors = []
        self.v1 = self.v2 = 0

    def walk(self):
        if absent(self.root):
            return self
        self._walk(self.root, 0, None, None)
        return self

    def _walk(self, ptr, depth, lo, hi):
        if depth > MAX_DEPTH:                                            # P1 §6.4 bound descent
            self.errors.append("depth > %d" % MAX_DEPTH)
            return
        try:
            phys, mxid = self.resolve(ptr)
        except KeyError as e:
            self.errors.append("unresolvable pointer %s" % e)
            return
        if phys in self.blocks:
            self.errors.append("node %d visited twice (cycle/shared)" % phys)
            return
        try:
            raw = self.img.blk(phys)
            n = parse_node(raw, phys)
        except (NodeError, ValueError) as e:
            self.errors.append(str(e))
            return
        self.blocks.add(phys)
        self.nodes.append(n)
        if n["v"] == 1:
            self.v1 += 1
        else:
            self.v2 += 1
            # P1 §6.3 identity validation
            if self.routed:
                if n["t_oid"] != ptr:
                    self.errors.append("V2 trailer oid %d != OID %d" % (n["t_oid"], ptr))
                if mxid and n["t_xid"] != mxid:
                    self.errors.append("V2 trailer xid %d != mapping xid %d (node %d)"
                                       % (n["t_xid"], mxid, phys))
            else:
                if n["t_oid"] != phys:   # SHOULD
                    self.errors.append("physical V2 trailer oid %d != addr %d" % (n["t_oid"], phys))
            if self.exp_type is not None and n["t_type"] != self.exp_type:  # SHOULD
                self.errors.append("node %d type %d != expected %d" % (phys, n["t_type"], self.exp_type))
            if self.exp_type is None:
                # P1 §6.3: types 4 and 8 never written; untyped trees always V1
                self.errors.append("untyped tree has V2 node %d (type %d)" % (phys, n["t_type"]))
        if not n["ascending"]:
            self.errors.append("keys not strictly ascending in node %d" % phys)
        if not n["pad_zero"]:
            self.errors.append("non-zero bytes after last entry in node %d" % phys)
        # P1 §6.4 invariant key[i-1] <= k < key[i]
        for k in n["keys"]:
            if (lo is not None and k < lo) or (hi is not None and k >= hi):
                self.errors.append("key %r outside separator range in node %d" % (k[:16], phys))
                break
        if n["leaf"]:
            self.entries.extend(zip(n["keys"], n["vals"]))
        else:
            ks = n["keys"]
            for i, c in enumerate(n["children"]):
                clo = ks[i - 1] if i > 0 else lo
                chi = ks[i] if i < len(ks) else hi
                self._walk(c, depth + 1, clo, chi)

    def report(self):
        ok = check(not self.errors, self.sec, "B-tree %s (P1 §6 nodes/trailer/order/bounds)" % self.name,
                   "%d nodes (V1 %d, V2 %d), %d entries%s" %
                   (len(self.nodes), self.v1, self.v2, len(self.entries),
                    "" if not self.errors else "; " + "; ".join(self.errors[:5])))
        # P1 §6.4 leaf-order ascending across the whole tree
        ks = [k for k, _ in self.entries]
        check(all(ks[i] < ks[i + 1] for i in range(len(ks) - 1)), "P1 §6.4",
              "tree %s keys globally ascending (bytewise)" % self.name)
        return ok


def physical(ptr):
    return ptr, 0


# --------------------------------------------------------------------------
# Omap (P1 §7)
# --------------------------------------------------------------------------
def load_omap(img, name, root, next_oid, sec="P1 §7"):
    t = Tree(img, name, root, physical, False, T_OMAP, sec).walk()
    t.report()
    m = {}
    bad = []
    for k, v in t.entries:
        if len(k) != 8:
            bad.append("key len %d" % len(k))
            continue
        oid = u64(k, 0)
        if len(v) < 8:                                                   # P1 §7 value validation
            bad.append("oid %d value len %d" % (oid, len(v)))
            continue
        phys = u64(v, 0)
        if phys == ADDR_INVALID:
            bad.append("oid %d -> u64::MAX" % oid)
            continue
        xid = u64(v, 8) if len(v) >= 16 else 0                           # 8 bytes -> xid 0; 9-15 as 8
        if oid == 0 or oid == ADDR_INVALID:                              # P1 §7 OID reservations
            bad.append("reserved oid %d" % oid)
        if next_oid and oid >= next_oid:                                 # SHOULD
            bad.append("oid %d >= next_oid %d" % (oid, next_oid))
        if phys >= img.dev_blocks:
            bad.append("oid %d -> %d out of device" % (oid, phys))
        m[oid] = (phys, xid)
    check(not bad, sec, "omap %s mappings valid" % name,
          "%d mappings %s%s" % (len(m), sorted((o, p, x) for o, (p, x) in m.items())[:12],
                                "" if not bad else "; " + "; ".join(bad[:5])))

    def resolve(oid):
        if oid not in m:
            raise KeyError("OID %d not in omap %s" % (oid, name))
        return m[oid]
    return m, resolve, t.blocks


# --------------------------------------------------------------------------
# Inodes (P2 §2.2, §2.3)
# --------------------------------------------------------------------------
def parse_inode(key, v, sb, img):
    """Returns (inode dict, list of errors, overflow blocks)."""
    errs = []
    ino = {}
    if len(v) < 80:                                                      # P2 §2.2.2 rule 1
        return None, ["value length %d < 80" % len(v)], set()
    if len(v) >= 84 and v[10] == 0xCC:                                   # rule 2: v4
        ino["ver"] = 4
        if u32(v, 80) != crc32c(v[:80]):
            errs.append("v4 inode CRC mismatch")
        ea = 84
    else:                                                                # rule 3: v3
        ino["ver"] = 3
        ea = 80
    ino["id"] = u64(v, 0)
    ino["type"] = v[8]
    ino["flags"] = v[9]
    ino["link_count"] = u32(v, 12)
    ino["size"] = u64(v, 16)
    ino["mode"] = u32(v, 56) & 0o7777                                    # P2 §2.2.3 mode
    ino["uid"], ino["gid"] = u32(v, 60), u32(v, 64)
    ne = u32(v, 68)
    ino["overflow"] = bool(ne & 0x80000000)
    ino["count"] = ne & 0x7FFFFFFF
    ino["xattr_root"] = u64(v, 72)
    if len(key) != 8 or u64(key, 0) != ino["id"]:                        # P2 §2.2.3 id == key
        errs.append("id %d != key" % ino["id"])
    if ino["type"] not in (1, 2, 3):                                     # type
        errs.append("bad type %d" % ino["type"])
    if ino["flags"] & 0xE0:                                              # P2 §2.2.5 undefined bits
        errs.append("undefined flag bits 0x%02x" % ino["flags"])
    ext = []
    ovf = set()
    if not ino["overflow"]:                                              # P2 §2.3.2 inline
        if len(v) < ea + 16 * ino["count"]:
            errs.append("inline extents truncated")
        else:
            for i in range(ino["count"]):
                ext.append((u64(v, ea + 16 * i), u64(v, ea + 16 * i + 8)))
            if len(v) != ea + 16 * ino["count"]:                         # SHOULD exactly that long
                errs.append("value len %d != %d" % (len(v), ea + 16 * ino["count"]))
        if ino["count"] > 200:                                           # threshold (writer MUST)
            errs.append("inline count %d > 200" % ino["count"])
    else:                                                                # P2 §2.3.3 overflow chain
        if len(v) < ea + 8:
            errs.append("overflow pointer missing")
        else:
            if ino["ver"] == 4 and len(v) != 92:
                errs.append("overflow value length %d != 92" % len(v))
            a = u64(v, ea)
            seen = set()
            while a != 0:
                if a in seen:                                            # MUST reject a loop
                    errs.append("overflow loop at %d" % a)
                    break
                seen.add(a)
                try:
                    b = img.blk(a)
                except ValueError:
                    errs.append("overflow block %d out of device" % a)
                    break
                if u32(b, 0) != EXTO_MAGIC:
                    errs.append("overflow magic at %d" % a)
                    break
                if u64(b, 4088) != fletcher64(b[:4088]):
                    errs.append("overflow fletcher at %d" % a)
                    break
                c = u32(b, 12)
                if c > 254:
                    errs.append("overflow count %d > 254" % c)
                    break
                for i in range(c):
                    ext.append((u64(b, 16 + 16 * i), u64(b, 24 + 16 * i)))
                if b[16 + 16 * c:4088] != bytes(4088 - 16 - 16 * c):
                    errs.append("overflow padding non-zero at %d" % a)
                a = u64(b, 4)
            ovf = seen
            if len(ext) != ino["count"]:                                 # SHOULD equal total_count
                errs.append("overflow sum %d != total_count %d" % (len(ext), ino["count"]))
    # P2 §2.3.1 extent validation (File/Symlink only)
    if ino["type"] in (1, 3):
        for s, c in ext:
            if c == 0:
                errs.append("zero-count extent")
            if s != 0 and (s + c > 0xFFFFFFFFFFFFFFFF or s + c > sb["block_count"]):
                errs.append("extent (%d,%d) out of bounds" % (s, c))
    ino["extents"] = ext
    holes = any(s == 0 for s, _ in ext)
    if ino["type"] == 1 and not (ino["flags"] & 0x01):
        if holes and not (ino["flags"] & 0x10):                          # P2 §2.2.5 SPARSE
            errs.append("hole without SPARSE flag")
        if (ino["flags"] & 0x10) and not holes:
            errs.append("SPARSE flag without hole (warning)")
    if ino["flags"] & 0x01 and ino["type"] != 1:                         # COMPRESSED only on File
        errs.append("COMPRESSED on non-file")
    if ino["type"] == 2:                                                 # P2 §2.4.1
        if ino["size"] != 0:
            errs.append("directory size %d != 0" % ino["size"])
        if len(ext) not in (0, 1):
            errs.append("directory with %d extents" % len(ext))
    return ino, errs, ovf


def walk_volume(img, sb, label, omap_root, omap_next, inode_root, sec_prefix=""):
    """Load volume omap + inode tree + xattr trees + dir trees.  Returns a dict."""
    vol = {"label": label}
    om, resolve, om_blocks = load_omap(img, label + " volume omap", omap_root, omap_next,
                                       "P1 §7")
    vol["omap"], vol["resolve"] = om, resolve
    reach = set(om_blocks)
    meta_reach = set(om_blocks)          # tree/overflow blocks (non-data)
    data_refs = {}                       # phys -> number of extent refs
    t = Tree(img, label + " inode tree", inode_root, resolve, True, T_INODE, "P2 §2.2.1").walk()
    t.report()
    reach |= t.blocks
    meta_reach |= t.blocks
    inodes = {}
    bad = []
    v3 = v4 = 0
    for k, v in t.entries:
        ino, errs, ovf = parse_inode(k, v, sb, img)
        if ino is None:
            bad.append("key %s: %s" % (k.hex(), errs))
            continue
        if ino["ver"] == 3:
            v3 += 1
        else:
            v4 += 1
        if errs:
            bad.append("inode %d: %s" % (ino["id"], "; ".join(errs)))
        inodes[ino["id"]] = ino
        reach |= ovf
        meta_reach |= ovf
        ino["ovf_blocks"] = ovf
        if ino["type"] in (1, 3):
            for s, c in ino["extents"]:
                if s:
                    for a in range(s, s + c):
                        data_refs[a] = data_refs.get(a, 0) + 1
                        reach.add(a)
    check(not bad, "P2 §2.2", "%s inode records (v3/v4 + CRC + extents + overflow)" % label,
          "%d inodes (v4 %d, v3 %d)%s" % (len(inodes), v4, v3, "" if not bad else "; " + " | ".join(bad[:6])))
    check(not (v3 and v4), "P2 §2.2.2", "%s no v3 records alongside v4 (SHOULD warn)" % label)
    check(1 in inodes and inodes[1]["type"] == 2, "P2 §2.4.1", "%s root inode 1 is a directory" % label)
    reserved = [i for i in inodes if 2 <= i <= 63 or i == 0]
    check(not reserved, "P2 §2.2.1", "%s no reserved inode numbers 0,2..63 in use" % label, str(reserved))
    # xattr trees (P2 §2.5)
    for iid, ino in sorted(inodes.items()):
        ino["xattrs"] = {}
        if ino["xattr_root"] == 0:
            continue
        xt = Tree(img, "%s xattr(ino %d)" % (label, iid), ino["xattr_root"], resolve, True, None,
                  "P2 §2.5").walk()
        xt.report()
        reach |= xt.blocks
        meta_reach |= xt.blocks
        xbad = []
        for k, v in xt.entries:
            if not (1 <= len(k) <= 255) or b"\0" in k:                   # P2 §2.5 name limits
                xbad.append("bad name %r" % k[:32])
            try:
                k.decode("utf-8")
            except UnicodeDecodeError:
                xbad.append("non-UTF-8 name")
            ino["xattrs"][k] = v
        if xbad:
            check(False, "P2 §2.5", "%s xattr names (ino %d)" % (label, iid), "; ".join(xbad))
    # directory trees (P2 §2.4)
    dirs = {}
    for iid, ino in sorted(inodes.items()):
        if ino["type"] != 2 or not ino["extents"]:
            continue
        oid = ino["extents"][0][0]
        if ino["extents"][0][1] != 1:
            check(False, "P2 §2.4.1", "%s dir %d extents[0].count == 1" % (label, iid))
        dt = Tree(img, "%s dir(ino %d)" % (label, iid), oid, resolve, True, T_DIR, "P2 §2.4.2").walk()
        dt.report()
        reach |= dt.blocks
        meta_reach |= dt.blocks
        dirs[iid] = dt.entries
    vol["inodes"], vol["dirs"] = inodes, dirs
    vol["reach"], vol["meta_reach"], vol["data_refs"] = reach, meta_reach, data_refs
    vol["inode_tree"] = t
    return vol


# --------------------------------------------------------------------------
# File reading (P2 §2.3.1, §2.6)
# --------------------------------------------------------------------------
def read_extents(img, ino):
    # P2 §2.3.1 mapping rules
    size = ino["size"]
    out = bytearray()
    for s, c in ino["extents"]:
        if len(out) >= size:
            break
        if s == 0:
            out += bytes(c * BS)
        else:
            out += img.data[s * BS:(s + c) * BS]
    if len(out) < size:
        out += bytes(size - len(out))   # sparse tail zero-fill
    return bytes(out[:size])


ZSTD = shutil.which("zstd")


def read_compressed(img, sb, ino, label, name):
    """P2 §2.6.2.  Returns (data or None, errors)."""
    errs = []
    if ino["flags"] & 0x02:
        errs.append("EXTERNAL_TABLE flag set")                           # P2 §2.2.5
    if ino["flags"] & 0x14:
        errs.append("compressed inode is ENCRYPTED or SPARSE")           # P2 §2.6.1
    tbl = ino["xattrs"].get(b"engram.compression")
    if tbl is None:
        return None, errs + ["COMPRESSED flag but no engram.compression xattr"]
    if len(tbl) < 14:
        return None, errs + ["table shorter than 14"]
    algo, mode, usize, n = tbl[0], tbl[1], u64(tbl, 2), u32(tbl, 10)
    if algo != 1:
        errs.append("algo %d != 1" % algo)
    if mode != 0:
        errs.append("table_mode %d != 0" % mode)
    if n != ceil_div(usize, 65536):
        errs.append("chunk_count %d != ceil(%d/65536)" % (n, usize))
    if len(tbl) < 14 + 16 * n:
        return None, errs + ["table truncated"]
    if usize != ino["size"]:
        errs.append("uncompressed_size %d != inode.size %d (SHOULD)" % (usize, ino["size"]))
    out = bytearray()
    exp_ext = []
    raw_n = z_n = 0
    for i in range(n):
        ps, cs, crc = u64(tbl, 14 + 16 * i), u32(tbl, 22 + 16 * i), u32(tbl, 26 + 16 * i)
        clen = min(usize, (i + 1) * 65536) - i * 65536
        if cs > 65536:
            errs.append("chunk %d csize %d > 65536" % (i, cs))
            continue
        if cs == 0:
            errs.append("chunk %d csize 0" % i)
            continue
        nb = ceil_div(cs, BS)
        if ps == 0 or ps + nb > sb["block_count"]:
            errs.append("chunk %d blocks out of container" % i)
            continue
        exp_ext.append((ps, nb))
        stored = img.data[ps * BS:ps * BS + nb * BS]
        if stored[cs:] != bytes(len(stored) - cs):
            errs.append("chunk %d tail of last block not zero" % i)
        stored = stored[:cs]
        if cs == clen:
            dec = stored
            raw_n += 1
        else:
            if stored[:4] != b"\x28\xB5\x2F\xFD":
                errs.append("chunk %d zstd magic missing" % i)
                continue
            z_n += 1
            if ZSTD is None:
                errs.append("chunk %d: zstd CLI not available, cannot decode" % i)
                continue
            p = subprocess.run([ZSTD, "-d", "-c", "-q"], input=stored, capture_output=True)
            if p.returncode != 0:
                errs.append("chunk %d zstd decode failed: %s" % (i, p.stderr[:80]))
                continue
            dec = p.stdout
            if len(dec) != clen:
                errs.append("chunk %d decoded %d != clen %d" % (i, len(dec), clen))
        if crc32c(dec) != crc:
            errs.append("chunk %d uncompressed CRC mismatch" % i)
        out += dec
    # P2 §2.6.2: one extent per non-empty chunk, in chunk order
    if exp_ext != ino["extents"]:
        errs.append("inode extents %s != table-derived %s" % (ino["extents"], exp_ext))
    check(not errs, "P2 §2.6.2", "%s compressed file %s table" % (label, name),
          "%d chunks (zstd %d, raw %d), table %d bytes%s" % (n, z_n, raw_n, len(tbl),
                                                             "" if not errs else "; " + "; ".join(errs)))
    return bytes(out), errs


# --------------------------------------------------------------------------
# Main
# --------------------------------------------------------------------------
def main(path):
    img = Image(path)
    print("== ENGRAM-fs format check: %s (%d bytes, %d blocks)" % (path, len(img.data), img.dev_blocks))
    selftest()
    # P1 §1.1 container size
    check(len(img.data) > 0 and len(img.data) % BS == 0, "P1 §1.1", "container is a non-zero multiple of 4096")

    # ---------------- checkpoint + superblock ----------------
    slot, sb = select_checkpoint(img)
    if sb is None:
        return
    info("P1 §2.1", "superblock: " + ", ".join("%s=%s" % (k, (hex(v) if isinstance(v, int) and v > 0xFFFFFF else v))
                                               for k, v in sb.items()))
    raw_slot = img.blk(slot)
    check(sb["magic"] == SB_MAGIC and sb["version"] == 8 and sb["block_size"] == BS, "P1 §2.1",
          "magic/version/block_size")
    check(not sb_validate(sb, img.dev_blocks), "P1 §2.3", "superblock region rules 1-6")
    lab_end = 203 + sb["label_len"]
    check(raw_slot[12:16] == bytes(4) and raw_slot[lab_end:460] == bytes(460 - lab_end)
          and raw_slot[500:4088] == bytes(3588), "P1 §2.1", "unlisted superblock bytes are zero")
    check(sb["sub_version"] <= 26, "P1 §2.2", "sub_version <= 26", "sub_version %d" % sb["sub_version"])
    bc = sb["block_count"]
    chunk_count = ceil_div(bc, 32768)
    cib_need = ceil_div(chunk_count, 170)
    check(sb["cib_start"] == 0 or sb["cib_block_count"] == cib_need, "P1 §2.3/§4.2",
          "cib_block_count == cib_blocks_needed (SHOULD)", "%d vs %d" % (sb["cib_block_count"], cib_need))
    cab_need = 0 if sb["cib_block_count"] <= 16 else ceil_div(sb["cib_block_count"], 255)
    check(sb["cab_block_count"] == cab_need, "P1 §2.3/§4.3", "cab_block_count == cab_blocks_needed (SHOULD)",
          "%d vs %d" % (sb["cab_block_count"], cab_need))
    check(sb["refcount_block_count"] == ceil_div(bc, 1024), "P1 §2.1", "legacy refcount_block_count == ceil(bc/1024)")
    check(sb["ckb_block"] == 0, "P3 §3.4", "plain image: no CKB (encryption not exercised)")

    # ---------------- bitmap (P1 §4.1) ----------------
    bm = img.data[sb["bitmap_start"] * BS:(sb["bitmap_start"] + sb["bitmap_block_count"]) * BS]

    def used(a):
        return (bm[a >> 3] >> (a & 7)) & 1
    if sb["bitmap_crc32c"]:
        check(crc32c(bm) == sb["bitmap_crc32c"], "P1 §4.1", "bitmap_crc32c matches bitmap",
              "0x%08x" % sb["bitmap_crc32c"])
    else:
        info("P1 §4.1", "bitmap_crc32c is 0 (not recorded)")
    pad_ok = all(not used(a) for a in range(bc, len(bm) * 8))
    check(pad_ok, "P1 §4.1", "bitmap padding bits past block_count written as 0")
    nused = sum(used(a) for a in range(bc))
    info("P1 §4.1", "bitmap: %d used, %d free" % (nused, bc - nused))

    # ---------------- CIB (P1 §4.2) ----------------
    cib_entries = []
    if sb["cib_start"]:
        bad = []
        for i in range(sb["cib_block_count"]):
            b = img.blk(sb["cib_start"] + i)
            if u64(b, 4088) != fletcher64(b[:4088]):
                bad.append("CIB block %d fletcher" % i)
                continue
            nent = min(170, chunk_count - 170 * i)
            for j in range(nent):
                o = 24 * j
                idx = 170 * i + j
                e = (u64(b, o), u32(b, o + 8), u32(b, o + 12), u32(b, o + 16), u32(b, o + 20))
                cib_entries.append(e)
                addr, bbi, free, cnt, hint = e
                exp_cnt = 32768 if (idx < chunk_count - 1 or bc % 32768 == 0) else bc % 32768
                exp_free = sum(1 - used(a) for a in range(idx * 32768, idx * 32768 + exp_cnt))
                if addr != idx * 32768:
                    bad.append("chunk %d addr %d" % (idx, addr))
                if bbi != idx:
                    bad.append("chunk %d bitmap_block_index %d (SHOULD)" % (idx, bbi))
                if free != exp_free:
                    bad.append("chunk %d free_count %d != bitmap zeros %d" % (idx, free, exp_free))
                if cnt != exp_cnt:
                    bad.append("chunk %d block_count %d != %d (SHOULD)" % (idx, cnt, exp_cnt))
                if hint >= cnt:
                    bad.append("chunk %d alloc_hint %d >= %d (SHOULD)" % (idx, hint, cnt))
            if b[24 * nent:4088] != bytes(4088 - 24 * nent):
                bad.append("CIB block %d unused bytes non-zero" % i)
        check(not bad, "P1 §4.2", "CIB blocks (Fletcher, entries vs bitmap)",
              "entries %s%s" % (cib_entries[:3], "" if not bad else "; " + "; ".join(bad)))
    else:
        info("P1 §4.2", "no CIB (cib_start == 0)")

    # ---------------- CAB (P1 §4.3) ----------------
    if sb["cab_block_count"]:
        bad = []
        for i in range(sb["cab_block_count"]):
            b = img.blk(sb["cab_start"] + i)
            if u64(b, 4088) != fletcher64(b[:4088]):
                bad.append("CAB block %d fletcher" % i)
                continue
            for j in range(min(255, sb["cib_block_count"] - 255 * i)):
                ci = 255 * i + j
                a, tf = u64(b, 16 * j), u64(b, 16 * j + 8)
                if a != sb["cib_start"] + ci:
                    bad.append("CAB entry %d addr" % ci)
                exp = sum(e[2] for e in cib_entries[170 * ci:170 * ci + 170])
                if tf != exp:
                    bad.append("CAB entry %d total_free %d != %d" % (ci, tf, exp))
        check(not bad, "P1 §4.3", "CAB blocks", "; ".join(bad))
    else:
        check(sb["cab_start"] == 0, "P1 §4.3", "no CAB (cib_block_count <= 16)")

    reach = set(range(RING))                                             # ring, P1 §3.1
    for s, c in ((sb["bitmap_start"], sb["bitmap_block_count"]), (sb["cib_start"], sb["cib_block_count"]),
                 (sb["cab_start"], sb["cab_block_count"]), (sb["refcount_start"], sb["refcount_block_count"])):
        reach |= set(range(s, s + c))
    # P1 §2.1: legacy refcount region is never written (all zeros)
    lr = img.data[sb["refcount_start"] * BS:(sb["refcount_start"] + sb["refcount_block_count"]) * BS]
    check(lr == bytes(len(lr)), "P1 §2.1/§5.1", "legacy refcount region is all zeros")

    # ---------------- container omap, volume catalog (P1 §7, P2 §2.1) ----------------
    if absent(sb["container_omap_root"]):
        c_resolve = physical
        c_omap = {}
        info("P1 §7", "no container omap")
    else:
        c_omap, c_resolve, cb = load_omap(img, "container", sb["container_omap_root"],
                                          sb["container_omap_next_oid"])
        reach |= cb
    vols = []
    if sb["volume_catalog_root"] == 0:
        # P2 §2.1.1 legacy single-volume
        vols.append({"volume_id": 1, "name": "root", "inode_tree_root": sb["volume_root"],
                     "next_inode_id": sb["next_inode_id"], "used_blocks": sb["used_blocks"],
                     "omap_root": sb["omap_root"], "next_oid": sb["next_oid"], "encrypted": 0,
                     "encryption_mode": 0})
        info("P2 §2.1.1", "legacy single-volume image")
    else:
        # P1 §1.3 volume_catalog_root_crc32c over the physical block the OID resolves to
        try:
            vphys = c_resolve(sb["volume_catalog_root"])[0]
        except KeyError:
            vphys = None
        check(vphys is not None, "P2 §2.1.1", "volume_catalog_root OID resolves through container omap",
              "OID %d -> %s" % (sb["volume_catalog_root"], vphys))
        if sb["volume_catalog_root_crc32c"] and vphys is not None:
            check(crc32c(img.blk(vphys)) == sb["volume_catalog_root_crc32c"], "P1 §1.3",
                  "volume_catalog_root_crc32c matches")
        vt = Tree(img, "volume catalog", sb["volume_catalog_root"], c_resolve, not absent(sb["container_omap_root"]),
                  T_VCAT, "P2 §2.1").walk()
        vt.report()
        reach |= vt.blocks
        bad = []
        names = set()
        for k, v in vt.entries:
            if len(k) != 8:                                              # P2 §2.1.1
                bad.append("catalog key length %d" % len(k))
                continue
            r = parse_volrec(v, bad)
            if r is None:
                continue
            if r["volume_id"] != u64(k, 0):
                bad.append("volume_id %d != key %d" % (r["volume_id"], u64(k, 0)))
            if r["name"] in names:
                bad.append("duplicate volume name %r" % r["name"])
            names.add(r["name"])
            vols.append(r)
            info("P2 §2.1.2", "VolumeRecord %s" % {kk: vv for kk, vv in r.items() if kk != "uuid"})
        check(not bad and vols, "P2 §2.1.2", "VolumeRecords valid", "; ".join(bad))
    # P1 §1.3 omap_root_crc32c (also part of slot validity)
    if sb["omap_root_crc32c"]:
        check(crc32c(img.blk(sb["omap_root"])) == sb["omap_root_crc32c"], "P1 §1.3", "omap_root_crc32c matches")
    # P2 §2.1.1 / Errata E11: on catalog images the legacy superblock fields mirror the volume most
    # recently committed through a mount (not necessarily volume 1). Informative only; readers use the record.
    if sb["volume_catalog_root"]:
        m = [r["name"] for r in vols if sb["omap_root"] == r["omap_root"] and sb["volume_root"] == r["inode_tree_root"]]
        info("P2 §2.1.1", "superblock legacy fields mirror volume(s): %s (informative, E11)" % (m or "none"))

    # ---------------- volumes ----------------
    all_data_refs = {}
    data_blocks_live = set()
    live_vols = []
    for r in vols:
        label = "vol%d(%s)" % (r["volume_id"], r["name"])
        if r["encryption_mode"] > 4:
            check(False, "P2 §2.1.2", "%s encryption_mode <= 4" % label)
            continue
        if r["encrypted"]:
            info("P3 §3.1", "%s is encrypted; not decoded by this checker" % label)
            check(False, "P3 §3.1", "%s encrypted volume not supported by checker" % label)
            continue
        vol = walk_volume(img, sb, label, r["omap_root"], r["next_oid"], r["inode_tree_root"])
        vol["rec"] = r
        live_vols.append(vol)
        reach |= vol["reach"]
        for a, n in vol["data_refs"].items():
            all_data_refs[a] = all_data_refs.get(a, 0) + n
        data_blocks_live |= set(vol["data_refs"])
        over = [i for i in vol["inodes"] if i >= r["next_inode_id"]]
        check(not over, "P2 §2.1.2", "%s inode ids < next_inode_id (%d)" % (label, r["next_inode_id"]), str(over))
        ndata = len(vol["data_refs"])
        info("P2 §2.1.2", "%s used_blocks=%d, distinct data blocks referenced=%d, extent block refs=%d"
             % (label, r["used_blocks"], ndata, sum(vol["data_refs"].values())))
        check_tree_and_files(img, sb, vol, label)

    # ---------------- refcount tree (P1 §5.1) ----------------
    refc = {}
    if absent(sb["refcount_tree_root"]):
        info("P1 §5.1", "refcount tree empty")
    else:
        if sb["refcount_root_crc32c"]:
            check(crc32c(img.blk(sb["refcount_tree_root"])) == sb["refcount_root_crc32c"], "P1 §1.3",
                  "refcount_root_crc32c matches")
        rt = Tree(img, "refcount", sb["refcount_tree_root"], physical, False, T_REFC, "P1 §5.1").walk()
        rt.report()
        reach |= rt.blocks
        bad = []
        for k, v in rt.entries:
            if len(k) != 8 or len(v) != 4:
                bad.append("key/val length %d/%d" % (len(k), len(v)))
                continue
            a, rc = u64(k, 0), u32(v, 0)
            refc[a] = rc
            if rc < 2:
                bad.append("block %d rc %d < 2" % (a, rc))
            if a >= bc:
                bad.append("block %d >= block_count" % a)
            elif not used(a):
                bad.append("block %d rc %d but free in bitmap" % (a, rc))
        check(not bad, "P1 §5.1", "refcount entries valid", "%d entries: %s%s" % (
            len(refc), sorted(refc.items())[:10], "" if not bad else "; " + "; ".join(bad[:5])))

    # ---------------- snapshot catalog (P3 §3.5) ----------------
    snap_vols = []
    if sb["snapshot_catalog_root"] == 0:
        info("P3 §3.5.1", "no snapshot catalog")
    else:
        try:
            sphys = c_resolve(sb["snapshot_catalog_root"])[0]
        except KeyError:
            sphys = None
        check(sphys is not None, "P3 §3.5.1", "snapshot_catalog_root resolves", "OID %d -> %s"
              % (sb["snapshot_catalog_root"], sphys))
        if sb["snapshot_catalog_root_crc32c"] and sphys is not None:
            check(crc32c(img.blk(sphys)) == sb["snapshot_catalog_root_crc32c"], "P1 §1.3",
                  "snapshot_catalog_root_crc32c matches")
        # P1 §6.3: snapshot-catalog trees are untyped (V1)
        st = Tree(img, "snapshot catalog", sb["snapshot_catalog_root"], c_resolve,
                  not absent(sb["container_omap_root"]), None, "P3 §3.5.1").walk()
        st.report()
        reach |= st.blocks
        bad = []
        for k, v in st.entries:
            if not (1 <= len(k) <= 255):
                bad.append("snapshot key length %d" % len(k))
            try:
                k.decode("utf-8")
            except UnicodeDecodeError:
                bad.append("snapshot key not UTF-8")
            s = parse_snaprec(v, bad)
            if s is None:
                continue
            if s["name"].encode() != k:
                bad.append("record name %r != key %r" % (s["name"], k))
            info("P3 §3.5.2", "SnapshotRecord %s" % s)
            if absent(s["omap_root"]):
                continue
            src = [r for r in vols if r["volume_id"] == s["volume_id"]]
            if src and src[0]["encrypted"]:
                continue
            sv = walk_volume(img, sb, "snap(%s)" % s["name"], s["omap_root"], s["next_oid"], s["volume_root"])
            sv["snap"] = s
            snap_vols.append(sv)
            reach |= sv["reach"]
        check(not bad, "P3 §3.5.2", "snapshot records valid", "%d snapshots%s" % (
            len(st.entries), "" if not bad else "; " + "; ".join(bad)))

    # ---- refcount semantics: expected rc = live refs + one per snapshot reaching the block (P1 §5.1, P3 §3.5.3)
    if live_vols:
        exp = {}
        for vol in live_vols:
            for a in vol["meta_reach"]:
                exp[a] = exp.get(a, 0) + 1
            for a, n in vol["data_refs"].items():
                exp[a] = exp.get(a, 0) + n
        # P3 §3.5.3 says "+1 for every block reachable". Literal (set) reading vs the
        # per-reference reading (one increment per extent reference) -- SPEC PROBLEM SP-1.
        exp_set = dict(exp)
        exp_ref = dict(exp)
        for sv in snap_vols:
            for a in sv["meta_reach"] | set(sv["data_refs"]):
                exp_set[a] = exp_set.get(a, 0) + 1
            for a in sv["meta_reach"]:
                exp_ref[a] = exp_ref.get(a, 0) + 1
            for a, n in sv["data_refs"].items():
                exp_ref[a] = exp_ref.get(a, 0) + n

        def mismatches(e_map):
            out = []
            for a in sorted(set(e_map) | set(refc)):
                e = e_map.get(a, 0)
                got = refc.get(a, 1 if (a < bc and used(a)) else 0)
                if (e >= 2 or a in refc) and e != got:
                    out.append("blk %d expected %d got %d" % (a, e, got))
            return out
        m_set, m_ref = mismatches(exp_set), mismatches(exp_ref)
        if snap_vols and m_set != m_ref:
            info("P3 §3.5.3", "literal 'one per reachable block' reading gives %d mismatches (%s); "
                 "using per-extent-reference reading instead (SPEC PROBLEM SP-1)" % (len(m_set), "; ".join(m_set[:4])))
        check(not m_ref, "P1 §5.1/P3 §3.5.3", "refcounts match reference multiplicity (clones + snapshots)",
              "%d mismatches%s" % (len(m_ref), "" if not m_ref else ": " + "; ".join(m_ref[:8])))

    # ---------------- checksum tree (P1 §5.2, P2 §2.7) ----------------
    snap_data = set()
    for sv in snap_vols:
        snap_data |= set(sv["data_refs"])
    if absent(sb["checksum_tree_root"]):
        info("P2 §2.7.1", "no checksum tree")
    else:
        ct = Tree(img, "checksum", sb["checksum_tree_root"], physical, False, T_CSUM, "P2 §2.7.1").walk()
        ct.report()
        reach |= ct.blocks
        bad = []
        nver = nskip = 0
        keys = set()
        for k, v in ct.entries:
            if len(k) != 8 or len(v) != 4:                               # P2 §2.7.1 MUST reject
                bad.append("key/val length %d/%d" % (len(k), len(v)))
                continue
            a, c = u64(k, 0), u32(v, 0)
            keys.add(a)
            if a >= bc:
                bad.append("block %d >= block_count" % a)
                continue
            if c == 0:                                                   # P1 §1.3 0 = not recorded
                nskip += 1
                continue
            if crc32c(img.blk(a)) != c:                                  # P2 §2.7.3 raw stored bytes
                bad.append("block %d CRC mismatch" % a)
            nver += 1
            if a not in data_blocks_live and a not in snap_data:         # P2 §2.7.2 data blocks only
                bad.append("entry for non-data block %d" % a)
        check(not bad, "P2 §2.7.3", "checksum-tree CRC32C of every entry vs raw block",
              "%d entries, %d verified, %d skipped(0)%s" % (len(ct.entries), nver, nskip,
                                                            "" if not bad else "; " + "; ".join(bad[:6])))
        sf = sb["sampling_factor"]
        if sf:
            should = set(a for a in data_blocks_live if a % sf == 0)
            missing = sorted(should - keys)
            info("P2 §2.7.2", "sampling_factor %d: %d live data blocks with addr%%sf==0, %d without entry %s"
                 % (sf, len(should), len(missing), missing[:10]))

    # ---------------- bitmap consistency (P1 §4.1) ----------------
    not_marked = sorted(a for a in reach if a >= bc or not used(a))
    check(not not_marked, "P1 §4.1", "every reachable block is marked used in the bitmap",
          "%d reachable blocks; unmarked: %s" % (len(reach), not_marked[:20]))
    orphans = sorted(a for a in range(bc) if used(a) and a not in reach)
    info("P1 §4.1", "used but unreachable (orphans/leaks, not corruption): %d %s" % (len(orphans), orphans[:20]))


def parse_volrec(v, bad):
    # P2 §2.1.2 VolumeRecord, optional groups A-D
    if len(v) < 10:
        bad.append("record too short")
        return None
    r = {"volume_id": u64(v, 0)}
    N = u16(v, 8)
    if 10 + N + 56 > len(v):
        bad.append("name_len %d overruns record" % N)
        return None
    if N == 0 or N > 255:
        bad.append("name_len %d outside 1..255 (SHOULD)" % N)
    try:
        r["name"] = v[10:10 + N].decode("utf-8")
    except UnicodeDecodeError:
        bad.append("volume name not UTF-8")
        return None
    o = 10 + N
    for f in ("inode_tree_root", "next_inode_id", "quota_blocks", "reserve_blocks", "used_blocks",
              "created", "modified"):
        r[f] = u64(v, o)
        o += 8
    r["omap_root"] = r["next_oid"] = 0
    r["encrypted"] = 0
    r["keybag_block"] = 0
    if len(v) - o >= 16:                                                 # group A
        r["omap_root"], r["next_oid"] = u64(v, o), u64(v, o + 8)
        o += 16
        if len(v) - o >= 9:                                              # group B
            r["encrypted"], r["keybag_block"] = v[o], u64(v, o + 1)
            o += 9
            if len(v) - o >= 1:                                          # group C
                r["encryption_mode"] = v[o]
                o += 1
                if len(v) - o >= 24:                                     # group D
                    r["uuid"] = v[o:o + 16].hex()
                    r["vkb_mirror"] = u64(v, o + 16)
                    o += 24
    r.setdefault("encryption_mode", 1 if r["encrypted"] else 0)
    r["rec_len"] = len(v)
    if len(v) != 116 + N:
        bad.append("record length %d != 116+N=%d (writers MUST emit full form)" % (len(v), 116 + N))
    if r["next_inode_id"] < 64:
        bad.append("next_inode_id < 64 (SHOULD)")
    return r


def parse_snaprec(v, bad):
    # P3 §3.5.2
    if len(v) < 2:
        bad.append("snapshot record too short")
        return None
    nl = u16(v, 0)
    N = 2 + nl
    if len(v) < N + 48:
        bad.append("snapshot record length %d < N+48" % len(v))
        return None
    try:
        name = v[2:N].decode("utf-8")
    except UnicodeDecodeError:
        bad.append("snapshot name not UTF-8")
        return None
    s = {"name": name}
    for i, f in enumerate(("created", "omap_root", "volume_root", "next_oid", "next_inode_id", "used_blocks")):
        s[f] = u64(v, N + 8 * i)
    s["volume_id"] = u64(v, N + 48) if len(v) >= N + 56 else 1
    s["locked"] = u64(v, N + 56) if len(v) >= N + 64 else 0
    s["rec_len"] = len(v)
    if len(v) != 66 + nl:
        bad.append("snapshot record length %d != 66+name_len" % len(v))
    return s


KNOWN = {
    "/hello.txt": b"Hello from engram-fs!\n",
    "/hello-clone.txt": b"Hello from engram-fs!\n",
    "/multiblock.bin": bytes(i % 256 for i in range(10000)),
    "/mb-clone.bin": bytes(i % 256 for i in range(10000)),
    "/exact.bin": b"\xEE" * 4096,
    "/docs/readme.txt": b"This is the readme inside /docs.\nLine 2.\n",
}
KNOWN_XATTR = {"/hello.txt": {b"user.demo": b"kernel-xattr-test"}}


def check_tree_and_files(img, sb, vol, label):
    inodes, dirs = vol["inodes"], vol["dirs"]
    links = {}
    paths = {}
    bad = []
    tree_lines = []

    def visit(iid, path, depth, stack):
        entries = dirs.get(iid, [])
        for k, v in entries:
            try:
                name = k.decode("utf-8")                                  # P2 §2.4.2 MUST be UTF-8
            except UnicodeDecodeError:
                bad.append("non-UTF-8 name in dir %d" % iid)
                continue
            if name in ("", ".", "..") or "/" in name or "\0" in name:
                bad.append("illegal name %r" % name)
            if len(v) < 9:                                                # value >= 9 bytes
                bad.append("dir value too short for %r" % name)
                continue
            cid, et = u64(v, 0), v[8]
            if et not in (1, 2, 3):
                bad.append("entry_type %d for %r" % (et, name))
            child = inodes.get(cid)
            p = path.rstrip("/") + "/" + name
            if child is None:
                bad.append("%s -> missing inode %d" % (p, cid))
                continue
            if child["type"] != et:                                       # SHOULD equal
                bad.append("%s entry_type %d != inode type %d" % (p, et, child["type"]))
            links[cid] = links.get(cid, 0) + 1
            paths.setdefault(cid, []).append(p)
            kind = {1: "file", 2: "dir", 3: "symlink"}.get(child["type"], "?")
            tree_lines.append("%s%s%s  [ino %d, %s, size %d, flags 0x%02x, links %d]"
                              % ("  " * depth, name, "/" if kind == "dir" else "", cid, kind,
                                 child["size"], child["flags"], child["link_count"]))
            if child["type"] == 2:
                if cid in stack:
                    bad.append("directory cycle at %s" % p)
                    continue
                visit(cid, p, depth + 1, stack | {cid})
    visit(1, "/", 1, {1})
    print("  tree of %s:\n    /  [ino 1]\n%s" % (label, "\n".join("  " + l for l in tree_lines)))
    check(not bad, "P2 §2.4", "%s directory entries (names, 9-byte values, types)" % label, "; ".join(bad))
    # link counts (SHOULD)
    lbad = []
    for iid, ino in inodes.items():
        if ino["type"] == 2:
            if ino["link_count"] != 1:
                lbad.append("dir %d link_count %d" % (iid, ino["link_count"]))
        elif ino["link_count"] != links.get(iid, 0):
            lbad.append("ino %d link_count %d vs %d entries" % (iid, ino["link_count"], links.get(iid, 0)))
    check(not lbad, "P2 §2.2.3", "%s link counts match directory entries" % label, "; ".join(lbad))
    unreach = sorted(i for i in inodes if i != 1 and i not in links)
    check(not unreach, "P2 §2.4.3", "%s every inode reachable from root" % label, str(unreach))

    # xattrs
    for iid, ino in sorted(inodes.items()):
        for p in paths.get(iid, ["<ino %d>" % iid] if iid != 1 else ["/"]):
            if ino["xattrs"]:
                info("P2 §2.5", "%s %s xattrs: %s" % (label, p, {k.decode("utf-8", "replace"):
                                                              (v if len(v) <= 40 else v[:20] + b"...(%d)" % len(v))
                                                              for k, v in ino["xattrs"].items()}))
    for p, xs in KNOWN_XATTR.items():
        iid = [i for i, ps in paths.items() if p in ps]
        if iid:
            got = inodes[iid[0]]["xattrs"]
            check(all(got.get(k) == v for k, v in xs.items()), "P2 §2.5", "%s xattr %s %s" % (label, p, xs))

    # file contents
    for iid, ino in sorted(inodes.items()):
        if ino["type"] not in (1, 3):
            continue
        name = paths.get(iid, ["<ino %d>" % iid])[0]
        if ino["flags"] & 0x01:                                           # P2 §2.2.5 COMPRESSED -> table
            data, errs = read_compressed(img, sb, ino, label, name)
            if data is None:
                check(False, "P2 §2.6", "%s read %s" % (label, name), "; ".join(errs))
                continue
        else:
            data = read_extents(img, ino)                                 # P2 §2.3.1
        check(len(data) == ino["size"], "P2 §2.3.1", "%s read %s" % (label, name),
              "size %d sha256 %s" % (len(data), hashlib.sha256(data).hexdigest()))
        for p in paths.get(iid, []):
            if p in KNOWN:
                check(data == KNOWN[p], "P2 §2.3.1", "%s content of %s matches known value" % (label, p))
    present = set(p for ps in paths.values() for p in ps)
    # Expected-path checks apply only to populate-style images (those holding /hello.txt).
    for p in (KNOWN if "/hello.txt" in present and "/exact.bin" in present or "/multiblock.bin" in present else {}):
        if p in ("/hello-clone.txt", "/mb-clone.bin"):
            continue
        check(p in present, "P2 §2.4", "%s expected path %s present" % (label, p))


# --------------------------------------------------------------------------
# SPEC PROBLEMS found while implementing this checker from the text alone.
# Printed with --problems.
# --------------------------------------------------------------------------
SPEC_PROBLEMS = [
    ("P3 §3.5.3 (and P1 §5.1)", "SP-1 WRONG RESULT IF READ LITERALLY",
     "The spec says snapshot creation 'increments the Part 1 refcount by exactly one for every block "
     "reachable'. If you read that as once per distinct block, block 76 in a fresh populate image should have "
     "rc 3 (2 live refs from hello.txt and its clone, plus 1). The tree holds rc 4: the snapshot adds "
     "one per extent reference (2 refs, so +2). The checker uses the per-reference reading and prints "
     "an INFO when the literal reading would have failed."),
    ("P1 §3.4 / §4.1 / §3.3", "SP-2 GAP",
     "§3.4 says slots N and N-1 are 'both fully intact', and §3.3 makes the older slot usable as a "
     "fallback. But the bitmap is one region, overwritten in place, and it is covered by that slot's "
     "bitmap_crc32c. With slot 5 of a --checksum-all image corrupted, the reader selects slot 4 and its "
     "bitmap_crc32c (0x9901f836) does not match the on-disk bitmap, so per §4.1 the image is no longer "
     "writable. The spec should say what a fallback slot's bitmap_crc32c means (expected mismatch? "
     "rebuild the bitmap?)."),
    ("Whole document: P1 §1-§8 vs P2 §2.1-§2.10", "SP-3 AMBIGUOUS REFERENCES",
     "Part 1 uses top-level numbers §1..§8 while Part 2 uses §2.1..§2.10, so '§2.2' is both 'Superblock "
     "versioning' (P1) and 'Inodes' (P2), '§2.3' is both 'Superblock validation' and 'Extents', and so on. "
     "Bare references such as '(§2.3)' can only be resolved from context. Part 3 (§3.x) also collides "
     "with P1 §3 (Checkpoint ring)."),
    ("P2 §2.1.2 used_blocks", "SP-4 AMBIGUOUS",
     "'Data blocks charged to this volume ... equals the data-block count' does not say how reflinks, "
     "compression or snapshots are counted. Observed: used_blocks equals the number of DISTINCT physical "
     "data blocks (fresh: 4 blocks for 5 extent refs; csum: 6 for 9). A clone charges nothing, and a "
     "compressed file charges only its stored chunk blocks."),
    ("P1 §4.2 ChunkInfo.free_count", "SP-5 AMBIGUOUS",
     "'the number of 0-bits for the chunk's blocks' does not say whether the last, short chunk counts "
     "the padding bits past block_count (they are 0). Observed: only the chunk's block_count blocks "
     "count (4096 - 84 used = 4012 on a fresh populate image, not 32768 - 84)."),
    ("P2 §2.6.2 header table, uncompressed_size row", "SP-6 GARBLED RULE",
     "The validation cell reads 'MUST equal ceil-consistent chunk_count (next row)', which is not a "
     "checkable rule. The real constraint is in the chunk_count row. Implemented as chunk_count == "
     "ceil(uncompressed_size/65536), plus uncompressed_size == inode.size as a SHOULD."),
    ("P1 §6.3 / P3 §3.5.1", "SP-7 UNDER-SPECIFIED",
     "P3 §3.5.1 calls the snapshot catalog 'omap-routed and always-CoW (with_root_versioned)', but P1 "
     "§6.3 says it is untyped and always V1. So the omap-routed identity checks (trailer oid/xid) can "
     "never apply to it, and nothing detects misdirected or stale writes to it. P2 §2.10 #15 says this "
     "for xattr trees; nothing says it for the snapshot catalog. Observed: V1 on a fresh populate image."),
    ("P1 §6.3 xid", "SP-8 UNDER-SPECIFIED",
     "xid = 'checkpoint_seq_at_open + 1 (constant for a session)', but one-shot commands commit two "
     "slots (§3.2), and no rule ties a node's xid to the selected checkpoint_seq (for example xid <= "
     "seq). So no freshness check beyond the omap-mapping match can be derived. Observed: container "
     "omap xids 6 and 8, selected seq 9 (a fresh populate image)."),
    ("P1 §1.1 vs P1 §2.1 / P2 §2.1.1 / P3 §3.5.1", "SP-9 AMBIGUOUS",
     "§1.1 says EVERY root or pointer field treats 0 and u64::MAX as absent. The rows for "
     "volume_catalog_root and snapshot_catalog_root define only 0 = none, and the legacy single-volume "
     "rule is triggered by '== 0'. What u64::MAX in a catalog root means is undefined. The checker "
     "uses ==0 for the catalogs and 0/u64::MAX for the physical tree roots."),
    ("P1 §2.1 label rows", "SP-10 MINOR",
     "'203+len..459 zero; bytes 458..459 are always zero' does not say whether range ends are inclusive. "
     "Taken as [203+len, 460), zero (checked)."),
    ("P3 §3.5.2", "SP-11 MINOR",
     "Optional fields volume_id (N+48) and locked (N+56) are 'absent' by record length, but the rule for "
     "a partial field (N+48 < len < N+56) is not given, unlike the VolumeRecord groups (P2 §2.1.2). "
     "The checker reads a field only if all 8 bytes are present."),
    ("P1 §6.2, §6.4, §7 (coverage)", "SP-13 UNTESTED BY THESE IMAGES",
     "Every tree in both images is a single leaf. The internal-node format, child OID routing, the "
     "separator invariant key[i-1] <= k < key[i], empty non-root leaves and depth bounds are implemented "
     "from the text only. The same goes for overflow chains, v3 inodes, holes, symlinks, CAB, raw "
     "(uncompressed) chunks and encrypted volumes: none appear in these images."),
]


if __name__ == "__main__":
    args = [a for a in sys.argv[1:] if not a.startswith("--")]
    QUIET = "--quiet" in sys.argv
    if "--problems" in sys.argv:
        for sec, tag, txt in SPEC_PROBLEMS:
            print("%s [%s]\n    %s" % (tag, sec, txt))
        if not args:
            sys.exit(0)
    if len(args) != 1:
        print(__doc__)
        sys.exit(2)
    try:
        main(args[0])
    except Exception as e:  # any crash is a failure
        import traceback
        traceback.print_exc()
        check(False, "-", "checker crashed", repr(e))
    nf = sum(1 for r in RESULTS if not r[0])
    print("== SUMMARY: %d checks, %d PASS, %d FAIL" % (len(RESULTS), len(RESULTS) - nf, nf))
    sys.exit(0 if nf == 0 else 1)
