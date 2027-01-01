"""Generate the targeted hostile fixtures (one per finding) from img/base.img.
Every mutated block keeps a valid Fletcher-64 and every edited v4 inode a valid
CRC32C, so only the driver's semantic checks can catch them."""
import random, struct, sys
import engimg as E

BASE = 'img/base.img'
OUT = 'img/'


def fresh():
    return E.Image(BASE)


def file_ino(im, name):
    return im.dirent(1, name)[0]


def mk_stale():          # finding 2: older generation of a node (xid mismatch)
    im = fresh(); a, _ = im.inode_loc(1); n = im.node(a); n.xid += 1
    im.put(a, n.serialize()); im.save(OUT + 'stale.img')


def mk_misdir():         # finding 2: node written for another OID
    im = fresh(); a, _ = im.inode_loc(1); n = im.node(a); n.oid += 7
    im.put(a, n.serialize()); im.save(OUT + 'misdir.img')


def mk_legacy():         # finding 2 guard: V1 node + 8-byte omap value must still mount
    im = fresh(); root, omap = im.volume()
    a, _ = im.inode_loc(1); n = im.node(a); n.magic, n.v2 = E.BTRE, False
    im.put(a, n.serialize())
    _, (oa, oi) = im.omap_phys(omap, root); on = im.node(oa)
    on.vals[oi] = on.vals[oi][:8]; im.put(oa, on.serialize())
    im.save(OUT + 'legacy.img')


def mk_trunc_leaf():     # finding 4: last dir entry overruns the node
    im = fresh(); _, (pa, _, _) = im.dirent(1, b'hello.txt'); raw = im.block(pa)
    n = E.Node(raw); p = 16
    for k, v in list(zip(n.keys, n.vals))[:-1]:
        p += 4 + len(k) + len(v)
    struct.pack_into('<H', raw, p + 2, 0xFF00)   # vlen of the last entry
    im.put(pa, raw); im.save(OUT + 'truncleaf.img')


def mk_ovf():            # finding 3: overflow chain shorter than num_extents
    im = fresh(); ino = file_ino(im, b'multiblock.bin'); v = im.inode_value(ino)
    start, cnt = struct.unpack_from('<QQ', v, 84)
    assert cnt >= 2, cnt
    blk = im.block_count - 10
    ex = bytearray(E.BS)
    struct.pack_into('<IQI', ex, 0, E.EXTO, 0, 1)        # one extent, no next
    struct.pack_into('<QQ', ex, 16, start, 1)
    im.put(blk, ex)
    nv = bytearray(v[:84]) + struct.pack('<Q', blk)
    struct.pack_into('<I', nv, 68, 0x80000000 | 2)       # claims two extents
    im.set_inode_value(ino, E.recrc(nv)); im.save(OUT + 'ovf.img')


def mk_oob():            # finding 5: extent past the container (device is larger)
    im = fresh(); ino = file_ino(im, b'hello.txt'); v = im.inode_value(ino)
    struct.pack_into('<QQ', v, 84, im.block_count + 2, 1)
    im.set_inode_value(ino, E.recrc(v))
    im.save(OUT + 'oob.img', extra_bytes=0)
    with open(OUT + 'oob.img', 'ab') as f:
        f.write(b'LEAKLEAK' * (16 * E.BS // 8))


def mk_v3():             # v3 inode: 80-byte header, extents at @80, no CRC
    im = fresh(); ino = file_ino(im, b'hello.txt'); v = im.inode_value(ino)
    nv = bytearray(v[:80]) + v[84:]; nv[10] = 0
    im.set_inode_value(ino, nv); im.save(OUT + 'v3.img')


def mk_id():             # finding 12: record's id disagrees with its key
    im = fresh(); ino = file_ino(im, b'hello.txt'); v = im.inode_value(ino)
    struct.pack_into('<Q', v, 0, 999); im.set_inode_value(ino, E.recrc(v))
    im.save(OUT + 'id.img')


def mk_symlink():        # finding 10: compressed symlink
    im = fresh(); ino = file_ino(im, b'hello.txt'); v = im.inode_value(ino)
    v[8] = 3; v[9] |= 0x01; im.set_inode_value(ino, E.recrc(v))
    # The entry must say symlink too, or lookup's type check stops it first.
    _, (pa, pi, _) = im.dirent(1, b'hello.txt'); n = im.node(pa)
    d = bytearray(n.vals[pi]); d[8] = 3; n.vals[pi] = bytes(d); im.put(pa, n.serialize())
    im.save(OUT + 'symlink.img')


def mk_statfs():         # finding 7: used_blocks > block_count
    im = fresh(); im.sb_set_u64(80, im.block_count + 5); im.save(OUT + 'statfs.img')


def mk_overlap():        # finding 9: a V2 entry that reaches into the trailer
    im = fresh(); _, (pa, _, _) = im.dirent(1, b'hello.txt'); n = im.node(pa)
    raw = n.serialize(); p = 16 + sum(4 + len(k) + len(v) for k, v in zip(n.keys, n.vals))
    key = b'~overlap'
    vlen = E.TRAILER + 24 - (p + 4 + len(key))
    val = bytearray(vlen); struct.pack_into('<Q', val, 0, 64)   # points at hello.txt
    val[8] = 1
    val[-24:] = raw[E.TRAILER:E.TRAILER + 24]                   # identity still valid
    raw[p:p + 4] = struct.pack('<HH', len(key), vlen); raw[p + 4:p + 4 + len(key)] = key
    raw[p + 4 + len(key):E.TRAILER + 24] = val
    struct.pack_into('<I', raw, 8, len(n.keys) + 1)
    im.put(pa, raw); im.save(OUT + 'overlap.img')


def mk_cycle():          # finding 8: a directory tree whose root is its own child
    im = fresh(); _, (pa, _, doid) = im.dirent(1, b'hello.txt'); n = im.node(pa)
    n.leaf = False; n.flags &= ~1; n.keys, n.vals, n.children = [], [], [doid]
    im.put(pa, n.serialize()); im.save(OUT + 'cycle.img')


def _dirent_edit(name, fn, out):
    im = fresh(); _, (pa, pi, _) = im.dirent(1, name); n = im.node(pa)
    n.vals[pi] = fn(bytearray(n.vals[pi])); im.put(pa, n.serialize()); im.save(OUT + out)


def mk_short_dirent():   # t-2144 residual 2: 8-byte dirent value (< 9)
    _dirent_edit(b'hello.txt', lambda v: bytes(v[:8]), 'shortdirent.img')


def mk_dtype():          # t-2144 residual 5: entry says directory, inode is a file
    def f(v): v[8] = 2; return bytes(v)
    _dirent_edit(b'hello.txt', f, 'dtype.img')


def mk_badtype():        # t-2144 residual 5: entry type outside InodeType
    def f(v): v[8] = 9; return bytes(v)
    _dirent_edit(b'hello.txt', f, 'badtype.img')


def mk_fuzz(count, seed):
    """Random byte flips in the live metadata blocks, checksums recomputed."""
    rnd = random.Random(seed)
    for k in range(count):
        im = fresh(); root, omap = im.volume()
        targets = [im.inode_loc(1)[0], im.dirent(1, b'hello.txt')[1][0],
                   im.omap_phys(omap, root)[1][0]]
        for _ in range(rnd.randint(1, 6)):
            a = rnd.choice(targets); raw = im.block(a)
            off = rnd.randrange(0, E.FOFF)
            raw[off] = rnd.randrange(256)
            im.put(a, raw)
        # half the time, make edited inode CRCs valid again
        if rnd.random() < 0.5:
            a = targets[0]
            try:
                n = im.node(a)
                if n.leaf:
                    n.vals = [bytes(E.recrc(bytearray(v))) if len(v) >= 84 and v[10] == 0xCC else v
                              for v in n.vals]
                    im.put(a, n.serialize())
            except Exception:
                pass
        im.save(OUT + 'fuzz%02d.img' % k)


if __name__ == '__main__':
    for f in [mk_stale, mk_misdir, mk_legacy, mk_trunc_leaf, mk_ovf, mk_oob, mk_v3,
              mk_id, mk_symlink, mk_statfs, mk_overlap, mk_cycle,
              mk_short_dirent, mk_dtype, mk_badtype]:
        f()
    mk_fuzz(int(sys.argv[1]) if len(sys.argv) > 1 else 20, 2144)
    print('fixtures written')
