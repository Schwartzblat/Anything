//! A made-up NTFS volume for benchmarks and tests.
//!
//! The real MFT can only be read elevated (or through the service), so the reader, the index
//! build and the journal apply are measured against a synthetic volume with the proportions of
//! a real system drive: 1 KB file records with update sequence fixups, a directory tree about
//! a dozen levels deep, names of realistic length of which roughly a third are distinct, DOS
//! 8.3 aliases, hard links, unused records, and files whose size and second name live in an
//! extension record named by an attribute list. Every record is a pure function of its number,
//! so the raw records (`fill_record`) and the expected result (`describe`) always agree.
//!
//! `any ntfs-bench` (see `bench_main`) drives it.

use super::{FullRecord, MftBuilder, MftSink, ROOT_RECORD};
use crate::db::{f, flags_from_attrs};
use crate::util::{filetime_to_unix, wide, OwnedHandle, FILETIME_UNIX_DIFF};
use std::io;

pub const RECORD_BYTES: usize = 1024;
const FIRST: u32 = 16;

#[inline]
fn mix(x: u64) -> u64 {
    let mut x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Unused,
    Dir,
    File,
    /// A file whose $DATA (and so its size) and second name are in the next record.
    Fragmented,
    /// The extension record of the `Fragmented` file before it.
    Extension,
}

/// Is record `r` free? Whole stretches (a deleted tree) and single records, 44% in all, as
/// on a volume that has been in use for a while.
fn free(r: u32) -> bool {
    mix((r / 64) as u64 ^ 0xF3EE) % 10 < 3 || matches!(r % 50, 3 | 7 | 13 | 19 | 23 | 29 | 32 | 33 | 39 | 43)
}

pub fn kind(r: u32) -> Kind {
    if r < FIRST {
        return if r == ROOT_RECORD { Kind::Dir } else { Kind::File };
    }
    let m = r % 50;
    if m % 10 == 6 {
        Kind::Dir
    } else if m == 49 {
        if free(r) || free(r - 1) {
            Kind::Unused
        } else {
            Kind::Extension
        }
    } else if free(r) {
        Kind::Unused
    } else if m == 48 {
        Kind::Fragmented
    } else {
        Kind::File
    }
}

/// Sequence number of a record (parents are referenced with it).
pub fn seq_of(r: u32) -> u16 {
    if r == ROOT_RECORD {
        5
    } else {
        1 + (mix(r as u64 ^ 0x5EED) % 7) as u16
    }
}

/// Number of directory records in `FIRST..r` (they are 16, 26, 36…).
fn dirs_below(r: u32) -> u32 {
    if r <= FIRST {
        0
    } else {
        (r - FIRST).div_ceil(10)
    }
}

/// The directory a name of record `r` is in. Folders pick any earlier folder (a tree about
/// ln(folders) deep); most files sit in one of the folders just before them, as on a real
/// volume, where a folder's files are allocated next to it.
pub fn parent_of(r: u32, link: u32) -> u32 {
    let d = dirs_below(r);
    if d == 0 {
        return ROOT_RECORD;
    }
    let h = mix((r as u64) << 4 | link as u64);
    let is_dir = kind(r) == Kind::Dir;
    if is_dir && h % 64 == 1 {
        return ROOT_RECORD;
    }
    let j = if !is_dir && link == 0 && !h.is_multiple_of(4) { d - 1 - ((h >> 8) % 8.min(d as u64)) as u32 } else { ((h >> 8) % d as u64) as u32 };
    FIRST + 10 * j
}

const WORDS: &[&str] = &[
    "index",
    "package",
    "readme",
    "license",
    "main",
    "util",
    "config",
    "setup",
    "test",
    "data",
    "image",
    "icon",
    "module",
    "component",
    "service",
    "manifest",
    "resource",
    "strings",
    "layout",
    "style",
    "en-US",
    "Microsoft",
    "Windows",
    "System",
    "Core",
    "Runtime",
    "Interop",
    "Native",
    "Common",
    "Shared",
    "Client",
    "Server",
    "Model",
    "View",
    "Controller",
    "Helper",
    "Provider",
    "Factory",
    "Manager",
    "Handler",
    "Settings",
    "Preferences",
    "Cache",
    "Temp",
    "Backup",
    "Report",
    "Invoice",
    "Photo",
    "Screenshot",
    "Document",
    "Presentation",
    "Budget",
    "amd64",
    "x86",
    "wow64",
    "neutral",
    "resources",
    "api-ms-win",
    "vcruntime",
    "msvcp",
    "ucrtbase",
    "kernel",
    "driver",
    "update",
];
const EXTS: &[&str] = &[
    "dll", "exe", "txt", "json", "js", "ts", "png", "jpg", "mui", "xml", "html", "css", "md", "py", "rs", "h", "cpp", "cat", "mum", "manifest", "pdf", "docx", "xlsx", "log", "ini", "dat", "bin",
    "svg", "map", "lock",
];
const SEPS: &[&str] = &["", ".", "-", "_", " "];
const FOREIGN: &[&str] = &["תמונה", "מסמך חדש", "Übersicht", "résumé", "写真", "Отчёт", "naïve café"];

fn pick<'a>(list: &[&'a str], h: u64) -> &'a str {
    list[(h % list.len() as u64) as usize]
}

fn words(mut h: u64, n: u64, out: &mut String) {
    for i in 0..n {
        if i > 0 {
            out.push_str(pick(SEPS, h >> 3));
        }
        out.push_str(pick(WORDS, h >> 8));
        h = mix(h);
    }
}

/// A component store style name (these make real names as long as they are).
fn component(h: u64, out: &mut String) {
    use std::fmt::Write;
    let _ = write!(out, "amd64_microsoft-windows-{}-{}_31bf3856ad364e35_10.0.26100.{}_none_{:016x}", pick(WORDS, h >> 8), pick(WORDS, h >> 16), (h >> 24) % 5000, mix(h));
}

/// Name number `idx` of the shared pool (the same name appears in many folders).
fn pool_name(idx: u64, dir: bool, out: &mut String) {
    let h = mix(idx ^ 0xABCD_EF01);
    if idx >= 4096 && h & 1 == 0 {
        return component(h, out);
    }
    words(h, if idx < 4096 { 3 + (h >> 1) % 4 } else { 2 }, out);
    if h & 0x1_0000_0000 != 0 {
        out.push_str(&format!("{}", (h >> 40) % 100));
    }
    if !dir {
        out.push('.');
        out.push_str(pick(EXTS, h >> 24));
    }
}

/// Name `link` (0 = first, 1 = hard link) of record `r`: 46 bytes on average, 3 in 10 distinct.
pub fn name_of(r: u32, link: u32, out: &mut String) {
    use std::fmt::Write;
    out.clear();
    let h = mix(((r as u64) << 8 | link as u64) ^ 0x1234_5678_9ABC);
    let dir = kind(r) == Kind::Dir;
    let class = h % 100;
    if class < 53 {
        // A few thousand very common names, the low numbers the most common.
        let x = (h >> 8) % 4096;
        pool_name(x * x / 4096, dir, out);
    } else if class < 80 {
        pool_name(4096 + (h >> 8) % 150_000, dir, out);
    } else {
        // Unique: a hash, a GUID-like or a counter name, as caches and component stores have.
        let u = mix(h);
        let _ = match u % 8 {
            0 | 1 => write!(out, "{:016x}{:016x}{:016x}{:016x}", u, mix(u), mix(u ^ 1), mix(u ^ 2)),
            2 | 3 => write!(out, "{{{:08X}-{:04X}-{:04X}-{:012X}}}", u as u32, (u >> 32) as u16, (u >> 48) as u16, mix(u) & 0xFFFF_FFFF_FFFF),
            4 | 5 => {
                component(u, out);
                Ok(())
            }
            6 => write!(out, "{}_{:08x}", pick(WORDS, u >> 8), (u >> 20) as u32),
            _ => write!(out, "{} ({})", pick(WORDS, u >> 8), r),
        };
        if class >= 97 {
            out.push(' ');
            out.push_str(pick(FOREIGN, u >> 30));
        }
        if class == 96 && link == 0 {
            // A long name (NTFS allows 255 UTF-16 units; two names must fit in a record).
            while out.len() < 120 + (u >> 40) as usize % 60 {
                out.push('_');
                out.push_str(pick(WORDS, mix(u ^ out.len() as u64)));
            }
        }
        if !dir {
            out.push('.');
            out.push_str(pick(EXTS, u >> 12));
        }
    }
}

/// What the index should hold for a record.
#[derive(Debug, Clone)]
pub struct Desc {
    pub seq: u16,
    pub is_dir: bool,
    pub size: u64,
    /// FILETIMEs: created, modified, accessed.
    pub ctime: u64,
    pub mtime: u64,
    pub atime: u64,
    /// FILE_ATTRIBUTE_* bits.
    pub attrs: u32,
    /// (parent record, name), the first name first.
    pub names: Vec<(u32, String)>,
}

fn times_of(r: u32) -> (u64, u64, u64) {
    let h = mix(r as u64 ^ 0x0071_31E5);
    let day = 86_400u64 * 10_000_000;
    // Created within ten years before 2026, modified and accessed after that.
    let base = FILETIME_UNIX_DIFF + 1_450_000_000 * 10_000_000;
    let c = base + h % (3650 * day);
    let m = c + (h >> 20) % (300 * day);
    let a = m + (h >> 40) % (30 * day);
    (c, m, a)
}

fn size_of(r: u32) -> u64 {
    let h = mix(r as u64 ^ 0x51_2E);
    if h % 10 < 6 {
        h >> 8 & 0x1FF // small, resident
    } else {
        // Log-uniform up to 4 GB.
        let bits = 10 + (h >> 8) % 23;
        (1u64 << bits) + ((h >> 16) & ((1u64 << bits) - 1))
    }
}

fn attrs_of(r: u32, dir: bool) -> u32 {
    let h = mix(r as u64 ^ 0xA77);
    let mut a = if dir { 0 } else { 0x20 };
    if h.is_multiple_of(40) {
        a |= 0x2; // hidden
    }
    if h % 60 == 1 {
        a |= 0x4; // system
    }
    if h % 30 == 2 {
        a |= 0x1; // read-only
    }
    if h % 50 == 3 {
        a |= 0x800; // compressed
    }
    a
}

/// Has file `r` a second name (a hard link) in its own record?
fn has_link(r: u32) -> bool {
    mix(r as u64 ^ 0x114B).is_multiple_of(5)
}

/// The entry a record stands for, `None` for unused and extension records. `total` is the
/// number of records of the volume (a `Fragmented` file at the very end has no extension).
pub fn describe(r: u32, total: u32) -> Option<Desc> {
    let k = kind(r);
    if r < FIRST || matches!(k, Kind::Unused | Kind::Extension) {
        return None;
    }
    let (ctime, mtime, atime) = times_of(r);
    let is_dir = k == Kind::Dir;
    let mut names = Vec::with_capacity(2);
    let mut s = String::new();
    name_of(r, 0, &mut s);
    names.push((parent_of(r, 0), s.clone()));
    let ext = k == Kind::Fragmented && r + 1 < total && kind(r + 1) == Kind::Extension;
    if ext || (k == Kind::File && has_link(r)) {
        let first = s.encode_utf16().count();
        name_of(r, 1, &mut s);
        // Two names in one record only if both fit in it with everything else.
        if ext || first + s.encode_utf16().count() <= 200 {
            names.push((parent_of(r, 1), s));
        }
    }
    let size = match k {
        Kind::File => size_of(r),
        Kind::Fragmented if ext => size_of(r) | 1 << 30,
        _ => 0,
    };
    Some(Desc { seq: seq_of(r), is_dir, size, ctime, mtime, atime, attrs: attrs_of(r, is_dir), names })
}

/// `describe` as the state a journal update would read for the record.
pub fn full_record(r: u32, total: u32) -> Option<FullRecord> {
    let d = describe(r, total)?;
    Some(FullRecord {
        seq: d.seq,
        is_dir: d.is_dir,
        size: d.size,
        mtime: filetime_to_unix(d.mtime),
        ctime: filetime_to_unix(d.ctime),
        atime: filetime_to_unix(d.atime),
        flags: flags_from_attrs(d.attrs) & !f::DIR | if d.is_dir { f::DIR } else { 0 },
        names: d.names.into_iter().map(|(p, n)| (p, seq_of(p), n)).collect(),
    })
}

// ------------------------------------------------------------------ raw records

struct Rec<'a> {
    b: &'a mut [u8],
    off: usize,
}

impl Rec<'_> {
    /// Append a resident attribute with a `value_len` byte value; returns the value's offset.
    fn resident(&mut self, ty: u32, attr_name: &str, value_len: usize) -> usize {
        let nm: Vec<u16> = attr_name.encode_utf16().collect();
        let voff = (24 + nm.len() * 2).next_multiple_of(8);
        let len = (voff + value_len).next_multiple_of(8);
        let (b, o) = (&mut *self.b, self.off);
        b[o..o + 4].copy_from_slice(&ty.to_le_bytes());
        b[o + 4..o + 8].copy_from_slice(&(len as u32).to_le_bytes());
        b[o + 9] = nm.len() as u8;
        b[o + 10..o + 12].copy_from_slice(&24u16.to_le_bytes());
        b[o + 0x10..o + 0x14].copy_from_slice(&(value_len as u32).to_le_bytes());
        b[o + 0x14..o + 0x16].copy_from_slice(&(voff as u16).to_le_bytes());
        for (i, c) in nm.iter().enumerate() {
            b[o + 24 + 2 * i..o + 26 + 2 * i].copy_from_slice(&c.to_le_bytes());
        }
        self.off += len;
        o + voff
    }

    /// Append the unnamed non-resident $DATA of a `size` byte file (one run).
    fn data_nonresident(&mut self, size: u64, lcn: u32) {
        let (b, o) = (&mut *self.b, self.off);
        let clusters = size.div_ceil(4096).max(1);
        b[o..o + 4].copy_from_slice(&0x80u32.to_le_bytes());
        b[o + 4..o + 8].copy_from_slice(&0x50u32.to_le_bytes());
        b[o + 8] = 1;
        b[o + 0x18..o + 0x20].copy_from_slice(&(clusters - 1).to_le_bytes());
        b[o + 0x20..o + 0x22].copy_from_slice(&0x40u16.to_le_bytes());
        b[o + 0x28..o + 0x30].copy_from_slice(&(clusters * 4096).to_le_bytes());
        b[o + 0x30..o + 0x38].copy_from_slice(&size.to_le_bytes());
        b[o + 0x38..o + 0x40].copy_from_slice(&size.to_le_bytes());
        // One run: 4 bytes of length, 4 of offset.
        b[o + 0x40] = 0x44;
        b[o + 0x41..o + 0x45].copy_from_slice(&(clusters as u32).to_le_bytes());
        b[o + 0x45..o + 0x49].copy_from_slice(&lcn.to_le_bytes());
        self.off += 0x50;
    }

    /// Append a $FILE_NAME (name space 1 = Win32, 2 = DOS). False if it doesn't fit.
    fn file_name(&mut self, parent: u32, name: &str, ns: u8, times: (u64, u64, u64), size: u64) -> bool {
        let w: Vec<u16> = name.encode_utf16().take(255).collect();
        let vlen = 66 + w.len() * 2;
        if self.off + 24 + vlen + 8 + 0x60 > RECORD_BYTES {
            return false;
        }
        let v = self.resident(0x30, "", vlen);
        let b = &mut *self.b;
        b[v..v + 8].copy_from_slice(&((seq_of(parent) as u64) << 48 | parent as u64).to_le_bytes());
        b[v + 8..v + 16].copy_from_slice(&times.0.to_le_bytes());
        b[v + 16..v + 24].copy_from_slice(&times.1.to_le_bytes());
        b[v + 24..v + 32].copy_from_slice(&times.1.to_le_bytes());
        b[v + 32..v + 40].copy_from_slice(&times.2.to_le_bytes());
        b[v + 40..v + 48].copy_from_slice(&size.next_multiple_of(4096).to_le_bytes());
        b[v + 48..v + 56].copy_from_slice(&size.to_le_bytes());
        b[v + 64] = w.len() as u8;
        b[v + 65] = ns;
        for (i, c) in w.iter().enumerate() {
            b[v + 66 + 2 * i..v + 68 + 2 * i].copy_from_slice(&c.to_le_bytes());
        }
        true
    }
}

/// Write record `r` of a `total` record volume into `rec` (`RECORD_BYTES` long), as it is on
/// disk: with the update sequence fixups still to be applied.
pub fn fill_record(r: u32, total: u32, rec: &mut [u8]) {
    let rec = &mut rec[..RECORD_BYTES];
    rec.fill(0);
    let k = kind(r);
    rec[0..4].copy_from_slice(b"FILE");
    rec[4..6].copy_from_slice(&48u16.to_le_bytes()); // update sequence array
    rec[6..8].copy_from_slice(&3u16.to_le_bytes());
    rec[0x10..0x12].copy_from_slice(&seq_of(r).to_le_bytes());
    rec[0x14..0x16].copy_from_slice(&56u16.to_le_bytes()); // first attribute
    rec[0x1C..0x20].copy_from_slice(&(RECORD_BYTES as u32).to_le_bytes());
    rec[0x2C..0x30].copy_from_slice(&r.to_le_bytes());
    let mut b = Rec { b: rec, off: 56 };
    let mut flags = 0u16;
    if r < FIRST {
        // NTFS metadata: in use, named, in the root; the index leaves these records out.
        flags = 1 | if r == ROOT_RECORD { 2 } else { 0 };
        let v = b.resident(0x10, "", 72);
        b.b[v + 32..v + 36].copy_from_slice(&6u32.to_le_bytes());
        b.file_name(ROOT_RECORD, if r == ROOT_RECORD { "." } else { "$Meta" }, 3, (0, 0, 0), 0);
    } else if k == Kind::Extension {
        // Belongs to the file before it: its $DATA (the size) and a hard link.
        flags = 1;
        let base = r - 1;
        b.b[0x20..0x28].copy_from_slice(&((seq_of(base) as u64) << 48 | base as u64).to_le_bytes());
        let d = describe(base, total).expect("fragmented file");
        b.data_nonresident(d.size, 1000 + r);
        b.file_name(d.names[1].0, &d.names[1].1, 1, (d.ctime, d.mtime, d.atime), d.size);
    } else if let Some(d) = describe(r, total) {
        flags = 1 | if d.is_dir { 2 } else { 0 };
        let times = (d.ctime, d.mtime, d.atime);
        let v = b.resident(0x10, "", 72);
        b.b[v..v + 8].copy_from_slice(&d.ctime.to_le_bytes());
        b.b[v + 8..v + 16].copy_from_slice(&d.mtime.to_le_bytes());
        b.b[v + 16..v + 24].copy_from_slice(&d.mtime.to_le_bytes());
        b.b[v + 24..v + 32].copy_from_slice(&d.atime.to_le_bytes());
        b.b[v + 32..v + 36].copy_from_slice(&d.attrs.to_le_bytes());
        let ext = k == Kind::Fragmented && d.names.len() > 1;
        if ext {
            // The attribute list says where the other attributes are: $DATA from VCN 0 and a
            // second $FILE_NAME in the next record.
            let entries: [(u32, u32); 4] = [(0x10, r), (0x30, r), (0x30, r + 1), (0x80, r + 1)];
            let v = b.resident(0x20, "", entries.len() * 32);
            for (i, (ty, seg)) in entries.iter().enumerate() {
                let e = v + i * 32;
                b.b[e..e + 4].copy_from_slice(&ty.to_le_bytes());
                b.b[e + 4..e + 6].copy_from_slice(&32u16.to_le_bytes());
                b.b[e + 7] = 26;
                b.b[e + 16..e + 24].copy_from_slice(&((seq_of(*seg) as u64) << 48 | *seg as u64).to_le_bytes());
            }
        }
        // One file in ten also has a DOS 8.3 alias, which the index ignores.
        if !d.is_dir && mix(r as u64 ^ 0xD05).is_multiple_of(10) {
            b.file_name(d.names[0].0, &format!("{:06X}~1.TMP", r & 0xFF_FFFF), 2, times, d.size);
        }
        assert!(b.file_name(d.names[0].0, &d.names[0].1, 1, times, d.size));
        if !ext && d.names.len() > 1 {
            assert!(b.file_name(d.names[1].0, &d.names[1].1, 1, times, d.size));
        }
        if d.is_dir {
            let v = b.resident(0x90, "$I30", 48); // an (empty) index root
            b.b[v..v + 4].copy_from_slice(&0x30u32.to_le_bytes());
        } else if !ext && k == Kind::File {
            if d.size < 512 && b.off + 24 + d.size as usize + 16 <= RECORD_BYTES {
                b.resident(0x80, "", d.size as usize);
            } else {
                b.data_nonresident(d.size, 1000 + r);
            }
        }
    }
    let end = b.off;
    let rec = b.b;
    rec[end..end + 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    rec[0x18..0x1C].copy_from_slice(&((end + 8) as u32).to_le_bytes());
    rec[0x16..0x18].copy_from_slice(&flags.to_le_bytes());
    // Fixups: the last two bytes of each sector are swapped for the update sequence number.
    let usn = (r as u16) | 1;
    rec[48..50].copy_from_slice(&usn.to_le_bytes());
    for i in 1..3 {
        let e = i * 512;
        rec[48 + 2 * i] = rec[e - 2];
        rec[48 + 2 * i + 1] = rec[e - 1];
        rec[e - 2..e].copy_from_slice(&usn.to_le_bytes());
    }
}

/// The whole raw MFT of a `total` record volume.
#[cfg(test)]
pub fn image(total: u32) -> Vec<u8> {
    let mut v = vec![0u8; total as usize * RECORD_BYTES];
    for (r, rec) in v.as_chunks_mut::<RECORD_BYTES>().0.iter_mut().enumerate() {
        fill_record(r as u32, total, rec);
    }
    v
}

/// Write the raw MFT of a `total` record volume (rounded up to whole clusters) to a file.
pub fn write_image(path: &std::path::Path, total: u32) -> io::Result<u32> {
    use rayon::prelude::*;
    use std::io::Write;
    let total = total.max(64).next_multiple_of(4);
    let mut out = std::fs::File::create(path)?;
    let step = 64 * 1024u32;
    let mut first = 0u32;
    while first < total {
        let n = step.min(total - first);
        let mut buf = vec![0u8; n as usize * RECORD_BYTES];
        buf.par_chunks_exact_mut(RECORD_BYTES).enumerate().for_each(|(i, rec)| fill_record(first + i as u32, total, rec));
        out.write_all(&buf)?;
        first += n;
    }
    out.sync_all()?;
    Ok(total)
}

fn open_image(path: &std::path::Path, buffered: bool) -> io::Result<OwnedHandle> {
    use windows_sys::Win32::Foundation::{GENERIC_READ, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{CreateFileW, FILE_FLAG_NO_BUFFERING, FILE_SHARE_READ, OPEN_EXISTING};
    let w = wide(&path.display().to_string());
    let flags = if buffered { 0 } else { FILE_FLAG_NO_BUFFERING };
    let h = unsafe { CreateFileW(w.as_ptr(), GENERIC_READ, FILE_SHARE_READ, std::ptr::null(), OPEN_EXISTING, flags, std::ptr::null_mut()) };
    if h == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Ok(OwnedHandle(h))
}

/// Read and parse an image file into `sink` exactly as `read_mft` reads a volume's MFT (the
/// same reader and parser threads; `buffered` reads through the file cache, not unbuffered).
pub fn read_image(path: &std::path::Path, buffered: bool, threads: usize, sink: &mut dyn MftSink, progress: &(dyn Fn(u64, u64) + Sync), stop: &(dyn Fn() -> bool + Sync)) -> io::Result<()> {
    let total = std::fs::metadata(path)?.len() / RECORD_BYTES as u64;
    // What the $MFT bitmap tells the reader of a real volume: how many records are in use.
    let in_use = (0..total as u32).filter(|&r| kind(r) != Kind::Unused).count() as u64;
    sink.begin(total, in_use)?;
    let jobs = super::plan_jobs(&[(0, total * RECORD_BYTES as u64 / 4096)], total, RECORD_BYTES, 4096, 512, &|_| true);
    super::read_jobs(&|| open_image(path, buffered), &jobs, RECORD_BYTES, total, threads, sink, progress, stop).map(|_| ())
}

/// The index of a `total` record synthetic volume, built from its records in memory.
#[cfg(test)]
pub fn build(total: u32, times: (bool, bool)) -> crate::db::Db {
    let mut img = image(total);
    let mut b = MftBuilder::new('Z', times);
    b.begin(total as u64, 0).unwrap();
    let per = 4096 * RECORD_BYTES;
    let mut chunks: Vec<_> = img.chunks_mut(per).enumerate().map(|(i, c)| super::parse_chunk(c, (i * 4096) as u32, c.len() / RECORD_BYTES, RECORD_BYTES)).collect();
    chunks.reverse(); // chunks arrive in any order
    for c in &chunks {
        b.chunk(c).unwrap();
    }
    b.finish(1)
}

// ------------------------------------------------------------------ benchmark driver

fn mem() -> (f64, f64) {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    unsafe {
        let mut c: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
        c.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c as *mut _ as *mut _, c.cb);
        (c.PrivateUsage as f64 / 1048576.0, c.PeakPagefileUsage as f64 / 1048576.0)
    }
}

/// Highest private bytes (in KB) a 1 ms sampler has seen since the last `line`: tells in
/// which phase the process peak (which the system only reports for the whole run) fell.
static PHASE_PEAK_KB: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn start_sampler() {
    std::thread::spawn(|| loop {
        PHASE_PEAK_KB.fetch_max((mem().0 * 1024.0) as u64, std::sync::atomic::Ordering::Relaxed);
        std::thread::sleep(std::time::Duration::from_millis(1));
    });
}

/// CPU time of this process so far, in ms (from its cycle count: exact to the microsecond,
/// where the system's process times move in steps of 15.6 ms), and its cycles in millions.
fn cpu() -> (f64, f64) {
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    use windows_sys::Win32::System::WindowsProgramming::QueryProcessCycleTime;
    static PER_MS: std::sync::OnceLock<f64> = std::sync::OnceLock::new();
    let cycles = || {
        let mut c = 0u64;
        unsafe { QueryProcessCycleTime(GetCurrentProcess(), &mut c) };
        c as f64
    };
    // Cycles per ms of CPU time, from 20 ms of spinning.
    let per_ms = *PER_MS.get_or_init(|| {
        let (c0, t0) = (cycles(), std::time::Instant::now());
        while t0.elapsed() < std::time::Duration::from_millis(20) {
            std::hint::spin_loop();
        }
        (cycles() - c0) / (t0.elapsed().as_secs_f64() * 1000.0)
    });
    let c = cycles();
    (c / per_ms, c / 1e6)
}

fn line(what: &str, t0: std::time::Instant) {
    let ms = t0.elapsed().as_secs_f64() * 1000.0;
    let (now, peak) = mem();
    let phase = (PHASE_PEAK_KB.swap(0, std::sync::atomic::Ordering::Relaxed) as f64 / 1024.0).max(now);
    println!("{what:<26} {ms:>8.1} ms   private {now:>6.1} MB   highest in this phase {phase:>6.1} MB   process peak {peak:>6.1} MB");
}

/// Journal bursts against the index `db` of a `total` record synthetic volume (the first one
/// creates `n_new` records): what applying each costs and, with `searching`, how long a thread
/// that keeps asking for the index (as searches do) waited for it meanwhile. Err = the index
/// is not what the bursts should have left.
fn bench_usn(db: crate::db::Db, vol: u32, total: u32, n_new: u32, searching: bool) -> Result<(), String> {
    use crate::index::{apply_batch, Shared, USN_REASON_FILE_CREATE};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::time::{Duration, Instant};
    const CLOSE: u32 = 0x8000_0000;
    let shared = Shared::new(std::env::temp_dir(), crate::config::Config::default(), db);
    let done = AtomicBool::new(false);
    let worst = AtomicU64::new(0);
    let read_us = AtomicU64::new(0);
    let base_live = shared.db.read().live();
    std::thread::scope(|sc| {
        // A stand-in for searches: how long does it take to get the index for reading?
        sc.spawn(|| {
            while searching && !done.load(Ordering::Relaxed) {
                let t = Instant::now();
                let g = shared.read_db();
                let waited = t.elapsed().as_micros() as u64;
                std::hint::black_box(g.len());
                drop(g);
                worst.fetch_max(waited, Ordering::Relaxed);
                std::thread::sleep(Duration::from_micros(500));
            }
        });
        // One batch; returns its duration in ms without the (made-up) reading of the records.
        let apply = |reasons: &HashMap<u32, u32>, state: &dyn Fn(u32) -> Option<FullRecord>| -> f64 {
            read_us.store(0, Ordering::Relaxed);
            let t0 = Instant::now();
            apply_batch(&shared, vol, reasons, &|need| {
                let t = Instant::now();
                let v = need.iter().map(|&r| (r, state(r))).collect();
                read_us.fetch_add(t.elapsed().as_micros() as u64, Ordering::Relaxed);
                v
            });
            (t0.elapsed().as_micros() as u64).saturating_sub(read_us.load(Ordering::Relaxed)) as f64 / 1000.0
        };
        let burst = |what: &str, reasons: &HashMap<u32, u32>, state: &dyn Fn(u32) -> Option<FullRecord>| {
            std::thread::sleep(Duration::from_millis(20));
            worst.store(0, Ordering::Relaxed);
            let ms = apply(reasons, state);
            std::thread::sleep(Duration::from_millis(5));
            let (now, peak) = mem();
            println!("{what:<34} {ms:>9.1} ms   longest wait of a search {:>7.1} ms   private {now:>7.1} MB   peak {peak:>7.1} MB", worst.load(Ordering::Relaxed) as f64 / 1000.0);
        };
        let r = (|| -> Result<(), String> {
            // "Unzip": a new tree of folders and files in the records after the volume's end
            // (the generator's pattern goes on, so the new folders hold most of the new files).
            let end = total + n_new;
            let created: HashMap<u32, u32> = (total..end).filter(|&r| describe(r, end).is_some()).map(|r| (r, USN_REASON_FILE_CREATE | CLOSE)).collect();
            let names: usize = created.keys().map(|&r| describe(r, end).map_or(0, |d| d.names.len())).sum();
            burst(&format!("usn: create {}", created.len()), &created, &|r| full_record(r, end));
            if shared.db.read().live() != base_live + names {
                return Err(format!("after the create burst: {} entries, expected {}", shared.db.read().live(), base_live + names));
            }
            // The whole tree deleted again.
            let deleted: HashMap<u32, u32> = created.keys().map(|&r| (r, 0x200 | CLOSE)).collect();
            burst(&format!("usn: delete {}", deleted.len()), &deleted, &|_| None);
            check(&shared.db.read(), vol, total).map_err(|e| format!("after the delete burst: {e}"))?;
            // 100,000 existing files written to (size and date change).
            let all_files: Vec<u32> = (FIRST..total).filter(|&r| kind(r) == Kind::File).collect();
            let step = (all_files.len() / 100_000).max(2);
            let files = |phase: usize| all_files.iter().copied().skip(phase).step_by(step).take(100_000);
            let modified: HashMap<u32, u32> = files(0).map(|r| (r, 0x1 | CLOSE)).collect();
            burst(&format!("usn: modify {}", modified.len()), &modified, &|r| {
                full_record(r, total).map(|mut fr| {
                    fr.size += 4096;
                    fr.mtime += 60;
                    fr
                })
            });
            // 100,000 existing files renamed in place.
            let renamed: HashMap<u32, u32> = files(1).map(|r| (r, 0x2000 | CLOSE)).collect();
            let rename = |r: u32| {
                full_record(r, total).map(|mut fr| {
                    fr.names[0].2.insert_str(0, "renamed ");
                    fr
                })
            };
            burst(&format!("usn: rename {}", renamed.len()), &renamed, &rename);
            {
                let db = shared.db.read();
                let v = db.volume(vol).ok_or("no volume")?;
                let is_renamed = |r: u32| std::iter::once(&v.frn[r as usize]).chain(v.links.get(r)).any(|&id| db.is_live(id) && db.name(id).starts_with("renamed "));
                if db.live() != base_live || !renamed.keys().all(|&r| is_renamed(r)) {
                    return Err("after the rename burst: wrong index".into());
                }
                if !db.by_name.windows(2).all(|w| db.cmp_ids(w[0], w[1]) == std::cmp::Ordering::Less) {
                    return Err("after the rename burst: the name order is broken".into());
                }
            }
            // Background activity: the same 900 changes (files created, written, deleted) as
            // 300 batches of 3 and as 15 batches of 60. Every batch costs a write lock and a
            // commit, which is why the volume thread waits a moment for more before applying.
            let dir = FIRST + 10 * (dirs_below(total) / 2);
            let temp = |r: u32| FullRecord { seq: 1, is_dir: false, size: r as u64, mtime: 1_700_000_000, ctime: 0, atime: 0, flags: 0, names: vec![(dir, seq_of(dir), format!("~tmp{r:08x}.tmp"))] };
            let mut first_new = end;
            for (batches, per) in [(300u32, 1u32), (15, 20)] {
                let (mut sum, mut max) = (0.0f64, 0.0f64);
                worst.store(0, Ordering::Relaxed);
                for i in 0..batches {
                    // New temporary files, the ones of the batch before deleted, and as many
                    // existing files written to.
                    let new = first_new + i * per..first_new + (i + 1) * per;
                    let old = if i > 0 { first_new + (i - 1) * per..first_new + i * per } else { 0..0 };
                    let touched = |k: u32| FIRST + 10 * ((i * per + k) % 1000) + 2;
                    let mut reasons: HashMap<u32, u32> = new.clone().map(|r| (r, USN_REASON_FILE_CREATE | CLOSE)).collect();
                    reasons.extend(old.map(|r| (r, 0x200 | CLOSE)));
                    reasons.extend((0..per).map(|k| (touched(k), 0x1 | CLOSE)));
                    let ms = apply(&reasons, &|r| {
                        if new.contains(&r) {
                            Some(temp(r))
                        } else if r < total {
                            full_record(r, total)
                        } else {
                            None
                        }
                    });
                    sum += ms;
                    max = max.max(ms);
                    std::thread::sleep(Duration::from_millis(2));
                }
                first_new += batches * per;
                println!(
                    "{:<34} {sum:>9.1} ms   longest wait of a search {:>7.1} ms   ({:.3} ms a batch, slowest {max:.3} ms)",
                    format!("usn: {} changes in {batches} batches", batches * per * 3),
                    worst.load(Ordering::Relaxed) as f64 / 1000.0,
                    sum / batches as f64
                );
            }
            Ok(())
        })();
        done.store(true, Ordering::Relaxed);
        r
    })
}

/// Run `any ntfs-bench …` (see the usage text).
pub fn bench_main(args: &[String]) -> i32 {
    use std::time::Instant;
    let usage = || {
        eprintln!(
            "usage:\n  any ntfs-bench gen <image file> <records>      write a synthetic MFT image\n  any ntfs-bench run <image file> [buffered] [nodates|alldates] [two] [usn|quiet] [threads=N]\n      read+parse the image, build the index, absorb it; with `usn`, apply journal bursts while\n      a thread keeps asking for the index as searches do (`quiet`: without that thread)\n  any ntfs-bench serve <image file> <pipe name> [buffered]\n      stand in for the service: serve the image's MFT to one `run <pipe name> pipe`, or\n      an unchanging journal to one `idle <pipe name>`\n  any ntfs-bench idle <pipe name> [seconds]\n      the app's side of an idle NTFS volume: ask the journal every 400 ms\n  any ntfs-bench accept <pipe name> [seconds]\n      the service's pipe server with two sessions that ask nothing"
        );
        2
    };
    let Some(cmd) = args.first() else { return usage() };
    let Some(path) = args.get(1).map(std::path::PathBuf::from) else { return usage() };
    let opt = |name: &str| args[2..].iter().any(|a| a == name);
    match cmd.as_str() {
        "gen" => {
            let n: u32 = args.get(2).and_then(|v| v.parse().ok()).unwrap_or(1_600_000);
            let t0 = Instant::now();
            match write_image(&path, n) {
                Ok(n) => {
                    println!("wrote {} records ({} MB) to {} in {:.1}s", n, (n as u64 * RECORD_BYTES as u64) >> 20, path.display(), t0.elapsed().as_secs_f64());
                    0
                }
                Err(e) => {
                    eprintln!("{e}");
                    1
                }
            }
        }
        "run" => {
            let threads =
                args[2..].iter().find_map(|a| a.strip_prefix("threads=").and_then(|v| v.parse().ok())).unwrap_or_else(|| std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(16));
            // The date columns the app indexes by default: created, not accessed.
            let times = if opt("nodates") { (false, false) } else { (true, opt("alldates")) };
            let shared = crate::index::Shared::new(std::env::temp_dir(), crate::config::Config::default(), {
                let mut db = crate::db::Db::new();
                db.set_time_columns(times.0, times.1);
                db
            });
            // What `ntfs_session` does for a volume that isn't in the index yet. With `two`, the
            // same image is indexed again as a second volume (it joins an index that isn't empty).
            start_sampler();
            let mut vol = 0;
            let mut total = 0;
            for letter in if opt("two") { vec!['Y', 'Z'] } else { vec!['Z'] } {
                let t_all = Instant::now();
                let t0 = Instant::now();
                // `pipe`: the path names a pipe served by `ntfs-bench serve` in another process.
                let mut builder = MftBuilder::new(letter, times);
                let read = if opt("pipe") {
                    crate::service::Client::connect_to(&path.display().to_string(), std::time::Duration::from_secs(5), false).and_then(|c| c.read_mft(&mut builder, &|_, _| {}, &|| false))
                } else {
                    read_image(&path, opt("buffered"), threads, &mut builder, &|_, _| {}, &|| false)
                };
                if let Err(e) = read {
                    eprintln!("{}: {e}", path.display());
                    return 1;
                }
                line(&format!("{letter}: read+parse+add"), t0);
                total = builder.total_recs as u32;
                let (names, distinct, bytes) = (builder.len() - 1, builder.distinct.len(), builder.db.names.len());
                println!("   {total} records, {names} names, {distinct} distinct ({:.1} MB)", bytes as f64 / 1048576.0);
                let t0 = Instant::now();
                let mut built = builder.finish(1);
                line(&format!("{letter}: finish"), t0);
                let t0 = Instant::now();
                built.compact();
                built.shrink();
                vol = shared.db.write().absorb(built, None);
                line(&format!("{letter}: compact+absorb"), t0);
                line(&format!("{letter}: first index, total"), t_all);
            }
            let db = std::mem::take(&mut *shared.db.write());
            let st = db.mem_stats();
            println!("   {} entries, index structures {:.1} MB", st.live, st.total_bytes as f64 / 1048576.0);
            if let Err(e) = check(&db, vol, total) {
                eprintln!("WRONG INDEX: {e}");
                return 1;
            }
            if opt("usn") || opt("quiet") {
                if let Err(e) = bench_usn(db, vol, total, 180_000, !opt("quiet")) {
                    eprintln!("WRONG INDEX: {e}");
                    return 1;
                }
            }
            0
        }
        "serve" => {
            let Some(pipe) = args.get(2) else { return usage() };
            println!("serving {} on {pipe} (process {})", path.display(), std::process::id());
            let t0 = Instant::now();
            // (`nosampler`: for the idle measurements, where its 1000 wake-ups a second would
            // be all there is to see.)
            if !opt("nosampler") {
                start_sampler();
            }
            let c0 = cpu();
            if let Err(e) = crate::service::bench_serve_image(pipe, &path, opt("buffered")) {
                eprintln!("{e}");
                return 1;
            }
            let (ms, s) = (cpu().0 - c0.0, t0.elapsed().as_secs_f64());
            println!("service side: {:.3} ms of CPU a second over {s:.1} s", ms / s);
            line("service: all MFT reads", t0);
            // What the service keeps once its client has what it asked for.
            std::thread::sleep(std::time::Duration::from_secs(2));
            println!("service: private {:.1} MB two seconds later", mem().0);
            0
        }
        // The app's side of an NTFS volume with no changes, through the service: the journal
        // is asked every 400 ms, as the volume thread asks it. `path` is the pipe of a `serve`.
        "idle" => {
            let secs: u64 = args.get(2).and_then(|v| v.parse().ok()).unwrap_or(20);
            let pipe = path.display().to_string();
            let client = match crate::service::Client::connect_to(&pipe, std::time::Duration::from_secs(5), false) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("{pipe}: {e}");
                    return 1;
                }
            };
            let _ = cpu();
            println!("asking {pipe} for journal changes for {secs} s (process {})", std::process::id());
            let (t0, c0) = (Instant::now(), cpu());
            let mut asked = 0u32;
            while t0.elapsed().as_secs() < secs {
                match client.usn_read(0, 0, 400) {
                    Ok(crate::index::usn::ReadResult::Timeout) => asked += 1,
                    _ => {
                        eprintln!("unexpected answer");
                        return 1;
                    }
                }
            }
            let (ms, mc) = (cpu().0 - c0.0, cpu().1 - c0.1);
            let s = t0.elapsed().as_secs_f64();
            println!("app side: {asked} journal reads in {s:.1} s: {:.3} ms of CPU a second ({:.2} M cycles a second)", ms / s, mc / s);
            0
        }
        // The service with nothing to do: the real accept loop and two sessions whose clients
        // are connected but ask nothing, for some seconds. `path` is the pipe name to use.
        "accept" => {
            let secs: u64 = args.get(2).and_then(|v| v.parse().ok()).unwrap_or(20);
            let pipe = path.display().to_string();
            let stop = std::sync::atomic::AtomicBool::new(false);
            // As the service runs it: with the event its control handler sets to stop it.
            let stopped = crate::service::StopEvent::new();
            std::thread::scope(|sc| {
                sc.spawn(|| crate::service::serve_with(&pipe, &|| stop.load(std::sync::atomic::Ordering::Relaxed), stopped));
                let clients: Vec<_> = (0..2)
                    .filter_map(|_| {
                        (0..50).find_map(|_| {
                            crate::service::Client::connect_to(&pipe, std::time::Duration::from_secs(1), false).ok().or_else(|| {
                                std::thread::sleep(std::time::Duration::from_millis(50));
                                None
                            })
                        })
                    })
                    .collect();
                let _ = cpu();
                std::thread::sleep(std::time::Duration::from_millis(500));
                println!("serving {pipe} with {} idle sessions for {secs} s (process {})", clients.len(), std::process::id());
                let (t0, c0) = (Instant::now(), cpu());
                std::thread::sleep(std::time::Duration::from_secs(secs));
                let (ms, mc) = (cpu().0 - c0.0, cpu().1 - c0.1);
                let s = t0.elapsed().as_secs_f64();
                println!("idle service: {:.3} ms of CPU a second ({:.2} M cycles a second), private {:.1} MB", ms / s, mc / s, mem().0);
                stop.store(true, std::sync::atomic::Ordering::Relaxed);
                if let Some(ev) = stopped {
                    ev.set();
                }
                drop(clients);
            });
            0
        }
        _ => usage(),
    }
}

/// Is the index of volume `vol` what `describe` says the first `total` records hold?
pub fn check(db: &crate::db::Db, vol: u32, total: u32) -> Result<(), String> {
    let v = db.volume(vol).ok_or("no volume")?;
    let mut want = 1usize; // the root
    let mut path = String::new();
    for r in FIRST..total {
        let Some(d) = describe(r, total) else { continue };
        want += d.names.len();
        // Every name of the record is an entry: under the right folder, with the right data.
        let mut ids: Vec<u32> = v.frn.get(r as usize).copied().into_iter().filter(|&i| i != crate::db::NONE).collect();
        ids.extend_from_slice(v.links.get(r));
        if ids.len() != d.names.len() {
            return Err(format!("record {r}: {} entries for {} names", ids.len(), d.names.len()));
        }
        for (p, name) in &d.names {
            let pid = if *p == ROOT_RECORD { v.root } else { v.frn[*p as usize] };
            let Some(&id) = ids.iter().find(|&&i| db.parent(i) == pid && db.name(i) == name) else {
                return Err(format!("record {r}: no entry {name:?} under record {p}"));
            };
            let size = if d.is_dir { db.size(id) } else { d.size };
            if db.is_dir(id) != d.is_dir || db.size(id) != size || db.mtime(id) != filetime_to_unix(d.mtime) {
                db.path_into(id, &mut path);
                return Err(format!("record {r} ({path}): wrong metadata"));
            }
            if (db.has_ctime && db.ctime(id) != filetime_to_unix(d.ctime)) || (db.has_atime && db.atime(id) != filetime_to_unix(d.atime)) {
                return Err(format!("record {r}: wrong dates"));
            }
        }
    }
    // Nothing else is in the index (given that this is its only volume).
    if db.volumes.len() == 1 && db.live() != want {
        return Err(format!("{} live entries, expected {want}", db.live()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthetic_volume_is_indexed_as_described() {
        // Through the same chunk parser and builder as a real read, in several chunks.
        let total = 20_000u32;
        let db = build(total, (true, true));
        let vol = db.volumes[0].id;
        check(&db, vol, total).unwrap();
        let depth = (0..db.len() as u32).map(|id| db.depth(id)).max().unwrap();
        assert!(depth >= 8, "a deep tree (deepest entry: {depth})");
        // Hard links, extension records and non-ASCII names are all there.
        assert!(db.volumes[0].links.len() > total as usize / 50);
        let frag = (FIRST..total).find(|&r| kind(r) == Kind::Fragmented && kind(r + 1) == Kind::Extension).unwrap();
        assert!(db.size(db.volumes[0].frn[frag as usize]) >= 1 << 30);
        assert!((0..db.len() as u32).any(|i| !db.name(i).is_ascii()));
        // Each distinct name is stored once.
        let mut seen = std::collections::HashSet::new();
        assert!(db.name_off.iter().all(|&o| seen.insert(o) || db.names[o as usize] > 0));
        let distinct: std::collections::HashSet<&[u8]> = (0..db.len() as u32).map(|i| db.name_bytes(i)).collect();
        assert_eq!(seen.len(), distinct.len());
    }

    #[test]
    fn image_file_reads_like_a_volume() {
        let path = std::env::temp_dir().join(format!("any-synth-{}.mft", std::process::id()));
        let total = write_image(&path, 5000).unwrap();
        for buffered in [true, false] {
            let mut b = MftBuilder::new('Z', (false, false));
            read_image(&path, buffered, 4, &mut b, &|_, _| {}, &|| false).unwrap();
            let db = b.finish(1);
            check(&db, db.volumes[0].id, total).unwrap();
        }
        // A sink that fails ends the read with its error.
        struct Refuse(u32);
        impl MftSink for Refuse {
            fn begin(&mut self, _: u64, _: u64) -> io::Result<()> {
                Ok(())
            }
            fn chunk(&mut self, _: &super::super::ChunkOut) -> io::Result<()> {
                self.0 += 1;
                Err(io::Error::other("no more"))
            }
        }
        let mut refuse = Refuse(0);
        let e = read_image(&path, true, 4, &mut refuse, &|_, _| {}, &|| false).unwrap_err();
        assert_eq!((e.to_string().as_str(), refuse.0), ("no more", 1));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn journal_bursts_leave_the_index_right() {
        // Create, delete, modify and rename bursts and a run of small batches through the
        // volume thread's apply code; `bench_usn` checks the index after each.
        let total = 30_000u32;
        let db = build(total, (true, false));
        let vol = db.volumes[0].id;
        bench_usn(db, vol, total, 5000, true).unwrap();
    }
}
