"""engimg — read and surgically mutate engram-fs images, keeping every checksum
valid, so the kernel driver's *semantic* checks are what a test exercises.

Only for images the bench creates itself. Layout facts from the Rust code at
filesystem-code 972580c (superblock.rs, btree.rs, omap.rs, inode.rs).
"""
import struct

BS = 4096
FOFF = BS - 8            # Fletcher-64 footer
TRAILER = BS - 8 - 24    # V2 object trailer
BTRE, BTRE2, EXTO = 0x42545245, 0x32545245, 0x4558544F


def fletcher64(data):
    s1 = s2 = 0
    for (w,) in struct.iter_unpack('<I', data[:len(data) // 4 * 4]):
        s1 += w
        s2 += s1
    c1 = 0xFFFFFFFF - (s1 + s2) % 0xFFFFFFFF
    c2 = 0xFFFFFFFF - (s1 + c1) % 0xFFFFFFFF
    return (c2 << 32) | c1


_T = []
for i in range(256):
    c = i
    for _ in range(8):
        c = (c >> 1) ^ 0x82F63B78 if c & 1 else c >> 1
    _T.append(c)


def crc32c(data):
    c = 0xFFFFFFFF
    for b in data:
        c = _T[(c ^ b) & 0xFF] ^ (c >> 8)
    return c ^ 0xFFFFFFFF


class Node:
    def __init__(self, raw):
        self.raw = bytearray(raw)
        self.magic, self.flags, n, _ = struct.unpack_from('<IIII', raw, 0)
        self.leaf = bool(self.flags & 1)
        self.v2 = self.magic == BTRE2
        self.oid, self.xid, self.ntype = struct.unpack_from('<QQI', raw, TRAILER) if self.v2 else (0, 0, 0)
        self.keys, self.vals, self.children = [], [], []
        p = 16
        if self.leaf:
            for _ in range(n):
                kl, vl = struct.unpack_from('<HH', raw, p); p += 4
                self.keys.append(bytes(raw[p:p + kl])); p += kl
                self.vals.append(bytes(raw[p:p + vl])); p += vl
        else:
            self.children.append(struct.unpack_from('<Q', raw, p)[0]); p += 8
            for _ in range(n):
                (kl,) = struct.unpack_from('<H', raw, p); p += 2
                self.keys.append(bytes(raw[p:p + kl])); p += kl
                self.children.append(struct.unpack_from('<Q', raw, p)[0]); p += 8

    def serialize(self):
        """Re-emit entries (after edits) keeping magic, flags and trailer."""
        b = bytearray(BS)
        b[0:16] = struct.pack('<IIII', self.magic, self.flags, len(self.keys), 0)
        p = 16
        if self.leaf:
            for k, v in zip(self.keys, self.vals):
                b[p:p + 4] = struct.pack('<HH', len(k), len(v)); p += 4
                b[p:p + len(k)] = k; p += len(k)
                b[p:p + len(v)] = v; p += len(v)
        else:
            b[p:p + 8] = struct.pack('<Q', self.children[0]); p += 8
            for k, c in zip(self.keys, self.children[1:]):
                b[p:p + 2] = struct.pack('<H', len(k)); p += 2
                b[p:p + len(k)] = k; p += len(k)
                b[p:p + 8] = struct.pack('<Q', c); p += 8
        if self.v2:
            b[TRAILER:TRAILER + 24] = struct.pack('<QQII', self.oid, self.xid, self.ntype, 0)
        assert p <= (TRAILER if self.v2 else FOFF), 'node overflow'
        return b


class Image:
    def __init__(self, path):
        self.path = path
        self.d = bytearray(open(path, 'rb').read())
        self.sb_slot = self._best_slot()
        sb = self.block(self.sb_slot)
        self.block_count = struct.unpack_from('<Q', sb, 16)[0]

    # ── raw blocks ──
    def block(self, a):
        return self.d[a * BS:(a + 1) * BS]

    def put(self, a, raw, fix=True):
        raw = bytearray(raw)
        if fix:
            raw[FOFF:BS] = struct.pack('<Q', fletcher64(bytes(raw[:FOFF])))
        self.d[a * BS:(a + 1) * BS] = raw

    def save(self, path, extra_bytes=0):
        open(path, 'wb').write(bytes(self.d) + b'\0' * extra_bytes)

    def _best_slot(self):
        best, seq = None, -1
        for s in range(64):
            b = self.block(s)
            if struct.unpack_from('<I', b, 0)[0] != 0x454E4653:
                continue
            if struct.unpack_from('<Q', b, FOFF)[0] != fletcher64(bytes(b[:FOFF])):
                continue
            q = struct.unpack_from('<Q', b, 56)[0]
            if q > seq:
                best, seq = s, q
        return best

    def sb_u64(self, off):
        return struct.unpack_from('<Q', self.block(self.sb_slot), off)[0]

    def sb_set_u64(self, off, v):
        b = self.block(self.sb_slot)
        struct.pack_into('<Q', b, off, v)
        self.put(self.sb_slot, b)

    # ── trees ──
    def node(self, a):
        return Node(self.block(a))

    def search(self, root, key):
        """Physical tree → (leaf block, index) of key."""
        a = root
        for _ in range(32):
            n = self.node(a)
            if n.leaf:
                return a, n.keys.index(key)
            i = 0
            while i < len(n.keys) and key >= n.keys[i]:
                i += 1
            a = n.children[i]
        raise RuntimeError('depth')

    def omap_phys(self, omap_root, oid):
        a, i = self.search(omap_root, struct.pack('<Q', oid))
        v = self.node(a).vals[i]
        return struct.unpack_from('<Q', v, 0)[0], (a, i)

    def search_omap(self, omap_root, root_oid, key):
        """OID tree → (phys leaf block, index)."""
        oid = root_oid
        for _ in range(32):
            phys, _ = self.omap_phys(omap_root, oid)
            n = self.node(phys)
            if n.leaf:
                return phys, n.keys.index(key)
            i = 0
            while i < len(n.keys) and key >= n.keys[i]:
                i += 1
            oid = n.children[i]
        raise RuntimeError('depth')

    def volume(self, name=b'root'):
        """→ (inode_root_oid, omap_root_phys) from the volume catalog."""
        cat_oid, cont_omap = self.sb_u64(156), self.sb_u64(184)
        phys, _ = self.omap_phys(cont_omap, cat_oid)
        n = self.node(phys)
        assert n.leaf, 'multi-level catalog not handled'
        for v in n.vals:
            nl = struct.unpack_from('<H', v, 8)[0]
            if v[10:10 + nl] == name:
                p = 10 + nl
                return struct.unpack_from('<Q', v, p)[0], struct.unpack_from('<Q', v, p + 56)[0]
        raise KeyError(name)

    def inode_loc(self, ino, vol=b'root'):
        root, omap = self.volume(vol)
        return self.search_omap(omap, root, struct.pack('<Q', ino))

    def dirent(self, dir_ino, name, vol=b'root'):
        """→ child inode id of name in directory dir_ino."""
        a, i = self.inode_loc(dir_ino, vol)
        v = self.node(a).vals[i]
        dir_oid = struct.unpack_from('<Q', v, 84)[0]
        _, omap = self.volume(vol)
        pa, pi = self.search_omap(omap, dir_oid, name)
        return struct.unpack_from('<Q', self.node(pa).vals[pi], 0)[0], (pa, pi, dir_oid)

    def set_inode_value(self, ino, newval, vol=b'root'):
        a, i = self.inode_loc(ino, vol)
        n = self.node(a)
        n.vals[i] = bytes(newval)
        self.put(a, n.serialize())

    def inode_value(self, ino, vol=b'root'):
        a, i = self.inode_loc(ino, vol)
        return bytearray(self.node(a).vals[i])


def recrc(v):
    """Recompute a v4 inode's CRC32C over [0..80)."""
    struct.pack_into('<I', v, 80, crc32c(bytes(v[:80])))
    return v
