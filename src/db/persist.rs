//! Binary save/load of the index. Arrays are written raw (little endian) so loading is a
//! handful of large sequential reads. A 64-bit checksum guards against torn/corrupt files;
//! saves go to a temp file which atomically replaces the old one.
//!
//! The checksum is one chain over the whole file, so it cannot be computed in pieces; a
//! second thread computes it while the first one reads or writes the large arrays.

use super::{Db, Links, RecTable, VolKind, Volume};
use rayon::prelude::*;
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::Path;

/// What an index file starts with.
const MAGIC: &[u8; 8] = b"ANYDB\0\0\x02";
/// Files of earlier builds start with five other capital letters before the same three bytes:
/// they are read too. What follows (the version, the checksum, the checks on every array)
/// decides whether such a file really is an index.
fn is_marker(m: &[u8; 8]) -> bool {
    m == MAGIC || (m[..5].iter().all(u8::is_ascii_uppercase) && m[5..] == MAGIC[5..])
}
/// 3: adds the optional date created / date accessed arrays. Version 2 files still load.
/// 4: same layout as 3. Version 3 files may come from a build whose NTFS record tables were
/// scrambled (a build's own compaction renumbered the entries but not the table), so their
/// NTFS volumes are read again instead of resumed from the journal.
const VERSION: u32 = 4;

struct Hasher(u64);
impl Hasher {
    fn new() -> Self {
        Hasher(0xcbf2_9ce4_8422_2325)
    }
    #[inline]
    fn update(&mut self, data: &[u8]) {
        let mut h = self.0;
        let (chunks, rest) = data.as_chunks::<8>();
        for c in chunks {
            let w = u64::from_le_bytes(*c);
            h = (h ^ w).wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(31);
        }
        for &b in rest {
            h = (h ^ b as u64).wrapping_mul(0x0100_0000_01b3);
        }
        self.0 = h;
    }
}

/// Arrays are hashed in blocks of this size. `Hasher::update(a ++ b)` equals `update(a)` then
/// `update(b)` whenever `a` is a multiple of 8 bytes long, so a reader may cut a block into
/// smaller pieces that are (only an array's last piece then has a tail).
const BLOCK: usize = 1 << 24;
/// Arrays at least this large are hashed on a second thread.
const BIG: usize = 4 << 20;
/// Bytes per piece of a large array read with the second thread: divides `BLOCK` and `BIG`
/// (a record table is read and written in pieces of `BIG` bytes), a multiple of 8.
const PIECE: usize = 1 << 20;

struct HW<W: Write> {
    w: W,
    h: Hasher,
}
impl<W: Write> HW<W> {
    fn put(&mut self, b: &[u8]) -> io::Result<()> {
        // Hash in large blocks; chunks keep the hash independent of write boundaries only
        // per call, which is fine because the reader mirrors the exact same calls.
        self.h.update(b);
        self.w.write_all(b)
    }
    /// An array's bytes, block by block; the hashing of a large one runs beside the writing.
    fn put_blocks(&mut self, b: &[u8]) -> io::Result<()> {
        if b.len() >= BIG {
            let (start, w) = (self.h.0, &mut self.w);
            let threaded = std::thread::scope(|s| {
                let hash = move || {
                    let mut h = Hasher(start);
                    b.chunks(BLOCK).for_each(|c| h.update(c));
                    h
                };
                let t = std::thread::Builder::new().spawn_scoped(s, hash).ok()?;
                let res = b.chunks(BLOCK).try_for_each(|c| w.write_all(c));
                Some((res, t.join()))
            });
            if let Some((res, h)) = threaded {
                self.h = h.map_err(|_| io::Error::other("hashing failed"))?;
                return res;
            }
            // No second thread to be had: one after the other, as for a small array.
        }
        b.chunks(BLOCK).try_for_each(|c| self.put(c))
    }
    fn u8(&mut self, v: u8) -> io::Result<()> {
        self.put(&[v])
    }
    fn u32(&mut self, v: u32) -> io::Result<()> {
        self.put(&v.to_le_bytes())
    }
    fn u64(&mut self, v: u64) -> io::Result<()> {
        self.put(&v.to_le_bytes())
    }
    fn str(&mut self, s: &str) -> io::Result<()> {
        self.u32(s.len() as u32)?;
        self.put(s.as_bytes())
    }
    fn u32s(&mut self, v: &[u32]) -> io::Result<()> {
        self.u64(v.len() as u64)?;
        // Safety: u32 has no padding; Windows is little endian.
        let b = unsafe { std::slice::from_raw_parts(v.as_ptr() as *const u8, v.len() * 4) };
        self.put_blocks(b)
    }
    fn u64s(&mut self, v: &[u64]) -> io::Result<()> {
        self.u64(v.len() as u64)?;
        let b = unsafe { std::slice::from_raw_parts(v.as_ptr() as *const u8, v.len() * 8) };
        self.put_blocks(b)
    }
    fn bytes(&mut self, v: &[u8]) -> io::Result<()> {
        self.u64(v.len() as u64)?;
        self.put_blocks(v)
    }
    /// A record table, written as the plain array it stands for, a piece at a time (each a
    /// multiple of 8 bytes but the last: the same hash as whole blocks, see `BLOCK`).
    fn rec_table(&mut self, t: &RecTable) -> io::Result<()> {
        self.u64(t.len() as u64)?;
        let mut piece: Vec<u32> = Vec::with_capacity(t.len().min(BIG / 4));
        let mut flush = |piece: &mut Vec<u32>| {
            // Safety: u32 has no padding; Windows is little endian.
            let b = unsafe { std::slice::from_raw_parts(piece.as_ptr() as *const u8, piece.len() * 4) };
            let r = self.put_blocks(b);
            piece.clear();
            r
        };
        for page in t.pages() {
            piece.extend_from_slice(page);
            if piece.len() >= BIG / 4 {
                flush(&mut piece)?;
            }
        }
        flush(&mut piece)
    }
}

struct HR<R: Read> {
    r: R,
    h: Hasher,
    remaining: u64,
}
fn bad(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}
impl<R: Read> HR<R> {
    fn get(&mut self, b: &mut [u8]) -> io::Result<()> {
        self.r.read_exact(b)?;
        self.h.update(b);
        Ok(())
    }
    /// An array's bytes, hashed as the writer did (see `BLOCK`). A large one is read in
    /// pieces that a second thread hashes while the next is being read.
    fn get_blocks(&mut self, b: &mut [u8]) -> io::Result<()> {
        if b.len() >= BIG {
            let (start, r) = (self.h.0, &mut self.r);
            let threaded = std::thread::scope(|s| {
                let (tx, rx) = std::sync::mpsc::channel::<&[u8]>();
                let hash = move || {
                    let mut h = Hasher(start);
                    rx.iter().for_each(|c| h.update(c));
                    h
                };
                let t = std::thread::Builder::new().spawn_scoped(s, hash).ok()?;
                let mut res = Ok(());
                for c in b.chunks_mut(PIECE) {
                    res = r.read_exact(c);
                    if res.is_err() {
                        break;
                    }
                    let _ = tx.send(c);
                }
                drop(tx);
                Some((res, t.join()))
            });
            if let Some((res, h)) = threaded {
                self.h = h.map_err(|_| io::Error::other("hashing failed"))?;
                return res;
            }
            // No second thread to be had (nothing was read yet): one after the other.
        }
        b.chunks_mut(BLOCK).try_for_each(|c| self.get(c))
    }
    fn u8(&mut self) -> io::Result<u8> {
        let mut b = [0u8; 1];
        self.get(&mut b)?;
        Ok(b[0])
    }
    fn u32(&mut self) -> io::Result<u32> {
        let mut b = [0u8; 4];
        self.get(&mut b)?;
        Ok(u32::from_le_bytes(b))
    }
    fn u64(&mut self) -> io::Result<u64> {
        let mut b = [0u8; 8];
        self.get(&mut b)?;
        Ok(u64::from_le_bytes(b))
    }
    fn len(&mut self, elem: u64) -> io::Result<usize> {
        let n = self.u64()?;
        if n.saturating_mul(elem) > self.remaining {
            return Err(bad("length exceeds file size"));
        }
        Ok(n as usize)
    }
    fn str(&mut self) -> io::Result<String> {
        let n = self.u32()? as u64;
        if n > self.remaining {
            return Err(bad("bad string"));
        }
        let mut b = vec![0u8; n as usize];
        self.get(&mut b)?;
        String::from_utf8(b).map_err(|_| bad("bad utf8"))
    }
    fn u32s(&mut self) -> io::Result<Vec<u32>> {
        let n = self.len(4)?;
        let mut v = vec![0u32; n];
        self.u32s_into(&mut v)?;
        Ok(v)
    }
    fn u32s_into(&mut self, v: &mut [u32]) -> io::Result<()> {
        // Safety: any bytes are a valid u32; Windows is little endian.
        let b = unsafe { std::slice::from_raw_parts_mut(v.as_mut_ptr() as *mut u8, v.len() * 4) };
        self.get_blocks(b)
    }
    fn u64s(&mut self) -> io::Result<Vec<u64>> {
        let n = self.len(8)?;
        let mut v = vec![0u64; n];
        let b = unsafe { std::slice::from_raw_parts_mut(v.as_mut_ptr() as *mut u8, n * 8) };
        self.get_blocks(b)?;
        Ok(v)
    }
    fn bytes(&mut self) -> io::Result<Vec<u8>> {
        let n = self.len(1)?;
        let mut v = vec![0u8; n];
        self.get_blocks(&mut v)?;
        Ok(v)
    }
    /// A record table (saved as a plain array), read a piece at a time so that only its
    /// pages with ids are ever stored.
    fn rec_table(&mut self) -> io::Result<RecTable> {
        let mut left = self.len(4)?;
        let mut t = RecTable::default();
        t.reserve(left);
        let mut piece = vec![0u32; left.min(BIG / 4)];
        while left > 0 {
            let n = left.min(piece.len());
            self.u32s_into(&mut piece[..n])?;
            t.extend_from_slice(&piece[..n]);
            left -= n;
        }
        t.shrink_to_fit();
        Ok(t)
    }
}

pub fn save(db: &Db, path: &Path) -> io::Result<()> {
    save_as(db, path, VERSION)
}

fn save_as(db: &Db, path: &Path, version: u32) -> io::Result<()> {
    let tmp = path.with_extension("db.tmp");
    {
        let f = File::create(&tmp)?;
        let mut w = HW { w: BufWriter::with_capacity(1 << 20, f), h: Hasher::new() };
        w.put(MAGIC)?;
        w.u32(version)?;
        w.u64(db.generation)?;
        w.bytes(&db.names)?;
        w.u32s(&db.name_off)?;
        w.u32s(&db.parent)?;
        w.u64s(&db.meta)?;
        w.u32s(&db.mtime)?;
        w.u8(db.has_ctime as u8 | (db.has_atime as u8) << 1)?;
        if db.has_ctime {
            w.u32s(&db.ctime)?;
        }
        if db.has_atime {
            w.u32s(&db.atime)?;
        }
        w.u32s(&db.by_name)?;
        w.u64(db.tombstones as u64)?;
        w.u64(db.garbage as u64)?;
        w.u32(db.next_vol_id)?;
        w.u32(db.volumes.len() as u32)?;
        for v in &db.volumes {
            w.u32(v.id)?;
            w.u8(v.kind as u8)?;
            w.str(&v.path)?;
            w.u32(v.root)?;
            w.u32(v.serial)?;
            w.u64(v.journal_id)?;
            w.u64(v.next_usn as u64)?;
            w.u64(v.last_scan)?;
            w.u8(v.complete as u8)?;
            w.rec_table(&v.frn)?;
            w.u32(v.links.len() as u32)?;
            for (rec, ids) in v.links.iter() {
                w.u32(rec)?;
                w.u32s(ids)?;
            }
        }
        let h = w.h.0;
        w.w.write_all(&h.to_le_bytes())?;
        let f = w.w.into_inner().map_err(|e| e.into_error())?;
        f.sync_all()?;
    }
    replace_file(&tmp, path)
}

fn replace_file(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH};
    let a: Vec<u16> = from.as_os_str().encode_wide().chain(Some(0)).collect();
    let b: Vec<u16> = to.as_os_str().encode_wide().chain(Some(0)).collect();
    let ok = unsafe { MoveFileExW(a.as_ptr(), b.as_ptr(), MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn load(path: &Path) -> io::Result<Db> {
    let f = File::open(path)?;
    let total = f.metadata()?.len();
    if total < 16 {
        return Err(bad("file too small"));
    }
    let mut r = HR { r: BufReader::with_capacity(1 << 20, f), h: Hasher::new(), remaining: total };
    let mut magic = [0u8; 8];
    r.get(&mut magic)?;
    if !is_marker(&magic) {
        return Err(bad("not an Anything index (or old version)"));
    }
    let version = r.u32()?;
    if !(2..=VERSION).contains(&version) {
        return Err(bad("unsupported index version"));
    }
    let mut db = Db::new();
    db.generation = r.u64()?;
    db.names = r.bytes()?;
    db.name_off = r.u32s()?;
    db.parent = r.u32s()?;
    db.meta = r.u64s()?;
    db.mtime = r.u32s()?;
    if version >= 3 {
        let fl = r.u8()?;
        if fl & 1 != 0 {
            db.ctime = r.u32s()?;
            db.has_ctime = true;
        }
        if fl & 2 != 0 {
            db.atime = r.u32s()?;
            db.has_atime = true;
        }
    }
    db.by_name = r.u32s()?;
    db.tombstones = r.u64()? as usize;
    db.garbage = r.u64()? as usize;
    db.next_vol_id = r.u32()?;
    let nv = r.u32()?;
    if nv > 100_000 {
        return Err(bad("bad volume count"));
    }
    for _ in 0..nv {
        let id = r.u32()?;
        let kind = match r.u8()? {
            1 => VolKind::Ntfs,
            2 => VolKind::Folder,
            _ => return Err(bad("bad volume kind")),
        };
        let path = r.str()?;
        let root = r.u32()?;
        let mut v = Volume::new(id, kind, path, root);
        v.serial = r.u32()?;
        v.journal_id = r.u64()?;
        v.next_usn = r.u64()? as i64;
        v.last_scan = r.u64()?;
        v.complete = r.u8()? != 0;
        v.frn = r.rec_table()?;
        if version < 4 && kind == VolKind::Ntfs {
            v.journal_id = 0; // can't be resumed: read the volume again (seconds)
        }
        // The hard-link records (record, count, ids...) are collected first, so the tables are
        // built at their final size instead of growing one record at a time.
        let nl = r.u32()? as u64;
        if nl * 12 > r.remaining {
            return Err(bad("bad link count"));
        }
        let mut groups: Vec<u32> = Vec::with_capacity(nl as usize * 3);
        for _ in 0..nl {
            let rec = r.u32()?;
            let n = r.len(4)?;
            if n > u32::MAX as usize {
                return Err(bad("bad link record"));
            }
            groups.extend_from_slice(&[rec, n as u32]);
            let at = groups.len();
            groups.resize(at + n, 0);
            r.u32s_into(&mut groups[at..])?;
        }
        v.links = Links::from_groups(&groups);
        db.volumes.push(v);
    }
    let expect = r.h.0;
    let mut hb = [0u8; 8];
    r.r.read_exact(&mut hb)?;
    if u64::from_le_bytes(hb) != expect {
        return Err(bad("checksum mismatch (corrupt index)"));
    }
    validate(&db)?;
    repair(&mut db);
    Ok(db)
}

/// Ensure the sorted list holds every live entry exactly once (it may not if the file was
/// written by an older build with uncommitted changes), and drop orphaned entries.
fn repair(db: &mut Db) {
    use super::f;
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    let n = db.len();
    let meta = &db.meta;
    // One bit per entry, set by its place in the list: a second place finds it set.
    let in_list: Vec<AtomicU64> = (0..n.div_ceil(64)).map(|_| AtomicU64::new(0)).collect();
    let ok = db.by_name.par_iter().all(|&id| {
        let bit = 1u64 << (id % 64);
        in_list[id as usize / 64].fetch_or(bit, Relaxed) & bit == 0 && (meta[id as usize] as u16) & (f::DELETED | f::RESORT) == 0
    });
    let live = meta.par_iter().filter(|&&m| (m as u16) & f::DELETED == 0).count();
    db.tombstones = n - live;
    if !ok || live != db.by_name.len() {
        crate::log_warn!("index sort order was inconsistent; rebuilding it");
        for m in db.meta.iter_mut() {
            *m &= !(f::RESORT as u64);
        }
        let mut ids: Vec<u32> = (0..n as u32).filter(|&i| (db.meta[i as usize] as u16) & f::DELETED == 0).collect();
        db.sort_ids(&mut ids);
        db.by_name = ids;
    }
    if db.delete_orphans() > 0 {
        db.commit();
    }
}

/// Structural validation so a damaged file can never cause out-of-bounds access later.
fn validate(db: &Db) -> io::Result<()> {
    let n = db.name_off.len();
    if db.parent.len() != n || db.meta.len() != n || db.mtime.len() != n {
        return Err(bad("array length mismatch"));
    }
    if (db.has_ctime && db.ctime.len() != n) || (db.has_atime && db.atime.len() != n) {
        return Err(bad("date array length mismatch"));
    }
    let names = &db.names;
    let nl = names.len();
    let name_ok = |off: u32| {
        let o = off as usize;
        if o >= nl {
            return false;
        }
        let b0 = names[o] as usize;
        let end = if b0 < 0x80 {
            o + 1 + b0
        } else {
            if o + 1 >= nl {
                return false;
            }
            o + 2 + ((b0 & 0x7f) | ((names[o + 1] as usize) << 7))
        };
        end <= nl
    };
    let in_range = |v: &[u32]| v.par_iter().all(|&x| x == super::NONE || (x as usize) < n);
    if !db.name_off.par_iter().all(|&off| name_ok(off)) {
        return Err(bad("name out of range"));
    }
    if !in_range(&db.parent) {
        return Err(bad("parent out of range"));
    }
    if !db.by_name.par_iter().all(|&id| (id as usize) < n) {
        return Err(bad("sorted id out of range"));
    }
    for v in &db.volumes {
        if v.root as usize >= n {
            return Err(bad("volume root out of range"));
        }
        if !v.frn.all_ids(|x| (x as usize) < n) {
            return Err(bad("frn out of range"));
        }
        for (_, ids) in v.links.iter() {
            if ids.iter().any(|&x| x as usize >= n) {
                return Err(bad("link out of range"));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{f, VolKind};

    #[test]
    fn roundtrip() {
        let mut db = Db::new();
        db.set_time_columns(true, true);
        let v = db.add_volume(VolKind::Ntfs, "C:");
        let root = db.volume(v).unwrap().root;
        let d = db.add(root, "Windows", 0, f::DIR, 5);
        let np = db.add(d, "notepad.exe", 12345, f::ARCHIVE, 77);
        db.set_extra_times(np, 1_600_000_000, 1_700_000_000);
        db.add(d, "ünïcode✓.txt", 1, 0, 1);
        {
            let vm = db.volume_mut(v).unwrap();
            vm.frn = vec![super::super::NONE, 1, 2].into();
            vm.journal_id = 99;
            vm.next_usn = 1234;
            vm.links.set(2, &[3]);
        }
        db.commit();
        let dir = std::env::temp_dir().join(format!("any_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("t.db");
        save(&db, &p).unwrap();
        let l = load(&p).unwrap();
        assert_eq!(l.len(), db.len());
        assert_eq!(l.by_name, db.by_name);
        assert_eq!(l.path(3), r"C:\Windows\ünïcode✓.txt");
        let lv = l.volume(v).unwrap();
        assert_eq!(lv.journal_id, 99);
        assert_eq!(lv.next_usn, 1234);
        assert_eq!(lv.links.get(2), &[3]);
        // A version 3 file loads, but its NTFS volumes aren't resumed from the journal (their
        // record tables may be scrambled): they are read again.
        save_as(&db, &p, 3).unwrap();
        let l3 = load(&p).unwrap();
        assert_eq!(l3.len(), db.len());
        assert_eq!(l3.volume(v).unwrap().journal_id, 0);
        assert!(l.has_ctime && l.has_atime);
        assert_eq!((l.ctime(np), l.atime(np)), (1_600_000_000, 1_700_000_000));
        // Without the optional arrays.
        let mut db2 = Db::new();
        db2.add_volume(VolKind::Folder, r"C:\x");
        db2.commit();
        let p2 = dir.join("t2.db");
        save(&db2, &p2).unwrap();
        let l2 = load(&p2).unwrap();
        assert!(!l2.has_ctime && !l2.has_atime && l2.len() == 1);
        // corrupt one byte -> must be rejected
        let mut bytes = std::fs::read(&p).unwrap();
        let mid = bytes.len() / 2;
        bytes[mid] ^= 0x55;
        std::fs::write(&p, &bytes).unwrap();
        assert!(load(&p).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The file as the writer of format versions 2 to 4 produced it before the hashing moved
    /// to a second thread, written out step by step: what an existing index.db holds.
    fn reference_bytes(db: &Db, version: u32, marker: &[u8; 8]) -> Vec<u8> {
        struct W {
            out: Vec<u8>,
            h: Hasher,
        }
        impl W {
            fn put(&mut self, b: &[u8]) {
                self.h.update(b);
                self.out.extend_from_slice(b);
            }
            fn u32(&mut self, v: u32) {
                self.put(&v.to_le_bytes())
            }
            fn u64(&mut self, v: u64) {
                self.put(&v.to_le_bytes())
            }
            fn array(&mut self, len: usize, bytes: &[u8]) {
                self.u64(len as u64);
                for c in bytes.chunks(1 << 24) {
                    self.put(c);
                }
            }
            fn u32s(&mut self, v: &[u32]) {
                let b: Vec<u8> = v.iter().flat_map(|x| x.to_le_bytes()).collect();
                self.array(v.len(), &b)
            }
            fn u64s(&mut self, v: &[u64]) {
                let b: Vec<u8> = v.iter().flat_map(|x| x.to_le_bytes()).collect();
                self.array(v.len(), &b)
            }
        }
        let mut w = W { out: Vec::new(), h: Hasher::new() };
        w.put(marker);
        w.u32(version);
        w.u64(db.generation);
        w.array(db.names.len(), &db.names);
        w.u32s(&db.name_off);
        w.u32s(&db.parent);
        w.u64s(&db.meta);
        w.u32s(&db.mtime);
        if version >= 3 {
            w.put(&[db.has_ctime as u8 | (db.has_atime as u8) << 1]);
            if db.has_ctime {
                w.u32s(&db.ctime);
            }
            if db.has_atime {
                w.u32s(&db.atime);
            }
        }
        w.u32s(&db.by_name);
        w.u64(db.tombstones as u64);
        w.u64(db.garbage as u64);
        w.u32(db.next_vol_id);
        w.u32(db.volumes.len() as u32);
        for v in &db.volumes {
            w.u32(v.id);
            w.put(&[v.kind as u8]);
            w.u32(v.path.len() as u32);
            w.put(v.path.as_bytes());
            w.u32(v.root);
            w.u32(v.serial);
            w.u64(v.journal_id);
            w.u64(v.next_usn as u64);
            w.u64(v.last_scan);
            w.put(&[v.complete as u8]);
            w.u32s(&v.frn.to_vec());
            w.u32(v.links.len() as u32);
            for (rec, ids) in v.links.iter() {
                w.u32(rec);
                w.u32s(ids);
            }
        }
        let h = w.h.0;
        w.out.extend_from_slice(&h.to_le_bytes());
        w.out
    }

    #[test]
    fn files_of_the_earlier_writer_load_and_are_still_written() {
        // The names and the record table are large enough to be hashed by the second thread,
        // and the names' length isn't a multiple of 8 (the hash treats such a tail apart).
        let mut db = Db::new();
        let v = db.add_volume(VolKind::Ntfs, "C:");
        let root = db.volume(v).unwrap().root;
        let long = "n".repeat(90);
        for i in 0..50_000u32 {
            db.add(root, &format!("{long}{i:06}"), i as u64, 0, i);
        }
        while db.names.len() % 8 != 5 {
            db.add(root, "xy", 1, 0, 1);
        }
        {
            let vm = db.volume_mut(v).unwrap();
            // Ids here and there, a stretch of a quarter million records without any, and
            // a last page that isn't full.
            let mut frn = vec![crate::db::NONE; 1_100_001];
            for i in (0..50_000).filter(|i| !(10_000..22_000).contains(i)) {
                frn[i * 22 + 5] = i as u32;
            }
            frn[1_100_000] = 9;
            vm.frn = frn.into();
            vm.links.set(7, &[3]);
            vm.links.set(9, &[4, 5, 6]);
            vm.links.push(11, 8);
            vm.links.push(9, 10);
            vm.journal_id = 5;
        }
        db.commit();
        assert!(db.names.len() >= BIG && db.names.len() % 8 == 5 && db.volumes[0].frn.len() * 4 >= BIG);
        let dir = std::env::temp_dir().join(format!("any_test_reference_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("t.db");
        // Today's writer produces the same bytes…
        save(&db, &p).unwrap();
        let reference = reference_bytes(&db, VERSION, MAGIC);
        assert!(std::fs::read(&p).unwrap() == reference, "the saved file differs from the reference writer's");
        // …and the files of every version that is still read load with the same contents.
        let links = |db: &Db| {
            let mut l: Vec<(u32, Vec<u32>)> = db.volumes[0].links.iter().map(|(r, ids)| (r, ids.to_vec())).collect();
            l.sort();
            l
        };
        assert_eq!(links(&db), vec![(7, vec![3]), (9, vec![4, 5, 6, 10]), (11, vec![8])]);
        // (earlier builds began their files with other letters)
        let earlier = b"OLDDB\0\0\x02";
        for (version, marker) in [(4, MAGIC), (4, earlier), (3, earlier), (2, earlier)] {
            std::fs::write(&p, reference_bytes(&db, version, marker)).unwrap();
            let l = load(&p).unwrap();
            assert_eq!(l.len(), db.len());
            assert!((0..db.len() as u32).all(|i| l.name_bytes(i) == db.name_bytes(i)));
            assert!(l.parent == db.parent && l.meta == db.meta && l.mtime == db.mtime && l.by_name == db.by_name);
            assert!(l.volumes[0].frn == db.volumes[0].frn);
            assert_eq!(links(&l), links(&db));
            assert_eq!(l.volumes[0].journal_id, if version == 4 { 5 } else { 0 });
        }
        // A file that starts with something else is not an index, whatever follows.
        assert!(is_marker(MAGIC) && is_marker(earlier));
        for other in [b"anydb\0\0\x02", b"ANY01\0\0\x02", b"ANYDB\0\0\x03", b"\0\0\0\0\0\0\0\x02"] {
            assert!(!is_marker(other), "{other:?}");
        }
        std::fs::write(&p, reference_bytes(&db, VERSION, b"anydb\0\0\x02")).unwrap();
        assert!(load(&p).is_err());
        // Damage inside a large array, or a file cut short there, is still caught.
        let mut bytes = reference.clone();
        bytes[3_000_000] ^= 1;
        std::fs::write(&p, &bytes).unwrap();
        assert!(load(&p).is_err());
        std::fs::write(&p, &reference[..reference.len() - 6_000_000]).unwrap();
        assert!(load(&p).is_err());
        std::fs::write(&p, &reference[..2_000_000]).unwrap();
        assert!(load(&p).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_repairs_uncommitted_state() {
        let mut db = Db::new();
        let v = db.add_volume(VolKind::Folder, r"C:\r");
        let root = db.volume(v).unwrap().root;
        let a = db.add_child(root, "aaa", 1, 0, 0);
        let b = db.add_child(root, "bbb", 1, 0, 0);
        db.commit();
        // Uncommitted changes, as an older build could have saved them:
        db.add_child(root, "ccc", 1, 0, 0); // not in by_name yet
        db.rename(a, "zzz"); // RESORT pending
        db.delete(b); // still in by_name
        let dir = std::env::temp_dir().join(format!("any_test_repair_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("t.db");
        save(&db, &p).unwrap();
        let l = load(&p).unwrap();
        let names: Vec<&str> = l.by_name.iter().map(|&i| l.name(i)).collect();
        assert_eq!(names, vec![r"C:\r", "ccc", "zzz"]);
        assert_eq!(l.tombstones, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
