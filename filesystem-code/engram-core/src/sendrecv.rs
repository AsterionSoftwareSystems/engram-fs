// ── Send/Receive Stream ────────────────────────────────────────────
//
// Serialises a snapshot into a portable byte stream (send) and
// reconstructs it on another image (receive).  Supports full and
// incremental (delta) streams.
//
// Wire format: TLV binary stream.
//   Header → Record* → Footer
//
// All data is emitted as **plaintext** — encryption is stripped on send
// (read_at_with_omap decrypts transparently) and re-applied on receive
// (encrypt_inode_with_omap).  Internal xattrs (engram.fek_id,
// engram.compression) are excluded from the stream.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::{self, Read, Write};

use sha2::{Sha256, Digest};

use crate::allocator::Allocator;
use crate::block::BlockDevice;
use crate::clone::release_file_blocks;
use crate::compress::COMPRESSION_XATTR_NAME;
use crate::crypto::FEK_XATTR_NAME;
use crate::inode::{InodeId, InodeType, ROOT_INODE};
use crate::omap::ObjectMap;
use crate::snapshot::SnapshotDiffEntry;
use crate::volume::Volume;

// ── Constants ──────────────────────────────────────────────────────

pub const STREAM_MAGIC: &[u8; 8] = b"ENGRMSND";
pub const STREAM_VERSION: u16 = 1;

/// Data chunk size for file data records (64 KiB, matches compression chunk).
const DATA_CHUNK_SIZE: usize = 65536;

/// Maximum recursion depth for directory send traversal.
const MAX_SEND_DEPTH: u32 = 128;

// ── Record types ───────────────────────────────────────────────────

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordType {
    Mkdir       = 0x01,
    Mkfile      = 0x02,
    Mksymlink   = 0x03,
    DataChunk   = 0x04,
    Xattr       = 0x06,
    DirEntry    = 0x07,
    Delete      = 0x08,
    ModifyStart = 0x09,
    SetAttrs    = 0x0A,
    Footer      = 0xFF,
}

impl RecordType {
    fn from_u8(v: u8) -> Result<Self, SendRecvError> {
        match v {
            0x01 => Ok(Self::Mkdir),
            0x02 => Ok(Self::Mkfile),
            0x03 => Ok(Self::Mksymlink),
            0x04 => Ok(Self::DataChunk),
            0x06 => Ok(Self::Xattr),
            0x07 => Ok(Self::DirEntry),
            0x08 => Ok(Self::Delete),
            0x09 => Ok(Self::ModifyStart),
            0x0A => Ok(Self::SetAttrs),
            0xFF => Ok(Self::Footer),
            _    => Err(SendRecvError::Format(format!("unknown record type 0x{:02X}", v))),
        }
    }
}

// ── Stream type ────────────────────────────────────────────────────

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamType {
    Full        = 1,
    Incremental = 2,
}

impl StreamType {
    fn from_u8(v: u8) -> Result<Self, SendRecvError> {
        match v {
            1 => Ok(Self::Full),
            2 => Ok(Self::Incremental),
            _ => Err(SendRecvError::Format(format!("unknown stream type {}", v))),
        }
    }
}

// ── Error type ─────────────────────────────────────────────────────

#[derive(Debug)]
pub enum SendRecvError {
    Io(io::Error),
    Format(String),
    Volume(String),
    Checksum { expected: [u8; 32], got: [u8; 32] },
}

impl fmt::Display for SendRecvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "I/O error: {}", e),
            Self::Format(s) => write!(f, "format error: {}", s),
            Self::Volume(s) => write!(f, "volume error: {}", s),
            Self::Checksum { .. } => write!(f, "stream checksum mismatch"),
        }
    }
}

impl From<io::Error> for SendRecvError {
    fn from(e: io::Error) -> Self { Self::Io(e) }
}

impl From<crate::volume::VolumeError> for SendRecvError {
    fn from(e: crate::volume::VolumeError) -> Self {
        Self::Volume(format!("{:?}", e))
    }
}

// ── Stream header ──────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamHeader {
    pub stream_type: StreamType,
    pub volume_id: u64,
    pub snap_name: String,
    pub parent_name: String,   // empty for full send
    pub timestamp: u64,        // nanos since epoch
}

impl StreamHeader {
    /// Serialise header to bytes (for writing to stream).
    pub fn to_bytes(&self) -> Vec<u8> {
        let snap_bytes = self.snap_name.as_bytes();
        let parent_bytes = self.parent_name.as_bytes();
        let total = 8 + 2 + 1 + 8 + 2 + snap_bytes.len() + 2 + parent_bytes.len() + 8;
        let mut buf = Vec::with_capacity(total);
        buf.extend_from_slice(STREAM_MAGIC);
        buf.extend_from_slice(&STREAM_VERSION.to_le_bytes());
        buf.push(self.stream_type as u8);
        buf.extend_from_slice(&self.volume_id.to_le_bytes());
        buf.extend_from_slice(&(snap_bytes.len() as u16).to_le_bytes());
        buf.extend_from_slice(snap_bytes);
        buf.extend_from_slice(&(parent_bytes.len() as u16).to_le_bytes());
        buf.extend_from_slice(parent_bytes);
        buf.extend_from_slice(&self.timestamp.to_le_bytes());
        buf
    }

    /// Deserialise header from a reader.
    pub fn from_reader<R: Read>(r: &mut R) -> Result<Self, SendRecvError> {
        let mut magic = [0u8; 8];
        r.read_exact(&mut magic)?;
        if &magic != STREAM_MAGIC {
            return Err(SendRecvError::Format("bad magic".into()));
        }
        let version = read_u16(r)?;
        if version != STREAM_VERSION {
            return Err(SendRecvError::Format(format!(
                "unsupported stream version {}", version)));
        }
        let stream_type = StreamType::from_u8(read_u8(r)?)?;
        let volume_id = read_u64(r)?;

        let snap_len = read_u16(r)? as usize;
        let mut snap_buf = vec![0u8; snap_len];
        r.read_exact(&mut snap_buf)?;
        let snap_name = String::from_utf8(snap_buf)
            .map_err(|_| SendRecvError::Format("invalid snap name utf-8".into()))?;

        let parent_len = read_u16(r)? as usize;
        let mut parent_buf = vec![0u8; parent_len];
        r.read_exact(&mut parent_buf)?;
        let parent_name = String::from_utf8(parent_buf)
            .map_err(|_| SendRecvError::Format("invalid parent name utf-8".into()))?;

        let timestamp = read_u64(r)?;

        Ok(Self { stream_type, volume_id, snap_name, parent_name, timestamp })
    }
}

// ── Checksum wrappers ──────────────────────────────────────────────

/// Wraps a `Write`, feeding every written byte into a SHA-256 hasher.
pub struct ChecksumWriter<W: Write> {
    inner: W,
    hasher: Sha256,
    bytes_written: u64,
}

impl<W: Write> ChecksumWriter<W> {
    pub fn new(inner: W) -> Self {
        Self { inner, hasher: Sha256::new(), bytes_written: 0 }
    }
    pub fn finalize(self) -> ([u8; 32], W, u64) {
        let hash: [u8; 32] = self.hasher.finalize().into();
        (hash, self.inner, self.bytes_written)
    }
}

impl<W: Write> Write for ChecksumWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        self.bytes_written += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> { self.inner.flush() }
}

/// Wraps a `Read`, feeding every read byte into a SHA-256 hasher.
pub struct ChecksumReader<R: Read> {
    inner: R,
    hasher: Sha256,
    bytes_read: u64,
}

impl<R: Read> ChecksumReader<R> {
    pub fn new(inner: R) -> Self {
        Self { inner, hasher: Sha256::new(), bytes_read: 0 }
    }
    pub fn finalize(self) -> ([u8; 32], R, u64) {
        let hash: [u8; 32] = self.hasher.finalize().into();
        (hash, self.inner, self.bytes_read)
    }
    /// Snapshot the current checksum without consuming self.
    pub fn current_hash(&self) -> [u8; 32] {
        self.hasher.clone().finalize().into()
    }
}

impl<R: Read> Read for ChecksumReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.hasher.update(&buf[..n]);
        self.bytes_read += n as u64;
        Ok(n)
    }
}

// ── Primitive I/O helpers ──────────────────────────────────────────

fn read_u8<R: Read>(r: &mut R) -> Result<u8, SendRecvError> {
    let mut b = [0u8; 1];
    r.read_exact(&mut b)?;
    Ok(b[0])
}

fn read_u16<R: Read>(r: &mut R) -> Result<u16, SendRecvError> {
    let mut b = [0u8; 2];
    r.read_exact(&mut b)?;
    Ok(u16::from_le_bytes(b))
}

fn read_u32<R: Read>(r: &mut R) -> Result<u32, SendRecvError> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn read_u64<R: Read>(r: &mut R) -> Result<u64, SendRecvError> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    Ok(u64::from_le_bytes(b))
}

fn write_u8<W: Write>(w: &mut W, v: u8) -> Result<(), SendRecvError> {
    w.write_all(&[v])?; Ok(())
}

#[allow(dead_code)]
fn write_u16<W: Write>(w: &mut W, v: u16) -> Result<(), SendRecvError> {
    w.write_all(&v.to_le_bytes())?; Ok(())
}

fn write_u32<W: Write>(w: &mut W, v: u32) -> Result<(), SendRecvError> {
    w.write_all(&v.to_le_bytes())?; Ok(())
}

#[allow(dead_code)]
fn write_u64<W: Write>(w: &mut W, v: u64) -> Result<(), SendRecvError> {
    w.write_all(&v.to_le_bytes())?; Ok(())
}

// ── Record-level I/O ───────────────────────────────────────────────

/// Write a TLV record: type (u8) + payload_len (u32) + payload.
fn write_record<W: Write>(w: &mut W, rtype: RecordType, payload: &[u8]) -> Result<(), SendRecvError> {
    write_u8(w, rtype as u8)?;
    write_u32(w, payload.len() as u32)?;
    w.write_all(payload)?;
    Ok(())
}

/// Largest payload this format can legitimately produce: a DATA_CHUNK plus its
/// inode_id/offset/len header. The stream may come from another machine, so a
/// declared length is a request to allocate — cap it before honouring it.
const MAX_RECORD_SIZE: usize = DATA_CHUNK_SIZE + 4096;

/// Read a TLV record.  Returns (type, payload).
fn read_record<R: Read>(r: &mut R) -> Result<(RecordType, Vec<u8>), SendRecvError> {
    let rtype = RecordType::from_u8(read_u8(r)?)?;
    let len = read_u32(r)? as usize;
    if len > MAX_RECORD_SIZE {
        return Err(SendRecvError::Format(format!(
            "record length {} exceeds maximum {}", len, MAX_RECORD_SIZE)));
    }
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload)?;
    Ok((rtype, payload))
}

// ── Payload encoders ───────────────────────────────────────────────

/// Encode MKDIR payload: inode_id(u64) + mode(u32) + uid(u32) + gid(u32) + name_len(u16) + name.
fn encode_mkdir(inode_id: u64, mode: u32, uid: u32, gid: u32, name: &str) -> Vec<u8> {
    let name_bytes = name.as_bytes();
    let mut buf = Vec::with_capacity(8 + 4 + 4 + 4 + 2 + name_bytes.len());
    buf.extend_from_slice(&inode_id.to_le_bytes());
    buf.extend_from_slice(&mode.to_le_bytes());
    buf.extend_from_slice(&uid.to_le_bytes());
    buf.extend_from_slice(&gid.to_le_bytes());
    buf.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
    buf.extend_from_slice(name_bytes);
    buf
}

/// Encode MKFILE — same layout as MKDIR.
fn encode_mkfile(inode_id: u64, mode: u32, uid: u32, gid: u32, name: &str) -> Vec<u8> {
    encode_mkdir(inode_id, mode, uid, gid, name)
}

/// Encode MKSYMLINK: like MKDIR + target_len(u16) + target.
fn encode_mksymlink(inode_id: u64, mode: u32, uid: u32, gid: u32, name: &str, target: &str) -> Vec<u8> {
    let name_bytes = name.as_bytes();
    let target_bytes = target.as_bytes();
    let mut buf = Vec::with_capacity(8 + 4 + 4 + 4 + 2 + name_bytes.len() + 2 + target_bytes.len());
    buf.extend_from_slice(&inode_id.to_le_bytes());
    buf.extend_from_slice(&mode.to_le_bytes());
    buf.extend_from_slice(&uid.to_le_bytes());
    buf.extend_from_slice(&gid.to_le_bytes());
    buf.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
    buf.extend_from_slice(name_bytes);
    buf.extend_from_slice(&(target_bytes.len() as u16).to_le_bytes());
    buf.extend_from_slice(target_bytes);
    buf
}

/// Encode DATA_CHUNK: inode_id(u64) + offset(u64) + data_len(u32) + data.
fn encode_data_chunk(inode_id: u64, offset: u64, data: &[u8]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(8 + 8 + 4 + data.len());
    buf.extend_from_slice(&inode_id.to_le_bytes());
    buf.extend_from_slice(&offset.to_le_bytes());
    buf.extend_from_slice(&(data.len() as u32).to_le_bytes());
    buf.extend_from_slice(data);
    buf
}

/// Encode XATTR: inode_id(u64) + name_len(u16) + name + value_len(u32) + value.
fn encode_xattr(inode_id: u64, name: &str, value: &[u8]) -> Vec<u8> {
    let name_bytes = name.as_bytes();
    let mut buf = Vec::with_capacity(8 + 2 + name_bytes.len() + 4 + value.len());
    buf.extend_from_slice(&inode_id.to_le_bytes());
    buf.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
    buf.extend_from_slice(name_bytes);
    buf.extend_from_slice(&(value.len() as u32).to_le_bytes());
    buf.extend_from_slice(value);
    buf
}

/// Encode DIR_ENTRY: parent_id(u64) + child_id(u64) + entry_type(u8) + name_len(u16) + name.
fn encode_dir_entry(parent_id: u64, child_id: u64, entry_type: InodeType, name: &str) -> Vec<u8> {
    let name_bytes = name.as_bytes();
    let mut buf = Vec::with_capacity(8 + 8 + 1 + 2 + name_bytes.len());
    buf.extend_from_slice(&parent_id.to_le_bytes());
    buf.extend_from_slice(&child_id.to_le_bytes());
    buf.push(entry_type as u8);
    buf.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
    buf.extend_from_slice(name_bytes);
    buf
}

/// Encode SET_ATTRS: inode_id(u64) + modified(u64) + accessed(u64) + changed(u64).
fn encode_set_attrs(inode_id: u64, modified: u64, accessed: u64, changed: u64) -> Vec<u8> {
    let mut buf = Vec::with_capacity(8 + 8 + 8 + 8);
    buf.extend_from_slice(&inode_id.to_le_bytes());
    buf.extend_from_slice(&modified.to_le_bytes());
    buf.extend_from_slice(&accessed.to_le_bytes());
    buf.extend_from_slice(&changed.to_le_bytes());
    buf
}

/// How deep a directory tree may be before the walk decides it is looping.
/// A real tree does not approach this; a cycle reaches it immediately.
const MAX_DIR_DEPTH: u32 = 256;

/// Would linking `child` under `parent` close a loop?
///
/// A stream that links a directory into its own descendant makes a path that
/// never ends — root/a/b/a/b/… — and nothing on the receive side was checking.
/// The result passed fsck, so `find`, `rm -r` and any backup ran until they were
/// killed. Ancestry is walked through the parents this stream has established,
/// which is what a stream can actually influence.
fn would_close_a_loop(
    parents: &HashMap<InodeId, InodeId>,
    parent: InodeId,
    child: InodeId,
) -> bool {
    if parent == child {
        return true;
    }
    let mut cur = parent;
    let mut hops = 0u32;
    while let Some(&up) = parents.get(&cur) {
        if up == child {
            return true;
        }
        cur = up;
        hops += 1;
        if hops > MAX_DIR_DEPTH {
            // Already looping, whoever put it there.
            return true;
        }
    }
    false
}

/// Encode DELETE: parent_id(u64) + name_len(u16) + name + inode_type(u8).
fn encode_delete(parent_id: u64, name: &str, inode_type: InodeType) -> Vec<u8> {
    let name_bytes = name.as_bytes();
    let mut buf = Vec::with_capacity(8 + 2 + name_bytes.len() + 1);
    buf.extend_from_slice(&parent_id.to_le_bytes());
    buf.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
    buf.extend_from_slice(name_bytes);
    buf.push(inode_type as u8);
    buf
}

/// Encode MODIFY_START: inode_id(u64) + new_size(u64).
fn encode_modify_start(inode_id: u64, new_size: u64) -> Vec<u8> {
    let mut buf = Vec::with_capacity(16);
    buf.extend_from_slice(&inode_id.to_le_bytes());
    buf.extend_from_slice(&new_size.to_le_bytes());
    buf
}

// ── Payload decoders ───────────────────────────────────────────────

/// Decode payload for MKDIR / MKFILE.
/// Returns (inode_id, mode, uid, gid, name).
fn decode_mkdir(payload: &[u8]) -> Result<(u64, u32, u32, u32, String), SendRecvError> {
    if payload.len() < 22 {
        return Err(SendRecvError::Format("mkdir payload too short".into()));
    }
    let inode_id = u64::from_le_bytes(payload[0..8].try_into().unwrap());
    let mode = u32::from_le_bytes(payload[8..12].try_into().unwrap());
    let uid = u32::from_le_bytes(payload[12..16].try_into().unwrap());
    let gid = u32::from_le_bytes(payload[16..20].try_into().unwrap());
    let name_len = u16::from_le_bytes(payload[20..22].try_into().unwrap()) as usize;
    if payload.len() < 22 + name_len {
        return Err(SendRecvError::Format("mkdir name truncated".into()));
    }
    let name = String::from_utf8(payload[22..22 + name_len].to_vec())
        .map_err(|_| SendRecvError::Format("mkdir name not utf-8".into()))?;
    Ok((inode_id, mode, uid, gid, name))
}

/// Decode MKSYMLINK.  Returns (inode_id, mode, uid, gid, name, target).
fn decode_mksymlink(payload: &[u8]) -> Result<(u64, u32, u32, u32, String, String), SendRecvError> {
    if payload.len() < 22 {
        return Err(SendRecvError::Format("mksymlink payload too short".into()));
    }
    let inode_id = u64::from_le_bytes(payload[0..8].try_into().unwrap());
    let mode = u32::from_le_bytes(payload[8..12].try_into().unwrap());
    let uid = u32::from_le_bytes(payload[12..16].try_into().unwrap());
    let gid = u32::from_le_bytes(payload[16..20].try_into().unwrap());
    let name_len = u16::from_le_bytes(payload[20..22].try_into().unwrap()) as usize;
    let off = 22 + name_len;
    if payload.len() < off + 2 {
        return Err(SendRecvError::Format("mksymlink name/target truncated".into()));
    }
    let name = String::from_utf8(payload[22..off].to_vec())
        .map_err(|_| SendRecvError::Format("mksymlink name not utf-8".into()))?;
    let target_len = u16::from_le_bytes(payload[off..off + 2].try_into().unwrap()) as usize;
    if payload.len() < off + 2 + target_len {
        return Err(SendRecvError::Format("mksymlink target truncated".into()));
    }
    let target = String::from_utf8(payload[off + 2..off + 2 + target_len].to_vec())
        .map_err(|_| SendRecvError::Format("mksymlink target not utf-8".into()))?;
    Ok((inode_id, mode, uid, gid, name, target))
}

/// Decode DATA_CHUNK.  Returns (inode_id, offset, data).
fn decode_data_chunk(payload: &[u8]) -> Result<(u64, u64, &[u8]), SendRecvError> {
    if payload.len() < 20 {
        return Err(SendRecvError::Format("data_chunk payload too short".into()));
    }
    let inode_id = u64::from_le_bytes(payload[0..8].try_into().unwrap());
    let offset = u64::from_le_bytes(payload[8..16].try_into().unwrap());
    let data_len = u32::from_le_bytes(payload[16..20].try_into().unwrap()) as usize;
    if payload.len() < 20 + data_len {
        return Err(SendRecvError::Format("data_chunk data truncated".into()));
    }
    Ok((inode_id, offset, &payload[20..20 + data_len]))
}

/// Decode XATTR.  Returns (inode_id, name, value).
fn decode_xattr(payload: &[u8]) -> Result<(u64, String, Vec<u8>), SendRecvError> {
    if payload.len() < 14 {
        return Err(SendRecvError::Format("xattr payload too short".into()));
    }
    let inode_id = u64::from_le_bytes(payload[0..8].try_into().unwrap());
    let name_len = u16::from_le_bytes(payload[8..10].try_into().unwrap()) as usize;
    if payload.len() < 10 + name_len + 4 {
        return Err(SendRecvError::Format("xattr name/value length truncated".into()));
    }
    let name = String::from_utf8(payload[10..10 + name_len].to_vec())
        .map_err(|_| SendRecvError::Format("xattr name not utf-8".into()))?;
    let off = 10 + name_len;
    let value_len = u32::from_le_bytes(payload[off..off + 4].try_into().unwrap()) as usize;
    if payload.len() < off + 4 + value_len {
        return Err(SendRecvError::Format("xattr value truncated".into()));
    }
    let value = payload[off + 4..off + 4 + value_len].to_vec();
    Ok((inode_id, name, value))
}

/// Decode DIR_ENTRY.  Returns (parent_id, child_id, entry_type, name).
fn decode_dir_entry(payload: &[u8]) -> Result<(u64, u64, InodeType, String), SendRecvError> {
    if payload.len() < 19 {
        return Err(SendRecvError::Format("dir_entry payload too short".into()));
    }
    let parent_id = u64::from_le_bytes(payload[0..8].try_into().unwrap());
    let child_id = u64::from_le_bytes(payload[8..16].try_into().unwrap());
    let entry_type = inode_type_from_u8(payload[16])?;
    let name_len = u16::from_le_bytes(payload[17..19].try_into().unwrap()) as usize;
    if payload.len() < 19 + name_len {
        return Err(SendRecvError::Format("dir_entry name truncated".into()));
    }
    let name = String::from_utf8(payload[19..19 + name_len].to_vec())
        .map_err(|_| SendRecvError::Format("dir_entry name not utf-8".into()))?;
    Ok((parent_id, child_id, entry_type, name))
}

/// Decode SET_ATTRS.  Returns (inode_id, modified, accessed, changed).
fn decode_set_attrs(payload: &[u8]) -> Result<(u64, u64, u64, u64), SendRecvError> {
    if payload.len() < 32 {
        return Err(SendRecvError::Format("set_attrs payload too short".into()));
    }
    let inode_id = u64::from_le_bytes(payload[0..8].try_into().unwrap());
    let modified = u64::from_le_bytes(payload[8..16].try_into().unwrap());
    let accessed = u64::from_le_bytes(payload[16..24].try_into().unwrap());
    let changed = u64::from_le_bytes(payload[24..32].try_into().unwrap());
    Ok((inode_id, modified, accessed, changed))
}

/// Decode DELETE.  Returns (parent_id, name, inode_type).
fn decode_delete(payload: &[u8]) -> Result<(u64, String, InodeType), SendRecvError> {
    if payload.len() < 11 {
        return Err(SendRecvError::Format("delete payload too short".into()));
    }
    let parent_id = u64::from_le_bytes(payload[0..8].try_into().unwrap());
    let name_len = u16::from_le_bytes(payload[8..10].try_into().unwrap()) as usize;
    if payload.len() < 10 + name_len + 1 {
        return Err(SendRecvError::Format("delete name/type truncated".into()));
    }
    let name = String::from_utf8(payload[10..10 + name_len].to_vec())
        .map_err(|_| SendRecvError::Format("delete name not utf-8".into()))?;
    let inode_type = inode_type_from_u8(payload[10 + name_len])?;
    Ok((parent_id, name, inode_type))
}

/// Decode MODIFY_START.  Returns (inode_id, new_size).
fn decode_modify_start(payload: &[u8]) -> Result<(u64, u64), SendRecvError> {
    if payload.len() < 16 {
        return Err(SendRecvError::Format("modify_start payload too short".into()));
    }
    let inode_id = u64::from_le_bytes(payload[0..8].try_into().unwrap());
    let new_size = u64::from_le_bytes(payload[8..16].try_into().unwrap());
    Ok((inode_id, new_size))
}

/// Decode FOOTER.  Returns sha256 checksum.
fn decode_footer(payload: &[u8]) -> Result<[u8; 32], SendRecvError> {
    if payload.len() < 32 {
        return Err(SendRecvError::Format("footer payload too short".into()));
    }
    let mut hash = [0u8; 32];
    hash.copy_from_slice(&payload[..32]);
    Ok(hash)
}

// ── InodeType helper ───────────────────────────────────────────────

fn inode_type_from_u8(v: u8) -> Result<InodeType, SendRecvError> {
    match v {
        1 => Ok(InodeType::File),
        2 => Ok(InodeType::Directory),
        3 => Ok(InodeType::Symlink),
        _ => Err(SendRecvError::Format(format!("unknown inode type {}", v))),
    }
}

/// Check if an xattr name is internal (should be excluded from the stream).
fn is_internal_xattr(name: &str) -> bool {
    name == FEK_XATTR_NAME || name == COMPRESSION_XATTR_NAME
}

// ── Receive report ─────────────────────────────────────────────────

#[derive(Debug, Default)]
pub struct ReceiveReport {
    pub inodes_created: u64,
    pub inodes_deleted: u64,
    pub inodes_modified: u64,
    pub bytes_written: u64,
    /// DELETE records the stream was not entitled to issue — see
    /// `receive_incremental`. Non-zero means the stream tried to remove
    /// something its own base snapshot never contained.
    pub deletes_refused: u64,
}

// ── send_full ──────────────────────────────────────────────────────

/// Serialise a full snapshot into a byte stream.
///
/// Reads from the frozen snapshot (via `vol` + `omap`) and writes a
/// self-contained stream that can reconstruct the entire directory tree.
pub fn send_full<W: Write>(
    dev: &BlockDevice,
    alloc: &Allocator,
    vol: &Volume,
    omap: &ObjectMap,
    snap_name: &str,
    volume_id: u64,
    writer: W,
) -> Result<u64, SendRecvError> {
    let mut cw = ChecksumWriter::new(writer);

    // ── Header ─────────────────────────────────────────────────────
    let header = StreamHeader {
        stream_type: StreamType::Full,
        volume_id,
        snap_name: snap_name.to_string(),
        parent_name: String::new(),
        timestamp: crate::inode::now_ns(),
    };
    cw.write_all(&header.to_bytes())?;

    // ── Depth-first traversal from root ────────────────────────────
    send_dir_recursive(dev, alloc, vol, omap, ROOT_INODE, "", &mut cw, 0)?;

    // ── Footer ─────────────────────────────────────────────────────
    let (hash, mut inner, bytes) = cw.finalize();
    // Write footer record directly to inner (not through checksum writer).
    let footer_payload = hash.to_vec();
    write_record(&mut inner, RecordType::Footer, &footer_payload)?;

    // Footer record size: 1 (type) + 4 (len) + 32 (hash) = 37
    Ok(bytes + 37)
}

/// Recursively send a directory and all its children.
fn send_dir_recursive<W: Write>(
    dev: &BlockDevice,
    alloc: &Allocator,
    vol: &Volume,
    omap: &ObjectMap,
    dir_id: InodeId,
    dir_name: &str,  // empty for root
    w: &mut W,
    depth: u32,
) -> Result<(), SendRecvError> {
    if depth > MAX_SEND_DEPTH {
        return Err(SendRecvError::Format("directory nesting too deep".into()));
    }

    let dir_inode = vol.get_inode_with_omap(dev, omap, dir_id)?;

    // Emit MKDIR (skip for root — receiver maps root id directly).
    if dir_id != ROOT_INODE {
        let payload = encode_mkdir(dir_id, dir_inode.mode, dir_inode.uid, dir_inode.gid, dir_name);
        write_record(w, RecordType::Mkdir, &payload)?;
    }

    // Emit xattrs for this directory (excluding internal ones).
    send_xattrs(dev, vol, omap, dir_id, w)?;

    // List children and recurse.
    let entries = vol.list_dir_entries_with_omap(dev, omap, dir_id)?;
    for entry in &entries {
        let child_inode = vol.get_inode_with_omap(dev, omap, entry.inode_id)?;
        match child_inode.inode_type {
            InodeType::Directory => {
                send_dir_recursive(dev, alloc, vol, omap, entry.inode_id, &entry.name, w, depth + 1)?;
            }
            InodeType::File => {
                send_file(dev, alloc, vol, omap, &child_inode, &entry.name, w)?;
            }
            InodeType::Symlink => {
                send_symlink(dev, alloc, vol, omap, &child_inode, &entry.name, w)?;
            }
        }
    }

    // Emit DIR_ENTRY records for this directory's children.
    for entry in &entries {
        let payload = encode_dir_entry(dir_id, entry.inode_id, entry.entry_type, &entry.name);
        write_record(w, RecordType::DirEntry, &payload)?;
    }

    // Emit SET_ATTRS for this directory.
    let payload = encode_set_attrs(dir_id, dir_inode.modified, dir_inode.accessed, dir_inode.changed);
    write_record(w, RecordType::SetAttrs, &payload)?;

    Ok(())
}

/// Send a single file: MKFILE + DATA_CHUNKs + xattrs + SET_ATTRS.
fn send_file<W: Write>(
    dev: &BlockDevice,
    alloc: &Allocator,
    vol: &Volume,
    omap: &ObjectMap,
    inode: &crate::inode::Inode,
    name: &str,
    w: &mut W,
) -> Result<(), SendRecvError> {
    // The stream format is always plaintext. read_at_with_omap only decrypts
    // when the volume was unlocked; a send from a locked (or CLI, keyless)
    // context would emit ciphertext labelled as file content — silently
    // unusable on receive. Refuse rather than produce a poisoned backup.
    if inode.is_encrypted() && vol.per_file_vek.is_none() {
        return Err(SendRecvError::Volume(format!(
            "inode {} is encrypted and the volume is locked — unlock with a \
             passphrase to send, or the stream would carry ciphertext", inode.id)));
    }

    let payload = encode_mkfile(inode.id, inode.mode, inode.uid, inode.gid, name);
    write_record(w, RecordType::Mkfile, &payload)?;

    send_data_chunks(dev, alloc, vol, omap, inode, w)?;

    // Xattrs (excluding internal).
    send_xattrs(dev, vol, omap, inode.id, w)?;

    // Timestamps.
    let payload = encode_set_attrs(inode.id, inode.modified, inode.accessed, inode.changed);
    write_record(w, RecordType::SetAttrs, &payload)?;

    Ok(())
}

/// Emit a file's contents as DATA_CHUNK records.
///
/// The loop advances by however many bytes came back, so a short read is
/// harmless — but a zero-length read never advances `offset`, and the sender
/// then writes DATA_CHUNK records until the destination disk fills.
/// `read_at_with_omap` returns nothing past a compressed file's block-table
/// size, which is a separate on-disk number from `inode.size` and can be
/// smaller when the inode or the xattr is damaged. Refuse the send instead of
/// emitting an unbounded stream.
fn send_data_chunks<W: Write>(
    dev: &BlockDevice,
    alloc: &Allocator,
    vol: &Volume,
    omap: &ObjectMap,
    inode: &crate::inode::Inode,
    w: &mut W,
) -> Result<(), SendRecvError> {
    let mut offset = 0u64;
    while offset < inode.size {
        let chunk_len = std::cmp::min(DATA_CHUNK_SIZE as u64, inode.size - offset);
        let data = vol.read_at_with_omap(dev, alloc, omap, inode.id, offset, chunk_len)?;
        if data.is_empty() {
            return Err(SendRecvError::Volume(format!(
                "inode {}: read at offset {} returned 0 bytes but the inode size is \
                 {} — inode and block table disagree; refusing to send",
                inode.id, offset, inode.size)));
        }
        let payload = encode_data_chunk(inode.id, offset, &data);
        write_record(w, RecordType::DataChunk, &payload)?;
        offset += data.len() as u64;
    }
    Ok(())
}

/// Send a symlink: MKSYMLINK + xattrs + SET_ATTRS.
fn send_symlink<W: Write>(
    dev: &BlockDevice,
    alloc: &Allocator,
    vol: &Volume,
    omap: &ObjectMap,
    inode: &crate::inode::Inode,
    name: &str,
    w: &mut W,
) -> Result<(), SendRecvError> {
    // Read symlink target (stored as file data).
    let target_bytes = vol.read_at_with_omap(dev, alloc, omap, inode.id, 0, inode.size)?;
    let target = String::from_utf8(target_bytes)
        .map_err(|_| SendRecvError::Format("symlink target not utf-8".into()))?;

    let payload = encode_mksymlink(inode.id, inode.mode, inode.uid, inode.gid, name, &target);
    write_record(w, RecordType::Mksymlink, &payload)?;

    // Xattrs (excluding internal).
    send_xattrs(dev, vol, omap, inode.id, w)?;

    // Timestamps.
    let payload = encode_set_attrs(inode.id, inode.modified, inode.accessed, inode.changed);
    write_record(w, RecordType::SetAttrs, &payload)?;

    Ok(())
}

/// Emit XATTR records for an inode, skipping internal xattrs.
fn send_xattrs<W: Write>(
    dev: &BlockDevice,
    vol: &Volume,
    omap: &ObjectMap,
    inode_id: InodeId,
    w: &mut W,
) -> Result<(), SendRecvError> {
    let names = vol.list_xattrs_with_omap(dev, omap, inode_id)?;
    for name in &names {
        if is_internal_xattr(name) {
            continue;
        }
        if let Ok(Some(value)) = vol.get_xattr_with_omap(dev, omap, inode_id, name) {
            let payload = encode_xattr(inode_id, name, &value);
            write_record(w, RecordType::Xattr, &payload)?;
        }
    }
    Ok(())
}

// ── receive_full ───────────────────────────────────────────────────

/// Receive a full stream, reconstructing the directory tree into an
/// existing (presumably empty) volume.
pub fn receive_full<R: Read>(
    dev: &BlockDevice,
    alloc: &mut Allocator,
    vol: &mut Volume,
    omap: &mut ObjectMap,
    reader: R,
) -> Result<ReceiveReport, SendRecvError> {
    let mut cr = ChecksumReader::new(reader);
    let header = StreamHeader::from_reader(&mut cr)?;
    if header.stream_type != StreamType::Full {
        return Err(SendRecvError::Format(
            format!("expected full stream, got {:?}", header.stream_type)));
    }

    let mut report = ReceiveReport::default();
    let mut id_map: HashMap<u64, InodeId> = HashMap::new();

    // Map the stream's root inode → local root inode.
    id_map.insert(ROOT_INODE, ROOT_INODE);
    // Directory parents as this stream establishes them — what an ancestry
    // check can be made against.
    let mut dir_parents: HashMap<InodeId, InodeId> = HashMap::new();

    let per_file_encrypted = vol.record.encryption_mode == 2 && vol.per_file_vek.is_some();

    loop {
        // Snapshot checksum state BEFORE reading this record, in case it's FOOTER.
        let pre_hash = cr.current_hash();

        let (rtype, payload) = read_record(&mut cr)?;

        match rtype {
            RecordType::Footer => {
                let expected = decode_footer(&payload)?;
                if pre_hash != expected {
                    return Err(SendRecvError::Checksum { expected, got: pre_hash });
                }
                break;
            }
            RecordType::Mkdir => {
                let (stream_id, mode, uid, gid, _name) = decode_mkdir(&payload)?;
                let mut inode = vol.create_inode_with_omap(dev, alloc, omap, InodeType::Directory)?;
                inode.mode = mode;
                inode.uid = uid;
                inode.gid = gid;
                vol.update_inode_with_omap(dev, alloc, omap, &inode)?;
                id_map.insert(stream_id, inode.id);
                report.inodes_created += 1;
            }
            RecordType::Mkfile => {
                let (stream_id, mode, uid, gid, _name) = decode_mkdir(&payload)?;
                let mut inode = vol.create_inode_with_omap(dev, alloc, omap, InodeType::File)?;
                inode.mode = mode;
                inode.uid = uid;
                inode.gid = gid;
                vol.update_inode_with_omap(dev, alloc, omap, &inode)?;
                if per_file_encrypted {
                    let _ = vol.encrypt_inode_with_omap(dev, alloc, omap, inode.id);
                }
                id_map.insert(stream_id, inode.id);
                report.inodes_created += 1;
            }
            RecordType::Mksymlink => {
                let (stream_id, mode, uid, gid, _name, target) = decode_mksymlink(&payload)?;
                let mut inode = vol.create_inode_with_omap(dev, alloc, omap, InodeType::Symlink)?;
                inode.mode = mode;
                inode.uid = uid;
                inode.gid = gid;
                vol.update_inode_with_omap(dev, alloc, omap, &inode)?;
                // Write symlink target as file data.
                vol.write_at_with_omap(dev, alloc, omap, inode.id, 0, target.as_bytes())?;
                id_map.insert(stream_id, inode.id);
                report.inodes_created += 1;
            }
            RecordType::DataChunk => {
                let (stream_id, offset, data) = decode_data_chunk(&payload)?;
                let local_id = id_map.get(&stream_id)
                    .copied()
                    .ok_or_else(|| SendRecvError::Format(
                        format!("data_chunk for unmapped inode {}", stream_id)))?;
                let written = vol.write_at_with_omap(dev, alloc, omap, local_id, offset, data)? as u64;
                report.bytes_written += written;
            }
            RecordType::Xattr => {
                let (stream_id, name, value) = decode_xattr(&payload)?;
                let local_id = id_map.get(&stream_id)
                    .copied()
                    .ok_or_else(|| SendRecvError::Format(
                        format!("xattr for unmapped inode {}", stream_id)))?;
                // engram.* is filesystem state, not user data: a stream that sets
                // engram.fek_id or engram.compression rewrites the target's key
                // derivation or block map. Internal xattrs are excluded on send,
                // so a stream carrying one is malformed or hostile.
                if name.starts_with("engram.") {
                    return Err(SendRecvError::Format(format!(
                        "stream sets internal xattr \"{}\" — refusing", name)));
                }
                vol.set_xattr_with_omap(dev, alloc, omap, local_id, &name, &value, 0)?;
            }
            RecordType::DirEntry => {
                let (stream_parent, stream_child, entry_type, name) = decode_dir_entry(&payload)?;
                let local_parent = id_map.get(&stream_parent)
                    .copied()
                    .ok_or_else(|| SendRecvError::Format(
                        format!("dir_entry for unmapped parent {}", stream_parent)))?;
                let local_child = id_map.get(&stream_child)
                    .copied()
                    .ok_or_else(|| SendRecvError::Format(
                        format!("dir_entry for unmapped child {}", stream_child)))?;
                if entry_type == InodeType::Directory
                    && would_close_a_loop(&dir_parents, local_parent, local_child)
                {
                    return Err(SendRecvError::Format(format!(
                        "stream links directory {} under its own descendant {} as '{}': \
                         that is a cycle, and the path through it never ends",
                        local_child, local_parent, name)));
                }
                vol.add_dir_entry_with_omap(dev, alloc, omap, local_parent, &name, local_child, entry_type)?;
                if entry_type == InodeType::Directory {
                    dir_parents.insert(local_child, local_parent);
                }
            }
            RecordType::SetAttrs => {
                let (stream_id, modified, accessed, changed) = decode_set_attrs(&payload)?;
                let local_id = id_map.get(&stream_id)
                    .copied()
                    .ok_or_else(|| SendRecvError::Format(
                        format!("set_attrs for unmapped inode {}", stream_id)))?;
                let mut inode = vol.get_inode_with_omap(dev, omap, local_id)?;
                inode.modified = modified;
                inode.accessed = accessed;
                inode.changed = changed;
                vol.update_inode_with_omap(dev, alloc, omap, &inode)?;
            }
            RecordType::Delete | RecordType::ModifyStart => {
                return Err(SendRecvError::Format(
                    format!("{:?} record not valid in full stream", rtype)));
            }
        }
    }

    Ok(report)
}

// ── send_incremental ───────────────────────────────────────────────

/// Serialise an incremental stream based on the diff between two
/// snapshots.  The receiver must already have the parent snapshot's
/// state.
pub fn send_incremental<W: Write>(
    dev: &BlockDevice,
    alloc: &Allocator,
    vol_child: &Volume,
    omap_child: &ObjectMap,
    parent_snap_name: &str,
    child_snap_name: &str,
    volume_id: u64,
    diff_entries: &[SnapshotDiffEntry],
    writer: W,
) -> Result<u64, SendRecvError> {
    let mut cw = ChecksumWriter::new(writer);

    // ── Header ─────────────────────────────────────────────────────
    let header = StreamHeader {
        stream_type: StreamType::Incremental,
        volume_id,
        snap_name: child_snap_name.to_string(),
        parent_name: parent_snap_name.to_string(),
        timestamp: crate::inode::now_ns(),
    };
    cw.write_all(&header.to_bytes())?;

    // ── Build parent map from child snapshot ──────────────────────
    // Maps inode_id → (parent_id, name) by walking the directory tree.
    let mut parent_map: HashMap<InodeId, (InodeId, String)> = HashMap::new();
    build_parent_map_recursive(dev, vol_child, omap_child, ROOT_INODE, &mut parent_map, 0)?;

    // ── Process diff entries ───────────────────────────────────────
    // Pass 1: Deletes first.
    for entry in diff_entries {
        if entry.change != crate::snapshot::ChangeType::Deleted {
            continue;
        }
        // Use ROOT_INODE as sentinel — receiver looks up by name.
        let payload = encode_delete(ROOT_INODE, &entry.name, entry.inode_type);
        write_record(&mut cw, RecordType::Delete, &payload)?;
    }

    // Pass 2: Added entries (emit as full entries + DIR_ENTRY).
    for entry in diff_entries {
        if entry.change != crate::snapshot::ChangeType::Added {
            continue;
        }
        let inode = vol_child.get_inode_with_omap(dev, omap_child, entry.inode_id)?;
        match inode.inode_type {
            InodeType::Directory => {
                // For added directories, emit recursively (includes DIR_ENTRY).
                send_dir_recursive(dev, alloc, vol_child, omap_child, entry.inode_id, &entry.name, &mut cw, 0)?;
            }
            InodeType::File => {
                send_file(dev, alloc, vol_child, omap_child, &inode, &entry.name, &mut cw)?;
            }
            InodeType::Symlink => {
                send_symlink(dev, alloc, vol_child, omap_child, &inode, &entry.name, &mut cw)?;
            }
        }
        // Emit DIR_ENTRY to link added inode to its parent.
        if let Some((parent_id, name)) = parent_map.get(&entry.inode_id) {
            let payload = encode_dir_entry(*parent_id, entry.inode_id, entry.inode_type, name);
            write_record(&mut cw, RecordType::DirEntry, &payload)?;
        }
    }

    // Pass 3: Modified entries.
    for entry in diff_entries {
        if entry.change != crate::snapshot::ChangeType::Modified {
            continue;
        }
        let new_size = entry.new_size.unwrap_or(0);
        let payload = encode_modify_start(entry.inode_id, new_size);
        write_record(&mut cw, RecordType::ModifyStart, &payload)?;

        let inode = vol_child.get_inode_with_omap(dev, omap_child, entry.inode_id)?;

        // Re-send full data.
        send_data_chunks(dev, alloc, vol_child, omap_child, &inode, &mut cw)?;

        // Re-send xattrs.
        send_xattrs(dev, vol_child, omap_child, inode.id, &mut cw)?;

        // Timestamps.
        let payload = encode_set_attrs(inode.id, inode.modified, inode.accessed, inode.changed);
        write_record(&mut cw, RecordType::SetAttrs, &payload)?;
    }

    // ── Footer ─────────────────────────────────────────────────────
    let (hash, mut inner, bytes) = cw.finalize();
    let footer_payload = hash.to_vec();
    write_record(&mut inner, RecordType::Footer, &footer_payload)?;
    Ok(bytes + 37)
}

// ── receive_incremental ────────────────────────────────────────────

/// Receive an incremental stream, applying deltas to an existing volume
/// that already has the parent snapshot state.
/// `base` is the snapshot named by the stream header's `parent_name`, opened
/// by the caller. It is what makes a DELETE record legitimate: the stream may
/// only remove entries its own base contained. Without it, a DELETE was
/// resolved by bare name against the whole live tree, so a hand-written stream
/// naming "Documents" removed the operator's Documents — the receive path
/// treated stream contents as authorisation. Pass `None` only when no base can
/// be found; every DELETE is then refused and counted.
pub fn receive_incremental<R: Read>(
    dev: &BlockDevice,
    alloc: &mut Allocator,
    vol: &mut Volume,
    omap: &mut ObjectMap,
    reader: R,
    base: Option<(&Volume, &ObjectMap)>,
) -> Result<ReceiveReport, SendRecvError> {
    let mut cr = ChecksumReader::new(reader);
    let header = StreamHeader::from_reader(&mut cr)?;
    if header.stream_type != StreamType::Incremental {
        return Err(SendRecvError::Format(
            format!("expected incremental stream, got {:?}", header.stream_type)));
    }

    let mut report = ReceiveReport::default();
    // For incremental receive, the id_map maps stream inode IDs → local
    // inode IDs.  Initially populate with identity mapping for all
    // existing inodes (since parent state was created from same stream
    // originally, IDs may differ — but for simplicity, newly created
    // inodes during full receive already have their own IDs).
    //
    // For incremental, we don't need a full id_map upfront — we process
    // records and map new inodes as they appear.  Existing inodes use
    // the stream_id as-is since they were mapped during full receive.
    let mut id_map: HashMap<u64, InodeId> = HashMap::new();
    id_map.insert(ROOT_INODE, ROOT_INODE);
    // Directory parents as this stream establishes them — what an ancestry
    // check can be made against.
    let mut dir_parents: HashMap<InodeId, InodeId> = HashMap::new();

    // Build map of existing inodes from the live tree.  Walk directory
    // entries to build name → id mapping for delete resolution.
    let mut name_to_id: HashMap<String, (InodeId, InodeId)> = HashMap::new(); // name → (inode_id, parent_id)
    build_name_map_recursive(dev, vol, omap, ROOT_INODE, &mut name_to_id, 0)?;

    // What this stream is entitled to delete: the names its own base snapshot
    // held. Anything else in the live tree is none of the stream's business.
    let mut deletable: HashMap<String, (InodeId, InodeId)> = HashMap::new();
    // Which inodes this stream may touch at all. An incremental stream is
    // defined relative to its base, so the inodes that existed in the base are
    // the ones it has any claim to; everything else in the volume is none of
    // its business.
    let mut base_inodes: HashSet<InodeId> = HashSet::new();
    if let Some((base_vol, base_omap)) = base {
        // A base that will not walk grants no delete authority — the receive
        // continues and every DELETE is refused and counted. Failing the whole
        // stream would turn a damaged snapshot into a failed restore.
        if build_name_map_recursive(dev, base_vol, base_omap, ROOT_INODE, &mut deletable, 0)
            .is_err()
        {
            deletable.clear();
        }
        base_inodes.extend(deletable.values().map(|(id, _)| *id));
        base_inodes.insert(ROOT_INODE);
    }

    let per_file_encrypted = vol.record.encryption_mode == 2 && vol.per_file_vek.is_some();

    loop {
        let pre_hash = cr.current_hash();
        let (rtype, payload) = read_record(&mut cr)?;

        match rtype {
            RecordType::Footer => {
                let expected = decode_footer(&payload)?;
                if pre_hash != expected {
                    return Err(SendRecvError::Checksum { expected, got: pre_hash });
                }
                break;
            }
            RecordType::Delete => {
                let (_stream_parent, name, _stream_type) = decode_delete(&payload)?;
                if !deletable.contains_key(&name) {
                    // The base snapshot never held this name, so the stream is
                    // asking to remove something it does not own.
                    report.deletes_refused += 1;
                    continue;
                }
                // Look up by name in the live tree.
                if let Some(&(inode_id, parent_id)) = name_to_id.get(&name) {
                    let inode = vol.get_inode_with_omap(dev, omap, inode_id)?;
                    // Trust the LOCAL inode's type, never the stream's: a
                    // crafted record claiming "file" for a directory made
                    // release_file_blocks unref the dir's B-tree root OID as
                    // if it were a data block address — freeing live metadata.
                    let _ = vol.remove_dir_entry_with_omap(dev, alloc, omap, parent_id, &name);
                    // Inode first, blocks after: a failed delete must not
                    // leave an inode naming rc-0 blocks (t-2148, Jim's
                    // residual on PR #7).
                    let _ = crate::clone::delete_then_release(dev, alloc, vol, omap, &inode);
                    report.inodes_deleted += 1;
                }
            }
            RecordType::Mkdir => {
                let (stream_id, mode, uid, gid, _name) = decode_mkdir(&payload)?;
                let mut inode = vol.create_inode_with_omap(dev, alloc, omap, InodeType::Directory)?;
                inode.mode = mode;
                inode.uid = uid;
                inode.gid = gid;
                vol.update_inode_with_omap(dev, alloc, omap, &inode)?;
                id_map.insert(stream_id, inode.id);
                report.inodes_created += 1;
            }
            RecordType::Mkfile => {
                let (stream_id, mode, uid, gid, _name) = decode_mkdir(&payload)?;
                let mut inode = vol.create_inode_with_omap(dev, alloc, omap, InodeType::File)?;
                inode.mode = mode;
                inode.uid = uid;
                inode.gid = gid;
                vol.update_inode_with_omap(dev, alloc, omap, &inode)?;
                if per_file_encrypted {
                    let _ = vol.encrypt_inode_with_omap(dev, alloc, omap, inode.id);
                }
                id_map.insert(stream_id, inode.id);
                report.inodes_created += 1;
            }
            RecordType::Mksymlink => {
                let (stream_id, mode, uid, gid, _name, target) = decode_mksymlink(&payload)?;
                let mut inode = vol.create_inode_with_omap(dev, alloc, omap, InodeType::Symlink)?;
                inode.mode = mode;
                inode.uid = uid;
                inode.gid = gid;
                vol.update_inode_with_omap(dev, alloc, omap, &inode)?;
                vol.write_at_with_omap(dev, alloc, omap, inode.id, 0, target.as_bytes())?;
                id_map.insert(stream_id, inode.id);
                report.inodes_created += 1;
            }
            RecordType::ModifyStart => {
                let (stream_id, _new_size) = decode_modify_start(&payload)?;
                // The stream_id here is the original inode ID from the
                // source snapshot.  We need to find the local ID.
                // For modified entries, the inode already exists in the
                // live volume.  Look it up by name_to_id or hope it's
                // already in id_map.
                //
                // The identity fallback here was a hole the same shape as the
                // one already closed on DELETE and DATA_CHUNK: an unmapped id
                // resolved to the SAME local inode, so a stream could name any
                // inode in the volume and truncate it. No DELETE record and no
                // valid base were needed, and the truncation happens before any
                // content arrives, so even an aborted stream destroyed the file.
                //
                // An inode the base snapshot held may be modified — that is what
                // an incremental stream is for. Anything else is refused.
                let local_id = match id_map.get(&stream_id).copied() {
                    Some(id) => id,
                    None if base_inodes.contains(&stream_id) => {
                        id_map.insert(stream_id, stream_id);
                        stream_id
                    }
                    None => {
                        return Err(SendRecvError::Format(format!(
                            "stream modifies inode {}, which its own base snapshot \
                             never contained", stream_id)));
                    }
                };
                // Truncate: set size=0, then release the old blocks.
                let inode = vol.get_inode_with_omap(dev, omap, local_id)?;
                if inode.size > 0 || inode.is_compressed() {
                    // The compression flag and the engram.compression xattr
                    // describe the blocks we are about to free. If either
                    // survives the truncation, the next read parses that block
                    // table and decompresses whatever now owns those addresses.
                    // Both must be gone before the blocks are handed back, and
                    // the inode must be persisted first so a crash in between
                    // only leaks blocks instead of publishing a stale table.
                    let mut trunc = inode.clone();
                    trunc.size = 0;
                    trunc.extents.clear();
                    trunc.set_compressed(false);
                    vol.update_inode_with_omap(dev, alloc, omap, &trunc)?;
                    if inode.is_compressed() {
                        let _ = vol.remove_xattr_with_omap(
                            dev, alloc, omap, local_id, COMPRESSION_XATTR_NAME);
                    }
                    let _ = release_file_blocks(alloc, vol, &inode);
                }
                report.inodes_modified += 1;
            }
            RecordType::DataChunk => {
                let (stream_id, offset, data) = decode_data_chunk(&payload)?;
                // No identity fallback: an unmapped id used to address ANY
                // pre-existing inode in the target volume. An incremental
                // stream must only touch inodes its parent snapshot created,
                // and those are in id_map.
                let local_id = id_map.get(&stream_id)
                    .copied()
                    .ok_or_else(|| SendRecvError::Format(format!(
                        "incremental stream references unmapped inode {}", stream_id)))?;
                let written = vol.write_at_with_omap(dev, alloc, omap, local_id, offset, data)? as u64;
                report.bytes_written += written;
            }
            RecordType::Xattr => {
                let (stream_id, name, value) = decode_xattr(&payload)?;
                // No identity fallback: an unmapped id used to address ANY
                // pre-existing inode in the target volume. An incremental
                // stream must only touch inodes its parent snapshot created,
                // and those are in id_map.
                let local_id = id_map.get(&stream_id)
                    .copied()
                    .ok_or_else(|| SendRecvError::Format(format!(
                        "incremental stream references unmapped inode {}", stream_id)))?;
                // engram.* is filesystem state, not user data: a stream that sets
                // engram.fek_id or engram.compression rewrites the target's key
                // derivation or block map. Internal xattrs are excluded on send,
                // so a stream carrying one is malformed or hostile.
                if name.starts_with("engram.") {
                    return Err(SendRecvError::Format(format!(
                        "stream sets internal xattr \"{}\" — refusing", name)));
                }
                vol.set_xattr_with_omap(dev, alloc, omap, local_id, &name, &value, 0)?;
            }
            RecordType::DirEntry => {
                let (stream_parent, stream_child, entry_type, name) = decode_dir_entry(&payload)?;
                let local_parent = id_map.get(&stream_parent)
                    .copied()
                    .unwrap_or(stream_parent);
                let local_child = id_map.get(&stream_child)
                    .copied()
                    .unwrap_or(stream_child);
                if entry_type == InodeType::Directory
                    && would_close_a_loop(&dir_parents, local_parent, local_child)
                {
                    return Err(SendRecvError::Format(format!(
                        "stream links directory {} under its own descendant {} as '{}': \
                         that is a cycle, and the path through it never ends",
                        local_child, local_parent, name)));
                }
                vol.add_dir_entry_with_omap(dev, alloc, omap, local_parent, &name, local_child, entry_type)?;
                if entry_type == InodeType::Directory {
                    dir_parents.insert(local_child, local_parent);
                }
            }
            RecordType::SetAttrs => {
                let (stream_id, modified, accessed, changed) = decode_set_attrs(&payload)?;
                // No identity fallback: an unmapped id used to address ANY
                // pre-existing inode in the target volume. An incremental
                // stream must only touch inodes its parent snapshot created,
                // and those are in id_map.
                let local_id = id_map.get(&stream_id)
                    .copied()
                    .ok_or_else(|| SendRecvError::Format(format!(
                        "incremental stream references unmapped inode {}", stream_id)))?;
                let mut inode = vol.get_inode_with_omap(dev, omap, local_id)?;
                inode.modified = modified;
                inode.accessed = accessed;
                inode.changed = changed;
                vol.update_inode_with_omap(dev, alloc, omap, &inode)?;
            }
        }
    }

    Ok(report)
}

/// Build an inode_id → (parent_id, name) map by walking a directory tree.
fn build_parent_map_recursive(
    dev: &BlockDevice,
    vol: &Volume,
    omap: &ObjectMap,
    dir_id: InodeId,
    map: &mut HashMap<InodeId, (InodeId, String)>,
    depth: u32,
) -> Result<(), SendRecvError> {
    // A received stream can create a directory cycle on disk (receive imposes
    // no acyclicity check), and this walk would then recurse until the stack dies.
    if depth > MAX_SEND_DEPTH {
        return Err(SendRecvError::Format(format!(
            "directory nesting exceeds {} — cycle?", MAX_SEND_DEPTH)));
    }
    let entries = vol.list_dir_entries_with_omap(dev, omap, dir_id)?;
    for entry in &entries {
        map.insert(entry.inode_id, (dir_id, entry.name.clone()));
        if entry.entry_type == InodeType::Directory {
            build_parent_map_recursive(dev, vol, omap, entry.inode_id, map, depth + 1)?;
        }
    }
    Ok(())
}

/// Build a name → (inode_id, parent_id) map by walking the live tree.
fn build_name_map_recursive(
    dev: &BlockDevice,
    vol: &Volume,
    omap: &ObjectMap,
    dir_id: InodeId,
    map: &mut HashMap<String, (InodeId, InodeId)>,
    depth: u32,
) -> Result<(), SendRecvError> {
    // A received stream can create a directory cycle on disk (receive imposes
    // no acyclicity check), and this walk would then recurse until the stack dies.
    if depth > MAX_SEND_DEPTH {
        return Err(SendRecvError::Format(format!(
            "directory nesting exceeds {} — cycle?", MAX_SEND_DEPTH)));
    }
    let entries = vol.list_dir_entries_with_omap(dev, omap, dir_id)?;
    for entry in &entries {
        map.insert(entry.name.clone(), (entry.inode_id, dir_id));
        if entry.entry_type == InodeType::Directory {
            build_name_map_recursive(dev, vol, omap, entry.inode_id, map, depth + 1)?;
        }
    }
    Ok(())
}

// ── Tests ──────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_roundtrip() {
        let hdr = StreamHeader {
            stream_type: StreamType::Full,
            volume_id: 42,
            snap_name: "snap1".to_string(),
            parent_name: String::new(),
            timestamp: 123456789,
        };
        let bytes = hdr.to_bytes();
        let mut cursor = std::io::Cursor::new(&bytes);
        let hdr2 = StreamHeader::from_reader(&mut cursor).unwrap();
        assert_eq!(hdr, hdr2);

        // Incremental header with parent.
        let hdr3 = StreamHeader {
            stream_type: StreamType::Incremental,
            volume_id: 7,
            snap_name: "child".to_string(),
            parent_name: "parent".to_string(),
            timestamp: 9999,
        };
        let bytes3 = hdr3.to_bytes();
        let mut cursor3 = std::io::Cursor::new(&bytes3);
        let hdr4 = StreamHeader::from_reader(&mut cursor3).unwrap();
        assert_eq!(hdr3, hdr4);
    }

    #[test]
    fn record_roundtrip() {
        // MKDIR
        let payload = encode_mkdir(100, 0o755, 1000, 1000, "testdir");
        let mut buf = Vec::new();
        write_record(&mut buf, RecordType::Mkdir, &payload).unwrap();
        let mut cursor = std::io::Cursor::new(&buf);
        let (rtype, rpayload) = read_record(&mut cursor).unwrap();
        assert_eq!(rtype, RecordType::Mkdir);
        let (id, mode, uid, gid, name) = decode_mkdir(&rpayload).unwrap();
        assert_eq!(id, 100);
        assert_eq!(mode, 0o755);
        assert_eq!(uid, 1000);
        assert_eq!(gid, 1000);
        assert_eq!(name, "testdir");

        // MKSYMLINK
        let payload = encode_mksymlink(200, 0o777, 0, 0, "link", "/target/path");
        let mut buf2 = Vec::new();
        write_record(&mut buf2, RecordType::Mksymlink, &payload).unwrap();
        let mut cursor2 = std::io::Cursor::new(&buf2);
        let (rtype2, rpayload2) = read_record(&mut cursor2).unwrap();
        assert_eq!(rtype2, RecordType::Mksymlink);
        let (id2, mode2, _uid2, _gid2, name2, target2) = decode_mksymlink(&rpayload2).unwrap();
        assert_eq!(id2, 200);
        assert_eq!(mode2, 0o777);
        assert_eq!(name2, "link");
        assert_eq!(target2, "/target/path");

        // DATA_CHUNK
        let data = vec![0xAB; 128];
        let payload = encode_data_chunk(300, 4096, &data);
        let mut buf3 = Vec::new();
        write_record(&mut buf3, RecordType::DataChunk, &payload).unwrap();
        let mut cursor3 = std::io::Cursor::new(&buf3);
        let (rtype3, rpayload3) = read_record(&mut cursor3).unwrap();
        assert_eq!(rtype3, RecordType::DataChunk);
        let (id3, off3, data3) = decode_data_chunk(&rpayload3).unwrap();
        assert_eq!(id3, 300);
        assert_eq!(off3, 4096);
        assert_eq!(data3, &data[..]);

        // XATTR
        let payload = encode_xattr(400, "user.test", b"hello");
        let mut buf4 = Vec::new();
        write_record(&mut buf4, RecordType::Xattr, &payload).unwrap();
        let mut cursor4 = std::io::Cursor::new(&buf4);
        let (rtype4, rpayload4) = read_record(&mut cursor4).unwrap();
        assert_eq!(rtype4, RecordType::Xattr);
        let (id4, name4, val4) = decode_xattr(&rpayload4).unwrap();
        assert_eq!(id4, 400);
        assert_eq!(name4, "user.test");
        assert_eq!(val4, b"hello");

        // DIR_ENTRY
        let payload = encode_dir_entry(1, 100, InodeType::File, "myfile.txt");
        let mut buf5 = Vec::new();
        write_record(&mut buf5, RecordType::DirEntry, &payload).unwrap();
        let mut cursor5 = std::io::Cursor::new(&buf5);
        let (rtype5, rpayload5) = read_record(&mut cursor5).unwrap();
        assert_eq!(rtype5, RecordType::DirEntry);
        let (pid5, cid5, etype5, name5) = decode_dir_entry(&rpayload5).unwrap();
        assert_eq!(pid5, 1);
        assert_eq!(cid5, 100);
        assert_eq!(etype5, InodeType::File);
        assert_eq!(name5, "myfile.txt");

        // SET_ATTRS
        let payload = encode_set_attrs(500, 111, 222, 333);
        let mut buf6 = Vec::new();
        write_record(&mut buf6, RecordType::SetAttrs, &payload).unwrap();
        let mut cursor6 = std::io::Cursor::new(&buf6);
        let (rtype6, rpayload6) = read_record(&mut cursor6).unwrap();
        assert_eq!(rtype6, RecordType::SetAttrs);
        let (id6, m6, a6, c6) = decode_set_attrs(&rpayload6).unwrap();
        assert_eq!(id6, 500);
        assert_eq!(m6, 111);
        assert_eq!(a6, 222);
        assert_eq!(c6, 333);

        // DELETE
        let payload = encode_delete(1, "oldfile.txt", InodeType::File);
        let mut buf7 = Vec::new();
        write_record(&mut buf7, RecordType::Delete, &payload).unwrap();
        let mut cursor7 = std::io::Cursor::new(&buf7);
        let (rtype7, rpayload7) = read_record(&mut cursor7).unwrap();
        assert_eq!(rtype7, RecordType::Delete);
        let (pid7, name7, itype7) = decode_delete(&rpayload7).unwrap();
        assert_eq!(pid7, 1);
        assert_eq!(name7, "oldfile.txt");
        assert_eq!(itype7, InodeType::File);

        // MODIFY_START
        let payload = encode_modify_start(600, 8192);
        let mut buf8 = Vec::new();
        write_record(&mut buf8, RecordType::ModifyStart, &payload).unwrap();
        let mut cursor8 = std::io::Cursor::new(&buf8);
        let (rtype8, rpayload8) = read_record(&mut cursor8).unwrap();
        assert_eq!(rtype8, RecordType::ModifyStart);
        let (id8, sz8) = decode_modify_start(&rpayload8).unwrap();
        assert_eq!(id8, 600);
        assert_eq!(sz8, 8192);
    }

    #[test]
    fn checksum_writer_reader() {
        let data = b"Hello, engram-fs send/receive stream!";

        // Write through ChecksumWriter.
        let mut cw = ChecksumWriter::new(Vec::new());
        cw.write_all(data).unwrap();
        let (hash_w, buf, bytes_w) = cw.finalize();
        assert_eq!(bytes_w, data.len() as u64);
        assert_eq!(&buf, data);

        // Read through ChecksumReader.
        let mut cr = ChecksumReader::new(std::io::Cursor::new(data));
        let mut out = vec![0u8; data.len()];
        cr.read_exact(&mut out).unwrap();
        let (hash_r, _, bytes_r) = cr.finalize();
        assert_eq!(bytes_r, data.len() as u64);
        assert_eq!(hash_w, hash_r);

        // Verify SHA-256 matches expected.
        use sha2::{Sha256, Digest};
        let mut hasher = Sha256::new();
        hasher.update(data);
        let expected: [u8; 32] = hasher.finalize().into();
        assert_eq!(hash_w, expected);
    }

    // ── Integration tests requiring BlockDevice + Volume ───────────

    use crate::allocator::Allocator;
    use crate::block::BlockDevice;
    use crate::checkpoint::FIRST_DATA_BLOCK;
    use crate::inode::{InodeType, ROOT_INODE};
    use crate::omap::{ObjectMap, OID_FIRST};
    use crate::volume::Volume;
    use tempfile::TempDir;

    fn setup_two_volumes() -> (
        TempDir,       // keep alive
        BlockDevice,
        Allocator,
        Volume,       // source volume
        ObjectMap,    // source omap
        Volume,       // dest volume
        ObjectMap,    // dest omap
    ) {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("test_sendrecv.img");
        let block_count = 4096u64;
        let dev = BlockDevice::create(&path, block_count).unwrap();
        let mut alloc = Allocator::new(FIRST_DATA_BLOCK, FIRST_DATA_BLOCK + 1, block_count, 0);
        // Reserve metadata blocks.
        for _ in 0..(FIRST_DATA_BLOCK + 2) {
            alloc.alloc().unwrap();
        }

        // Source volume with its own omap.
        let mut src_omap = ObjectMap::new(OID_FIRST);
        let src_vol = Volume::format_with_omap(
            &dev, &mut alloc, &mut src_omap, 1, "source", 0, 0,
        ).unwrap();

        // Dest volume with its own omap.
        let mut dst_omap = ObjectMap::new(OID_FIRST + 1000);
        let dst_vol = Volume::format_with_omap(
            &dev, &mut alloc, &mut dst_omap, 2, "dest", 0, 0,
        ).unwrap();

        (dir, dev, alloc, src_vol, src_omap, dst_vol, dst_omap)
    }

    #[test]
    fn send_receive_full_single_file() {
        let (_tmp, dev, mut alloc, mut src_vol, mut src_omap, mut dst_vol, mut dst_omap) =
            setup_two_volumes();

        // Create a file in source volume.
        let file = src_vol.create_inode_with_omap(&dev, &mut alloc, &mut src_omap, InodeType::File).unwrap();
        let data = b"Hello, send/receive world! This is test data for a single file.";
        src_vol.write_at_with_omap(&dev, &mut alloc, &mut src_omap, file.id, 0, data).unwrap();
        src_vol.set_xattr_with_omap(&dev, &mut alloc, &mut src_omap, file.id, "user.tag", b"test_value", 0).unwrap();
        src_vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut src_omap, ROOT_INODE, "hello.txt", file.id, InodeType::File).unwrap();

        // Send full.
        let mut stream_buf = Vec::new();
        let bytes = send_full(&dev, &alloc, &src_vol, &src_omap, "snap1", 1, &mut stream_buf).unwrap();
        assert!(bytes > 0);
        assert_eq!(stream_buf.len(), bytes as usize);

        // Receive full into dest volume.
        let report = receive_full(&dev, &mut alloc, &mut dst_vol, &mut dst_omap,
            std::io::Cursor::new(&stream_buf)).unwrap();
        assert_eq!(report.inodes_created, 1); // one file
        assert!(report.bytes_written > 0);

        // Verify file data.
        let entries = dst_vol.list_dir_entries_with_omap(&dev, &dst_omap, ROOT_INODE).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "hello.txt");

        let recv_data = dst_vol.read_at_with_omap(&dev, &alloc, &dst_omap, entries[0].inode_id, 0, data.len() as u64).unwrap();
        assert_eq!(&recv_data, data);

        // Verify xattr.
        let xattr_val = dst_vol.get_xattr_with_omap(&dev, &dst_omap, entries[0].inode_id, "user.tag").unwrap();
        assert_eq!(xattr_val, Some(b"test_value".to_vec()));
    }

    #[test]
    fn send_receive_full_directory_tree() {
        let (_tmp, dev, mut alloc, mut src_vol, mut src_omap, mut dst_vol, mut dst_omap) =
            setup_two_volumes();

        // Build: /subdir/nested.txt + /subdir/link -> /target + /top.txt
        let subdir = src_vol.create_inode_with_omap(&dev, &mut alloc, &mut src_omap, InodeType::Directory).unwrap();
        src_vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut src_omap, ROOT_INODE, "subdir", subdir.id, InodeType::Directory).unwrap();

        let nested = src_vol.create_inode_with_omap(&dev, &mut alloc, &mut src_omap, InodeType::File).unwrap();
        src_vol.write_at_with_omap(&dev, &mut alloc, &mut src_omap, nested.id, 0, b"nested content").unwrap();
        src_vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut src_omap, subdir.id, "nested.txt", nested.id, InodeType::File).unwrap();

        let link = src_vol.create_inode_with_omap(&dev, &mut alloc, &mut src_omap, InodeType::Symlink).unwrap();
        src_vol.write_at_with_omap(&dev, &mut alloc, &mut src_omap, link.id, 0, b"/target").unwrap();
        src_vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut src_omap, subdir.id, "link", link.id, InodeType::Symlink).unwrap();

        let top = src_vol.create_inode_with_omap(&dev, &mut alloc, &mut src_omap, InodeType::File).unwrap();
        src_vol.write_at_with_omap(&dev, &mut alloc, &mut src_omap, top.id, 0, b"top level file").unwrap();
        src_vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut src_omap, ROOT_INODE, "top.txt", top.id, InodeType::File).unwrap();

        // Send full → receive full.
        let mut stream_buf = Vec::new();
        send_full(&dev, &alloc, &src_vol, &src_omap, "snap_tree", 1, &mut stream_buf).unwrap();

        let report = receive_full(&dev, &mut alloc, &mut dst_vol, &mut dst_omap,
            std::io::Cursor::new(&stream_buf)).unwrap();

        // 4 inodes: subdir, nested, link, top
        assert_eq!(report.inodes_created, 4);

        // Verify root has two entries.
        let root_entries = dst_vol.list_dir_entries_with_omap(&dev, &dst_omap, ROOT_INODE).unwrap();
        let names: Vec<&str> = root_entries.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"subdir"));
        assert!(names.contains(&"top.txt"));

        // Verify nested file.
        let subdir_entry = root_entries.iter().find(|e| e.name == "subdir").unwrap();
        let sub_entries = dst_vol.list_dir_entries_with_omap(&dev, &dst_omap, subdir_entry.inode_id).unwrap();
        let sub_names: Vec<&str> = sub_entries.iter().map(|e| e.name.as_str()).collect();
        assert!(sub_names.contains(&"nested.txt"));
        assert!(sub_names.contains(&"link"));

        let nested_entry = sub_entries.iter().find(|e| e.name == "nested.txt").unwrap();
        let nested_data = dst_vol.read_at_with_omap(&dev, &alloc, &dst_omap, nested_entry.inode_id, 0, 14).unwrap();
        assert_eq!(&nested_data, b"nested content");

        // Verify symlink.
        let link_entry = sub_entries.iter().find(|e| e.name == "link").unwrap();
        let link_inode = dst_vol.get_inode_with_omap(&dev, &dst_omap, link_entry.inode_id).unwrap();
        assert!(link_inode.is_symlink());
        let link_target = dst_vol.read_at_with_omap(&dev, &alloc, &dst_omap, link_entry.inode_id, 0, link_inode.size).unwrap();
        assert_eq!(&link_target, b"/target");

        // Verify top file.
        let top_entry = root_entries.iter().find(|e| e.name == "top.txt").unwrap();
        let top_data = dst_vol.read_at_with_omap(&dev, &alloc, &dst_omap, top_entry.inode_id, 0, 14).unwrap();
        assert_eq!(&top_data, b"top level file");
    }

    /// A frozen view of a volume at its current roots — what a base snapshot
    /// is, without needing a catalog. CoW keeps those roots readable while the
    /// live volume moves on.
    fn frozen_view(vol: &Volume, omap: &ObjectMap) -> (Volume, ObjectMap) {
        let mut record = vol.record.clone();
        record.inode_tree_root = vol.inode_tree_root();
        record.omap_root = omap.root();
        record.next_oid = omap.next_oid();
        (Volume::open_versioned(record, 0),
         ObjectMap::with_root(omap.root(), omap.next_oid()))
    }

    #[test]
    fn send_receive_incremental_add_delete() {
        let (_tmp, dev, mut alloc, mut src_vol, mut src_omap, mut dst_vol, mut dst_omap) =
            setup_two_volumes();

        // Base state: one file "base.txt".
        let base_file = src_vol.create_inode_with_omap(&dev, &mut alloc, &mut src_omap, InodeType::File).unwrap();
        src_vol.write_at_with_omap(&dev, &mut alloc, &mut src_omap, base_file.id, 0, b"base data").unwrap();
        src_vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut src_omap, ROOT_INODE, "base.txt", base_file.id, InodeType::File).unwrap();

        // Send full to dest (establish base state).
        let mut stream1 = Vec::new();
        send_full(&dev, &alloc, &src_vol, &src_omap, "snap_base", 1, &mut stream1).unwrap();
        receive_full(&dev, &mut alloc, &mut dst_vol, &mut dst_omap,
            std::io::Cursor::new(&stream1)).unwrap();

        // Now modify source: add "new.txt", delete "base.txt".
        let new_file = src_vol.create_inode_with_omap(&dev, &mut alloc, &mut src_omap, InodeType::File).unwrap();
        src_vol.write_at_with_omap(&dev, &mut alloc, &mut src_omap, new_file.id, 0, b"new data").unwrap();
        src_vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut src_omap, ROOT_INODE, "new.txt", new_file.id, InodeType::File).unwrap();

        // Build a synthetic diff.
        let diff = vec![
            SnapshotDiffEntry {
                inode_id: base_file.id,
                name: "base.txt".to_string(),
                change: crate::snapshot::ChangeType::Deleted,
                old_size: Some(9),
                new_size: None,
                inode_type: InodeType::File,
            },
            SnapshotDiffEntry {
                inode_id: new_file.id,
                name: "new.txt".to_string(),
                change: crate::snapshot::ChangeType::Added,
                old_size: None,
                new_size: Some(8),
                inode_type: InodeType::File,
            },
        ];

        // Send incremental.
        let mut stream2 = Vec::new();
        send_incremental(&dev, &alloc, &src_vol, &src_omap, "snap_base", "snap_new", 1, &diff, &mut stream2).unwrap();

        // Receive incremental.
        dst_omap.flush(&dev, &mut alloc).unwrap();
        let (base_vol, base_omap) = frozen_view(&dst_vol, &dst_omap);
        let report = receive_incremental(&dev, &mut alloc, &mut dst_vol, &mut dst_omap,
            std::io::Cursor::new(&stream2), Some((&base_vol, &base_omap))).unwrap();
        assert_eq!(report.inodes_deleted, 1);
        assert_eq!(report.inodes_created, 1);

        // Verify: base.txt gone, new.txt present.
        let entries = dst_vol.list_dir_entries_with_omap(&dev, &dst_omap, ROOT_INODE).unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert!(!names.contains(&"base.txt"));
        assert!(names.contains(&"new.txt"));

        let new_entry = entries.iter().find(|e| e.name == "new.txt").unwrap();
        let new_data = dst_vol.read_at_with_omap(&dev, &alloc, &dst_omap, new_entry.inode_id, 0, 8).unwrap();
        assert_eq!(&new_data, b"new data");
    }

    /// ModifyStart kept an identity fallback: an unmapped stream id resolved
    /// to the SAME local inode id, so a crafted incremental stream could name
    /// any inode in the target volume and truncate it. No DELETE record and no
    /// valid base snapshot needed — the truncation happens before any content
    /// is written, so even an aborted stream destroys the file.
    #[test]
    fn a_crafted_stream_cannot_truncate_an_inode_it_never_created() {
        let (_tmp, dev, mut alloc, _src_vol, _src_omap, mut dst_vol, mut dst_omap) =
            setup_two_volumes();

        // The operator's file, nothing to do with any stream.
        let victim = dst_vol.create_inode_with_omap(&dev, &mut alloc, &mut dst_omap,
            InodeType::File).unwrap();
        dst_vol.write_at_with_omap(&dev, &mut alloc, &mut dst_omap, victim.id, 0,
            b"the only copy of something important").unwrap();
        dst_vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut dst_omap, ROOT_INODE,
            "important.txt", victim.id, InodeType::File).unwrap();
        dst_omap.flush(&dev, &mut alloc).unwrap();

        // A stream naming that inode directly.
        let mut stream = Vec::new();
        let header = StreamHeader {
            stream_type: StreamType::Incremental,
            volume_id: dst_vol.record.volume_id,
            snap_name: "evil".to_string(),
            parent_name: "no-such-base".to_string(),
            timestamp: 0,
        };
        let mut cw = ChecksumWriter::new(&mut stream);
        cw.write_all(&header.to_bytes()).unwrap();
        write_record(&mut cw, RecordType::ModifyStart,
            &encode_modify_start(victim.id, 0)).unwrap();
        let (hash, mut inner, _) = cw.finalize();
        write_record(&mut inner, RecordType::Footer, &hash.to_vec()).unwrap();

        let result = receive_incremental(&dev, &mut alloc, &mut dst_vol, &mut dst_omap,
            std::io::Cursor::new(&stream), None);

        // Either the stream is refused, or it is ignored — but the file must
        // be exactly as it was.
        let inode = dst_vol.get_inode_with_omap(&dev, &dst_omap, victim.id).unwrap();
        assert_eq!(inode.size, 36,
            "a stream truncated a file it had no claim to (result: {:?})", result.is_ok());
        let back = dst_vol.read_at_with_omap(&dev, &alloc, &dst_omap, victim.id, 0, 36).unwrap();
        assert_eq!(&back, b"the only copy of something important");
    }

    /// A stream that links a directory into its own descendant makes a cycle:
    /// the path A/B/A/B/… never ends. Nothing on the receive side checked
    /// ancestry, and fsck reported the result CLEAN, so a walk of the tree —
    /// `find`, `rm -r`, any backup — runs until it is killed.
    #[test]
    fn a_received_stream_cannot_link_a_directory_into_itself() {
        let (_tmp, dev, mut alloc, _src_vol, _src_omap, mut dst_vol, mut dst_omap) =
            setup_two_volumes();

        let mut stream = Vec::new();
        let header = StreamHeader {
            stream_type: StreamType::Full,
            volume_id: dst_vol.record.volume_id,
            snap_name: "cycle".to_string(),
            parent_name: String::new(),
            timestamp: 0,
        };
        let mut cw = ChecksumWriter::new(&mut stream);
        cw.write_all(&header.to_bytes()).unwrap();

        // Two directories, then a link that closes the loop: root/a/b/a/b/…
        write_record(&mut cw, RecordType::Mkdir, &encode_mkdir(1001, 0o755, 0, 0, "a")).unwrap();
        write_record(&mut cw, RecordType::Mkdir, &encode_mkdir(1002, 0o755, 0, 0, "b")).unwrap();
        write_record(&mut cw, RecordType::DirEntry,
            &encode_dir_entry(ROOT_INODE, 1001, InodeType::Directory, "a")).unwrap();
        write_record(&mut cw, RecordType::DirEntry,
            &encode_dir_entry(1001, 1002, InodeType::Directory, "b")).unwrap();
        write_record(&mut cw, RecordType::DirEntry,
            &encode_dir_entry(1002, 1001, InodeType::Directory, "loop")).unwrap();
        let (hash, mut inner, _) = cw.finalize();
        write_record(&mut inner, RecordType::Footer, &hash.to_vec()).unwrap();

        let err = receive_full(&dev, &mut alloc, &mut dst_vol, &mut dst_omap,
            std::io::Cursor::new(&stream))
            .expect_err("a stream that closes a directory loop must be refused");
        let msg = format!("{}", err);
        assert!(msg.contains("cycle") || msg.contains("ancestor"),
            "the refusal must say what was wrong: {}", msg);

        // The loop-closing link must not be on disk.
        let entries = dst_vol
            .list_dir_entries_with_omap(&dev, &dst_omap, ROOT_INODE).unwrap();
        if let Some(a) = entries.iter().find(|e| e.name == "a") {
            let inside = dst_vol
                .list_dir_entries_with_omap(&dev, &dst_omap, a.inode_id).unwrap();
            if let Some(b) = inside.iter().find(|e| e.name == "b") {
                let deeper = dst_vol
                    .list_dir_entries_with_omap(&dev, &dst_omap, b.inode_id).unwrap();
                assert!(deeper.iter().all(|e| e.inode_id != a.inode_id),
                    "the cycle was written to disk");
            }
        }
    }

    /// A directory cannot be its own parent either.
    #[test]
    fn a_received_stream_cannot_link_a_directory_to_itself() {
        let (_tmp, dev, mut alloc, _src_vol, _src_omap, mut dst_vol, mut dst_omap) =
            setup_two_volumes();

        let mut stream = Vec::new();
        let header = StreamHeader {
            stream_type: StreamType::Full,
            volume_id: dst_vol.record.volume_id,
            snap_name: "self".to_string(),
            parent_name: String::new(),
            timestamp: 0,
        };
        let mut cw = ChecksumWriter::new(&mut stream);
        cw.write_all(&header.to_bytes()).unwrap();
        write_record(&mut cw, RecordType::Mkdir, &encode_mkdir(1001, 0o755, 0, 0, "d")).unwrap();
        write_record(&mut cw, RecordType::DirEntry,
            &encode_dir_entry(ROOT_INODE, 1001, InodeType::Directory, "d")).unwrap();
        write_record(&mut cw, RecordType::DirEntry,
            &encode_dir_entry(1001, 1001, InodeType::Directory, "me")).unwrap();
        let (hash, mut inner, _) = cw.finalize();
        write_record(&mut inner, RecordType::Footer, &hash.to_vec()).unwrap();

        assert!(receive_full(&dev, &mut alloc, &mut dst_vol, &mut dst_omap,
            std::io::Cursor::new(&stream)).is_err(),
            "a directory linked into itself must be refused");
    }

    /// The receive path used to treat stream contents as authorisation: a
    /// DELETE was resolved by bare name against the whole live tree, so a
    /// hand-written 100-byte stream naming "Documents" removed the operator's
    /// Documents. A stream may now only delete what its own base held.
    #[test]
    fn crafted_delete_cannot_touch_entries_the_base_never_had() {
        let (_tmp, dev, mut alloc, _src_vol, _src_omap, mut dst_vol, mut dst_omap) =
            setup_two_volumes();

        // The operator's live data — nothing to do with any stream.
        let secret = dst_vol.create_inode_with_omap(&dev, &mut alloc, &mut dst_omap,
            InodeType::Directory).unwrap();
        dst_vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut dst_omap, ROOT_INODE,
            "Documents", secret.id, InodeType::Directory).unwrap();
        let child = dst_vol.create_inode_with_omap(&dev, &mut alloc, &mut dst_omap,
            InodeType::File).unwrap();
        dst_vol.write_at_with_omap(&dev, &mut alloc, &mut dst_omap, child.id, 0, b"payroll").unwrap();
        dst_vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut dst_omap, secret.id,
            "payroll.csv", child.id, InodeType::File).unwrap();

        // An empty base: the stream's own history contains nothing.
        dst_omap.flush(&dev, &mut alloc).unwrap();
        let mut empty_omap = ObjectMap::new(9_000_000);
        let empty_base = Volume::format_with_omap(
            &dev, &mut alloc, &mut empty_omap, 9, "base", 0, 0).unwrap();
        empty_omap.flush(&dev, &mut alloc).unwrap();

        // The whole attack: a header and one DELETE record.
        let mut stream = Vec::new();
        let header = StreamHeader {
            stream_type: StreamType::Incremental,
            volume_id: dst_vol.record.volume_id,
            snap_name: "evil".to_string(),
            parent_name: "base".to_string(),
            timestamp: 0,
        };
        let mut cw = ChecksumWriter::new(&mut stream);
        cw.write_all(&header.to_bytes()).unwrap();
        let payload = encode_delete(ROOT_INODE, "Documents", InodeType::Directory);
        write_record(&mut cw, RecordType::Delete, &payload).unwrap();
        let (hash, mut inner, _) = cw.finalize();
        write_record(&mut inner, RecordType::Footer, &hash.to_vec()).unwrap();

        let report = receive_incremental(&dev, &mut alloc, &mut dst_vol, &mut dst_omap,
            std::io::Cursor::new(&stream), Some((&empty_base, &empty_omap))).unwrap();

        assert_eq!(report.inodes_deleted, 0, "the stream deleted live data");
        assert_eq!(report.deletes_refused, 1, "the refusal must be reported, not silent");

        let names: Vec<String> = dst_vol
            .list_dir_entries_with_omap(&dev, &dst_omap, ROOT_INODE).unwrap()
            .into_iter().map(|e| e.name).collect();
        assert!(names.iter().any(|n| n == "Documents"), "Documents must survive");
        let back = dst_vol.read_at_with_omap(&dev, &alloc, &dst_omap, child.id, 0, 7).unwrap();
        assert_eq!(&back, b"payroll");
    }

    /// With no base at all — a stream naming a snapshot this image does not
    /// have — the receive gets no delete authority whatsoever.
    #[test]
    fn delete_is_refused_when_no_base_snapshot_resolves() {
        let (_tmp, dev, mut alloc, _src_vol, _src_omap, mut dst_vol, mut dst_omap) =
            setup_two_volumes();
        let victim = dst_vol.create_inode_with_omap(&dev, &mut alloc, &mut dst_omap,
            InodeType::File).unwrap();
        dst_vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut dst_omap, ROOT_INODE,
            "keep.txt", victim.id, InodeType::File).unwrap();

        let mut stream = Vec::new();
        let header = StreamHeader {
            stream_type: StreamType::Incremental,
            volume_id: dst_vol.record.volume_id,
            snap_name: "evil".to_string(),
            parent_name: "no-such-snapshot".to_string(),
            timestamp: 0,
        };
        let mut cw = ChecksumWriter::new(&mut stream);
        cw.write_all(&header.to_bytes()).unwrap();
        write_record(&mut cw, RecordType::Delete,
            &encode_delete(ROOT_INODE, "keep.txt", InodeType::File)).unwrap();
        let (hash, mut inner, _) = cw.finalize();
        write_record(&mut inner, RecordType::Footer, &hash.to_vec()).unwrap();

        let report = receive_incremental(&dev, &mut alloc, &mut dst_vol, &mut dst_omap,
            std::io::Cursor::new(&stream), None).unwrap();
        assert_eq!(report.inodes_deleted, 0);
        assert_eq!(report.deletes_refused, 1);
        let names: Vec<String> = dst_vol
            .list_dir_entries_with_omap(&dev, &dst_omap, ROOT_INODE).unwrap()
            .into_iter().map(|e| e.name).collect();
        assert!(names.iter().any(|n| n == "keep.txt"));
    }

    #[test]
    fn send_receive_incremental_modify() {
        let (_tmp, dev, mut alloc, mut src_vol, mut src_omap, mut dst_vol, mut dst_omap) =
            setup_two_volumes();

        // Base state: file "doc.txt" with old content.
        let doc = src_vol.create_inode_with_omap(&dev, &mut alloc, &mut src_omap, InodeType::File).unwrap();
        src_vol.write_at_with_omap(&dev, &mut alloc, &mut src_omap, doc.id, 0, b"old content").unwrap();
        src_vol.add_dir_entry_with_omap(&dev, &mut alloc, &mut src_omap, ROOT_INODE, "doc.txt", doc.id, InodeType::File).unwrap();

        // Send full to dest.
        let mut stream1 = Vec::new();
        send_full(&dev, &alloc, &src_vol, &src_omap, "snap_old", 1, &mut stream1).unwrap();
        receive_full(&dev, &mut alloc, &mut dst_vol, &mut dst_omap,
            std::io::Cursor::new(&stream1)).unwrap();

        // Modify file in source: overwrite with new content.
        // (In real usage, this would be a snapshot diff.  Here we simulate.)
        src_vol.write_at_with_omap(&dev, &mut alloc, &mut src_omap, doc.id, 0, b"new content!!").unwrap();

        // Build synthetic diff.
        let diff = vec![
            SnapshotDiffEntry {
                inode_id: doc.id,
                name: "doc.txt".to_string(),
                change: crate::snapshot::ChangeType::Modified,
                old_size: Some(11),
                new_size: Some(13),
                inode_type: InodeType::File,
            },
        ];

        // Send incremental.
        let mut stream2 = Vec::new();
        send_incremental(&dev, &alloc, &src_vol, &src_omap, "snap_old", "snap_new", 1, &diff, &mut stream2).unwrap();

        // Receive incremental.
        dst_omap.flush(&dev, &mut alloc).unwrap();
        let (base_vol, base_omap) = frozen_view(&dst_vol, &dst_omap);
        let report = receive_incremental(&dev, &mut alloc, &mut dst_vol, &mut dst_omap,
            std::io::Cursor::new(&stream2), Some((&base_vol, &base_omap))).unwrap();
        assert_eq!(report.inodes_modified, 1);

        // Verify: doc.txt has new content.
        let entries = dst_vol.list_dir_entries_with_omap(&dev, &dst_omap, ROOT_INODE).unwrap();
        let doc_entry = entries.iter().find(|e| e.name == "doc.txt").unwrap();
        let doc_data = dst_vol.read_at_with_omap(&dev, &alloc, &dst_omap, doc_entry.inode_id, 0, 13).unwrap();
        assert_eq!(&doc_data, b"new content!!");
    }
    /// A stream from another machine declares its own record lengths. An
    /// unbounded one is a 4 GiB allocation — and allocation failure aborts,
    /// so it cannot be reported as a corrupt-stream error.
    #[test]
    fn oversized_record_is_rejected() {
        let mut bytes = vec![RecordType::DataChunk as u8];
        bytes.extend_from_slice(&u32::MAX.to_le_bytes());
        let mut cursor = std::io::Cursor::new(&bytes);
        match read_record(&mut cursor) {
            Err(SendRecvError::Format(msg)) => assert!(msg.contains("exceeds"), "got: {}", msg),
            other => panic!("expected Format error, got {:?}", other.map(|(t, _)| t)),
        }
    }

}
