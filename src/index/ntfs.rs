//! Direct NTFS Master File Table reader.
//!
//! The MFT is read sequentially in large unbuffered chunks (so it doesn't evict the file
//! cache) while a pool of worker threads parses records in parallel. This yields names,
//! parents, sizes, timestamps and attributes for every file on the volume in one pass —
//! typically 1-3 seconds per million files on an SSD.
//!
//! Requires an elevated process (raw volume access).

use crate::db::{f, flags_from_attrs, Db, VolKind, NONE};
use crate::util::{filetime_to_unix, wide, OwnedHandle};
use std::io;
use windows_sys::Win32::Foundation::{GetLastError, GENERIC_READ, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{CreateFileW, ReadFile, FILE_FLAG_NO_BUFFERING, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING};
use windows_sys::Win32::System::Ioctl::{FSCTL_GET_NTFS_FILE_RECORD, FSCTL_GET_NTFS_VOLUME_DATA, NTFS_FILE_RECORD_INPUT_BUFFER, NTFS_VOLUME_DATA_BUFFER};
use windows_sys::Win32::System::IO::{DeviceIoControl, OVERLAPPED};

pub mod synth;

pub const ROOT_RECORD: u32 = 5;
const FIRST_USER_RECORD: u32 = 16;
/// Bytes of the MFT per read. The reads are sequential and unbuffered, so the size hardly
/// matters for speed (1 MB and 4 MB read a 2.3 GB MFT equally fast from an NVMe drive), but
/// every read and every chunk being parsed holds a buffer of this size.
const CHUNK_BYTES: usize = 1 << 20;

// ------------------------------------------------------------------ aligned buffer

pub struct AlignedBuf {
    ptr: *mut u8,
    len: usize,
}
unsafe impl Send for AlignedBuf {}
impl AlignedBuf {
    pub fn new(len: usize) -> AlignedBuf {
        let layout = std::alloc::Layout::from_size_align(len.max(4096), 4096).expect("layout");
        let ptr = unsafe { std::alloc::alloc_zeroed(layout) };
        if ptr.is_null() {
            std::alloc::handle_alloc_error(layout);
        }
        AlignedBuf { ptr, len: len.max(4096) }
    }
    pub fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}
impl Drop for AlignedBuf {
    fn drop(&mut self) {
        unsafe { std::alloc::dealloc(self.ptr, std::alloc::Layout::from_size_align(self.len, 4096).unwrap()) }
    }
}

// ------------------------------------------------------------------ little endian readers

#[inline]
fn u16_at(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
#[inline]
fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}
#[inline]
fn u64_at(b: &[u8], o: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[o..o + 8]);
    u64::from_le_bytes(a)
}

// ------------------------------------------------------------------ volume

pub struct NtfsVolume {
    pub letter: char,
    pub h: OwnedHandle,
    pub bytes_per_sector: u32,
    pub bytes_per_cluster: u32,
    pub bytes_per_record: u32,
    pub mft_start_lcn: i64,
    pub mft_valid_len: i64,
    /// Size of the volume in bytes (bounds what its metadata may claim).
    pub volume_bytes: u64,
    pub serial: u64,
}

pub fn open_volume_handle(letter: char, flags: u32) -> io::Result<OwnedHandle> {
    let path = wide(&format!(r"\\.\{}:", letter));
    let h = unsafe { CreateFileW(path.as_ptr(), GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, std::ptr::null(), OPEN_EXISTING, flags, std::ptr::null_mut()) };
    if h == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Ok(OwnedHandle(h))
}

impl NtfsVolume {
    pub fn open(letter: char) -> io::Result<NtfsVolume> {
        let h = open_volume_handle(letter, 0)?;
        let mut vd: NTFS_VOLUME_DATA_BUFFER = unsafe { std::mem::zeroed() };
        let mut ret = 0u32;
        let ok = unsafe {
            DeviceIoControl(h.0, FSCTL_GET_NTFS_VOLUME_DATA, std::ptr::null(), 0, &mut vd as *mut _ as *mut _, std::mem::size_of::<NTFS_VOLUME_DATA_BUFFER>() as u32, &mut ret, std::ptr::null_mut())
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        if vd.BytesPerFileRecordSegment < 512 || vd.BytesPerFileRecordSegment > 65536 || vd.BytesPerCluster == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected NTFS geometry"));
        }
        Ok(NtfsVolume {
            letter,
            h,
            bytes_per_sector: vd.BytesPerSector,
            bytes_per_cluster: vd.BytesPerCluster,
            bytes_per_record: vd.BytesPerFileRecordSegment,
            mft_start_lcn: vd.MftStartLcn,
            mft_valid_len: vd.MftValidDataLength,
            volume_bytes: (vd.TotalClusters.max(0) as u64).saturating_mul(vd.BytesPerCluster as u64),
            serial: vd.VolumeSerialNumber as u64,
        })
    }

    /// Positioned read on the volume (offset/len must be sector aligned).
    fn read_at(h: &OwnedHandle, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
        ov.Anonymous.Anonymous.Offset = offset as u32;
        ov.Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
        let mut got = 0u32;
        let ok = unsafe { ReadFile(h.0, buf.as_mut_ptr(), buf.len() as u32, &mut got, &mut ov) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(got as usize)
    }

    /// Read one raw MFT record via FSCTL_GET_NTFS_FILE_RECORD (fixups applied).
    /// Ok(None) = record not in use / beyond end.
    pub fn read_record(&self, rec: u32, out: &mut Vec<u8>) -> Result<Option<()>, u32> {
        let rs = self.bytes_per_record as usize;
        let mut buf = vec![0u8; 16 + rs];
        let inp = NTFS_FILE_RECORD_INPUT_BUFFER { FileReferenceNumber: rec as i64 };
        let mut ret = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                self.h.0,
                FSCTL_GET_NTFS_FILE_RECORD,
                &inp as *const _ as *const _,
                std::mem::size_of::<NTFS_FILE_RECORD_INPUT_BUFFER>() as u32,
                buf.as_mut_ptr() as *mut _,
                buf.len() as u32,
                &mut ret,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            let e = unsafe { GetLastError() };
            // ERROR_HANDLE_EOF / invalid parameter: beyond the end of the MFT
            if e == 38 || e == 87 {
                return Ok(None);
            }
            return Err(e);
        }
        let got_rec = (u64_at(&buf, 0) & 0x0000_FFFF_FFFF_FFFF) as u32;
        let len = u32_at(&buf, 8) as usize;
        if got_rec != rec || len < 48 || 12 + len > buf.len() {
            return Ok(None);
        }
        out.clear();
        out.extend_from_slice(&buf[12..12 + len]);
        // FSCTL_GET_NTFS_FILE_RECORD already returns the record with fixups applied.
        if &out[0..4] != b"FILE" {
            return Ok(None);
        }
        Ok(Some(()))
    }
}

// ------------------------------------------------------------------ record parsing

/// Apply the update sequence fixups of a raw record in place.
pub fn apply_fixup(rec: &mut [u8]) -> bool {
    if rec.len() < 48 || &rec[0..4] != b"FILE" {
        return false;
    }
    let usa_off = u16_at(rec, 4) as usize;
    let usa_cnt = u16_at(rec, 6) as usize;
    if usa_cnt < 2 || usa_off + usa_cnt * 2 > rec.len() {
        return false;
    }
    let stride = 512;
    let usn = [rec[usa_off], rec[usa_off + 1]];
    for i in 1..usa_cnt {
        let end = i * stride;
        if end > rec.len() {
            break;
        }
        if rec[end - 2] != usn[0] || rec[end - 1] != usn[1] {
            return false;
        }
        rec[end - 2] = rec[usa_off + 2 * i];
        rec[end - 1] = rec[usa_off + 2 * i + 1];
    }
    true
}

pub struct NameRef {
    pub parent_ref: u64,
    pub ns: u8,
    /// byte offset/len of the UTF-16LE name inside the record buffer
    pub off: usize,
    pub len: usize,
}

#[derive(Default, Debug)]
pub struct RecInfo {
    /// base record number if this is an extension record, else the record's own number
    pub base: u32,
    pub seq: u16,
    pub in_use: bool,
    pub is_dir: bool,
    pub mtime: Option<u64>,
    /// Creation and last access times from $STANDARD_INFORMATION (FILETIME).
    pub ctime: Option<u64>,
    pub atime: Option<u64>,
    pub attrs: Option<u32>,
    pub size: Option<u64>,
    /// (offset, len) of the resident $ATTRIBUTE_LIST value, if present
    pub attr_list: Option<(usize, usize)>,
    /// Offset of the $ATTRIBUTE_LIST attribute when it is non-resident (a large list: the file
    /// is spread over many extension records, e.g. a heavily fragmented file).
    pub attr_list_nonres: Option<usize>,
    /// The record has an $ATTRIBUTE_LIST (usable or not): the file has extension records.
    pub has_attr_list: bool,
}

/// Parse a fixed-up record. Names are appended to `names` (offsets into `rec`).
pub fn parse_record(rec: &[u8], rec_no_hint: u32, names: &mut Vec<NameRef>) -> Option<RecInfo> {
    if rec.len() < 48 || &rec[0..4] != b"FILE" {
        return None;
    }
    let flags = u16_at(rec, 0x16);
    let mut info = RecInfo { seq: u16_at(rec, 0x10), in_use: flags & 1 != 0, is_dir: flags & 2 != 0, ..Default::default() };
    let base_ref = u64_at(rec, 0x20) & 0x0000_FFFF_FFFF_FFFF;
    info.base = if base_ref != 0 { base_ref as u32 } else { rec_no_hint };
    if !info.in_use {
        return Some(info);
    }
    let used = (u32_at(rec, 0x18) as usize).min(rec.len());
    let mut off = u16_at(rec, 0x14) as usize;
    while off + 16 <= used {
        let ty = u32_at(rec, off);
        if ty == 0xFFFF_FFFF {
            break;
        }
        let alen = u32_at(rec, off + 4) as usize;
        if alen < 16 || off + alen > used {
            break;
        }
        let nonres = rec[off + 8] != 0;
        let name_len = rec[off + 9];
        match ty {
            0x10 if !nonres && alen >= 24 => {
                let vlen = u32_at(rec, off + 0x10) as usize;
                let voff = off + u16_at(rec, off + 0x14) as usize;
                if vlen >= 36 && voff + 36 <= off + alen {
                    info.ctime = Some(u64_at(rec, voff));
                    info.mtime = Some(u64_at(rec, voff + 8));
                    info.atime = Some(u64_at(rec, voff + 24));
                    info.attrs = Some(u32_at(rec, voff + 32));
                }
            }
            0x20 => {
                info.has_attr_list = true;
                if nonres {
                    if alen >= 0x40 {
                        info.attr_list_nonres = Some(off);
                    }
                } else if alen >= 24 {
                    let vlen = u32_at(rec, off + 0x10) as usize;
                    let voff = off + u16_at(rec, off + 0x14) as usize;
                    if voff + vlen <= off + alen {
                        info.attr_list = Some((voff, vlen));
                    }
                }
            }
            0x30 if !nonres && alen >= 24 => {
                let vlen = u32_at(rec, off + 0x10) as usize;
                let v = off + u16_at(rec, off + 0x14) as usize;
                if vlen >= 66 && v + 66 <= off + alen {
                    let nchars = rec[v + 64] as usize;
                    let ns = rec[v + 65];
                    if v + 66 + nchars * 2 <= off + alen {
                        names.push(NameRef { parent_ref: u64_at(rec, v), ns, off: v + 66, len: nchars * 2 });
                    }
                }
            }
            0x80 if name_len == 0 => {
                if !nonres {
                    if alen >= 24 {
                        info.size = Some(u32_at(rec, off + 0x10) as u64);
                    }
                } else if alen >= 0x40 {
                    let start_vcn = u64_at(rec, off + 0x10);
                    if start_vcn == 0 {
                        info.size = Some(u64_at(rec, off + 0x30));
                    }
                }
            }
            _ => {}
        }
        off += alen;
    }
    Some(info)
}

/// Data runs of a non-resident attribute at `attr_off`. Returns (lcn or -1 for sparse, clusters).
fn parse_runs(rec: &[u8], attr_off: usize) -> Vec<(i64, u64)> {
    let alen = u32_at(rec, attr_off + 4) as usize;
    let end = (attr_off + alen).min(rec.len());
    let mut p = attr_off + u16_at(rec, attr_off + 0x20) as usize;
    let mut lcn: i64 = 0;
    let mut runs = Vec::new();
    while p < end {
        let hdr = rec[p];
        if hdr == 0 {
            break;
        }
        let lsz = (hdr & 0xF) as usize;
        let osz = (hdr >> 4) as usize;
        p += 1;
        if lsz == 0 || lsz > 8 || osz > 8 || p + lsz + osz > end {
            break;
        }
        let mut count: u64 = 0;
        for i in 0..lsz {
            count |= (rec[p + i] as u64) << (8 * i);
        }
        p += lsz;
        if osz == 0 {
            runs.push((-1, count));
        } else {
            let mut delta: i64 = 0;
            for i in 0..osz {
                delta |= (rec[p + i] as i64) << (8 * i);
            }
            let shift = 64 - 8 * osz as u32;
            delta = (delta << shift) >> shift; // sign extend
            lcn += delta;
            runs.push((lcn, count));
        }
        p += osz;
    }
    runs
}

/// Every extent of the non-resident unnamed $DATA attribute in a record (a record can hold
/// several): (starting VCN, runs).
fn data_extents_of(rec: &[u8]) -> Vec<(u64, Vec<(i64, u64)>)> {
    let mut out = Vec::new();
    let used = (u32_at(rec, 0x18) as usize).min(rec.len());
    let mut off = u16_at(rec, 0x14) as usize;
    while off + 16 <= used {
        let ty = u32_at(rec, off);
        if ty == 0xFFFF_FFFF {
            break;
        }
        let alen = u32_at(rec, off + 4) as usize;
        if alen < 16 || off + alen > used {
            break;
        }
        if ty == 0x80 && rec[off + 8] != 0 && rec[off + 9] == 0 && alen >= 0x40 {
            out.push((u64_at(rec, off + 0x10), parse_runs(rec, off)));
        }
        off += alen;
    }
    out
}

/// The runs of the $MFT's $DATA from its extents, in VCN order. Stops at a gap (an extension
/// record that couldn't be read) or an inconsistent extent: every record after it would get
/// the wrong number. An extent listed twice is used once.
fn join_extents(mut extents: Vec<(u64, Vec<(i64, u64)>)>) -> Vec<(i64, u64)> {
    extents.sort_by_key(|e| e.0);
    let mut runs = Vec::new();
    let mut vcn = 0u64;
    for (start, r) in extents {
        if start < vcn {
            continue;
        }
        if start > vcn {
            break;
        }
        for (lcn, clusters) in r {
            runs.push((lcn, clusters));
            vcn = vcn.saturating_add(clusters);
        }
    }
    runs
}

/// NTFS never lets an attribute list grow beyond 256 KB.
const MAX_ATTR_LIST: usize = 256 << 10;
const ERROR_FILE_CORRUPT: u32 = 1392;

/// Extension records named by an $ATTRIBUTE_LIST value whose entries pass
/// `want(type, name length, starting VCN)`, each once, without `base` itself.
fn attr_list_segments(al: &[u8], base: u32, want: impl Fn(u32, u8, u64) -> bool) -> Vec<u32> {
    let mut segs = Vec::new();
    let mut p = 0;
    while p + 26 <= al.len() {
        let elen = u16_at(al, p + 4) as usize;
        if elen == 0 {
            break;
        }
        let seg = (u64_at(al, p + 16) & 0x0000_FFFF_FFFF_FFFF) as u32;
        if seg != base && want(u32_at(al, p), al[p + 6], u64_at(al, p + 8)) {
            segs.push(seg);
        }
        p += elen;
    }
    segs.sort_unstable();
    segs.dedup();
    segs
}

/// Read the value of the non-resident attribute at `attr_off` of `rec` from the volume (at
/// most `max` bytes). Err = Windows error code.
fn read_nonresident(h: &OwnedHandle, rec: &[u8], attr_off: usize, bpc: u64, max: usize) -> Result<Vec<u8>, u32> {
    if attr_off + 0x40 > rec.len() || (u32_at(rec, attr_off + 4) as usize) < 0x40 {
        return Err(ERROR_FILE_CORRUPT);
    }
    let size = (u64_at(rec, attr_off + 0x30) as usize).min(max);
    let mut out = Vec::with_capacity(size);
    for (lcn, clusters) in parse_runs(rec, attr_off) {
        if out.len() >= size {
            break;
        }
        let left = (size - out.len()) as u64;
        let bytes = clusters.saturating_mul(bpc).min(left.div_ceil(bpc).saturating_mul(bpc)) as usize;
        if lcn < 0 {
            out.extend(std::iter::repeat_n(0u8, bytes));
            continue;
        }
        // Whole clusters into an aligned buffer: volume reads must be sector aligned.
        let mut buf = AlignedBuf::new(bytes.next_multiple_of(4096));
        let got = NtfsVolume::read_at(h, lcn as u64 * bpc, &mut buf.as_mut_slice()[..bytes]).map_err(|e| e.raw_os_error().unwrap_or(1) as u32)?;
        if got < bytes {
            return Err(ERROR_FILE_CORRUPT);
        }
        out.extend_from_slice(&buf.as_slice()[..bytes]);
    }
    if out.len() < size {
        return Err(ERROR_FILE_CORRUPT); // the runs don't cover the value
    }
    out.truncate(size);
    Ok(out)
}

// ------------------------------------------------------------------ bulk MFT read

/// One MFT record's file data. Packed (25 bytes instead of 32 with padding): there is one per
/// record in every parsed chunk, in memory and on the pipe from the service.
#[derive(Clone, Copy, Default)]
#[repr(C, packed)]
pub struct Slot {
    pub size: u64,
    pub mtime: u32,
    pub ctime: u32,
    pub atime: u32,
    pub flags: u16,
    pub seq: u16,
    /// 1 = in use (base record), 2 = directory, 4 = has an attribute list (so names or the
    /// size may be in extension records)
    pub state: u8,
}

/// A name found in a record: `rec` is the file's base record, `off`/`len` the name's UTF-8
/// bytes in the chunk's arena.
#[derive(Clone, Copy)]
pub struct NameRec {
    pub rec: u32,
    pub parent: u32,
    pub parent_seq: u16,
    pub off: u32,
    pub len: u16,
}

/// What one read of the MFT (a run of consecutive records) parses to.
#[derive(Default)]
pub struct ChunkOut {
    pub first_rec: u32,
    /// One per record of the run.
    pub slots: Vec<Slot>,
    pub names: Vec<NameRec>,
    /// The names' UTF-8 bytes.
    pub arena: Vec<u8>,
    /// (base record, size) for each extension record holding the start of a file's data.
    pub ext_sizes: Vec<(u32, u64)>,
}

/// Takes the parsed MFT while it is read: the index builder in this process, or the pipe to
/// the app in the service. Nothing collects the whole table first (hundreds of MB for a big
/// volume, on top of the index built from it).
pub trait MftSink {
    /// Called once, before the first chunk: the number of records in the MFT and how many of
    /// them are in use (0 = unknown).
    fn begin(&mut self, total_recs: u64, in_use: u64) -> io::Result<()>;
    /// A parsed run of records; runs arrive in any order. An error ends the read.
    fn chunk(&mut self, c: &ChunkOut) -> io::Result<()>;
}

fn utf16le_to_utf8(src: &[u8], out: &mut Vec<u8>) {
    let units = src.as_chunks::<2>().0;
    // Nearly every name is ASCII: one byte per unit, no decoding.
    if units.iter().all(|c| c[1] == 0 && c[0] < 0x80) {
        out.extend(units.iter().map(|c| c[0]));
        return;
    }
    for ch in char::decode_utf16(units.iter().map(|c| u16::from_le_bytes(*c))) {
        let c = ch.unwrap_or('\u{FFFD}');
        let mut b = [0u8; 4];
        out.extend_from_slice(c.encode_utf8(&mut b).as_bytes());
    }
}

/// `parse_chunk_into` a new chunk.
#[cfg(test)]
pub fn parse_chunk(buf: &mut [u8], first_rec: u32, count: usize, rs: usize) -> ChunkOut {
    let mut out = ChunkOut::default();
    parse_chunk_into(buf, first_rec, count, rs, &mut out);
    out
}

/// Parse `count` raw records of `rs` bytes each (their fixups are applied in place) into a
/// chunk whose buffers are reused.
fn parse_chunk_into(buf: &mut [u8], first_rec: u32, count: usize, rs: usize, out: &mut ChunkOut) {
    out.first_rec = first_rec;
    out.slots.clear();
    out.slots.resize(count, Slot::default());
    out.names.clear();
    out.arena.clear();
    out.ext_sizes.clear();
    let mut names = Vec::with_capacity(4);
    for i in 0..count {
        let r = &mut buf[i * rs..(i + 1) * rs];
        if !apply_fixup(r) {
            continue;
        }
        names.clear();
        let rec_no = first_rec + i as u32;
        let Some(info) = parse_record(r, rec_no, &mut names) else { continue };
        if !info.in_use {
            continue;
        }
        let is_ext = info.base != rec_no;
        if !is_ext {
            let s = &mut out.slots[i];
            s.state = 1 | if info.is_dir { 2 } else { 0 } | if info.has_attr_list { 4 } else { 0 };
            s.seq = info.seq;
            s.size = info.size.unwrap_or(0);
            s.mtime = info.mtime.map(filetime_to_unix).unwrap_or(0);
            s.ctime = info.ctime.map(filetime_to_unix).unwrap_or(0);
            s.atime = info.atime.map(filetime_to_unix).unwrap_or(0);
            s.flags = info.attrs.map(|a| flags_from_attrs(a) & !f::DIR).unwrap_or(0);
        } else if let Some(sz) = info.size {
            out.ext_sizes.push((info.base, sz));
        }
        for n in &names {
            if n.ns == 2 {
                continue; // DOS 8.3 alias
            }
            let off = out.arena.len();
            utf16le_to_utf8(&r[n.off..n.off + n.len], &mut out.arena);
            // At most 255 UTF-16 units, so at most 765 bytes.
            let len = (out.arena.len() - off) as u16;
            out.names.push(NameRec { rec: info.base, parent: (n.parent_ref & 0x0000_FFFF_FFFF_FFFF) as u32, parent_seq: (n.parent_ref >> 48) as u16, off: off as u32, len });
        }
    }
}

/// Read and parse the whole MFT into `sink`. `progress(records_done, records_total)`.
pub fn read_mft(vol: &NtfsVolume, threads: usize, sink: &mut dyn MftSink, progress: &(dyn Fn(u64, u64) + Sync), stop: &(dyn Fn() -> bool + Sync)) -> io::Result<()> {
    let rs = vol.bytes_per_record as usize;
    let bpc = vol.bytes_per_cluster as u64;
    // Unbuffered handle so the multi-GB MFT read doesn't flush the system file cache.
    let h = open_volume_handle(vol.letter, FILE_FLAG_NO_BUFFERING)?;

    // Record 0 describes the MFT itself.
    let first_len = (rs as u64).max(bpc).max(vol.bytes_per_sector as u64).next_multiple_of(4096) as usize;
    let mut b0 = AlignedBuf::new(first_len);
    NtfsVolume::read_at(&h, vol.mft_start_lcn as u64 * bpc, b0.as_mut_slice())?;
    let rec0 = &mut b0.as_mut_slice()[..rs];
    if !apply_fixup(rec0) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad $MFT record"));
    }
    let rec0 = rec0.to_vec();
    let mut extents = data_extents_of(&rec0);
    // Heavily fragmented MFT: more $DATA extents live in extension records listed in the
    // attribute list of record 0 (non-resident when the list itself is large).
    {
        let mut nm = Vec::new();
        let al = match parse_record(&rec0, 0, &mut nm) {
            Some(RecInfo { attr_list: Some((aoff, alen)), .. }) => Some(rec0[aoff..aoff + alen].to_vec()),
            Some(RecInfo { attr_list_nonres: Some(off), .. }) => read_nonresident(&h, &rec0, off, bpc, MAX_ATTR_LIST).ok(),
            _ => None,
        };
        if let Some(al) = al {
            // The extension records are found through the extents record 0 itself holds.
            let base_runs = join_extents(extents.clone());
            let read_len = (8192 + rs).next_multiple_of(vol.bytes_per_sector.max(512) as usize);
            for seg in attr_list_segments(&al, 0, |ty, name_len, _| ty == 0x80 && name_len == 0) {
                let Some(off) = locate_record(&base_runs, seg as u64, rs as u64, bpc) else { continue };
                let aligned = off & !4095;
                let mut b = AlignedBuf::new(read_len);
                if NtfsVolume::read_at(&h, aligned, b.as_mut_slice()).is_ok() {
                    let s = (off - aligned) as usize;
                    let r = &mut b.as_mut_slice()[s..s + rs];
                    if apply_fixup(r) {
                        extents.extend(data_extents_of(r));
                    }
                }
            }
        }
    }
    let runs = join_extents(extents);
    if runs.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "no $MFT data runs"));
    }
    // Sizes read from the volume are checked against what is physically there, so a corrupt
    // or crafted volume (a USB stick, a VHD) can't make us allocate absurd amounts of memory.
    let run_bytes = runs.iter().map(|r| r.1).fold(0u64, |a, c| a.saturating_add(c)).saturating_mul(bpc);
    if run_bytes < vol.mft_valid_len.max(0) as u64 {
        crate::log_warn!(
            "{}: only {} of {} MB of the $MFT could be mapped (unreadable extension record); entries in the rest are missing until they change",
            vol.letter,
            run_bytes >> 20,
            vol.mft_valid_len >> 20
        );
    }
    let vol_cap = if vol.volume_bytes > 0 { vol.volume_bytes } else { u64::MAX };
    let total_bytes = (vol.mft_valid_len.max(0) as u64).min(run_bytes).min(vol_cap);
    let total_recs = total_bytes / rs as u64;
    if total_recs > u32::MAX as u64 - 16 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "MFT too large"));
    }

    // The $MFT bitmap tells which records are in use; whole unused stretches aren't read.
    let bitmap = read_mft_bitmap(&h, &rec0, bpc, total_recs).unwrap_or_default();
    let in_use = |r: u64| -> bool {
        if bitmap.is_empty() {
            return true;
        }
        bitmap.get((r / 8) as usize).map(|b| b & (1 << (r % 8)) != 0).unwrap_or(true)
    };
    let used = if bitmap.is_empty() {
        0
    } else {
        let whole = ((total_recs / 8) as usize).min(bitmap.len());
        let mut n: u64 = bitmap[..whole].iter().map(|b| b.count_ones() as u64).sum();
        if let (Some(&last), bits @ 1..) = (bitmap.get(whole), total_recs % 8) {
            n += (last & ((1u8 << bits) - 1)).count_ones() as u64;
        }
        n
    };
    sink.begin(total_recs, used)?;
    let jobs = plan_jobs(&runs, total_recs, rs, bpc, vol.bytes_per_sector.max(512) as usize, &in_use);
    let t_all = std::time::Instant::now();
    let bytes_read = read_jobs(&|| open_volume_handle(vol.letter, FILE_FLAG_NO_BUFFERING), &jobs, rs, total_recs, threads, sink, progress, stop)?;
    let secs = t_all.elapsed().as_secs_f64();
    crate::log_info!(
        "{}: MFT {} records ({} MB, {} MB read after skipping unused records) in {:.2}s ({:.0} MB/s)",
        vol.letter,
        total_recs,
        (total_recs * rs as u64) >> 20,
        bytes_read >> 20,
        secs,
        bytes_read as f64 / 1048576.0 / secs.max(1e-9)
    );
    Ok(())
}

/// One read of the MFT: (byte offset in the source, bytes, first record, record count).
type ReadJob = (u64, usize, u64, u64);

/// The reads that cover every record `in_use` of the first `total_recs` records of the MFT
/// laid out in `runs`: at most `CHUNK_BYTES` each, without the unused records at either end.
fn plan_jobs(runs: &[(i64, u64)], total_recs: u64, rs: usize, bpc: u64, sector: usize, in_use: &dyn Fn(u64) -> bool) -> Vec<ReadJob> {
    let align_recs = (4096 / rs).max(1) as u64;
    let chunk_recs = (CHUNK_BYTES / rs) as u64;
    let mut jobs: Vec<ReadJob> = Vec::new();
    let mut rec_cursor: u64 = 0;
    for &(lcn, clusters) in runs {
        if rec_cursor >= total_recs {
            break;
        }
        let run_recs = clusters * bpc / rs as u64;
        if lcn >= 0 {
            let mut done = 0u64;
            while done < run_recs && rec_cursor + done < total_recs {
                let n = (run_recs - done).min(chunk_recs).min(total_recs - rec_cursor - done);
                let first = rec_cursor + done;
                // trim unused records at both ends (keeping 4 KB alignment)
                let mut a = 0u64;
                while a < n && !in_use(first + a) {
                    a += 1;
                }
                if a < n {
                    let mut b = n;
                    while b > a && !in_use(first + b - 1) {
                        b -= 1;
                    }
                    let a2 = a / align_recs * align_recs;
                    let b2 = (b.div_ceil(align_recs) * align_recs).min(n);
                    let off = lcn as u64 * bpc + (done + a2) * rs as u64;
                    let bytes = ((b2 - a2) as usize * rs).next_multiple_of(sector);
                    jobs.push((off, bytes, first + a2, b2 - a2));
                }
                done += n;
            }
        }
        rec_cursor += run_recs;
    }
    jobs
}

/// Run the reads in `jobs` (each reader thread on its own handle from `open`), parse what they
/// return on `threads` workers and hand each parsed chunk to `sink` on the calling thread.
/// Returns the bytes read.
#[allow(clippy::too_many_arguments)]
fn read_jobs(
    open: &(dyn Fn() -> io::Result<OwnedHandle> + Sync),
    jobs: &[ReadJob],
    rs: usize,
    total_recs: u64,
    threads: usize,
    sink: &mut dyn MftSink,
    progress: &(dyn Fn(u64, u64) + Sync),
    stop: &(dyn Fn() -> bool + Sync),
) -> io::Result<u64> {
    // Parsing is far from the bottleneck: two workers keep up with an NVMe drive (3.5 GB/s),
    // and the one thread that takes the parsed chunks can't use more than about four.
    let workers = threads.clamp(1, 4);
    let readers = 4usize;
    let (tx_work, rx_work) = crossbeam_channel::bounded::<(u32, usize, AlignedBuf)>(workers + readers);
    let (tx_free, rx_free) = crossbeam_channel::unbounded::<AlignedBuf>();
    let (tx_out, rx_out) = crossbeam_channel::bounded::<ChunkOut>(workers * 2);
    // Parsed chunks go back to the workers, to be filled again instead of allocated anew.
    let (tx_spare, rx_spare) = crossbeam_channel::unbounded::<ChunkOut>();
    // One buffer per read in progress and per chunk being parsed, and two in between.
    for _ in 0..workers + readers + 2 {
        let _ = tx_free.send(AlignedBuf::new(CHUNK_BYTES));
    }
    let next_job = std::sync::atomic::AtomicUsize::new(0);
    let failed = std::sync::atomic::AtomicBool::new(false);
    let done_recs = std::sync::atomic::AtomicU64::new(0);
    let bytes_read = std::sync::atomic::AtomicU64::new(0);
    let read_err: parking_lot::Mutex<Option<io::Error>> = parking_lot::Mutex::new(None);
    let mut sink_err: Option<io::Error> = None;
    std::thread::scope(|sc| {
        for _ in 0..workers {
            let rx = rx_work.clone();
            let txo = tx_out.clone();
            let txf = tx_free.clone();
            let spare = rx_spare.clone();
            sc.spawn(move || {
                for (first, count, mut buf) in rx.iter() {
                    let mut out = spare.try_recv().unwrap_or_default();
                    parse_chunk_into(&mut buf.as_mut_slice()[..count * rs], first, count, rs, &mut out);
                    let _ = txo.send(out);
                    let _ = txf.send(buf);
                }
            });
        }
        drop(tx_out);
        for _ in 0..readers {
            let tx = tx_work.clone();
            let rxf = rx_free.clone();
            let (next_job, failed, done_recs, bytes_read, read_err) = (&next_job, &failed, &done_recs, &bytes_read, &read_err);
            sc.spawn(move || {
                use std::sync::atomic::Ordering::Relaxed;
                let fail = |e: io::Error| {
                    failed.store(true, Relaxed);
                    let mut g = read_err.lock();
                    if g.is_none() {
                        *g = Some(e);
                    }
                };
                let h = match open() {
                    Ok(h) => h,
                    Err(e) => return fail(e),
                };
                loop {
                    if failed.load(Relaxed) {
                        return;
                    }
                    if stop() {
                        return fail(io::Error::new(io::ErrorKind::Interrupted, "stopped"));
                    }
                    let j = next_job.fetch_add(1, Relaxed);
                    let Some(&(off, bytes, first, count)) = jobs.get(j) else { return };
                    let Ok(mut buf) = rxf.recv() else { return };
                    match NtfsVolume::read_at(&h, off, &mut buf.as_mut_slice()[..bytes]) {
                        Ok(got) if got >= count as usize * rs => {}
                        Ok(_) => return fail(io::Error::new(io::ErrorKind::UnexpectedEof, "short MFT read")),
                        Err(e) => return fail(e),
                    }
                    bytes_read.fetch_add(bytes as u64, Relaxed);
                    let _ = tx.send((first as u32, count as usize, buf));
                    let d = done_recs.fetch_add(count, Relaxed) + count;
                    progress(d, total_recs);
                }
            });
        }
        drop(tx_work);
        drop(tx_free);
        // Chunks go to the sink as they arrive (in any order), so nothing piles up in memory.
        for c in rx_out.iter() {
            if sink_err.is_none() {
                if let Err(e) = sink.chunk(&c) {
                    // The readers stop; what is already on its way is drained and dropped.
                    failed.store(true, std::sync::atomic::Ordering::Relaxed);
                    sink_err = Some(e);
                }
            }
            let _ = tx_spare.send(c);
        }
    });
    if let Some(e) = sink_err {
        return Err(e);
    }
    if let Some(e) = read_err.into_inner() {
        return Err(e);
    }
    Ok(bytes_read.into_inner())
}

/// Read the $MFT $BITMAP attribute (one bit per record, 1 = in use).
fn read_mft_bitmap(h: &OwnedHandle, rec0: &[u8], bpc: u64, total_recs: u64) -> Option<Vec<u8>> {
    let used = (u32_at(rec0, 0x18) as usize).min(rec0.len());
    let mut off = u16_at(rec0, 0x14) as usize;
    while off + 16 <= used {
        let ty = u32_at(rec0, off);
        if ty == 0xFFFF_FFFF {
            break;
        }
        let alen = u32_at(rec0, off + 4) as usize;
        if alen < 16 || off + alen > used {
            break;
        }
        if ty == 0xB0 && rec0[off + 9] == 0 {
            let want = total_recs.div_ceil(8) as usize;
            if rec0[off + 8] == 0 {
                let vlen = u32_at(rec0, off + 0x10) as usize;
                let voff = off + u16_at(rec0, off + 0x14) as usize;
                let v = rec0.get(voff..voff + vlen)?;
                return if v.len() >= want { Some(v.to_vec()) } else { None };
            }
            // Only `want` bytes are needed; a larger claimed size is capped.
            let out = read_nonresident(h, rec0, off, bpc, want.saturating_add(1 << 16)).ok()?;
            return if out.len() >= want { Some(out) } else { None };
        }
        off += alen;
    }
    None
}

fn locate_record(runs: &[(i64, u64)], rec: u64, rs: u64, bpc: u64) -> Option<u64> {
    let mut byte = rec * rs;
    for &(lcn, clusters) in runs {
        let len = clusters.saturating_mul(bpc);
        if byte < len {
            if lcn < 0 {
                return None;
            }
            return (lcn as u64).checked_mul(bpc)?.checked_add(byte);
        }
        byte -= len;
    }
    None
}

/// The name stored at `off` in the index's name storage (a 1-2 byte length, then UTF-8).
fn stored_name(names: &[u8], off: usize) -> &[u8] {
    let b0 = names[off] as usize;
    let (pre, len) = if b0 < 0x80 { (1, b0) } else { (2, (b0 & 0x7f) | (names[off + 1] as usize) << 7) };
    &names[off + pre..off + pre + len]
}

/// Builds the index of one NTFS volume from the parsed chunks of its MFT, as they arrive.
///
/// Every name goes straight into the index's own arrays (the names each stored once, as the
/// compacted index stores them anyway: on a system drive two thirds are repeats). Only what
/// can't be settled within a chunk is kept aside until the end: parents (a record number until
/// every record has its entry), and the few names and sizes found in extension records whose
/// base record is in another chunk.
pub struct MftBuilder {
    db: Db,
    vol_id: u32,
    root: u32,
    begun: bool,
    total_recs: usize,
    /// MFT record -> entry of its first name: the volume's record table in the making.
    frn: Vec<u32>,
    links: crate::db::Links,
    /// Sequence number of each directory record (parents are named with it), 0 elsewhere.
    dir_seq: Vec<u16>,
    /// For each entry after the root: the sequence number its name gives for its parent.
    parent_seq: Vec<u16>,
    /// Offset in the name storage of each distinct name.
    distinct: hashbrown::HashTable<u32>,
    hasher: hashbrown::DefaultHashBuilder,
    /// Base records with an attribute list: their data, for names in extension records.
    listed: hashbrown::HashMap<u32, Slot>,
    /// Names in extension records whose base record wasn't in the same chunk:
    /// (base record, parent, parent sequence number, offset and length in `ext_arena`).
    ext_names: Vec<(u32, u32, u16, u32, u16)>,
    ext_arena: Vec<u8>,
    ext_sizes: Vec<(u32, u64)>,
    /// The index can't take more entries or names.
    full: bool,
}

impl MftBuilder {
    /// `times` = (date created, date accessed) columns to collect.
    pub fn new(letter: char, times: (bool, bool)) -> MftBuilder {
        let mut db = Db::new();
        db.track_folder_sizes = false;
        db.set_time_columns(times.0, times.1);
        let path = format!("{}:", letter.to_ascii_uppercase());
        let vol_id = db.add_volume(VolKind::Ntfs, &path);
        let root = db.volume(vol_id).unwrap().root;
        MftBuilder {
            db,
            vol_id,
            root,
            begun: false,
            total_recs: 0,
            frn: Vec::new(),
            links: Default::default(),
            dir_seq: Vec::new(),
            parent_seq: Vec::new(),
            distinct: hashbrown::HashTable::new(),
            hasher: Default::default(),
            listed: Default::default(),
            ext_names: Vec::new(),
            ext_arena: Vec::new(),
            ext_sizes: Vec::new(),
            full: false,
        }
    }

    /// Entries added so far (the root included).
    pub fn len(&self) -> usize {
        self.db.len()
    }

    pub fn is_empty(&self) -> bool {
        self.db.is_empty()
    }

    /// Offset of `name` in the index's name storage, adding it if it isn't there yet. None:
    /// the storage is full.
    fn intern(&mut self, name: &[u8]) -> Option<u32> {
        use std::hash::BuildHasher;
        // The name storage is written here directly: names in the index's own format, each
        // distinct one once.
        let names = &mut self.db.names;
        let h = self.hasher.hash_one(name);
        if let Some(&o) = self.distinct.find(h, |&o| stored_name(names, o as usize) == name) {
            return Some(o);
        }
        let o = names.len();
        let len = name.len();
        if o + len + 2 >= u32::MAX as usize {
            return None;
        }
        if names.capacity() - o < len + 2 {
            // In steps of a quarter: doubling would leave up to as much again unused.
            names.reserve_exact((o / 4).max(1 << 20));
        }
        if len < 0x80 {
            names.push(len as u8);
        } else {
            names.push(0x80 | (len & 0x7f) as u8);
            names.push((len >> 7) as u8);
        }
        names.extend_from_slice(name);
        let hasher = &self.hasher;
        self.distinct.insert_unique(h, o as u32, |&x| hasher.hash_one(stored_name(names, x as usize)));
        Some(o as u32)
    }

    /// Add the entry of one name of base record `base`, whose data is `s`.
    fn add_name(&mut self, base: u32, s: &Slot, parent: u32, parent_seq: u16, name: &[u8]) {
        // (No name of a record is longer than 765 bytes; the index takes up to 16383.)
        if self.full || name.len() > 16383 {
            return;
        }
        let Some(off) = self.intern(name) else {
            self.full = true;
            return;
        };
        let fl = s.flags | if s.state & 2 != 0 { f::DIR } else { 0 };
        let id = self.db.add_stored(parent, off, s.size, fl, s.mtime);
        if id == NONE {
            self.full = true;
            return;
        }
        self.db.set_extra_times(id, s.ctime, s.atime);
        if self.parent_seq.len() == self.parent_seq.capacity() {
            // In small steps, like the index's own arrays (doubling would hold it three times).
            self.parent_seq.reserve_exact((self.parent_seq.len() / 16).max(4096));
        }
        self.parent_seq.push(parent_seq);
        let first = &mut self.frn[base as usize];
        if *first == NONE {
            *first = id;
        } else {
            self.links.push(base, id);
        }
    }

    /// The finished index of the volume (a standalone database holding just it).
    pub fn finish(mut self, serial: u64) -> Db {
        drop(std::mem::take(&mut self.distinct));
        let nrec = self.total_recs.max(ROOT_RECORD as usize + 1);
        self.frn.resize(nrec, NONE);
        self.frn[ROOT_RECORD as usize] = self.root;
        // A file's data can start in an extension record: its size is there, not in the base
        // record (where it reads 0).
        for (base, sz) in std::mem::take(&mut self.ext_sizes) {
            if let Some(s) = self.listed.get_mut(&base) {
                if s.size == 0 {
                    s.size = sz;
                }
            }
            if base < FIRST_USER_RECORD || base as usize >= nrec || self.frn[base as usize] == NONE {
                continue;
            }
            let first = self.frn[base as usize];
            for &id in std::iter::once(&first).chain(self.links.get(base)) {
                if !self.db.is_dir(id) && self.db.size(id) == 0 {
                    self.db.set_meta(id, sz, self.db.flags(id), self.db.mtime(id));
                }
            }
        }
        // Names from extension records read in another chunk than their base record.
        let ext_arena = std::mem::take(&mut self.ext_arena);
        for (base, parent, pseq, off, len) in std::mem::take(&mut self.ext_names) {
            let name = &ext_arena[off as usize..off as usize + len as usize];
            let slot = match self.listed.get(&base) {
                Some(s) => *s,
                // Not marked as having an attribute list (the record changed while the MFT
                // was read): the data of the entry the base record gave.
                None => match self.frn[base as usize] {
                    NONE => continue,
                    id => Slot {
                        size: self.db.size(id),
                        mtime: self.db.mtime(id),
                        ctime: self.db.ctime(id),
                        atime: self.db.atime(id),
                        flags: self.db.flags(id) & f::ATTRS & !f::DIR,
                        seq: 0,
                        state: 1 | if self.db.is_dir(id) { 2 } else { 0 },
                    },
                },
            };
            self.add_name(base, &slot, parent, pseq, name);
        }
        let MftBuilder { mut db, vol_id, root, mut frn, mut links, dir_seq, parent_seq, .. } = self;
        // Second pass: parent record numbers -> entry ids. On all cores: for every entry a
        // look into the record table and at its parent's flags, both anywhere in memory.
        {
            use rayon::prelude::*;
            let (parent, meta) = (&mut db.parent, &db.meta);
            let (frn, dir_seq) = (&frn, &dir_seq);
            parent[root as usize + 1..].par_iter_mut().zip(parent_seq.par_iter()).for_each(|(p, &pseq)| {
                let prec = *p;
                *p = match frn.get(prec as usize) {
                    Some(&id) if id != NONE && (prec == ROOT_RECORD || dir_seq.get(prec as usize) == Some(&pseq)) && (meta[id as usize] as u16) & f::DIR != 0 => id,
                    _ => NONE,
                };
            });
        }
        // Done with: free them before the sort in `commit`, the other memory peak of the build.
        drop(parent_seq);
        drop(dir_seq);
        let orphans = db.delete_orphans();
        if orphans > 0 {
            // Orphans are usually $Extend metadata and records mid-deletion.
            for x in frn.iter_mut() {
                if *x != NONE && !db.is_live(*x) {
                    *x = NONE;
                }
            }
            links.remap(|i| if db.is_live(i) { i } else { NONE });
        }
        db.recompute_folder_sizes();
        db.track_folder_sizes = true;
        // The record tables must belong to the volume before the commit: a build this large is
        // compacted by it, which renumbers every id (and remaps only the tables it can see).
        let v = db.volume_mut(vol_id).unwrap();
        v.frn = frn.into();
        v.links = links;
        db.commit();
        db.shrink();
        let v = db.volume_mut(vol_id).unwrap();
        v.serial = serial as u32;
        v.complete = true;
        v.last_scan = crate::util::now_unix();
        db
    }
}

fn too_large() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "MFT too large")
}

impl MftSink for MftBuilder {
    fn begin(&mut self, total_recs: u64, in_use: u64) -> io::Result<()> {
        if self.begun {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "the MFT began twice"));
        }
        if total_recs > u32::MAX as u64 - 16 {
            return Err(too_large());
        }
        let total = total_recs as usize;
        // Entries to make room for: about one per record in use, more with hard links (growing
        // an array later means holding it twice for a moment). Half the records if unknown.
        let in_use = if in_use == 0 { total_recs / 2 } else { in_use.min(total_recs) } as usize;
        let expect = in_use + in_use / 8 + 2;
        // A third of the names are distinct on a system drive, at some 50 bytes each.
        let name_bytes = in_use.saturating_mul(24);
        // The sizes come from the volume, or over the pipe from the service: refuse what this
        // computer can't hold instead of dying in an allocation.
        let per_entry = 4 + 4 + 8 + 4 + 4 + 4 + 4 + 2;
        let need = expect.saturating_mul(per_entry).saturating_add(name_bytes).saturating_add(total.saturating_mul(4 + 2));
        let mut probe: Vec<u8> = Vec::new();
        probe.try_reserve_exact(need).map_err(|_| too_large())?;
        drop(probe);
        self.db.reserve_exact(expect, name_bytes);
        self.parent_seq.reserve_exact(expect);
        {
            use std::hash::BuildHasher;
            let (names, hasher) = (&self.db.names, &self.hasher);
            self.distinct.reserve(in_use / 2, |&x| hasher.hash_one(stored_name(names, x as usize)));
        }
        // The record tables grow as records arrive, within the room reserved here.
        self.frn.reserve_exact(total.max(ROOT_RECORD as usize + 1));
        self.dir_seq.reserve_exact(total);
        self.total_recs = total;
        self.begun = true;
        Ok(())
    }

    fn chunk(&mut self, c: &ChunkOut) -> io::Result<()> {
        let bad = || io::Error::new(io::ErrorKind::InvalidData, "bad MFT chunk");
        if !self.begun {
            return Err(bad());
        }
        // Everything in a chunk is checked: it may have come over the pipe from the service.
        let first = c.first_rec as usize;
        let end = first.checked_add(c.slots.len()).filter(|&e| e <= self.total_recs).ok_or_else(bad)?;
        if self.frn.len() < end {
            self.frn.resize(end, NONE);
        }
        if self.dir_seq.len() < end {
            self.dir_seq.resize(end, 0);
        }
        for (i, s) in c.slots.iter().enumerate() {
            let state = s.state;
            if state & 1 == 0 {
                continue;
            }
            if state & 2 != 0 {
                self.dir_seq[first + i] = s.seq;
            }
            if state & 4 != 0 {
                self.listed.insert((first + i) as u32, *s);
            }
        }
        for nr in &c.names {
            let base = nr.rec;
            if base < FIRST_USER_RECORD || base as usize >= self.total_recs {
                continue;
            }
            let Some(name) = c.arena.get(nr.off as usize..nr.off as usize + nr.len as usize) else { continue };
            match (base as usize).checked_sub(first).and_then(|i| c.slots.get(i)) {
                Some(s) => {
                    if s.state & 1 != 0 {
                        let s = *s;
                        self.add_name(base, &s, nr.parent, nr.parent_seq, name);
                    }
                }
                // The base record is in another chunk (the name is in an extension record).
                None => {
                    let off = self.ext_arena.len();
                    if off + name.len() < u32::MAX as usize {
                        self.ext_arena.extend_from_slice(name);
                        self.ext_names.push((base, nr.parent, nr.parent_seq, off as u32, nr.len));
                    }
                }
            }
        }
        self.ext_sizes.extend_from_slice(&c.ext_sizes);
        Ok(())
    }
}

// ------------------------------------------------------------------ single-record reads (USN updates)

pub struct FullRecord {
    pub seq: u16,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: u32,
    pub ctime: u32,
    pub atime: u32,
    pub flags: u16,
    /// (parent record, parent seq, name)
    pub names: Vec<(u32, u16, String)>,
}

/// Read the current state of an MFT record, following its attribute list for names and
/// sizes stored in extension records. Ok(None) = not in use.
pub fn read_full_record(vol: &NtfsVolume, rec: u32) -> Result<Option<FullRecord>, u32> {
    let bpc = vol.bytes_per_cluster as u64;
    full_record(rec, &mut |r, out| vol.read_record(r, out), &mut |b, off| read_nonresident(&vol.h, b, off, bpc, MAX_ATTR_LIST))
}

/// Reads one record (fixups applied) into the buffer; Ok(None) = not in use.
type RecordReader<'a> = dyn FnMut(u32, &mut Vec<u8>) -> Result<Option<()>, u32> + 'a;
/// Reads the value of a non-resident attribute: (record, attribute offset).
type ValueReader<'a> = dyn FnMut(&[u8], usize) -> Result<Vec<u8>, u32> + 'a;

/// `read_full_record` given a reader of records and one of non-resident attribute values.
fn full_record(rec: u32, read_rec: &mut RecordReader, read_value: &mut ValueReader) -> Result<Option<FullRecord>, u32> {
    let mut buf = Vec::new();
    if read_rec(rec, &mut buf)?.is_none() {
        return Ok(None);
    }
    let mut nm = Vec::new();
    let Some(info) = parse_record(&buf, rec, &mut nm) else { return Ok(None) };
    if !info.in_use || info.base != rec {
        return Ok(None);
    }
    let mut fr = FullRecord {
        seq: info.seq,
        is_dir: info.is_dir,
        size: info.size.unwrap_or(0),
        mtime: info.mtime.map(filetime_to_unix).unwrap_or(0),
        ctime: info.ctime.map(filetime_to_unix).unwrap_or(0),
        atime: info.atime.map(filetime_to_unix).unwrap_or(0),
        flags: info.attrs.map(|a| flags_from_attrs(a) & !f::DIR).unwrap_or(0) | if info.is_dir { f::DIR } else { 0 },
        names: Vec::new(),
    };
    let push_names = |rec_buf: &[u8], refs: &[NameRef], out: &mut Vec<(u32, u16, String)>| {
        for n in refs {
            if n.ns == 2 {
                continue;
            }
            let mut s = Vec::new();
            utf16le_to_utf8(&rec_buf[n.off..n.off + n.len], &mut s);
            out.push(((n.parent_ref & 0x0000_FFFF_FFFF_FFFF) as u32, (n.parent_ref >> 48) as u16, String::from_utf8(s).unwrap_or_default()));
        }
    };
    push_names(&buf, &nm, &mut fr.names);
    // Names and the size can live in extension records listed in the attribute list. A large
    // list is non-resident: without reading it from the volume, a heavily fragmented file
    // (its first $DATA extent in an extension record) lost its size on every change.
    // A list that can't be read fails the whole record, so the entry keeps its last state.
    let al = match (info.attr_list, info.attr_list_nonres) {
        (Some((aoff, alen)), _) => Some(buf[aoff..aoff + alen].to_vec()),
        (None, Some(off)) => Some(read_value(&buf, off)?),
        (None, None) => None,
    };
    if let Some(al) = al {
        // Only the extents that matter: every name, and the first extent of the unnamed
        // $DATA (it holds the size); a fragmented file can list thousands of other extents.
        let segs = attr_list_segments(&al, rec, |ty, name_len, vcn| ty == 0x30 || (ty == 0x80 && name_len == 0 && vcn == 0));
        let mut eb = Vec::new();
        for seg in segs {
            if read_rec(seg, &mut eb)?.is_some() {
                let mut enm = Vec::new();
                if let Some(ei) = parse_record(&eb, seg, &mut enm) {
                    if ei.in_use && ei.base == rec {
                        if fr.size == 0 {
                            if let Some(s) = ei.size {
                                fr.size = s;
                            }
                        }
                        push_names(&eb, &enm, &mut fr.names);
                    }
                }
            }
        }
    }
    if fr.is_dir {
        fr.size = 0;
    }
    Ok(Some(fr))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a synthetic 1024-byte FILE record with SI, FILE_NAME and resident DATA.
    fn synth_record(name: &str, parent: u64, size: u32, dir: bool) -> Vec<u8> {
        let mut r = vec![0u8; 1024];
        r[0..4].copy_from_slice(b"FILE");
        r[4..6].copy_from_slice(&48u16.to_le_bytes()); // usa offset
        r[6..8].copy_from_slice(&3u16.to_le_bytes()); // usa count
        r[0x10..0x12].copy_from_slice(&7u16.to_le_bytes()); // seq
        r[0x14..0x16].copy_from_slice(&56u16.to_le_bytes()); // first attr
        r[0x16..0x18].copy_from_slice(&(1u16 | if dir { 2 } else { 0 }).to_le_bytes());
        let mut off = 56;
        // $STANDARD_INFORMATION (resident, 72 bytes value)
        let si_len = 24 + 72;
        r[off..off + 4].copy_from_slice(&0x10u32.to_le_bytes());
        r[off + 4..off + 8].copy_from_slice(&(si_len as u32).to_le_bytes());
        r[off + 0x10..off + 0x14].copy_from_slice(&72u32.to_le_bytes());
        r[off + 0x14..off + 0x16].copy_from_slice(&24u16.to_le_bytes());
        let v = off + 24;
        r[v..v + 8].copy_from_slice(&(crate::util::FILETIME_UNIX_DIFF + 10_000_000 * 500).to_le_bytes());
        r[v + 8..v + 16].copy_from_slice(&(crate::util::FILETIME_UNIX_DIFF + 10_000_000 * 1000).to_le_bytes());
        r[v + 24..v + 32].copy_from_slice(&(crate::util::FILETIME_UNIX_DIFF + 10_000_000 * 2000).to_le_bytes());
        r[v + 32..v + 36].copy_from_slice(&0x20u32.to_le_bytes());
        off += si_len;
        // $FILE_NAME
        let w: Vec<u16> = name.encode_utf16().collect();
        let vlen = 66 + w.len() * 2;
        let fn_len = (24 + vlen).next_multiple_of(8);
        r[off..off + 4].copy_from_slice(&0x30u32.to_le_bytes());
        r[off + 4..off + 8].copy_from_slice(&(fn_len as u32).to_le_bytes());
        r[off + 0x10..off + 0x14].copy_from_slice(&(vlen as u32).to_le_bytes());
        r[off + 0x14..off + 0x16].copy_from_slice(&24u16.to_le_bytes());
        let v = off + 24;
        r[v..v + 8].copy_from_slice(&parent.to_le_bytes());
        r[v + 64] = w.len() as u8;
        r[v + 65] = 1;
        for (i, c) in w.iter().enumerate() {
            r[v + 66 + 2 * i..v + 68 + 2 * i].copy_from_slice(&c.to_le_bytes());
        }
        off += fn_len;
        // $DATA resident
        let d_len = 24 + 8;
        r[off..off + 4].copy_from_slice(&0x80u32.to_le_bytes());
        r[off + 4..off + 8].copy_from_slice(&(d_len as u32).to_le_bytes());
        r[off + 0x10..off + 0x14].copy_from_slice(&size.to_le_bytes());
        r[off + 0x14..off + 0x16].copy_from_slice(&24u16.to_le_bytes());
        off += d_len;
        r[off..off + 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        r[0x18..0x1C].copy_from_slice(&((off + 8) as u32).to_le_bytes());
        // fixups: usn = 0x0101, save last bytes of each sector
        r[48..50].copy_from_slice(&0x0101u16.to_le_bytes());
        for i in 1..3 {
            let end = i * 512;
            let saved = [r[end - 2], r[end - 1]];
            r[48 + 2 * i] = saved[0];
            r[48 + 2 * i + 1] = saved[1];
            r[end - 2] = 1;
            r[end - 1] = 1;
        }
        r
    }

    fn attr_resident(ty: u32, value: &[u8]) -> Vec<u8> {
        let len = (24 + value.len()).next_multiple_of(8);
        let mut a = vec![0u8; len];
        a[0..4].copy_from_slice(&ty.to_le_bytes());
        a[4..8].copy_from_slice(&(len as u32).to_le_bytes());
        a[0x10..0x14].copy_from_slice(&(value.len() as u32).to_le_bytes());
        a[0x14..0x16].copy_from_slice(&24u16.to_le_bytes());
        a[24..24 + value.len()].copy_from_slice(value);
        a
    }

    /// Unnamed non-resident attribute: one run of `clusters` at `lcn`.
    fn attr_nonresident(ty: u32, start_vcn: u64, size: u64, lcn: u32, clusters: u8) -> Vec<u8> {
        let mut a = vec![0u8; 0x48];
        a[0..4].copy_from_slice(&ty.to_le_bytes());
        a[4..8].copy_from_slice(&0x48u32.to_le_bytes());
        a[8] = 1;
        a[0x10..0x18].copy_from_slice(&start_vcn.to_le_bytes());
        a[0x18..0x20].copy_from_slice(&(start_vcn + clusters as u64 - 1).to_le_bytes());
        a[0x20..0x22].copy_from_slice(&0x40u16.to_le_bytes());
        for o in [0x28, 0x30, 0x38] {
            a[o..o + 8].copy_from_slice(&size.to_le_bytes());
        }
        // run: 1 byte length, 4 bytes offset
        a[0x40] = 0x41;
        a[0x41] = clusters;
        a[0x42..0x46].copy_from_slice(&lcn.to_le_bytes());
        a
    }

    fn file_name_value(parent: u64, name: &str) -> Vec<u8> {
        let w: Vec<u16> = name.encode_utf16().collect();
        let mut v = vec![0u8; 66 + 2 * w.len()];
        v[0..8].copy_from_slice(&parent.to_le_bytes());
        v[64] = w.len() as u8;
        v[65] = 1;
        for (i, c) in w.iter().enumerate() {
            v[66 + 2 * i..68 + 2 * i].copy_from_slice(&c.to_le_bytes());
        }
        v
    }

    fn attr_list_entry(ty: u32, start_vcn: u64, seg: u64) -> Vec<u8> {
        let mut e = vec![0u8; 32];
        e[0..4].copy_from_slice(&ty.to_le_bytes());
        e[4..6].copy_from_slice(&32u16.to_le_bytes());
        e[7] = 26;
        e[8..16].copy_from_slice(&start_vcn.to_le_bytes());
        e[16..24].copy_from_slice(&seg.to_le_bytes());
        e
    }

    /// An in-use 1024-byte record (fixups already applied, as FSCTL_GET_NTFS_FILE_RECORD
    /// returns it) holding `attrs`.
    fn record_of(base_ref: u64, attrs: &[Vec<u8>]) -> Vec<u8> {
        let mut r = vec![0u8; 1024];
        r[0..4].copy_from_slice(b"FILE");
        r[4..6].copy_from_slice(&48u16.to_le_bytes());
        r[6..8].copy_from_slice(&3u16.to_le_bytes());
        r[0x10..0x12].copy_from_slice(&3u16.to_le_bytes());
        r[0x14..0x16].copy_from_slice(&56u16.to_le_bytes());
        r[0x16..0x18].copy_from_slice(&1u16.to_le_bytes());
        r[0x20..0x28].copy_from_slice(&base_ref.to_le_bytes());
        let mut off = 56;
        for a in attrs {
            r[off..off + a.len()].copy_from_slice(a);
            off += a.len();
        }
        r[off..off + 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        r[0x18..0x1C].copy_from_slice(&((off + 8) as u32).to_le_bytes());
        r
    }

    #[test]
    fn full_record_follows_attribute_list() {
        let si = attr_resident(0x10, &[0u8; 72]);
        let entries = [
            attr_list_entry(0x10, 0, 40),
            attr_list_entry(0x30, 0, 40),
            attr_list_entry(0x80, 0, 41),
            attr_list_entry(0x80, 9, 42), // a later extent: irrelevant for the size
            attr_list_entry(0x30, 0, 41),
        ]
        .concat();
        // A heavily fragmented file: its first $DATA extent and a hard link live in extension
        // record 41.
        let ext = record_of(40, &[attr_nonresident(0x80, 0, 5_000_000_000, 500, 9), attr_resident(0x30, &file_name_value(5, "link.vhdx"))]);
        for nonres in [false, true] {
            let list_attr = if nonres { attr_nonresident(0x20, 0, entries.len() as u64, 100, 1) } else { attr_resident(0x20, &entries) };
            let base = record_of(0, &[si.clone(), attr_resident(0x30, &file_name_value((1 << 48) | 5, "big.vhdx")), list_attr]);
            let mut reads = Vec::new();
            let fr = full_record(
                40,
                &mut |r, out| {
                    reads.push(r);
                    out.clear();
                    match r {
                        40 => out.extend_from_slice(&base),
                        41 => out.extend_from_slice(&ext),
                        _ => return Ok(None),
                    }
                    Ok(Some(()))
                },
                &mut |b, off| {
                    assert_eq!(u32_at(b, off), 0x20);
                    Ok(entries.clone())
                },
            )
            .unwrap()
            .unwrap();
            assert_eq!(fr.size, 5_000_000_000, "non-resident list: {nonres}");
            let names: Vec<&str> = fr.names.iter().map(|n| n.2.as_str()).collect();
            assert_eq!(names, ["big.vhdx", "link.vhdx"]);
            assert_eq!(reads, [40, 41]); // extension record 42 isn't needed
        }
    }

    #[test]
    fn mft_extents_join_in_vcn_order() {
        // One extension record can hold several extents of the $MFT's $DATA.
        let ext = record_of(0, &[attr_nonresident(0x80, 8, 0, 300, 4), attr_nonresident(0x80, 12, 0, 400, 4)]);
        let in_ext = data_extents_of(&ext);
        assert_eq!(in_ext, vec![(8, vec![(300, 4)]), (12, vec![(400, 4)])]);
        let first = (0u64, vec![(100i64, 8u64)]);
        // Out of order, and the extension record listed twice in the attribute list.
        let mut all = in_ext.clone();
        all.extend(in_ext.clone());
        all.push(first.clone());
        let runs = join_extents(all);
        assert_eq!(runs, vec![(100, 8), (300, 4), (400, 4)]);
        // With 1 KB records and 4 KB clusters, record 33 is the second record in cluster 300.
        assert_eq!(locate_record(&runs, 33, 1024, 4096), Some(300 * 4096 + 1024));
        // A missing extent (unreadable extension record) ends the mapping there instead of
        // shifting every later record.
        assert_eq!(join_extents(vec![first, in_ext[1].clone()]), vec![(100, 8)]);
    }

    #[test]
    fn parse_synthetic() {
        let mut r = synth_record("hello wörld.txt", (3u64 << 48) | 5, 1234, false);
        assert!(apply_fixup(&mut r));
        let mut names = Vec::new();
        let info = parse_record(&r, 42, &mut names).unwrap();
        assert!(info.in_use && !info.is_dir);
        assert_eq!(info.size, Some(1234));
        assert_eq!(info.seq, 7);
        assert_eq!(info.mtime.map(filetime_to_unix), Some(1000));
        assert_eq!(info.ctime.map(filetime_to_unix), Some(500));
        assert_eq!(info.atime.map(filetime_to_unix), Some(2000));
        assert_eq!(names.len(), 1);
        let mut s = Vec::new();
        utf16le_to_utf8(&r[names[0].off..names[0].off + names[0].len], &mut s);
        assert_eq!(String::from_utf8(s).unwrap(), "hello wörld.txt");
        assert_eq!(std::mem::size_of::<Slot>(), 25);
        assert_eq!(names[0].parent_ref & 0xFFFF_FFFF_FFFF, 5);
    }

    /// The index a builder makes of `chunks` of a `total` record volume.
    fn build(total: u64, times: (bool, bool), chunks: &[ChunkOut]) -> Db {
        let mut b = MftBuilder::new('Z', times);
        b.begin(total, 0).unwrap();
        for c in chunks {
            b.chunk(c).unwrap();
        }
        b.finish(1)
    }

    #[test]
    fn builder_stores_each_name_once() {
        let rs = 1024;
        let long: String = "é".repeat(200); // 400 bytes: a two-byte length prefix
        let chunk = |first: usize, recs: &[(&str, u64, bool)]| {
            let mut buf = vec![0u8; rs * 4];
            for (i, (name, parent, dir)) in recs.iter().enumerate() {
                buf[i * rs..(i + 1) * rs].copy_from_slice(&synth_record(name, *parent, 5, *dir));
            }
            parse_chunk(&mut buf, first as u32, 4, rs)
        };
        let a = chunk(16, &[("Users", 5, true), ("readme.txt", (7 << 48) | 16, false), ("x", 5, true), (&long, (7 << 48) | 16, false)]);
        let b = chunk(20, &[("readme.txt", (7 << 48) | 18, false), (&long, (7 << 48) | 18, false), ("Users", 5, false)]);
        assert_eq!(a.names.len() + b.names.len(), 7);
        let db = build(24, (false, false), &[b, a]); // chunks arrive in any order
        let distinct = ["Z:", "Users", "readme.txt", "x"].iter().map(|n| 1 + n.len()).sum::<usize>() + 2 + long.len();
        assert_eq!(db.names.len(), distinct);
        let mut paths: Vec<String> = db.by_name.iter().map(|&i| db.path(i)).collect();
        paths.sort();
        let mut want: Vec<String> = vec![
            r"Z:".into(),
            r"Z:\Users".into(),
            r"Z:\Users".into(), // the file of that name, record 22
            format!(r"Z:\Users\{long}"),
            r"Z:\Users\readme.txt".into(),
            r"Z:\x".into(),
            format!(r"Z:\x\{long}"),
            r"Z:\x\readme.txt".into(),
        ];
        want.sort();
        assert_eq!(paths, want);
    }

    #[test]
    fn chunk_and_build() {
        let rs = 1024;
        let n = 20;
        let mut buf = vec![0u8; rs * n];
        // record 16: dir "Users" in root; record 17: file "a.txt" in 16; 18: file in missing parent
        buf[16 * rs..17 * rs].copy_from_slice(&synth_record("Users", 5, 0, true));
        buf[17 * rs..18 * rs].copy_from_slice(&synth_record("a.txt", (7u64 << 48) | 16, 99, false));
        buf[18 * rs..19 * rs].copy_from_slice(&synth_record("orphan", 19, 1, false));
        let out = parse_chunk(&mut buf, 0, n, rs);
        let db = build(n as u64, (true, true), &[out]);
        let names: Vec<String> = db.by_name.iter().map(|&i| db.path(i)).collect();
        assert_eq!(names, vec![r"Z:\Users\a.txt", r"Z:\Users", "Z:"]);
        let v = &db.volumes[0];
        assert_eq!(v.frn.len(), n);
        assert_eq!(db.path(v.frn[17]), r"Z:\Users\a.txt");
        assert_eq!(v.frn[18], NONE);
        assert_eq!(db.size(v.root), 99);
        assert_eq!((db.ctime(v.frn[17]), db.mtime(v.frn[17]), db.atime(v.frn[17])), (500, 1000, 2000));
        // A parent named with another sequence number is a folder that no longer exists.
        let mut buf = vec![0u8; rs * n];
        buf[16 * rs..17 * rs].copy_from_slice(&synth_record("Users", 5, 0, true));
        buf[17 * rs..18 * rs].copy_from_slice(&synth_record("a.txt", (6u64 << 48) | 16, 99, false));
        let db = build(n as u64, (false, false), &[parse_chunk(&mut buf, 0, n, rs)]);
        assert_eq!(db.live(), 2);
    }

    /// A hand-made chunk: `slots` from `first` on, and names (base record, parent, parent
    /// sequence number, name).
    fn chunk_of(first: u32, slots: &[Slot], names: &[(u32, u32, u16, &str)], ext_sizes: &[(u32, u64)]) -> ChunkOut {
        let mut c = ChunkOut { first_rec: first, slots: slots.to_vec(), ext_sizes: ext_sizes.to_vec(), ..Default::default() };
        for &(rec, parent, parent_seq, name) in names {
            let off = c.arena.len() as u32;
            c.arena.extend_from_slice(name.as_bytes());
            c.names.push(NameRec { rec, parent, parent_seq, off, len: name.len() as u16 });
        }
        c
    }

    #[test]
    fn names_and_sizes_from_extension_records_in_other_chunks() {
        let dir = Slot { state: 3, seq: 7, mtime: 10, ..Default::default() };
        let file = |size: u64, state: u8| Slot { size, state, seq: 2, mtime: 20, ctime: 30, flags: f::HIDDEN, ..Default::default() };
        let free = Slot::default();
        // 16: folder "d"; 17: a file with an attribute list, its data and a second name in an
        // extension record; 18: a plain file; 19: free.
        let a = chunk_of(16, &[dir, file(0, 5), file(40, 1), free], &[(16, 5, 0, "d"), (17, 16, 7, "big"), (18, 16, 7, "n")], &[]);
        // What the extension records of the next chunk hold: 17's second name and its size; a
        // name of 18 (which doesn't say it has extension records: it changed during the read);
        // names of a free record, of NTFS metadata and of a record beyond the MFT.
        let b =
            chunk_of(20, &[free; 4], &[(17, 5, 0, "link"), (18, 16, 7, "other"), (19, 16, 7, "gone"), (9, 5, 0, "$Secure"), (4000, 5, 0, "far")], &[(17, 5_000_000_000), (17, 1), (18, 77), (4000, 3)]);
        for chunks in [[&a, &b], [&b, &a]] {
            let mut m = MftBuilder::new('Z', (true, false));
            m.begin(24, 3).unwrap();
            for c in chunks {
                m.chunk(c).unwrap();
            }
            let db = m.finish(1);
            let mut got: Vec<(String, u64)> = db.by_name.iter().map(|&i| (db.path(i), db.size(i))).collect();
            got.sort();
            let big = 5_000_000_000u64;
            let want = [("Z:", 2 * big + 80), (r"Z:\d", big + 80), (r"Z:\d\big", big), (r"Z:\d\n", 40), (r"Z:\d\other", 40), (r"Z:\link", big)];
            assert_eq!(got, want.map(|(p, s)| (p.to_string(), s)));
            let v = &db.volumes[0];
            assert_eq!(db.path(v.frn[17]), r"Z:\d\big");
            assert_eq!(v.links.get(17).iter().map(|&i| db.path(i)).collect::<Vec<_>>(), [r"Z:\link"]);
            assert_eq!(v.links.get(18).len(), 1);
            // The names from extension records carry their file's data.
            let link = v.links.get(17)[0];
            assert_eq!((db.mtime(link), db.ctime(link), db.flags(link) & f::ATTRS), (20, 30, f::HIDDEN));
        }
    }

    #[test]
    fn builder_refuses_bad_input() {
        let file = Slot { size: 1, state: 1, seq: 1, ..Default::default() };
        let mut m = MftBuilder::new('Z', (false, false));
        // Nothing before the size of the MFT is known, and that only once.
        assert!(m.chunk(&chunk_of(16, &[file], &[], &[])).is_err());
        assert!(m.begin(u32::MAX as u64, 0).is_err(), "more records than the index can number");
        m.begin(32, 0).unwrap();
        assert!(m.begin(32, 0).is_err());
        // Records beyond the end of the MFT.
        assert!(m.chunk(&chunk_of(30, &[file; 3], &[], &[])).is_err());
        assert!(m.chunk(&chunk_of(u32::MAX, &[file], &[], &[])).is_err());
        // Names pointing outside the chunk's name bytes are left out; the rest is kept.
        let mut c = chunk_of(16, &[file; 3], &[(16, 5, 0, "ok"), (17, 5, 0, "cut"), (18, 5, 0, "far")], &[]);
        c.names[1].len = 9;
        c.names[2].off = u32::MAX;
        m.chunk(&c).unwrap();
        let db = m.finish(1);
        assert_eq!(db.by_name.iter().map(|&i| db.path(i)).collect::<Vec<_>>(), [r"Z:\ok", "Z:"]);
    }

    #[test]
    fn big_build_keeps_record_table() {
        // Enough records for the build's commit to be large enough to compact (renumber) the
        // index: the record table must still map each record to its own entry afterwards.
        let n = 300_000u32;
        let first = FIRST_USER_RECORD;
        let mut c = ChunkOut { slots: vec![Slot::default(); (first + n + 1) as usize], ..Default::default() };
        for i in 0..=n {
            let rec = first + i;
            // record `first` is a folder in the root; the others are files in it, named so that
            // name order is the reverse of record order
            let (name, parent, state) = if i == 0 { ("dir".to_string(), ROOT_RECORD, 3) } else { (format!("f{:07}", n - i), first, 1) };
            c.slots[rec as usize] = Slot { size: 1, state, seq: 1, ..Default::default() };
            let off = c.arena.len() as u32;
            c.arena.extend_from_slice(name.as_bytes());
            c.names.push(NameRec { rec, parent, parent_seq: 1, off, len: name.len() as u16 });
        }
        let db = build(c.slots.len() as u64, (false, false), &[c]);
        let v = &db.volumes[0];
        assert_eq!(db.path(v.frn[first as usize]), r"Z:\dir");
        for i in [1, 2, n / 2, n] {
            assert_eq!(db.path(v.frn[(first + i) as usize]), format!(r"Z:\dir\f{:07}", n - i));
        }
    }

    #[test]
    fn names_decode_from_utf16() {
        let utf8 = |s: &str| {
            let w: Vec<u8> = s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
            let mut out = Vec::new();
            utf16le_to_utf8(&w, &mut out);
            String::from_utf8(out).unwrap()
        };
        for s in ["", "plain.txt", "wörld", "写真 𝄞.png", "a\u{7f}b", "é"] {
            assert_eq!(utf8(s), s);
        }
        // An unpaired surrogate (NTFS allows any 16-bit units) becomes U+FFFD.
        let mut out = Vec::new();
        utf16le_to_utf8(&[b'a', 0, 0x00, 0xD8, b'b', 0], &mut out);
        assert_eq!(String::from_utf8(out).unwrap(), "a\u{FFFD}b");
    }
}
