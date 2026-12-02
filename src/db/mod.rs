//! The in-memory file index.
//!
//! Layout is struct-of-arrays so a search touches as little memory as possible:
//!
//! * `names`    – one arena of UTF-8 names, each prefixed by a 1-2 byte length varint
//! * `name_off` – u32 offset of each entry's name in the arena
//! * `parent`   – u32 id of the parent directory (`NONE` for volume roots)
//! * `meta`     – u64: size (48 bits) << 16 | flags (16 bits)
//! * `mtime`    – u32 unix seconds of the last modification
//! * `by_name`  – all live ids ordered by case-insensitive name, so results come out
//!   presorted and "sort by name" is free.
//!
//! That is ~20 bytes per entry plus the name itself (typically 15-25 bytes in UTF-8).
//! NTFS volumes additionally keep a `frn` table (MFT record -> id, 4 bytes per record, in
//! pages; stretches of free records take no room).
//!
//! Ids are stable between compactions. Compaction (triggered when many entries were deleted)
//! renumbers ids in name order, which also makes the search scan almost perfectly sequential;
//! it bumps `epoch` so holders of old ids know to refresh.

pub mod persist;

use crate::util::{cmp_fold, eq_fold, fold_prefix_key, hash_child};
use hashbrown::HashTable;
use rayon::prelude::*;
use std::cmp::Ordering;
use std::sync::Arc;

pub const NONE: u32 = u32::MAX;
pub const MAX_SIZE: u64 = (1u64 << 48) - 1;

/// Entry flags (low 16 bits of `meta`).
pub mod f {
    pub const DIR: u16 = 1 << 0;
    pub const HIDDEN: u16 = 1 << 1;
    pub const SYSTEM: u16 = 1 << 2;
    pub const READONLY: u16 = 1 << 3;
    pub const ARCHIVE: u16 = 1 << 4;
    pub const REPARSE: u16 = 1 << 5;
    pub const COMPRESSED: u16 = 1 << 6;
    pub const ENCRYPTED: u16 = 1 << 7;
    pub const OFFLINE: u16 = 1 << 8;
    pub const TEMPORARY: u16 = 1 << 9;
    /// Name is pure ASCII (enables fast paths).
    pub const ASCII: u16 = 1 << 10;
    /// Volume / folder root.
    pub const ROOT: u16 = 1 << 11;
    /// Tombstone.
    pub const DELETED: u16 = 1 << 12;
    /// Name changed since the last commit; must be re-sorted.
    pub const RESORT: u16 = 1 << 13;
    /// Directory completely listed by a first scan that hasn't finished yet (lets an
    /// interrupted scan resume instead of starting over). Saved with the index.
    pub const LISTED: u16 = 1 << 14;
    /// Attribute bits that come from the file system.
    pub const ATTRS: u16 = DIR | HIDDEN | SYSTEM | READONLY | ARCHIVE | REPARSE | COMPRESSED | ENCRYPTED | OFFLINE | TEMPORARY;
    /// Bits owned by the database itself.
    pub const INTERNAL: u16 = ASCII | ROOT | DELETED | RESORT | LISTED;
}

/// Convert Win32 FILE_ATTRIBUTE_* to entry flags.
pub fn flags_from_attrs(a: u32) -> u16 {
    let mut fl = 0;
    if a & 0x10 != 0 {
        fl |= f::DIR;
    }
    if a & 0x2 != 0 {
        fl |= f::HIDDEN;
    }
    if a & 0x4 != 0 {
        fl |= f::SYSTEM;
    }
    if a & 0x1 != 0 {
        fl |= f::READONLY;
    }
    if a & 0x20 != 0 {
        fl |= f::ARCHIVE;
    }
    if a & 0x400 != 0 {
        fl |= f::REPARSE;
    }
    if a & 0x800 != 0 {
        fl |= f::COMPRESSED;
    }
    if a & 0x4000 != 0 {
        fl |= f::ENCRYPTED;
    }
    if a & 0x1000 != 0 {
        fl |= f::OFFLINE;
    }
    if a & 0x100 != 0 {
        fl |= f::TEMPORARY;
    }
    fl
}

#[inline]
fn pack(size: u64, flags: u16) -> u64 {
    (size.min(MAX_SIZE) << 16) | flags as u64
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum VolKind {
    Ntfs = 1,
    Folder = 2,
}

pub struct Volume {
    /// Stable id (not an index into `volumes`).
    pub id: u32,
    pub kind: VolKind,
    /// "C:" for NTFS volumes, the normalized folder path for folder roots.
    pub path: String,
    pub root: u32,
    pub serial: u32,
    pub journal_id: u64,
    pub next_usn: i64,
    /// NTFS: MFT record number -> entry id of its first name.
    pub frn: RecTable,
    /// NTFS: additional hard links (record -> ids).
    pub links: Links,
    pub last_scan: u64,
    /// The initial index of this volume has completed.
    pub complete: bool,
    /// Runtime only: currently reachable.
    pub online: bool,
}

impl Volume {
    fn new(id: u32, kind: VolKind, path: String, root: u32) -> Self {
        Volume { id, kind, path, root, serial: 0, journal_id: 0, next_usn: 0, frn: RecTable::default(), links: Links::default(), last_scan: 0, complete: false, online: true }
    }
}

/// Records per page of a `RecTable`.
const REC_PAGE: usize = 64;
static NO_PAGE: [u32; REC_PAGE] = [NONE; REC_PAGE];

/// NTFS: MFT record number -> entry id of the record's first name (`NONE`: no entry).
///
/// Used like the `Vec<u32>` it replaces, but kept in pages of 64 records, and a page without
/// any id isn't stored: the MFT of a system in use has long stretches of free records (over
/// a third of the pages on the machine this was measured on), which cost 4 bytes per record
/// in a plain vector.
#[derive(Default, Clone, Debug)]
pub struct RecTable {
    len: usize,
    /// Page number -> its place in `pool`, `NONE` while the page holds no id.
    page: Vec<u32>,
    pool: Vec<[u32; REC_PAGE]>,
}

impl RecTable {
    /// Number of records covered (ids and `NONE`s alike), as `Vec::len`.
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub fn get(&self, rec: usize) -> Option<&u32> {
        if rec >= self.len {
            return None;
        }
        Some(match self.page[rec / REC_PAGE] {
            NONE => &NONE,
            p => &self.pool[p as usize][rec % REC_PAGE],
        })
    }

    /// The slot of a record, to be written. Its page is stored from now on (until
    /// `shrink_to_fit` or a compaction finds it without ids again).
    pub fn get_mut(&mut self, rec: usize) -> Option<&mut u32> {
        if rec >= self.len {
            return None;
        }
        let p = &mut self.page[rec / REC_PAGE];
        if *p == NONE {
            if self.pool.len() == self.pool.capacity() {
                // In small steps: doubling would hand back what leaving out pages saves.
                self.pool.reserve_exact((self.pool.len() / 32).max(64));
            }
            *p = self.pool.len() as u32;
            self.pool.push(NO_PAGE);
        }
        Some(&mut self.pool[*p as usize][rec % REC_PAGE])
    }

    /// Set the number of records covered; new ones get `value`.
    pub fn resize(&mut self, len: usize, value: u32) {
        let old = self.len;
        if len < old {
            let mut v = self.to_vec();
            v.truncate(len);
            *self = v.into();
            return;
        }
        let pages = len.div_ceil(REC_PAGE);
        let more = pages - self.page.len();
        reserve_gently(&mut self.page, more);
        self.page.resize(pages, NONE);
        self.len = len;
        if value != NONE {
            for rec in old..len {
                self[rec] = value;
            }
        }
    }

    /// The table page by page, in order: 64 slots each (the last may be shorter), all `NONE`
    /// for a page that isn't stored.
    pub fn pages(&self) -> impl Iterator<Item = &[u32]> {
        self.page.iter().enumerate().map(|(i, &p)| {
            let page = if p == NONE { &NO_PAGE } else { &self.pool[p as usize] };
            &page[..REC_PAGE.min(self.len - i * REC_PAGE)]
        })
    }

    /// Every record's slot in order, as a vector's `iter` (`NONE` where there is no id).
    pub fn iter(&self) -> impl Iterator<Item = &u32> {
        self.pages().flatten()
    }

    /// The slots that are stored, in no particular order: every id is in one of them; the
    /// slots of pages without ids are left out.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut u32> {
        self.pool.iter_mut().flatten()
    }

    /// Does `f` hold for every id in the table?
    pub fn all_ids(&self, f: impl Fn(u32) -> bool + Sync) -> bool {
        self.pool.par_iter().all(|page| page.iter().all(|&x| x == NONE || f(x)))
    }

    /// Rewrite every id (on all cores); `f` returns NONE to drop one. Pages left without an
    /// id are released.
    pub fn remap(&mut self, f: impl Fn(u32) -> u32 + Sync) {
        self.pool.par_iter_mut().for_each(|page| {
            for x in page.iter_mut().filter(|x| **x != NONE) {
                *x = f(*x);
            }
        });
        self.shrink_to_fit();
    }

    /// Release the pages that hold no id any more, and excess capacity.
    pub fn shrink_to_fit(&mut self) {
        if self.pool.contains(&NO_PAGE) {
            let mut pool = Vec::with_capacity(self.pool.iter().filter(|page| **page != NO_PAGE).count());
            for p in self.page.iter_mut().filter(|p| **p != NONE) {
                let page = self.pool[*p as usize];
                *p = if page == NO_PAGE { NONE } else { pool.len() as u32 };
                if page != NO_PAGE {
                    pool.push(page);
                }
            }
            self.pool = pool;
        }
        self.pool.shrink_to_fit();
        self.page.shrink_to_fit();
    }

    /// The table as the plain vector it stands for.
    pub fn to_vec(&self) -> Vec<u32> {
        let mut v = Vec::with_capacity(self.len);
        self.pages().for_each(|page| v.extend_from_slice(page));
        v
    }

    /// Heap bytes.
    pub fn mem_bytes(&self) -> usize {
        4 * self.page.capacity() + 4 * REC_PAGE * self.pool.capacity()
    }

    /// Room for `records` more, even if every page of them has to be stored (untouched
    /// memory; `shrink_to_fit` gives back what wasn't needed). Without it a table read piece
    /// by piece would be copied over and over as it grows.
    pub fn reserve(&mut self, records: usize) {
        let pages = (self.len + records).div_ceil(REC_PAGE) - self.page.len();
        self.page.reserve_exact(pages);
        self.pool.reserve_exact(pages);
    }

    /// Append records from their slots in order (a piece of any length): how a saved table
    /// is read without holding it as one vector first.
    pub fn extend_from_slice(&mut self, mut slots: &[u32]) {
        let mut rec = self.len;
        self.resize(rec + slots.len(), NONE);
        while !slots.is_empty() {
            let (at, n) = (rec % REC_PAGE, (REC_PAGE - rec % REC_PAGE).min(slots.len()));
            if let Some(&id) = slots[..n].iter().find(|&&x| x != NONE) {
                self[rec] = id; // stores the page
                let p = self.page[rec / REC_PAGE] as usize;
                self.pool[p][at..at + n].copy_from_slice(&slots[..n]);
            }
            rec += n;
            slots = &slots[n..];
        }
    }
}

impl std::ops::Index<usize> for RecTable {
    type Output = u32;
    #[inline]
    fn index(&self, rec: usize) -> &u32 {
        self.get(rec).expect("record number out of range")
    }
}

impl std::ops::IndexMut<usize> for RecTable {
    fn index_mut(&mut self, rec: usize) -> &mut u32 {
        self.get_mut(rec).expect("record number out of range")
    }
}

impl From<Vec<u32>> for RecTable {
    fn from(v: Vec<u32>) -> RecTable {
        let stored = v.chunks(REC_PAGE).filter(|c| c.iter().any(|&x| x != NONE)).count();
        let mut t = RecTable { len: 0, page: Vec::with_capacity(v.len().div_ceil(REC_PAGE)), pool: Vec::with_capacity(stored) };
        t.extend_from_slice(&v);
        t
    }
}

impl PartialEq for RecTable {
    fn eq(&self, other: &RecTable) -> bool {
        self.len == other.len && self.pages().eq(other.pages())
    }
}

/// NTFS hard links: MFT record -> the entry ids of its names beyond the first.
///
/// Windows' component store alone has hundreds of thousands of hard-linked files, nearly all
/// with exactly one extra name. Those are kept inline (`rec -> id`, about 12 bytes each). The
/// records with more names keep theirs in one shared list (`rec -> start, length`: about 18
/// bytes each plus 4 per id) instead of a vector each (about 80 bytes each: map slot, vector
/// header, heap block).
#[derive(Default, Clone, Debug)]
pub struct Links {
    one: hashbrown::HashMap<u32, u32>,
    /// Record -> (start, length) of its ids in `pool`.
    many: hashbrown::HashMap<u32, (u32, u32)>,
    pool: Vec<u32>,
    /// Entries of `pool` that no record refers to any more.
    dead: usize,
}

impl Links {
    /// The extra ids of a record (empty if it has a single name).
    pub fn get(&self, rec: u32) -> &[u32] {
        if let Some(x) = self.one.get(&rec) {
            std::slice::from_ref(x)
        } else if let Some(&(start, len)) = self.many.get(&rec) {
            &self.pool[start as usize..start as usize + len as usize]
        } else {
            &[]
        }
    }

    /// Replace the extra ids of a record.
    pub fn set(&mut self, rec: u32, ids: &[u32]) {
        self.remove(rec);
        match ids.len() {
            0 => {}
            1 => {
                self.one.insert(rec, ids[0]);
            }
            n => {
                let start = self.pool.len();
                if start + n > u32::MAX as usize {
                    return; // 4G listed ids: cannot happen (each is an entry of the index)
                }
                self.pool.extend_from_slice(ids);
                self.many.insert(rec, (start as u32, n as u32));
            }
        }
    }

    pub fn push(&mut self, rec: u32, id: u32) {
        if let Some(x) = self.one.remove(&rec) {
            self.set(rec, &[x, id]);
        } else if let Some(run) = self.many.get_mut(&rec) {
            let (s, l) = (run.0 as usize, run.1 as usize);
            if self.pool.len() + l + 1 > u32::MAX as usize {
                return;
            }
            if s + l != self.pool.len() {
                // Only the last list can grow in place (a build adds a record's names in a
                // row, so that is the usual case): move this one to the end.
                self.pool.extend_from_within(s..s + l);
                self.dead += l;
                run.0 = (self.pool.len() - l) as u32;
            }
            self.pool.push(id);
            run.1 += 1;
            self.collect_garbage();
        } else {
            self.one.insert(rec, id);
        }
    }

    pub fn remove(&mut self, rec: u32) {
        self.one.remove(&rec);
        if let Some((start, len)) = self.many.remove(&rec) {
            if start as usize + len as usize == self.pool.len() {
                self.pool.truncate(start as usize);
            } else {
                self.dead += len as usize;
                self.collect_garbage();
            }
        }
    }

    /// Rewrite the shared list without its unreferenced entries once they are most of it.
    fn collect_garbage(&mut self) {
        if self.dead >= 1024 && self.dead >= self.pool.len() / 2 {
            self.rewrite_pool();
        }
    }

    fn rewrite_pool(&mut self) {
        let mut pool = Vec::with_capacity(self.many.values().map(|&(_, len)| len as usize).sum());
        for (start, len) in self.many.values_mut() {
            let at = pool.len() as u32;
            pool.extend_from_slice(&self.pool[*start as usize..*start as usize + *len as usize]);
            *start = at;
        }
        self.pool = pool;
        self.dead = 0;
    }

    /// From `record, count, ids...` groups (the saved form), with every table at its final
    /// size: growing them a record at a time leaves a trail of freed blocks in the heap.
    pub(crate) fn from_groups(groups: &[u32]) -> Links {
        let each = |f: &mut dyn FnMut(u32, &[u32])| {
            let mut i = 0;
            while i + 2 <= groups.len() {
                let end = (i + 2 + groups[i + 1] as usize).min(groups.len());
                f(groups[i], &groups[i + 2..end]);
                i = end;
            }
        };
        let (mut ones, mut lists, mut listed) = (0, 0, 0);
        each(&mut |_, ids| match ids.len() {
            0 => {}
            1 => ones += 1,
            n => {
                lists += 1;
                listed += n;
            }
        });
        let mut l = Links { one: hashbrown::HashMap::with_capacity(ones), many: hashbrown::HashMap::with_capacity(lists), pool: Vec::with_capacity(listed), dead: 0 };
        each(&mut |rec, ids| l.set(rec, ids));
        l
    }

    /// Number of records with extra names.
    pub fn len(&self) -> usize {
        self.one.len() + self.many.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn clear(&mut self) {
        *self = Default::default();
    }

    pub fn iter(&self) -> impl Iterator<Item = (u32, &[u32])> {
        let listed = self.many.iter().map(|(r, &(start, len))| (*r, &self.pool[start as usize..start as usize + len as usize]));
        self.one.iter().map(|(r, x)| (*r, std::slice::from_ref(x))).chain(listed)
    }

    /// Rewrite every id; `f` returns NONE to drop one.
    pub fn remap(&mut self, f: impl Fn(u32) -> u32) {
        self.one.retain(|_, x| {
            *x = f(*x);
            *x != NONE
        });
        let old = std::mem::take(&mut self.pool);
        let mut pool = Vec::with_capacity(old.len().saturating_sub(self.dead));
        let mut single = Vec::new();
        self.many.retain(|&rec, (start, len)| {
            let at = pool.len();
            pool.extend(old[*start as usize..*start as usize + *len as usize].iter().map(|&i| f(i)).filter(|&i| i != NONE));
            match pool.len() - at {
                0 => false,
                1 => {
                    single.push((rec, pool[at]));
                    pool.truncate(at);
                    false
                }
                n => {
                    (*start, *len) = (at as u32, n as u32);
                    true
                }
            }
        });
        self.one.extend(single);
        self.pool = pool;
        self.dead = 0;
        // Give room back when most of the records went (a volume emptied by exclusions).
        if self.one.capacity() > 2 * self.one.len() + 16 || self.many.capacity() > 2 * self.many.len() + 16 || self.pool.capacity() > 2 * self.pool.len() + 16 {
            self.shrink_to_fit();
        }
    }

    /// Release excess capacity.
    pub fn shrink_to_fit(&mut self) {
        self.one.shrink_to_fit();
        self.many.shrink_to_fit();
        if self.dead > 0 {
            self.rewrite_pool();
        }
        self.pool.shrink_to_fit();
    }

    /// Heap bytes.
    pub fn mem_bytes(&self) -> usize {
        // A bucket is the (key, value) plus one control byte.
        hash_buckets(self.one.capacity()) * (8 + 1) + hash_buckets(self.many.capacity()) * (12 + 1) + 4 * self.pool.capacity()
    }
}

/// The buckets a hashbrown table of this `capacity()` has allocated: the capacity is 7/8 of
/// them (one less than them for tiny tables).
fn hash_buckets(capacity: usize) -> usize {
    match capacity {
        0 => 0,
        1..8 => capacity + 1,
        _ => capacity / 7 * 8,
    }
}

/// The child lookup of folder volumes: (parent id, folded name) -> entry id.
///
/// Sixteen hash tables instead of one, so that a rebuild can fill them on all cores. It is
/// rebuilt after every compaction (which renumbers the ids the hashes are made of), with the
/// index locked for writing: a single table took 77 ms for 1.5 M entries, whatever the number
/// of cores.
struct ChildTable {
    parts: Vec<HashTable<u32>>,
}

const CHILD_PARTS: usize = 16;
/// Entries hashed at a time while the table is built (8 bytes each, for that moment).
const CHILD_BLOCK: usize = 1 << 20;

impl ChildTable {
    /// The table a hash belongs to. From bits that the tables themselves don't use (they take
    /// the lowest bits for the bucket and the top seven for its tag), so that each table
    /// still sees all of both.
    #[inline]
    fn part(h: u64) -> usize {
        (h >> 40) as usize & (CHILD_PARTS - 1)
    }

    fn mem_bytes(&self) -> usize {
        self.parts.iter().map(|t| hash_buckets(t.capacity()) * 5).sum()
    }
}

pub struct Db {
    pub names: Vec<u8>,
    pub name_off: Vec<u32>,
    pub parent: Vec<u32>,
    pub meta: Vec<u64>,
    pub mtime: Vec<u32>,
    /// Date created / date accessed (unix seconds, 0 = unknown). Optional: an empty vector
    /// when that date isn't indexed, so it costs no memory unless enabled.
    pub ctime: Vec<u32>,
    pub atime: Vec<u32>,
    pub has_ctime: bool,
    pub has_atime: bool,
    pub by_name: Vec<u32>,
    pub volumes: Vec<Volume>,
    pub tombstones: usize,
    pub garbage: usize,
    /// Bumped on every committed change.
    pub generation: u64,
    /// Bumped when ids are renumbered (compaction / volume removal).
    pub epoch: u64,
    /// While > 0 compaction is postponed (a scan holds ids across lock releases).
    pub no_compact: u32,
    /// Maintain folder sizes incrementally on every change.
    pub track_folder_sizes: bool,
    pending: Vec<u32>,
    /// Entries added since the last compaction (compaction shares their repeated names).
    added_since_compact: usize,
    need_filter: bool,
    /// Some live entry may have lost its chain to a root since the last orphan sweep (a folder
    /// was deleted, an entry was attached under a dead folder or into a cycle). Starts true:
    /// bulk builds and loads write `parent` directly.
    sweep_due: bool,
    /// Nothing has been added, renamed or deleted since the last compaction, so another would
    /// change nothing (false for a loaded index: it may predate name sharing).
    compacted: bool,
    children: Option<ChildTable>,
    children_junk: usize,
    next_vol_id: u32,
    path_rank: parking_lot::Mutex<Option<(u64, Arc<Vec<u32>>)>>,
}

impl Default for Db {
    fn default() -> Self {
        Self::new()
    }
}

#[inline]
fn name_at<'a>(names: &'a [u8], name_off: &[u32], id: u32) -> &'a [u8] {
    let off = name_off[id as usize] as usize;
    let b0 = names[off] as usize;
    if b0 < 0x80 {
        &names[off + 1..off + 1 + b0]
    } else {
        let len = (b0 & 0x7f) | ((names[off + 1] as usize) << 7);
        &names[off + 2..off + 2 + len]
    }
}

#[inline]
fn encoded_len(names: &[u8], off: usize) -> usize {
    let b0 = names[off] as usize;
    if b0 < 0x80 {
        1 + b0
    } else {
        2 + ((b0 & 0x7f) | ((names[off + 1] as usize) << 7))
    }
}

/// Grow a vector in ~6% steps instead of doubling, so a huge index doesn't carry up to 2x
/// slack after a handful of incremental additions.
#[inline]
fn reserve_gently<T>(v: &mut Vec<T>, extra: usize) {
    if v.capacity() - v.len() < extra {
        let step = (v.len() / 16).max(4096).max(extra);
        v.reserve_exact(step);
    }
}

/// Is a compaction worth its cost (tens of milliseconds, and every id changes)? When an
/// eighth of the entries are deleted ones (each still takes its 24 bytes and its name; at a
/// quarter, the old rule, an index with files coming and going was 17% larger on average
/// than a compacted one, at an eighth 11%), when a third of the name storage is unused, or
/// when a quarter of the entries are new (their names aren't shared yet).
fn compaction_due(entries: usize, tombstones: usize, garbage: usize, name_bytes: usize, added: usize) -> bool {
    tombstones > 100_000usize.max(entries / 8) || (garbage > (32 << 20) && garbage > name_bytes / 3) || added > 250_000usize.max(entries / 4)
}

/// `resolve_path`: up to this many entries with the wanted name are each compared with the
/// path; more are matched by their parent id against the folder found first.
const SHORT_RUN: usize = 16;

pub struct MemStats {
    pub entries: usize,
    pub live: usize,
    pub names_bytes: usize,
    pub total_bytes: usize,
}

impl Db {
    pub fn new() -> Self {
        Db {
            names: Vec::new(),
            name_off: Vec::new(),
            parent: Vec::new(),
            meta: Vec::new(),
            mtime: Vec::new(),
            ctime: Vec::new(),
            atime: Vec::new(),
            has_ctime: false,
            has_atime: false,
            by_name: Vec::new(),
            volumes: Vec::new(),
            tombstones: 0,
            garbage: 0,
            generation: 1,
            epoch: 1,
            no_compact: 0,
            track_folder_sizes: true,
            pending: Vec::new(),
            need_filter: false,
            sweep_due: true,
            compacted: false,
            added_since_compact: 0,
            children: None,
            children_junk: 0,
            next_vol_id: 1,
            path_rank: parking_lot::Mutex::new(None),
        }
    }

    // ------------------------------------------------------------------ accessors

    #[inline]
    pub fn len(&self) -> usize {
        self.parent.len()
    }
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.parent.is_empty()
    }
    pub fn live(&self) -> usize {
        self.len() - self.tombstones
    }
    #[inline]
    pub fn name_bytes(&self, id: u32) -> &[u8] {
        name_at(&self.names, &self.name_off, id)
    }
    /// Name as &str (checked; invalid UTF-8 can only come from a corrupt file).
    #[inline]
    pub fn name(&self, id: u32) -> &str {
        std::str::from_utf8(self.name_bytes(id)).unwrap_or("\u{FFFD}")
    }
    #[inline]
    pub fn flags(&self, id: u32) -> u16 {
        self.meta[id as usize] as u16
    }
    #[inline]
    pub fn size(&self, id: u32) -> u64 {
        self.meta[id as usize] >> 16
    }
    #[inline]
    pub fn is_dir(&self, id: u32) -> bool {
        self.flags(id) & f::DIR != 0
    }
    #[inline]
    pub fn is_live(&self, id: u32) -> bool {
        (id as usize) < self.len() && self.flags(id) & f::DELETED == 0
    }
    #[inline]
    pub fn mtime(&self, id: u32) -> u32 {
        self.mtime[id as usize]
    }
    #[inline]
    pub fn parent(&self, id: u32) -> u32 {
        self.parent[id as usize]
    }
    /// Date created (0 = unknown or not indexed).
    #[inline]
    pub fn ctime(&self, id: u32) -> u32 {
        if self.has_ctime {
            self.ctime[id as usize]
        } else {
            0
        }
    }
    /// Date accessed (0 = unknown or not indexed).
    #[inline]
    pub fn atime(&self, id: u32) -> u32 {
        if self.has_atime {
            self.atime[id as usize]
        } else {
            0
        }
    }

    /// Turn the date created / date accessed columns on or off. Returns true when a column was
    /// newly turned on: its values are 0 until the entries are indexed again.
    pub fn set_time_columns(&mut self, ctime: bool, atime: bool) -> bool {
        let n = self.len();
        let mut added = false;
        for (on, has, v) in [(ctime, &mut self.has_ctime, &mut self.ctime), (atime, &mut self.has_atime, &mut self.atime)] {
            if on && !*has {
                *v = vec![0; n];
                added = true;
            } else if !on && *has {
                *v = Vec::new();
            }
            *has = on;
        }
        added
    }

    /// Reserve exact room for `entries` more entries and `name_bytes` more name bytes.
    pub fn reserve_exact(&mut self, entries: usize, name_bytes: usize) {
        self.names.reserve_exact(name_bytes);
        self.name_off.reserve_exact(entries);
        self.parent.reserve_exact(entries);
        self.meta.reserve_exact(entries);
        self.mtime.reserve_exact(entries);
        self.pending.reserve_exact(entries);
        if self.has_ctime {
            self.ctime.reserve_exact(entries);
        }
        if self.has_atime {
            self.atime.reserve_exact(entries);
        }
    }

    /// Set date created / accessed (ignored for columns that aren't indexed).
    #[inline]
    pub fn set_extra_times(&mut self, id: u32, ctime: u32, atime: u32) {
        if self.has_ctime {
            self.ctime[id as usize] = ctime;
        }
        if self.has_atime {
            self.atime[id as usize] = atime;
        }
    }

    pub fn mem_stats(&self) -> MemStats {
        let total = self.names.capacity()
            + 4 * self.name_off.capacity()
            + 4 * self.parent.capacity()
            + 8 * self.meta.capacity()
            + 4 * self.mtime.capacity()
            + 4 * self.ctime.capacity()
            + 4 * self.atime.capacity()
            + 4 * self.by_name.capacity()
            + self.volumes.iter().map(|v| v.frn.mem_bytes() + v.links.mem_bytes()).sum::<usize>()
            + self.children.as_ref().map(|t| t.mem_bytes()).unwrap_or(0);
        MemStats { entries: self.len(), live: self.live(), names_bytes: self.names.len(), total_bytes: total }
    }

    /// Full path of an entry ("C:\dir\file.txt").
    pub fn path_into(&self, id: u32, out: &mut String) {
        let mut chain = Vec::with_capacity(32);
        self.path_into_with(id, out, &mut chain);
    }

    pub fn path_into_with(&self, id: u32, out: &mut String, chain: &mut Vec<u32>) {
        out.clear();
        chain.clear();
        let mut cur = id;
        while cur != NONE && (cur as usize) < self.len() && chain.len() < 16384 {
            chain.push(cur);
            if self.flags(cur) & f::ROOT != 0 {
                break;
            }
            cur = self.parent[cur as usize];
        }
        // The names are joined as bytes and checked as UTF-8 once, not name by name.
        let mut buf = std::mem::take(out).into_bytes();
        for (i, &c) in chain.iter().rev().enumerate() {
            if i > 0 {
                buf.push(b'\\');
            }
            buf.extend_from_slice(self.name_bytes(c));
        }
        match String::from_utf8(buf) {
            Ok(s) => *out = s,
            // A name that isn't UTF-8 (a damaged index): each such name shows as U+FFFD.
            Err(_) => {
                for (i, &c) in chain.iter().rev().enumerate() {
                    if i > 0 {
                        out.push('\\');
                    }
                    out.push_str(self.name(c));
                }
            }
        }
    }

    pub fn path(&self, id: u32) -> String {
        let mut s = String::new();
        self.path_into(id, &mut s);
        s
    }

    /// Path of the folder containing `id` (empty for roots).
    pub fn parent_path_into(&self, id: u32, out: &mut String) {
        out.clear();
        if self.flags(id) & f::ROOT != 0 {
            return;
        }
        let p = self.parent(id);
        if p != NONE {
            self.path_into(p, out);
        }
    }

    /// Depth (root = 0).
    pub fn depth(&self, id: u32) -> u32 {
        let mut d = 0;
        let mut cur = id;
        while cur != NONE && self.flags(cur) & f::ROOT == 0 && d < 16384 {
            cur = self.parent(cur);
            d += 1;
        }
        d
    }

    pub fn cmp_ids(&self, a: u32, b: u32) -> Ordering {
        let (na, nb) = (self.name_bytes(a), self.name_bytes(b));
        cmp_fold(na, nb).then_with(|| na.cmp(nb)).then_with(|| a.cmp(&b))
    }

    // ------------------------------------------------------------------ mutation

    fn push_name(&mut self, name: &[u8]) -> Option<u32> {
        let mut len = name.len().min(16383);
        while len < name.len() && len > 0 && (name[len] & 0xC0) == 0x80 {
            len -= 1;
        }
        let off = self.names.len();
        if off + len + 2 >= u32::MAX as usize {
            return None;
        }
        reserve_gently(&mut self.names, len + 2);
        if len < 0x80 {
            self.names.push(len as u8);
        } else {
            self.names.push(0x80 | (len & 0x7f) as u8);
            self.names.push((len >> 7) as u8);
        }
        self.names.extend_from_slice(&name[..len]);
        Some(off as u32)
    }

    /// Add an entry. Returns `NONE` only if the index is full (4 GB of names / 4G entries).
    pub fn add(&mut self, parent: u32, name: &str, size: u64, flags: u16, mtime: u32) -> u32 {
        if self.len() >= (NONE - 1) as usize {
            return NONE;
        }
        let Some(off) = self.push_name(name.as_bytes()) else { return NONE };
        self.push_entry(parent, off, name.is_ascii(), size, flags, mtime)
    }

    /// Add an entry whose name is already in the name storage, at `name_off`.
    pub fn add_stored(&mut self, parent: u32, name_off: u32, size: u64, flags: u16, mtime: u32) -> u32 {
        if self.len() >= (NONE - 1) as usize {
            return NONE;
        }
        let ascii = name_at(&self.names, std::slice::from_ref(&name_off), 0).is_ascii();
        self.push_entry(parent, name_off, ascii, size, flags, mtime)
    }

    fn push_entry(&mut self, parent: u32, off: u32, ascii: bool, size: u64, flags: u16, mtime: u32) -> u32 {
        let id = self.parent.len() as u32;
        let mut fl = flags & !(f::ASCII | f::DELETED | f::RESORT);
        if ascii {
            fl |= f::ASCII;
        }
        let size = if fl & f::DIR != 0 { 0 } else { size.min(MAX_SIZE) };
        reserve_gently(&mut self.name_off, 1);
        reserve_gently(&mut self.parent, 1);
        reserve_gently(&mut self.meta, 1);
        reserve_gently(&mut self.mtime, 1);
        self.name_off.push(off);
        self.parent.push(parent);
        self.meta.push(pack(size, fl));
        self.mtime.push(mtime);
        self.added_since_compact += 1;
        self.compacted = false;
        if self.has_ctime {
            reserve_gently(&mut self.ctime, 1);
            self.ctime.push(0);
        }
        if self.has_atime {
            reserve_gently(&mut self.atime, 1);
            self.atime.push(0);
        }
        self.pending.push(id);
        if fl & f::ROOT == 0 && !self.is_live(parent) {
            self.sweep_due = true;
        }
        if self.track_folder_sizes && size > 0 {
            self.adjust_ancestors(parent, size as i64);
        }
        id
    }

    /// Add an entry belonging to a folder volume (keeps the child lookup table current).
    pub fn add_child(&mut self, parent: u32, name: &str, size: u64, flags: u16, mtime: u32) -> u32 {
        let id = self.add(parent, name, size, flags, mtime);
        if id != NONE {
            self.children_insert(id);
        }
        id
    }

    fn adjust_ancestors(&mut self, mut cur: u32, delta: i64) {
        let mut guard = 0;
        while cur != NONE && (cur as usize) < self.meta.len() && guard < 16384 {
            let m = self.meta[cur as usize];
            let size = m >> 16;
            let ns = if delta >= 0 { size.saturating_add(delta as u64).min(MAX_SIZE) } else { size.saturating_sub(delta.unsigned_abs()) };
            self.meta[cur as usize] = (ns << 16) | (m & 0xFFFF);
            if (m as u16) & f::ROOT != 0 {
                break;
            }
            cur = self.parent[cur as usize];
            guard += 1;
        }
    }

    pub fn rename(&mut self, id: u32, name: &str) {
        if self.name_bytes(id) == name.as_bytes() {
            return;
        }
        let old = encoded_len(&self.names, self.name_off[id as usize] as usize);
        if let Some(off) = self.push_name(name.as_bytes()) {
            self.garbage += old;
            self.name_off[id as usize] = off;
            let m = &mut self.meta[id as usize];
            *m &= !(f::ASCII as u64);
            if name.is_ascii() {
                *m |= f::ASCII as u64;
            }
            *m |= f::RESORT as u64;
            self.need_filter = true;
            self.pending.push(id);
            self.compacted = false;
        }
    }

    pub fn set_parent(&mut self, id: u32, parent: u32) {
        let old = self.parent[id as usize];
        if old == parent {
            return;
        }
        if self.track_folder_sizes {
            let s = self.size(id) as i64;
            if s > 0 {
                self.adjust_ancestors(old, -s);
                self.adjust_ancestors(parent, s);
            }
        }
        self.parent[id as usize] = parent;
        if !self.chain_ok(parent, id) {
            self.sweep_due = true; // moved under a dead folder, or into its own subtree
        }
    }

    /// Does the chain from `start` reach a live root without passing through `avoid`?
    fn chain_ok(&self, start: u32, avoid: u32) -> bool {
        let mut cur = start;
        for _ in 0..16384 {
            if cur == avoid || !self.is_live(cur) {
                return false;
            }
            if self.flags(cur) & f::ROOT != 0 {
                return true;
            }
            cur = self.parent[cur as usize];
        }
        false
    }

    /// Rename and/or move an entry of a folder volume, keeping the lookup table valid.
    pub fn move_child(&mut self, id: u32, parent: u32, name: &str) {
        self.set_parent(id, parent);
        self.rename(id, name);
        // The old (parent, name) slot stays behind as junk; lookups verify current values.
        self.children_junk += 1;
        self.children_insert(id);
    }

    /// Update size/attributes/mtime. Directory sizes are owned by the database (folder size
    /// accounting), so `size` is ignored for directories.
    pub fn set_meta(&mut self, id: u32, size: u64, attr_flags: u16, mtime: u32) {
        let i = id as usize;
        let m = self.meta[i];
        let old_fl = m as u16;
        let new_fl = (old_fl & f::INTERNAL) | (attr_flags & f::ATTRS);
        let old_size = m >> 16;
        let was_dir = old_fl & f::DIR != 0;
        let is_dir = new_fl & f::DIR != 0;
        let new_size = if is_dir {
            if was_dir {
                old_size
            } else {
                0
            }
        } else {
            size.min(MAX_SIZE)
        };
        if self.track_folder_sizes && new_size != old_size && !(was_dir && is_dir) {
            let p = self.parent[i];
            let d = new_size as i64 - old_size as i64;
            self.adjust_ancestors(p, d);
        }
        if was_dir && !is_dir {
            self.sweep_due = true; // its children may be left behind once it goes
        }
        self.meta[i] = pack(new_size, new_fl);
        self.mtime[i] = mtime;
    }

    /// Tombstone a single entry (children are not touched; see `delete_orphans`).
    pub fn delete(&mut self, id: u32) {
        let i = id as usize;
        let m = self.meta[i];
        if (m as u16) & f::DELETED != 0 {
            return;
        }
        if self.track_folder_sizes && (m as u16) & f::DIR == 0 {
            let s = (m >> 16) as i64;
            if s > 0 {
                self.adjust_ancestors(self.parent[i], -s);
            }
        }
        self.garbage += encoded_len(&self.names, self.name_off[i] as usize);
        self.meta[i] = m | f::DELETED as u64;
        self.tombstones += 1;
        self.need_filter = true;
        self.compacted = false;
        if (m as u16) & f::DIR != 0 {
            self.sweep_due = true;
        }
    }

    /// Delete every live entry whose ancestor chain is broken (deleted parent, missing root).
    /// Cheap when nothing can have been orphaned since the last sweep (e.g. only files were
    /// deleted), so callers may call it after every batch of changes.
    pub fn delete_orphans(&mut self) -> usize {
        if !self.sweep_due {
            return 0;
        }
        self.sweep_orphans()
    }

    /// The full O(n) pass of `delete_orphans`, whether or not a sweep is due.
    fn sweep_orphans(&mut self) -> usize {
        let n = self.len();
        // 0 = unknown, 1 = alive, 2 = dead, 3 = on stack
        let mut state = vec![0u8; n];
        let mut stack: Vec<u32> = Vec::new();
        let mut killed = Vec::new();
        for start in 0..n {
            if state[start] != 0 {
                continue;
            }
            let mut cur = start as u32;
            let verdict;
            loop {
                let c = cur as usize;
                match state[c] {
                    1 => {
                        verdict = 1;
                        break;
                    }
                    2 | 3 => {
                        verdict = 2;
                        break;
                    }
                    _ => {}
                }
                let fl = self.meta[c] as u16;
                if fl & f::DELETED != 0 {
                    state[c] = 2;
                    verdict = 2;
                    break;
                }
                if fl & f::ROOT != 0 {
                    state[c] = 1;
                    verdict = 1;
                    break;
                }
                state[c] = 3;
                stack.push(cur);
                let p = self.parent[c];
                if p == NONE || p as usize >= n {
                    verdict = 2;
                    break;
                }
                cur = p;
            }
            for &s in &stack {
                state[s as usize] = verdict;
                if verdict == 2 {
                    killed.push(s);
                }
            }
            stack.clear();
        }
        // Delete files before directories so folder-size accounting walks intact chains.
        killed.sort_by_key(|&id| self.is_dir(id));
        for &id in &killed {
            self.delete(id);
        }
        // One pass finds every orphan (deleting the orphaned folders above set the flag again).
        self.sweep_due = false;
        killed.len()
    }

    /// Apply pending additions/renames/deletions to `by_name`. Cheap when nothing changed.
    pub fn commit(&mut self) -> bool {
        let changed = self.commit_inner();
        if changed {
            self.maybe_compact();
        }
        changed
    }

    fn commit_inner(&mut self) -> bool {
        if self.pending.is_empty() && !self.need_filter {
            return false;
        }
        if self.need_filter {
            let meta = &self.meta;
            self.by_name.retain(|&id| (meta[id as usize] as u16) & (f::DELETED | f::RESORT) == 0);
            self.need_filter = false;
        }
        let mut pend = std::mem::take(&mut self.pending);
        if !pend.is_empty() {
            pend.sort_unstable();
            pend.dedup();
            pend.retain(|&id| (self.meta[id as usize] as u16) & f::DELETED == 0);
            for &id in &pend {
                self.meta[id as usize] &= !(f::RESORT as u64);
            }
            self.sort_ids(&mut pend);
            let mut by = std::mem::take(&mut self.by_name);
            self.merge_sorted(&mut by, &pend);
            self.by_name = by;
        }
        self.generation += 1;
        // The folder ranks of the old generation are of no use any more (6 MB on a big index
        // that would otherwise stay until the next sort by path).
        *self.path_rank.get_mut() = None;
        true
    }

    /// Sort ids by name using a 64-bit folded prefix key for cache-friendly comparisons.
    pub fn sort_ids(&self, ids: &mut [u32]) {
        if ids.len() < 20_000 {
            ids.sort_unstable_by(|&a, &b| self.cmp_ids(a, b));
            return;
        }
        let mut keyed: Vec<(u64, u32)> = ids.par_iter().map(|&id| (fold_prefix_key(self.name_bytes(id)), id)).collect();
        keyed.par_sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| self.cmp_ids(a.1, b.1)));
        ids.par_iter_mut().zip(keyed.par_iter()).for_each(|(d, s)| *d = s.1);
    }

    /// Merge sorted `src` into sorted `dst` in place.
    fn merge_sorted(&self, dst: &mut Vec<u32>, src: &[u32]) {
        if src.is_empty() {
            return;
        }
        let n = dst.len();
        let m = src.len();
        if n == 0 {
            dst.extend_from_slice(src);
            return;
        }
        // Where each new id goes (how many old ones sort before it). Finding that is all the
        // name comparing there is, so a large batch is cut into pieces done on all cores: a
        // piece starts from the place of its last id, found by binary search.
        const PIECE: usize = 256;
        let mut pos = vec![0u32; m];
        if m < 4 * PIECE {
            self.merge_places(dst, src, &mut pos);
        } else {
            pos.par_chunks_mut(PIECE).zip(src.par_chunks(PIECE)).for_each(|(pos, src)| {
                let last = src[src.len() - 1];
                let end = dst.partition_point(|&x| self.cmp_ids(x, last) != Ordering::Greater);
                self.merge_places(&dst[..end], src, pos);
            });
        }
        reserve_gently(dst, m);
        dst.resize(n + m, 0);
        let mut i = n; // dst[..i] = unmerged old part
        let mut k = n + m; // write cursor (exclusive)
        for j in (0..m).rev() {
            // Move the whole block that sorts after src[j], then place it.
            let p = pos[j] as usize;
            let cnt = i - p;
            dst.copy_within(p..i, k - cnt);
            k -= cnt;
            i = p;
            k -= 1;
            dst[k] = src[j];
        }
    }

    /// For each id of sorted `src`: the number of ids in sorted `dst` that sort before it.
    fn merge_places(&self, dst: &[u32], src: &[u32], pos: &mut [u32]) {
        let mut i = dst.len();
        for j in (0..src.len()).rev() {
            let s = src[j];
            // Gallop back from the previous insertion point (1, 2, 4… entries), then binary
            // search the last step: O(log gap) comparisons near recently touched names, where
            // a binary search over all of dst[..i] or a linear merge compares far more.
            let mut bound = 1usize;
            while bound <= i && self.cmp_ids(dst[i - bound], s) == Ordering::Greater {
                bound *= 2;
            }
            let lo = if bound <= i { i - bound + 1 } else { 0 };
            let hi = i - bound / 2; // dst[hi..i] are all greater than s
            i = lo + dst[lo..hi].partition_point(|&x| self.cmp_ids(x, s) != Ordering::Greater);
            pos[j] = i as u32;
        }
    }

    fn maybe_compact(&mut self) {
        if self.no_compact > 0 {
            return;
        }
        if compaction_due(self.len(), self.tombstones, self.garbage, self.names.len(), self.added_since_compact) {
            self.compact();
        }
    }

    /// End of a scan that blocked compaction: compact now if it is due (e.g. after indexing
    /// a large share, which shares its repeated names).
    pub fn release_no_compact(&mut self) {
        self.no_compact = self.no_compact.saturating_sub(1);
        if self.no_compact == 0 {
            self.commit_inner();
            self.maybe_compact();
        }
    }

    /// Bytes that compaction would save by sharing identical names that are still stored
    /// separately (e.g. an index saved by an older version).
    pub fn unshared_name_bytes(&self) -> usize {
        self.by_name
            .par_windows(2)
            .map(|w| {
                let (a, b) = (self.name_off[w[0] as usize], self.name_off[w[1] as usize]);
                if a != b && self.name_bytes(w[0]) == self.name_bytes(w[1]) {
                    encoded_len(&self.names, b as usize)
                } else {
                    0
                }
            })
            .sum()
    }

    /// Drop tombstones and renumber ids in name order (ids change: `epoch` is bumped).
    ///
    /// Every array is rebuilt one at a time and the old one freed before the next, so the peak
    /// is the index plus one more copy of the (shared) names; the passes run on all cores.
    pub fn compact(&mut self) {
        // Already compact (e.g. a fresh build compacted by its own commit): ids stay as they are.
        if self.compacted && !self.sweep_due {
            return;
        }
        // Unconditional: remapping relies on every live entry having a live parent.
        self.sweep_orphans();
        self.commit_inner();
        let mut order = std::mem::take(&mut self.by_name);
        // Everything that holds ids first, so the old -> new table can go before the names
        // (the largest array) are copied.
        {
            let mut remap = vec![NONE; self.len()];
            for (i, &old) in order.iter().enumerate() {
                remap[old as usize] = i as u32;
            }
            let rm = |x: u32| remap.get(x as usize).copied().unwrap_or(NONE);
            let parent = &self.parent;
            let new_parent: Vec<u32> = order.par_iter().map(|&old| rm(parent[old as usize])).collect();
            self.parent = new_parent;
            for v in &mut self.volumes {
                v.root = rm(v.root);
                v.frn.remap(rm);
                v.links.remap(rm);
            }
            // Volumes whose root vanished are dropped.
            self.volumes.retain(|v| v.root != NONE);
        }
        {
            let meta = &self.meta;
            let new_meta: Vec<u64> = order.par_iter().map(|&old| meta[old as usize]).collect();
            self.meta = new_meta;
        }
        for (has, v) in [(true, &mut self.mtime), (self.has_ctime, &mut self.ctime), (self.has_atime, &mut self.atime)] {
            if has {
                let t: Vec<u32> = order.par_iter().map(|&old| v[old as usize]).collect();
                *v = t;
            }
        }
        {
            let name_off = &self.name_off;
            let in_order: Vec<u32> = order.par_iter().map(|&old| name_off[old as usize]).collect();
            self.name_off = in_order;
        }
        self.share_names();
        // The sorted list is now 0, 1, 2…: written over the old one.
        order.par_iter_mut().enumerate().for_each(|(i, x)| *x = i as u32);
        order.shrink_to_fit();
        self.by_name = order;
        self.children = None;
        self.children_junk = 0;
        self.added_since_compact = 0;
        self.tombstones = 0;
        self.garbage = 0;
        self.compacted = true;
        self.epoch += 1;
        self.generation += 1;
        *self.path_rank.get_mut() = None;
    }

    /// Rewrite the name storage in entry order with each distinct name stored once (on a
    /// Windows system drive two thirds of the name bytes are repeats: thousands of "en-US",
    /// "Assets", "*.dll.mui"…). Entries with equal names must be neighbours, as they are when
    /// the ids are in name order.
    fn share_names(&mut self) {
        const CHUNK: usize = 16 * 1024;
        let cnt = self.name_off.len();
        let old = std::mem::take(&mut self.names);
        // Pass 1: which entries start a new name, and the bytes each chunk of entries needs, so
        // the new storage is allocated at its exact size.
        let mut starts = vec![0u8; cnt];
        let offs = &self.name_off;
        let sizes: Vec<usize> = starts
            .par_chunks_mut(CHUNK)
            .enumerate()
            .map(|(c, st)| {
                let base = c * CHUNK;
                let mut prev = if base > 0 {
                    let po = offs[base - 1] as usize;
                    Some((po, encoded_len(&old, po)))
                } else {
                    None
                };
                let mut bytes = 0;
                for (j, s) in st.iter_mut().enumerate() {
                    let off = offs[base + j] as usize;
                    let l = encoded_len(&old, off);
                    let same = prev.is_some_and(|(po, pl)| po == off || (pl == l && old[po..po + pl] == old[off..off + l]));
                    if !same {
                        *s = 1;
                        bytes += l;
                    }
                    prev = Some((off, l));
                }
                bytes
            })
            .collect();
        let mut names = vec![0u8; sizes.iter().sum()];
        // Pass 2: copy each distinct name and point its entries at the copy. Entries at the
        // start of a chunk that repeat the name before the chunk are left for pass 3.
        let mut parts = Vec::with_capacity(sizes.len());
        let (mut rest, mut base) = (names.as_mut_slice(), 0usize);
        for &sz in &sizes {
            let (part, tail) = rest.split_at_mut(sz);
            parts.push((part, base));
            rest = tail;
            base += sz;
        }
        self.name_off.par_chunks_mut(CHUNK).zip(starts.par_chunks(CHUNK)).zip(parts).for_each(|((offs, st), (out, base))| {
            let mut w = 0usize;
            let mut cur = NONE; // never a real offset (see `push_name`)
            for (o, &s) in offs.iter_mut().zip(st) {
                if s != 0 {
                    let off = *o as usize;
                    let l = encoded_len(&old, off);
                    out[w..w + l].copy_from_slice(&old[off..off + l]);
                    cur = (base + w) as u32;
                    w += l;
                }
                *o = cur;
            }
        });
        // Pass 3: a run of equal names that crosses a chunk boundary (in order, since a long
        // run crosses several).
        for start in (CHUNK..cnt).step_by(CHUNK) {
            let prev = self.name_off[start - 1];
            for o in self.name_off[start..].iter_mut().take_while(|o| **o == NONE) {
                *o = prev;
            }
        }
        self.names = names;
    }

    /// Release excess capacity (after a big bulk operation).
    pub fn shrink(&mut self) {
        self.names.shrink_to_fit();
        self.name_off.shrink_to_fit();
        self.parent.shrink_to_fit();
        self.meta.shrink_to_fit();
        self.mtime.shrink_to_fit();
        self.ctime.shrink_to_fit();
        self.atime.shrink_to_fit();
        self.by_name.shrink_to_fit();
        self.pending.shrink_to_fit();
        for v in &mut self.volumes {
            v.frn.shrink_to_fit();
            v.links.shrink_to_fit();
        }
    }

    // ------------------------------------------------------------------ volumes

    pub fn add_volume(&mut self, kind: VolKind, path: &str) -> u32 {
        let root = self.add(NONE, path, 0, f::DIR | f::ROOT, 0);
        let id = self.next_vol_id;
        self.next_vol_id += 1;
        self.volumes.push(Volume::new(id, kind, path.to_string(), root));
        self.children = None; // membership changed
        id
    }

    pub fn volume(&self, id: u32) -> Option<&Volume> {
        self.volumes.iter().find(|v| v.id == id)
    }
    pub fn volume_mut(&mut self, id: u32) -> Option<&mut Volume> {
        self.volumes.iter_mut().find(|v| v.id == id)
    }
    pub fn volume_by_path(&self, path: &str) -> Option<&Volume> {
        self.volumes.iter().find(|v| v.path.eq_ignore_ascii_case(path))
    }

    /// Per entry: index into `volumes` of the volume it belongs to, or u16::MAX.
    pub fn membership(&self) -> Vec<u16> {
        const UNKNOWN: u16 = 0xFFFE;
        const NOVOL: u16 = 0xFFFF;
        const BUSY: u16 = 0xFFFD;
        let n = self.len();
        let mut st = vec![UNKNOWN; n];
        for (vi, v) in self.volumes.iter().enumerate() {
            if (v.root as usize) < n {
                st[v.root as usize] = vi as u16;
            }
        }
        let mut stack = Vec::new();
        for start in 0..n {
            if st[start] != UNKNOWN {
                continue;
            }
            let mut cur = start as u32;
            let verdict;
            loop {
                let c = cur as usize;
                let s = st[c];
                if s == BUSY {
                    verdict = NOVOL;
                    break;
                }
                if s != UNKNOWN {
                    verdict = s;
                    break;
                }
                st[c] = BUSY;
                stack.push(cur);
                let p = self.parent[c];
                if p == NONE || p as usize >= n {
                    verdict = NOVOL;
                    break;
                }
                cur = p;
            }
            for &s in &stack {
                st[s as usize] = verdict;
            }
            stack.clear();
        }
        st
    }

    pub fn remove_volume(&mut self, vol_id: u32) {
        let Some(vi) = self.volumes.iter().position(|v| v.id == vol_id) else { return };
        let mem = self.membership();
        for id in 0..self.len() as u32 {
            if mem[id as usize] == vi as u16 {
                self.delete(id);
            }
        }
        self.volumes.remove(vi);
        self.children = None;
        self.commit();
    }

    /// Move everything from a freshly built database (one volume) into this one.
    /// `replace` names an existing volume whose entries are dropped in the same step.
    pub fn absorb(&mut self, mut other: Db, replace: Option<u32>) -> u32 {
        other.commit_inner();
        // Replacing the only volume (re-reading a single drive) keeps nothing either. Ids all
        // change, which is fine while no scan holds any (the same rule as for compaction).
        let only = replace.is_some_and(|old| self.no_compact == 0 && self.volumes.len() == 1 && self.volumes[0].id == old);
        if only || (self.is_empty() && self.volumes.is_empty()) {
            // Nothing to merge with (first index): take the other's arrays as they are instead
            // of copying them, which would briefly hold the whole index twice.
            let (want_c, want_a) = (self.has_ctime, self.has_atime);
            let (no_compact, generation, epoch, mut next_vol_id) = (self.no_compact, self.generation, self.epoch, self.next_vol_id);
            *self = other;
            self.set_time_columns(want_c, want_a);
            self.no_compact = no_compact;
            self.generation = self.generation.max(generation) + 1;
            self.epoch = self.epoch.max(epoch) + 1;
            *self.path_rank.get_mut() = None;
            self.children = None;
            let mut keep_id = if only { replace } else { None };
            let mut last = 0;
            for v in self.volumes.iter_mut() {
                v.id = match keep_id.take() {
                    Some(k) => k,
                    None => {
                        next_vol_id += 1;
                        next_vol_id - 1
                    }
                };
                last = v.id;
            }
            self.next_vol_id = next_vol_id;
            self.maybe_compact();
            return last;
        }
        let mut keep_id = None;
        if let Some(old) = replace {
            if let Some(vi) = self.volumes.iter().position(|v| v.id == old) {
                let mem = self.membership();
                for id in 0..self.len() as u32 {
                    if mem[id as usize] == vi as u16 {
                        self.delete(id);
                    }
                }
                self.volumes.remove(vi);
                keep_id = Some(old);
            }
        }
        self.commit_inner();
        let base = self.len() as u32;
        let name_base = self.names.len() as u32;
        self.names.reserve_exact(other.names.len());
        self.names.extend_from_slice(&other.names);
        drop(std::mem::take(&mut other.names));
        self.name_off.reserve_exact(other.name_off.len());
        self.name_off.extend(other.name_off.iter().map(|&o| o + name_base));
        drop(std::mem::take(&mut other.name_off));
        self.parent.reserve_exact(other.parent.len());
        self.parent.extend(other.parent.iter().map(|&p| if p == NONE { NONE } else { p + base }));
        drop(std::mem::take(&mut other.parent));
        self.meta.reserve_exact(other.meta.len());
        self.meta.extend_from_slice(&other.meta);
        drop(std::mem::take(&mut other.meta));
        let added = other.mtime.len();
        self.mtime.reserve_exact(added);
        self.mtime.extend_from_slice(&other.mtime);
        drop(std::mem::take(&mut other.mtime));
        // Dates the other side didn't collect are unknown (0).
        for (has, v, ohas, ov) in
            [(self.has_ctime, &mut self.ctime, other.has_ctime, std::mem::take(&mut other.ctime)), (self.has_atime, &mut self.atime, other.has_atime, std::mem::take(&mut other.atime))]
        {
            if has {
                v.reserve_exact(added);
                if ohas && ov.len() == added {
                    v.extend_from_slice(&ov);
                } else {
                    v.resize(v.len() + added, 0);
                }
            }
        }
        self.tombstones += other.tombstones;
        self.garbage += other.garbage;
        self.sweep_due |= other.sweep_due;
        self.compacted = false;
        let mut add = std::mem::take(&mut other.by_name);
        add.iter_mut().for_each(|i| *i += base);
        let mut by = std::mem::take(&mut self.by_name);
        if by.is_empty() {
            by = add;
        } else {
            self.merge_sorted(&mut by, &add); // both sides sorted
        }
        self.by_name = by;
        let mut last = 0;
        for mut v in other.volumes.drain(..) {
            v.root += base;
            v.frn.remap(|x| x + base);
            v.links.remap(|x| x + base);
            v.id = match keep_id.take() {
                Some(k) => k,
                None => {
                    let id = self.next_vol_id;
                    self.next_vol_id += 1;
                    id
                }
            };
            last = v.id;
            self.volumes.push(v);
        }
        self.next_vol_id = self.next_vol_id.max(last + 1);
        self.children = None;
        self.generation += 1;
        *self.path_rank.get_mut() = None;
        self.maybe_compact();
        last
    }

    /// Recompute all folder sizes from scratch (after bulk builds).
    pub fn recompute_folder_sizes(&mut self) {
        if !self.sum_folder_sizes() {
            self.recompute_folder_sizes_plain();
        }
    }

    /// `recompute_folder_sizes` on all cores, for an index in good order: every file's and
    /// folder's parent is a live folder (or none), and no chain of folders is a loop or deeper
    /// than the plain way follows. False when it isn't so: the plain way must then run.
    ///
    /// The plain way adds every file's size to each of its ancestors: 10 random memory accesses
    /// a file in a tree 10 folders deep, on one thread (47 ms for 1.6 M entries fresh from an
    /// MFT, a third of what finishing a first index took on 32 threads). Here every file is
    /// added to its own folder only, on all cores, and then every folder to its parent,
    /// deepest folders first.
    fn sum_folder_sizes(&mut self) -> bool {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
        const DEEPEST: u32 = 16384;
        let n = self.len();
        // The flags aside for the moment (2 bytes an entry), so that a folder's whole word can
        // count: a sum beyond the largest size is cut to it at the end, which gives what the
        // plain way gets by cutting along the way.
        let flags: Vec<u16> = self.meta.par_iter().map(|&m| m as u16).collect();
        self.meta.par_iter_mut().zip(flags.par_iter()).for_each(|(m, &fl)| {
            if fl & f::DIR != 0 {
                *m = 0;
            }
        });
        // The same array as counters that several threads may add to (same layout: the
        // conversion keeps the allocation).
        let sums: Vec<AtomicU64> = std::mem::take(&mut self.meta).into_iter().map(AtomicU64::new).collect();
        let parent = &self.parent;
        let bad = AtomicBool::new(false);
        let live_dir = |id: u32| flags[id as usize] & (f::DIR | f::DELETED) == f::DIR;
        let add = |to: u32, size: u64| {
            let counter = &sums[to as usize];
            let mut seen = counter.load(Relaxed);
            while let Err(now) = counter.compare_exchange_weak(seen, seen.saturating_add(size), Relaxed, Relaxed) {
                seen = now;
            }
        };
        // Every file to its folder. Files of one folder often follow each other (always in a
        // fresh index, which is in the order of the MFT), and such a run is added at once:
        // fewer additions, and fewer threads after the same counter. In at most 8 pieces: with
        // more threads they mostly wait for each other's counters (9 ms on 32 threads against
        // 5 to 8 ms on 8, measured).
        (0..n)
            .into_par_iter()
            .with_min_len((n / 8).max(4096))
            .fold(
                || (NONE, 0u64),
                |(to, sum), i| {
                    let fl = flags[i];
                    if fl & f::DELETED != 0 {
                        return (to, sum);
                    }
                    let p = parent[i];
                    let has_parent = p != NONE && (p as usize) < n;
                    if fl & f::DIR != 0 {
                        // (what is above a root is never followed)
                        if fl & f::ROOT == 0 && has_parent && !live_dir(p) {
                            bad.store(true, Relaxed);
                        }
                        return (to, sum);
                    }
                    // (a file's word is its own: nothing is added to it in an index in good order)
                    let size = sums[i].load(Relaxed) >> 16;
                    if size == 0 || !has_parent {
                        return (to, sum);
                    }
                    if !live_dir(p) {
                        bad.store(true, Relaxed);
                        return (to, sum);
                    }
                    if p == to {
                        return (to, sum.saturating_add(size));
                    }
                    if sum > 0 {
                        add(to, sum);
                    }
                    (p, size)
                },
            )
            .for_each(|(to, sum)| {
                if sum > 0 {
                    add(to, sum);
                }
            });
        // The folders, each with the number of folders above it.
        let mut dirs: Vec<(u32, u32)> = (0..n as u32)
            .into_par_iter()
            .filter(|&id| live_dir(id))
            .map(|id| {
                let (mut cur, mut depth) = (id, 0u32);
                loop {
                    if flags[cur as usize] & f::ROOT != 0 {
                        break;
                    }
                    let p = parent[cur as usize];
                    if p == NONE || p as usize >= n {
                        break;
                    }
                    depth += 1;
                    if depth >= DEEPEST {
                        bad.store(true, Relaxed); // a loop, or deeper than the plain way goes
                        break;
                    }
                    cur = p;
                }
                (depth, id)
            })
            .collect();
        let mut meta: Vec<u64> = sums.into_iter().map(AtomicU64::into_inner).collect();
        let good = !bad.into_inner();
        if good {
            // Deepest first: a folder's own sum is complete before it is added to its parent.
            dirs.par_sort_unstable_by(|a, b| b.0.cmp(&a.0));
            for &(depth, id) in &dirs {
                let sum = meta[id as usize];
                if depth > 0 && sum > 0 {
                    // (depth > 0: it is no root and has a parent)
                    let p = parent[id as usize] as usize;
                    meta[p] = meta[p].saturating_add(sum);
                }
            }
        }
        // The folders' words are sizes with flags again (also when the plain way takes over:
        // it needs the flags, and sets the sizes itself).
        meta.par_iter_mut().zip(flags.par_iter()).for_each(|(m, &fl)| {
            if fl & f::DIR != 0 {
                *m = pack(*m, fl);
            }
        });
        self.meta = meta;
        good
    }

    /// The plain way of `recompute_folder_sizes`: right for an index in any state.
    fn recompute_folder_sizes_plain(&mut self) {
        let n = self.len();
        for m in self.meta.iter_mut() {
            if (*m as u16) & f::DIR != 0 {
                *m &= 0xFFFF;
            }
        }
        for i in 0..n {
            let m = self.meta[i];
            let fl = m as u16;
            if fl & (f::DIR | f::DELETED) == 0 && (m >> 16) > 0 {
                let p = self.parent[i];
                self.adjust_ancestors(p, (m >> 16) as i64);
            }
        }
    }

    // ------------------------------------------------------------------ child lookup (folder volumes)

    fn children_insert(&mut self, id: u32) {
        let Db { children, names, name_off, parent, children_junk, .. } = self;
        if let Some(t) = children.as_mut() {
            let h = hash_child(parent[id as usize], name_at(names, name_off, id));
            t.parts[ChildTable::part(h)].insert_unique(h, id, |&x| hash_child(parent[x as usize], name_at(names, name_off, x)));
        } else {
            let _ = children_junk;
        }
    }

    /// Forget the child lookup table (rebuilt on next use), e.g. after a volume changed kind.
    pub fn invalidate_children(&mut self) {
        self.children = None;
    }

    pub fn ensure_children(&mut self) {
        if self.children.is_some() && self.children_junk < self.len() / 2 + 100_000 {
            return;
        }
        let mem = self.membership();
        let folder: Vec<bool> = self.volumes.iter().map(|v| v.kind == VolKind::Folder).collect();
        let n = self.len();
        let (names, name_off, parent, meta) = (&self.names, &self.name_off, &self.parent, &self.meta);
        let wanted = |i: usize| {
            let m = mem[i] as usize;
            m < folder.len() && folder[m] && (meta[i] as u16) & f::DELETED == 0
        };
        let hash = |id: u32| hash_child(parent[id as usize], name_at(names, name_off, id));
        let count = (0..n).into_par_iter().filter(|&i| wanted(i)).count();
        // Room for each table's share and what chance adds to it (five standard deviations),
        // so that none has to grow while it is filled. Nothing for an index without folder
        // volumes.
        let share = count.div_ceil(CHILD_PARTS);
        let room = if count == 0 { 0 } else { share + 5 * (share as f64).sqrt() as usize + 16 };
        let mut parts: Vec<HashTable<u32>> = (0..CHILD_PARTS).map(|_| HashTable::with_capacity(room)).collect();
        let mut hashes: Vec<u64> = Vec::new();
        for start in (0..n).step_by(CHILD_BLOCK) {
            let end = (start + CHILD_BLOCK).min(n);
            // Half the work is the hashes (every name is read and folded), the other half the
            // insertions (a cache miss each). The hashes of a block are made on all cores;
            // then every table takes its own entries from the block, all tables at once.
            (start..end).into_par_iter().map(|i| if wanted(i) { hash(i as u32) } else { 0 }).collect_into_vec(&mut hashes);
            let hashes = &hashes;
            parts.par_iter_mut().enumerate().for_each(|(p, t)| {
                for (k, &h) in hashes.iter().enumerate() {
                    // (an entry that isn't wanted has the hash 0, which is table 0's to refuse)
                    if ChildTable::part(h) == p && wanted(start + k) {
                        t.insert_unique(h, (start + k) as u32, |&x| hash(x));
                    }
                }
            });
        }
        self.children = Some(ChildTable { parts });
        self.children_junk = 0;
    }

    /// Find a live child of `parent` by (case-insensitive) name. Folder volumes only.
    pub fn find_child(&mut self, parent: u32, name: &str) -> Option<u32> {
        self.ensure_children();
        let h = hash_child(parent, name.as_bytes());
        let (names, name_off, par, meta) = (&self.names, &self.name_off, &self.parent, &self.meta);
        self.children.as_ref()?.parts[ChildTable::part(h)]
            .find(h, |&id| {
                let i = id as usize;
                i < par.len() && par[i] == parent && (meta[i] as u16) & f::DELETED == 0 && eq_fold(name_at(names, name_off, id), name.as_bytes())
            })
            .copied()
    }

    /// Resolve a relative path ("a\b\c") under a root id using the child table.
    pub fn resolve_under(&mut self, root: u32, rel: &str) -> Option<u32> {
        let mut cur = root;
        for comp in rel.split('\\').filter(|c| !c.is_empty()) {
            cur = self.find_child(cur, comp)?;
        }
        Some(cur)
    }

    /// Resolve an absolute path to an entry id (works for every volume kind): by the name of
    /// its last part in the sorted list, then by the folders above it.
    pub fn resolve_path(&self, path: &str) -> Option<u32> {
        self.resolve_normalized(crate::util::normalize_folder_path(path))
    }

    /// Like `resolve_path`, but spaces at the start or end of the path are part of the name.
    pub fn resolve_path_exact(&self, path: &str) -> Option<u32> {
        self.resolve_normalized(crate::util::normalize_path_exact(path))
    }

    fn resolve_normalized(&self, path: String) -> Option<u32> {
        if path.is_empty() {
            return None;
        }
        for v in &self.volumes {
            if eq_fold(v.path.as_bytes(), path.as_bytes()) && self.is_live(v.root) {
                return Some(v.root);
            }
        }
        let last = path.rsplit('\\').next()?;
        let (lb, path) = (last.as_bytes(), path.as_bytes());
        let at_path = |id: u32| self.is_live(id) && self.path_is(id, path);
        if self.need_filter {
            // Uncommitted renames leave the sorted list out of order until the next commit.
            let scanned: Vec<u32> = self.by_name.par_iter().copied().filter(|&id| eq_fold(self.name_bytes(id), lb)).collect();
            return scanned.into_iter().find(|&id| at_path(id));
        }
        // Names equal ignoring case are neighbours in name order: no need to scan them all
        // (this runs for every web request and `parent:` search).
        let run = self.name_run(lb);
        match path.len().checked_sub(lb.len() + 1) {
            // A common name ("src", "en-US": tens of thousands of candidates, each in another
            // folder): find the folder first, then its child among the candidates, instead
            // of comparing every candidate's parent names with the path.
            Some(sep) if run.len() > SHORT_RUN && self.pending.is_empty() => {
                let folders = self.entries_at(&path[..sep], 0);
                run.iter().copied().find(|&id| self.is_child_at(id, &folders, path))
            }
            _ => run.iter().copied().find(|&id| at_path(id)),
        }
    }

    /// The entries named `name` (ignoring case): a range of the sorted list, which must be in
    /// order (no uncommitted rename).
    fn name_run(&self, name: &[u8]) -> &[u32] {
        let lo = self.by_name.partition_point(|&id| cmp_fold(self.name_bytes(id), name) == Ordering::Less);
        let len = self.by_name[lo..].partition_point(|&id| cmp_fold(self.name_bytes(id), name) == Ordering::Equal);
        &self.by_name[lo..lo + len]
    }

    /// Every live entry whose full path is `path` (ignoring case; usually one), sorted by id.
    /// The sorted list must hold every live entry (nothing uncommitted).
    fn entries_at(&self, path: &[u8], depth: u32) -> Vec<u32> {
        // A root's name is its whole path.
        let mut out: Vec<u32> = self.name_run(path).iter().copied().filter(|&id| self.flags(id) & f::ROOT != 0 && self.is_live(id)).collect();
        if let Some(sep) = path.iter().rposition(|&b| b == b'\\') {
            let run = self.name_run(&path[sep + 1..]);
            if run.len() <= SHORT_RUN || depth >= 32 {
                out.extend(run.iter().copied().filter(|&id| self.flags(id) & f::ROOT == 0 && self.is_live(id) && self.path_is(id, path)));
            } else {
                let folders = self.entries_at(&path[..sep], depth + 1);
                out.extend(run.iter().copied().filter(|&id| self.is_child_at(id, &folders, path)));
            }
        }
        out.sort_unstable();
        out.dedup();
        out
    }

    /// `is_live(id) && path_is(id, path)` for an entry that has the name of the path's last
    /// part, given `folders`: every live entry at the path before that part (sorted).
    #[inline]
    fn is_child_at(&self, id: u32, folders: &[u32], path: &[u8]) -> bool {
        let p = self.parent[id as usize];
        if folders.binary_search(&p).is_ok() {
            return self.flags(id) & (f::ROOT | f::DELETED) == 0;
        }
        // Not in a folder at that path, unless the folder is a deleted one whose contents
        // haven't been swept yet (only then can a live entry have a dead parent).
        self.sweep_due && !self.is_live(p) && self.is_live(id) && self.path_is(id, path)
    }

    /// Is `path` the full path of `id` (ignoring case)? Compares names from the end, so a
    /// candidate in another folder fails at its parent without building its path.
    fn path_is(&self, id: u32, path: &[u8]) -> bool {
        let mut rest = path;
        let mut cur = id;
        for _ in 0..16384 {
            if cur as usize >= self.len() {
                return false;
            }
            let name = self.name_bytes(cur);
            if self.flags(cur) & f::ROOT != 0 {
                return eq_fold(name, rest); // a root's name is the whole volume path
            }
            let Some(sep) = rest.iter().rposition(|&b| b == b'\\') else { return false };
            if !eq_fold(&rest[sep + 1..], name) {
                return false;
            }
            rest = &rest[..sep];
            cur = self.parent[cur as usize];
        }
        false
    }

    // ------------------------------------------------------------------ path ordering

    /// Rank of every directory in path order (pre-order DFS, children by name).
    /// Cached until the next change.
    pub fn dir_path_rank(&self) -> Arc<Vec<u32>> {
        let mut g = self.path_rank.lock();
        if let Some((gen, r)) = g.as_ref() {
            if *gen == self.generation {
                return r.clone();
            }
        }
        let n = self.len();
        let meta = &self.meta;
        // The folders in name order: a quarter of the entries or less, so the passes below
        // run over this list instead of the whole sorted list.
        let mut dirs: Vec<u32> = Vec::with_capacity(n / 4 + 16);
        dirs.extend(self.by_name.iter().copied().filter(|&id| (meta[id as usize] as u16) & (f::DIR | f::ROOT) != 0));
        let folder_in = |id: u32| {
            let p = self.parent[id as usize];
            ((meta[id as usize] as u16) & f::DIR != 0 && p != NONE && (p as usize) < n).then_some(p as usize)
        };
        // kids: the folders grouped by parent, each group in name order (a counting sort).
        let mut start = vec![0u32; n + 1];
        for &id in &dirs {
            if let Some(p) = folder_in(id) {
                start[p + 1] += 1;
            }
        }
        for i in 0..n {
            start[i + 1] += start[i];
        }
        let mut kids = vec![0u32; start[n] as usize];
        for &id in &dirs {
            if let Some(p) = folder_in(id) {
                kids[start[p] as usize] = id;
                start[p] += 1;
            }
        }
        // Filling moved start[p] from the beginning of p's group to its end, which is where
        // the group of p + 1 begins: no second copy of the table is needed.
        let mut stack: Vec<u32> = dirs.iter().copied().filter(|&id| (meta[id as usize] as u16) & f::ROOT != 0).rev().collect();
        // The walk lists the folders in path order (over the list of folders, which is done
        // with), so the tables above can go before the ranks, as large as they, are allocated.
        let mut order = dirs;
        order.clear();
        let mut seen = vec![0u64; n / 64 + 1];
        while let Some(d) = stack.pop() {
            let i = d as usize;
            if seen[i / 64] & (1 << (i % 64)) != 0 {
                continue;
            }
            seen[i / 64] |= 1 << (i % 64);
            order.push(d);
            let (a, b) = (if i == 0 { 0 } else { start[i - 1] as usize }, start[i] as usize);
            for &k in kids[a..b].iter().rev() {
                stack.push(k);
            }
        }
        drop((start, kids, seen));
        let mut rank = vec![0u32; n];
        for (r, &d) in order.iter().enumerate() {
            rank[d as usize] = r as u32 + 1;
        }
        let arc = Arc::new(rank);
        *g = Some((self.generation, arc.clone()));
        arc
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names_sorted(db: &Db) -> Vec<String> {
        db.by_name.iter().map(|&i| db.name(i).to_string()).collect()
    }

    #[test]
    fn add_sort_rename_delete_compact() {
        let mut db = Db::new();
        let v = db.add_volume(VolKind::Folder, r"D:\data");
        let root = db.volume(v).unwrap().root;
        let a = db.add_child(root, "beta.txt", 100, 0, 1);
        let d = db.add_child(root, "Alpha", 0, f::DIR, 1);
        let c = db.add_child(d, "gamma.TXT", 50, 0, 1);
        db.commit();
        assert_eq!(names_sorted(&db), vec!["Alpha", "beta.txt", r"D:\data", "gamma.TXT"]);
        assert_eq!(db.path(c), r"D:\data\Alpha\gamma.TXT");
        assert_eq!(db.size(root), 150);
        assert_eq!(db.size(d), 50);
        db.rename(a, "zzz.txt");
        db.commit();
        assert_eq!(names_sorted(&db).last().unwrap(), "zzz.txt");
        assert_eq!(db.find_child(root, "ALPHA"), Some(d));
        db.move_child(c, root, "moved.txt");
        db.commit();
        assert_eq!(db.path(c), r"D:\data\moved.txt");
        assert_eq!(db.size(d), 0);
        assert_eq!(db.size(root), 150);
        db.delete(d);
        db.delete_orphans();
        db.commit();
        assert_eq!(db.live(), 3);
        db.compact();
        assert_eq!(db.len(), 3);
        assert_eq!(names_sorted(&db), vec![r"D:\data", "moved.txt", "zzz.txt"]);
        let r = db.volume(v).unwrap().root;
        assert_eq!(db.name(r), r"D:\data");
        let m = db.find_child(r, "MOVED.TXT").unwrap();
        assert_eq!(db.path(m), r"D:\data\moved.txt");
        assert_eq!(db.resolve_path(r"d:\DATA\zzz.txt").map(|i| db.name(i).to_string()), Some("zzz.txt".into()));
    }

    #[test]
    fn paths_are_joined_names() {
        let mut db = Db::new();
        let v = db.add_volume(VolKind::Folder, r"\\srv\share");
        let root = db.volume(v).unwrap().root;
        let d = db.add_child(root, "תיקייה", 0, f::DIR, 0);
        let e = db.add_child(d, "ünï ✓", 0, f::DIR, 0);
        let file = db.add_child(e, "a.txt", 1, 0, 0);
        db.commit();
        // The buffers are reused: whatever they held is replaced.
        let (mut out, mut chain) = (String::from("left over from the last call"), vec![9, 9, 9]);
        db.path_into_with(file, &mut out, &mut chain);
        assert_eq!(out, r"\\srv\share\תיקייה\ünï ✓\a.txt");
        assert_eq!(chain, vec![file, e, d, root]);
        db.path_into_with(root, &mut out, &mut chain);
        assert_eq!(out, r"\\srv\share");
        db.path_into(NONE, &mut out);
        assert_eq!(out, "");
        let mut parent = String::from("x");
        db.parent_path_into(file, &mut parent);
        assert_eq!(parent, r"\\srv\share\תיקייה\ünï ✓");
        // A name that isn't UTF-8 (only a damaged index file has one) shows as U+FFFD, as
        // `name` gives it; the other names of the path are kept.
        let at = db.name_off[e as usize] as usize + 1;
        db.names[at] = 0xFF;
        assert_eq!(db.path(file), "\\\\srv\\share\\תיקייה\\\u{FFFD}\\a.txt");
        assert_eq!(db.path(d), r"\\srv\share\תיקייה");
    }

    #[test]
    fn resolve_paths() {
        let mut db = Db::new();
        let v = db.add_volume(VolKind::Folder, r"\\srv\share");
        let root = db.volume(v).unwrap().root;
        // Many entries share the name being looked up; only the path tells them apart.
        let mut dirs = Vec::new();
        for i in 0..50 {
            let d = db.add_child(root, &format!("d{i:02}"), 0, f::DIR, 1);
            db.add_child(d, "Same.txt", 1, 0, 1);
            db.add_child(d, &format!("other{i}"), 1, 0, 1);
            dirs.push(d);
        }
        let heb = db.add_child(dirs[7], "תיקייה", 0, f::DIR, 1);
        let ecole = db.add_child(heb, "École.TXT", 1, 0, 1);
        let spaced = db.add_child(root, "trail ", 0, f::DIR, 1);
        db.commit();
        let r = |db: &Db, p: &str| db.resolve_path_exact(p);
        assert_eq!(r(&db, r"\\srv\share"), Some(root));
        assert_eq!(r(&db, r"\\SRV\Share\d07\same.TXT").map(|i| db.parent(i)), Some(dirs[7]));
        assert_eq!(r(&db, r"\\srv\share\d49\Same.txt").map(|i| db.parent(i)), Some(dirs[49]));
        assert_eq!(r(&db, r"\\srv\share\d07\תיקייה\école.txt"), Some(ecole));
        assert_eq!(r(&db, r"\\srv\share\trail "), Some(spaced));
        assert_eq!(r(&db, r"\\srv\share\trail"), None);
        assert_eq!(r(&db, r"\\srv\share\d50\Same.txt"), None);
        assert_eq!(r(&db, r"\\srv\share\d07\zzz"), None);
        // A rename not committed yet is still found under its new name.
        db.rename(ecole, "aaa.txt");
        assert_eq!(r(&db, r"\\srv\share\d07\תיקייה\AAA.txt"), Some(ecole));
        db.commit();
        assert_eq!(r(&db, r"\\srv\share\d07\תיקייה\AAA.txt"), Some(ecole));
        assert_eq!(r(&db, r"\\srv\share\d07\תיקייה\école.txt"), None);
    }

    #[test]
    fn orphans_and_absorb() {
        let mut db = Db::new();
        let v = db.add_volume(VolKind::Folder, r"C:\x");
        let root = db.volume(v).unwrap().root;
        let d1 = db.add_child(root, "d1", 0, f::DIR, 0);
        let d2 = db.add_child(d1, "d2", 0, f::DIR, 0);
        let _f = db.add_child(d2, "f", 10, 0, 0);
        db.commit();
        db.delete(d1);
        assert_eq!(db.delete_orphans(), 2);
        db.commit();
        assert_eq!(db.live(), 1);

        let mut other = Db::new();
        let ov = other.add_volume(VolKind::Ntfs, "E:");
        let oroot = other.volume(ov).unwrap().root;
        other.add(oroot, "b", 1, 0, 0);
        other.add(oroot, "a", 1, 0, 0);
        other.commit();
        let nv = db.absorb(other, None);
        assert_eq!(names_sorted(&db), vec!["a", "b", r"C:\x", "E:"]);
        let r = db.volume(nv).unwrap().root;
        assert_eq!(db.name(r), "E:");
        assert_eq!(db.size(r), 2);
        let mem = db.membership();
        assert_eq!(mem.iter().filter(|&&m| m == 1).count(), 3);
    }

    #[test]
    fn resolve_path_finds_every_same_named_entry() {
        let mut db = Db::new();
        let v = db.add_volume(VolKind::Folder, r"C:\r");
        let root = db.volume(v).unwrap().root;
        let mut same = Vec::new();
        for i in 0..20 {
            let d = db.add_child(root, &format!("d{i:02}"), 0, f::DIR, 0);
            for j in 0..50 {
                db.add_child(d, &format!("f{j:02}.txt"), 1, 0, 0);
            }
            // Equal ignoring case (and non-ASCII folding), stored with different cases.
            same.push((d, db.add_child(d, if i % 2 == 0 { "Same.txt" } else { "sAME.TXT" }, 1, 0, 0)));
            db.add_child(d, if i % 2 == 0 { "Ünï.txt" } else { "üNÏ.TXT" }, 1, 0, 0);
        }
        db.commit();
        for (i, &(_, id)) in same.iter().enumerate() {
            assert_eq!(db.resolve_path(&format!(r"c:\R\D{i:02}\same.txt")), Some(id));
        }
        assert_eq!(db.resolve_path(r"C:\r\d07\ÜNÏ.txt").map(|i| db.path(i)), Some(r"C:\r\d07\üNÏ.TXT".to_string()));
        assert_eq!(db.resolve_path(r"C:\r\d07\f49.txt").map(|i| db.path(i)), Some(r"C:\r\d07\f49.txt".to_string()));
        assert_eq!(db.resolve_path(r"C:\r\d07\nope.txt"), None);
        assert_eq!(db.resolve_path(r"C:\r\d99\same.txt"), None);
        assert_eq!(db.resolve_path(r"C:\R"), Some(root));
        // A folder whose name folds to a different byte length (Kelvin sign: 3 bytes, k: 1).
        let kd = db.add_child(root, "\u{212A}dir", 0, f::DIR, 0);
        let kf = db.add_child(kd, "x.txt", 1, 0, 0);
        db.commit();
        assert_eq!(db.resolve_path(r"C:\r\kDIR\X.txt"), Some(kf));
        assert_eq!(db.resolve_path(r"C:\r\kdi\X.txt"), None);
        // Uncommitted changes: a deleted entry isn't found, a renamed one is (by its new name).
        let (d3, s3) = same[3];
        db.delete(same[2].1);
        db.rename(s3, "zz.txt");
        assert_eq!(db.resolve_path(r"C:\r\d02\same.txt"), None);
        assert_eq!(db.resolve_path(r"C:\r\d03\ZZ.txt"), Some(s3));
        assert_eq!(db.resolve_path(r"C:\r\d04\same.txt"), Some(same[4].1));
        db.commit();
        assert_eq!(db.resolve_path(r"C:\r\d03\zz.txt"), Some(s3));
        assert_eq!(db.resolve_path(r"C:\r\d05\Same.txt"), Some(same[5].1));
        assert_eq!(db.parent(s3), d3);
    }

    /// `resolve_path_exact` as it was before folders were looked up first: every entry with
    /// the name of the last part, in name order, is compared with the path.
    fn resolve_reference(db: &Db, path: &str) -> Option<u32> {
        let path = crate::util::normalize_path_exact(path);
        if path.is_empty() {
            return None;
        }
        if let Some(v) = db.volumes.iter().find(|v| eq_fold(v.path.as_bytes(), path.as_bytes()) && db.is_live(v.root)) {
            return Some(v.root);
        }
        let last = path.rsplit('\\').next()?;
        db.by_name.iter().copied().filter(|&id| eq_fold(db.name_bytes(id), last.as_bytes())).find(|&id| db.is_live(id) && db.path_is(id, path.as_bytes()))
    }

    #[test]
    fn resolve_path_with_common_names_matches_the_plain_search() {
        let mut db = Db::new();
        let v = db.add_volume(VolKind::Folder, r"C:\r");
        let root = db.volume(v).unwrap().root;
        let share = db.add_volume(VolKind::Folder, r"\\srv\share");
        let share_root = db.volume(share).unwrap().root;
        // Names shared by far more entries than are compared one by one, on several levels
        // of the same path ("common\common\bin"), with case variants and non-ASCII names.
        let mut dirs = Vec::new();
        for i in 0..40 {
            let top = db.add_child(if i % 8 == 7 { share_root } else { root }, &format!("d{i:02}"), 0, f::DIR, 0);
            let c1 = db.add_child(top, if i % 2 == 0 { "common" } else { "Common" }, 0, f::DIR, 0);
            let c2 = db.add_child(c1, "common", 0, f::DIR, 0);
            let bin = db.add_child(c2, if i % 3 == 0 { "BIN" } else { "bin" }, 0, f::DIR, 0);
            db.add_child(bin, "x.txt", 1, 0, 0);
            db.add_child(bin, if i % 2 == 0 { "Ünï.txt" } else { "üNÏ.TXT" }, 1, 0, 0);
            db.add_child(c1, "x.txt", 1, 0, 0);
            db.add_child(top, &format!("only{i}"), 1, 0, 0);
            dirs.push((top, c1, c2, bin));
        }
        // Two folders whose paths differ only in case, with children of the same name: the
        // first in name order wins, as before.
        let (dup_a, dup_b) = (db.add_child(dirs[5].0, "Dup", 0, f::DIR, 0), db.add_child(dirs[5].0, "dup", 0, f::DIR, 0));
        for d in [dup_b, dup_a] {
            let c = db.add_child(d, "common", 0, f::DIR, 0);
            db.add_child(c, "x.txt", 1, 0, 0);
        }
        // A folder named like a volume, and a volume inside another one's tree.
        db.add_child(dirs[1].2, "C:", 0, f::DIR, 0);
        let inner = db.add_volume(VolKind::Folder, r"C:\r\d02\common");
        let inner_root = db.volume(inner).unwrap().root;
        db.add_child(inner_root, "x.txt", 1, 0, 0);
        db.add_child(inner_root, "common", 0, f::DIR, 0);
        db.commit();
        db.delete_orphans();

        let check = |db: &Db, what: &str| {
            let mut paths: Vec<String> = (0..db.len() as u32).map(|i| db.path(i)).collect();
            for p in paths.clone() {
                paths.push(p.to_uppercase());
                paths.push(p.to_lowercase());
                paths.push(format!(r"{p}\x.txt"));
                paths.push(format!(r"{p}\common"));
                paths.push(format!(r"{p}\common\common\bin\x.txt"));
                paths.push(p.replacen(r"\common", r"\commonn", 1));
                paths.push(p.replacen(r"\common", "", 1));
                paths.push(p.replacen(r"d0", "d1", 1));
                if let Some(cut) = p.rfind('\\') {
                    paths.push(format!(r"{}\nothing\{}", &p[..cut], &p[cut + 1..]));
                }
            }
            paths.extend(["", "x.txt", "common", r"common\x.txt", r"\\srv", r"C:", r"C:\x.txt", r"\x.txt"].map(String::from));
            let mut found = 0;
            for p in &paths {
                let got = db.resolve_path_exact(p);
                assert_eq!(got, resolve_reference(db, p), "{what}: {p}");
                found += got.is_some() as usize;
            }
            assert!(found > paths.len() / 8, "{what}: only {found} of {} paths exist", paths.len());
        };
        assert!(db.pending.is_empty() && !db.need_filter && !db.sweep_due);
        check(&db, "committed");
        assert_eq!(db.resolve_path(r"c:\R\D09\COMMON\common\Bin\X.TXT").map(|i| db.parent(i)), Some(dirs[9].3));
        assert_eq!(db.resolve_path(r"\\SRV\share\d15\common\COMMON\bin\ünï.txt").map(|i| db.parent(i)), Some(dirs[15].3));
        assert_eq!(db.resolve_path(r"C:\r\d02\common\x.txt").map(|i| db.parent(i)), Some(dirs[2].1));
        // A deleted folder whose contents aren't swept yet, and a new folder in its place.
        db.delete(dirs[3].1);
        let again = db.add_child(dirs[3].0, "common", 0, f::DIR, 0);
        db.add_child(again, "x.txt", 1, 0, 0);
        let c2 = db.add_child(again, "common", 0, f::DIR, 0);
        db.add_child(c2, "bin", 0, f::DIR, 0);
        db.commit();
        assert!(db.sweep_due && db.pending.is_empty() && !db.need_filter);
        check(&db, "unswept");
        // Additions that aren't in the sorted list yet, one of them the new home of a folder.
        let fresh = db.add_child(dirs[4].0, "fresh", 0, f::DIR, 0);
        db.set_parent(dirs[4].1, fresh);
        db.add_child(dirs[6].3, "common", 0, f::DIR, 0);
        assert!(!db.pending.is_empty());
        check(&db, "uncommitted additions");
        // An uncommitted rename: the list is out of order.
        db.rename(dirs[8].2, "bin");
        db.rename(dirs[10].3, "common");
        assert!(db.need_filter);
        check(&db, "uncommitted renames");
        db.commit();
        db.delete_orphans();
        db.commit();
        check(&db, "committed again");
        db.compact();
        check(&db, "compacted");
    }

    #[test]
    fn orphan_sweep_runs_only_when_due() {
        let mut db = Db::new();
        let v = db.add_volume(VolKind::Folder, r"C:\o");
        let root = db.volume(v).unwrap().root;
        let d = db.add_child(root, "d", 0, f::DIR, 0);
        let e = db.add_child(d, "e", 0, f::DIR, 0);
        let x = db.add_child(e, "x", 0, 0, 0);
        let y = db.add_child(root, "y", 1, 0, 0);
        db.commit();
        assert_eq!(db.delete_orphans(), 0);
        assert!(!db.sweep_due);
        // Deleting a file or moving it between live folders can't orphan anything.
        db.delete(y);
        db.set_parent(x, d);
        db.set_parent(x, e);
        assert!(!db.sweep_due);
        // A folder moved into its own subtree forms a cycle cut off from the root.
        db.set_parent(d, e);
        assert!(db.sweep_due);
        assert_eq!(db.delete_orphans(), 3);
        assert!(!db.sweep_due && !db.is_live(x));
        // Deleting a folder: its contents go with it.
        let a = db.add_child(root, "a", 0, f::DIR, 0);
        let b = db.add_child(a, "b", 2, 0, 0);
        assert!(!db.sweep_due);
        db.delete(a);
        assert_eq!(db.delete_orphans(), 1);
        assert!(!db.is_live(b) && db.size(root) == 0);
        // Added under, or moved into, a folder that is already gone.
        let c = db.add_child(root, "c", 0, f::DIR, 0);
        let g = db.add_child(root, "g", 3, 0, 0);
        db.delete(c);
        db.delete_orphans();
        db.set_parent(g, c);
        assert!(db.sweep_due);
        db.delete_orphans();
        let h = db.add_child(c, "h", 0, 0, 0);
        assert!(db.sweep_due);
        db.delete_orphans();
        assert!(!db.is_live(g) && !db.is_live(h) && db.size(root) == 0);
        // A folder that turned into a file may leave children behind when it goes.
        let k = db.add_child(root, "k", 0, f::DIR, 0);
        let kk = db.add_child(k, "kk", 4, 0, 0);
        db.set_meta(k, 1, 0, 0);
        db.delete(k);
        assert!(db.sweep_due);
        db.delete_orphans();
        assert!(!db.is_live(kk));
        db.commit();
        assert_eq!(db.live(), 1);
    }

    #[test]
    fn compacting_an_unchanged_index_does_nothing() {
        let mut db = Db::new();
        let v = db.add_volume(VolKind::Folder, r"C:\c");
        let root = db.volume(v).unwrap().root;
        db.add_child(root, "b", 1, 0, 0);
        db.add_child(root, "a", 1, 0, 0);
        db.commit();
        db.compact();
        let epoch = db.epoch;
        db.compact();
        assert_eq!(db.epoch, epoch, "nothing changed: ids stay valid");
        // Each kind of change makes the next compaction real again.
        for change in 0..4 {
            let a = db.by_name[0];
            match change {
                0 => drop(db.add_child(root, "c", 1, 0, 0)),
                1 => db.rename(a, "z"),
                2 => db.delete(a),
                _ => {
                    let other = Db::new();
                    db.absorb(other, None);
                }
            }
            db.commit();
            let epoch = db.epoch;
            db.compact();
            assert!(db.epoch > epoch, "change {change}");
        }
        // A loaded index may store repeated names separately: it is compacted.
        let dir = std::env::temp_dir().join(format!("any_test_compacted_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("t.db");
        persist::save(&db, &p).unwrap();
        let mut l = persist::load(&p).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let epoch = l.epoch;
        l.compact();
        assert!(l.epoch > epoch);
    }

    #[test]
    fn when_a_compaction_is_due() {
        let due = |entries, tombstones, garbage, names, added| compaction_due(entries, tombstones, garbage, names, added);
        // Deleted entries: an eighth of all, but never for fewer than 100,000.
        assert!(!due(1_600_000, 200_000, 0, 30 << 20, 0) && due(1_600_000, 200_001, 0, 30 << 20, 0));
        assert!(!due(300_000, 100_000, 0, 5 << 20, 0) && due(300_000, 100_001, 0, 5 << 20, 0));
        // Unused name bytes: a third of the storage, above 32 MB.
        assert!(!due(1_000_000, 0, 32 << 20, 60 << 20, 0) && due(1_000_000, 0, (32 << 20) + 1, 60 << 20, 0));
        assert!(!due(9_000_000, 0, 40 << 20, 150 << 20, 0));
        // New entries: a quarter of all, at least 250,000.
        assert!(!due(2_000_000, 0, 0, 40 << 20, 500_000) && due(2_000_000, 0, 0, 40 << 20, 500_001));
        assert!(!due(400_000, 0, 0, 8 << 20, 250_000) && due(400_000, 0, 0, 8 << 20, 250_001));
    }

    #[test]
    fn commits_keep_the_sorted_list_sorted() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut db = Db::new();
        let v = db.add_volume(VolKind::Folder, r"C:\m");
        let root = db.volume(v).unwrap().root;
        // Batches smaller and larger than the list, clustered and spread names, renames and
        // deletions mixed in.
        for batch in [1usize, 3, 50, 2000, 7, 5000, 1, 300, 20000, 2] {
            for _ in 0..batch {
                let r = rnd();
                let name = match r % 3 {
                    0 => format!("same{}", r % 4),
                    1 => format!("{}x{}", (b'a' + (r >> 8) as u8 % 26) as char, r % 100_000),
                    _ => format!("Ünï{}", r % 1000),
                };
                db.add(root, &name, 0, 0, 0);
            }
            for _ in 0..batch / 10 + 1 {
                let id = (rnd() % db.len() as u64) as u32;
                if db.is_live(id) && id != root {
                    if rnd() % 2 == 0 {
                        db.rename(id, &format!("ren{}", rnd() % 500));
                    } else {
                        db.delete(id);
                    }
                }
            }
            db.commit();
            let mut want: Vec<u32> = (0..db.len() as u32).filter(|&i| db.is_live(i)).collect();
            want.sort_by(|&a, &b| db.cmp_ids(a, b));
            assert_eq!(db.by_name, want, "after a batch of {batch}");
        }
    }

    #[test]
    fn absorb_merges_large_volumes_in_name_order() {
        // Enough entries for the merge to be cut into pieces (see `merge_sorted`), with equal
        // names on both sides and one side's names clustered inside the other's.
        let build = |vol: &str, n: u32, name: &dyn Fn(u32) -> String| {
            let mut o = Db::new();
            let ov = o.add_volume(VolKind::Ntfs, vol);
            let r = o.volume(ov).unwrap().root;
            for i in 0..n {
                o.add(r, &name(i), 1, 0, i);
            }
            o.commit();
            o
        };
        let mut db = Db::new();
        db.absorb(build("E:", 5000, &|i| format!("f{:05}", (i * 7) % 4999)), None);
        db.absorb(build("F:", 3000, &|i| format!("F{:05}", (i * 13) % 2999)), None);
        db.absorb(build("G:", 2500, &|i| format!("f02{:04}x", i)), None);
        assert_eq!((db.by_name.len(), db.live(), db.volumes.len()), (10_503, 10_503, 3));
        assert!(db.by_name.windows(2).all(|w| db.cmp_ids(w[0], w[1]) == Ordering::Less));
        let mut seen = db.by_name.clone();
        seen.sort_unstable();
        assert_eq!(seen, (0..10_503).collect::<Vec<u32>>());
        // Each volume's entries are still under its root.
        let mem = db.membership();
        assert_eq!([0, 1, 2].map(|v| mem.iter().filter(|&&m| m == v).count()), [5001, 3001, 2501]);
    }

    #[test]
    fn absorb_replacing_a_volume() {
        let build = |names: &[&str]| {
            let mut o = Db::new();
            let ov = o.add_volume(VolKind::Ntfs, "E:");
            let r = o.volume(ov).unwrap().root;
            for n in names {
                o.add(r, n, 1, 0, 0);
            }
            o.volume_mut(ov).unwrap().frn = vec![r, NONE].into();
            o.compact();
            o
        };
        // The only volume: the new build is taken over as it is.
        let mut db = Db::new();
        db.set_time_columns(true, false);
        let e = db.absorb(build(&["old1", "old2", "old3"]), None);
        let (epoch, generation) = (db.epoch, db.generation);
        let e2 = db.absorb(build(&["new"]), Some(e));
        assert_eq!(e2, e);
        assert_eq!(names_sorted(&db), vec!["E:", "new"]);
        assert_eq!((db.len(), db.tombstones, db.volumes.len()), (2, 0, 1));
        assert!(db.epoch > epoch && db.generation > generation);
        assert!(db.has_ctime && db.ctime.len() == 2);
        let v = db.volume(e).unwrap();
        assert_eq!(db.name(v.frn[0]), "E:");
        assert_eq!(db.size(v.root), 1);
        // Another volume stays: merged, the replaced volume's entries dropped.
        let x = db.add_volume(VolKind::Folder, r"C:\x");
        let xr = db.volume(x).unwrap().root;
        db.add_child(xr, "keep", 1, 0, 0);
        db.commit();
        let e3 = db.absorb(build(&["newer", "newest"]), Some(e));
        assert_eq!(e3, e);
        assert_eq!(names_sorted(&db), vec!["C:\\x", "E:", "keep", "newer", "newest"]);
        assert_eq!(db.volumes.len(), 2);
        let xr = db.volume(x).unwrap().root;
        assert_eq!(db.find_child(xr, "KEEP").map(|i| db.path(i)), Some(r"C:\x\keep".to_string()));
        // While a scan holds ids, the only volume is merged rather than swapped.
        let mut db = Db::new();
        let e = db.absorb(build(&["a"]), None);
        let keep = db.volume(e).unwrap().root;
        db.no_compact += 1;
        db.absorb(build(&["b"]), Some(e));
        assert!(!db.is_live(keep) && db.len() == 4);
    }

    #[test]
    fn repeated_names_are_shared() {
        let mut db = Db::new();
        let v = db.add_volume(VolKind::Folder, r"C:\s");
        let root = db.volume(v).unwrap().root;
        let mut dirs = Vec::new();
        for i in 0..50 {
            let d = db.add_child(root, &format!("dir{i}"), 0, f::DIR, 0);
            db.add_child(d, "desktop.ini", 1, 0, 0);
            db.add_child(d, "Thumbs.db", 1, 0, 0);
            db.add_child(d, &format!("unique{i}.txt"), 1, 0, 0);
            dirs.push(d);
        }
        db.commit();
        assert!(db.unshared_name_bytes() > 0);
        let before = db.names.len();
        db.compact();
        assert_eq!(db.unshared_name_bytes(), 0);
        assert!(db.names.len() < before / 2, "{} -> {}", before, db.names.len());
        // Every entry still reads back its own name, and lookups work.
        let r = db.volume(v).unwrap().root;
        let d7 = db.find_child(r, "dir7").unwrap();
        let ini = db.find_child(d7, "DESKTOP.INI").unwrap();
        assert_eq!(db.path(ini), r"C:\s\dir7\desktop.ini");
        assert_eq!(db.by_name.iter().filter(|&&i| db.name(i) == "Thumbs.db").count(), 50);
        // Renaming one shared name leaves the others alone.
        db.rename(ini, "other.ini");
        db.commit();
        assert_eq!(db.by_name.iter().filter(|&&i| db.name(i) == "desktop.ini").count(), 49);
        assert_eq!(db.name(ini), "other.ini");
    }

    #[test]
    fn compaction_of_a_large_index() {
        // More entries than several chunks of the parallel passes, with runs of equal names
        // that cross chunk boundaries (16,384 entries), one of them longer than a whole chunk.
        let mut db = Db::new();
        db.set_time_columns(true, false);
        let v = db.add_volume(VolKind::Ntfs, "C:");
        let root = db.volume(v).unwrap().root;
        let dir = db.add(root, "dir", 0, f::DIR, 7);
        let mut want: Vec<(String, u32, u64, u32, u32)> = Vec::new(); // name, parent's name length, size, mtime, ctime
        for i in 0..70_000u32 {
            let name = match i % 7 {
                0 | 1 => "aaa-twenty-thousand".to_string(),
                2..=5 => "mmm-forty-thousand".to_string(),
                _ if i % 14 == 6 => format!("pair{:05}", i / 28),
                _ => format!("unique{i:05}"),
            };
            let parent = if i % 3 == 0 { root } else { dir };
            let id = db.add(parent, &name, i as u64, 0, i);
            db.set_extra_times(id, i ^ 0x5555, 0);
            if i % 1000 == 3 {
                db.delete(id);
            } else {
                want.push((name, if parent == root { 2 } else { 3 }, i as u64, i, i ^ 0x5555));
            }
        }
        db.volume_mut(v).unwrap().frn = (0..db.len() as u32).rev().collect::<Vec<u32>>().into();
        db.volume_mut(v).unwrap().links.set(5, &[root, dir]);
        db.commit();
        let (root_size, dir_size) = (db.size(root), db.size(dir));
        db.compact();
        assert_eq!(db.len(), want.len() + 2);
        assert_eq!(db.by_name, (0..db.len() as u32).collect::<Vec<_>>());
        assert!(db.by_name.windows(2).all(|w| db.cmp_ids(w[0], w[1]) == Ordering::Less));
        assert_eq!(db.unshared_name_bytes(), 0);
        let distinct: std::collections::HashSet<&str> = db.by_name.iter().map(|&i| db.name(i)).collect();
        assert_eq!(db.names.len(), distinct.iter().map(|n| n.len() + 1).sum::<usize>());
        assert_eq!(db.names.capacity(), db.names.len());
        // Every entry kept its own name, parent and values.
        let (root, dir) = (db.volume(v).unwrap().root, db.resolve_path(r"C:\dir").unwrap());
        assert_eq!((db.name(root), db.name(dir), db.parent(dir), db.size(root), db.size(dir), db.mtime(dir)), ("C:", "dir", root, root_size, dir_size, 7));
        let mut got: Vec<(String, u32, u64, u32, u32)> =
            (0..db.len() as u32).filter(|&i| i != root && i != dir).map(|i| (db.name(i).to_string(), db.name(db.parent(i)).len() as u32, db.size(i), db.mtime(i), db.ctime(i))).collect();
        got.sort();
        want.sort();
        assert_eq!(got, want);
        // The record tables follow the new ids (the reversed table held every old id once).
        let vol = db.volume(v).unwrap();
        let mut seen: Vec<u32> = vol.frn.iter().copied().filter(|&x| x != NONE).collect();
        seen.sort();
        assert_eq!(seen, (0..db.len() as u32).collect::<Vec<_>>());
        assert_eq!(vol.frn.len(), 70_002);
        assert_eq!(vol.links.get(5), &[root, dir]);
    }

    #[test]
    fn record_table_matches_a_vector() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let check = |t: &RecTable, v: &Vec<u32>| {
            assert_eq!((t.len(), t.is_empty()), (v.len(), v.is_empty()));
            assert!(t.iter().eq(v.iter()) && t.to_vec() == *v && *t == RecTable::from(v.clone()));
            assert_eq!(t.pages().map(|p| p.len()).sum::<usize>(), v.len());
            for rec in [0, 1, 63, 64, 65, v.len() / 2, v.len().wrapping_sub(1), v.len(), v.len() + 70] {
                assert_eq!(t.get(rec), v.get(rec), "record {rec} of {}", v.len());
            }
            assert_eq!(t.iter().position(|&x| x == 77), v.iter().position(|&x| x == 77));
            assert!(t.all_ids(|x| x < 1 << 30) && (t.all_ids(|x| x != 77) == !v.contains(&77)));
        };
        let (mut t, mut v) = (RecTable::default(), Vec::new());
        check(&t, &v);
        assert!(t.get(0).is_none() && t.get_mut(0).is_none() && t.mem_bytes() == 0);
        for step in 0..20_000u32 {
            // Records cluster in a few stretches of the table, with long gaps between them.
            let rec = ((rnd() % 6) * 3000 + rnd() % 300) as usize;
            match rnd() % 16 {
                0..=8 => {
                    if v.len() <= rec {
                        v.resize(rec + 1, NONE);
                        t.resize(rec + 1, NONE);
                    }
                    v[rec] = step;
                    t[rec] = step;
                }
                9..=11 => {
                    if let (Some(a), Some(b)) = (v.get_mut(rec), t.get_mut(rec)) {
                        *a = NONE;
                        *b = NONE;
                    }
                }
                12 if step % 64 == 5 => {
                    let f = |x: u32| if x % 5 == 1 { NONE } else { x + 1 };
                    v.iter_mut().filter(|x| **x != NONE).for_each(|x| *x = f(*x));
                    t.remap(f);
                }
                13 if step % 64 == 7 => {
                    v.iter_mut().filter(|x| **x != NONE && **x % 2 == 1).for_each(|x| *x = NONE);
                    t.iter_mut().filter(|x| **x != NONE && **x % 2 == 1).for_each(|x| *x = NONE);
                }
                14 if step % 256 == 9 => {
                    let len = (rnd() % (v.len() as u64 + 1)) as usize;
                    v.resize(len, NONE);
                    t.resize(len, NONE);
                    let grow = len + (rnd() % 200) as usize;
                    v.resize(grow, 7);
                    t.resize(grow, 7);
                }
                15 if step % 256 == 11 => t.shrink_to_fit(),
                _ => {}
            }
            if step % 250 == 0 {
                check(&t, &v);
            }
        }
        check(&t, &v);
        // Only pages with an id are stored once the table is tidied, however it got there.
        t.shrink_to_fit();
        check(&t, &v);
        let stored = v.chunks(REC_PAGE).filter(|c| c.iter().any(|&x| x != NONE)).count();
        assert!(stored * 4 < v.len().div_ceil(REC_PAGE), "{stored} pages of {}", v.len() / REC_PAGE);
        assert_eq!((t.pool.len(), t.pool.capacity()), (stored, stored));
        assert_eq!(t.mem_bytes(), 4 * t.page.capacity() + 256 * stored);
        // Read back piece by piece, as from a file.
        let mut pieces = RecTable::default();
        for piece in v.chunks(1000) {
            pieces.extend_from_slice(piece);
        }
        check(&pieces, &v);
        assert_eq!(pieces.pool.len(), stored);
    }

    #[test]
    fn hard_links() {
        let mut l = Links::default();
        l.push(7, 100);
        assert_eq!(l.get(7), &[100]);
        l.push(7, 101);
        assert_eq!(l.get(7), &[100, 101]);
        l.set(8, &[5]);
        assert_eq!(l.len(), 2);
        l.remap(|x| if x == 100 { NONE } else { x + 1 });
        assert_eq!(l.get(7), &[102]);
        assert_eq!(l.get(8), &[6]);
        l.remove(7);
        assert!(l.get(7).is_empty() && l.len() == 1);
    }

    #[test]
    fn hard_link_lists_match_a_map_of_vectors() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut l = Links::default();
        let mut model: std::collections::BTreeMap<u32, Vec<u32>> = Default::default();
        let check = |l: &Links, model: &std::collections::BTreeMap<u32, Vec<u32>>| {
            for rec in 0..300 {
                assert_eq!(l.get(rec), model.get(&rec).map(|v| v.as_slice()).unwrap_or(&[]), "record {rec}");
            }
            assert_eq!(l.len(), model.len());
            let mut all: Vec<(u32, Vec<u32>)> = l.iter().map(|(r, ids)| (r, ids.to_vec())).collect();
            all.sort();
            assert_eq!(all, model.iter().map(|(r, v)| (*r, v.clone())).collect::<Vec<_>>());
            // Lists that were replaced or outgrown don't pile up.
            let listed: usize = model.values().filter(|v| v.len() > 1).map(|v| v.len()).sum();
            assert!(l.pool.len() - l.dead == listed && l.dead <= listed.max(1024), "{} listed, {} dead", listed, l.dead);
        };
        for step in 0..60_000u32 {
            let rec = (rnd() % 300) as u32;
            match rnd() % 20 {
                0..=11 => {
                    l.push(rec, step);
                    model.entry(rec).or_default().push(step);
                }
                12..=14 => {
                    l.remove(rec);
                    model.remove(&rec);
                }
                15..=18 => {
                    let ids: Vec<u32> = (0..rnd() % 5).map(|k| step * 8 + k as u32).collect();
                    l.set(rec, &ids);
                    model.remove(&rec);
                    if !ids.is_empty() {
                        model.insert(rec, ids);
                    }
                }
                _ if step % 16 == 0 => {
                    // Renumber, dropping some ids: lists shrink, turn into single ids, vanish.
                    let f = |x: u32| if x.is_multiple_of(3) { NONE } else { x / 3 };
                    l.remap(f);
                    model = model.into_iter().map(|(r, v)| (r, v.into_iter().map(f).filter(|&x| x != NONE).collect::<Vec<_>>())).filter(|(_, v)| !v.is_empty()).collect();
                }
                _ => {}
            }
            if step % 500 == 0 {
                check(&l, &model);
            }
        }
        check(&l, &model);
        assert!(l.mem_bytes() >= 4 * l.pool.len() + 9 * l.one.len() + 13 * l.many.len());
        l.shrink_to_fit();
        check(&l, &model);
        assert_eq!((l.dead, l.pool.capacity()), (0, l.pool.len()));
        l.clear();
        assert!(l.is_empty() && l.get(1).is_empty() && l.mem_bytes() == 0);
        // Built in one go from the saved form: sized exactly; a record listed twice keeps its
        // last ids, one without ids isn't kept.
        let l = Links::from_groups(&[7, 1, 100, 8, 2, 5, 6, 9, 0, 10, 3, 1, 2, 3, 7, 2, 50, 51]);
        assert_eq!((l.get(7), l.get(8), l.get(9), l.get(10), l.len()), (&[50, 51][..], &[5, 6][..], &[][..], &[1, 2, 3][..], 3));
        let l = Links::from_groups(&[7, 1, 100, 8, 2, 5, 6]);
        assert_eq!((l.get(7), l.get(8), l.pool.capacity(), l.dead), (&[100][..], &[5, 6][..], 2, 0));
    }

    /// Two volumes with `n` entries under them, a quarter of them folders, some 12 deep; files
    /// of up to `largest` bytes.
    fn size_tree(seed: u64, n: usize, largest: u64) -> (Db, Vec<u32>) {
        let mut db = Db::new();
        let mut s = seed;
        let mut rnd = move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        let mut dirs = Vec::new();
        for v in 0..2 {
            let vid = db.add_volume(VolKind::Folder, &format!(r"V{v}:\x"));
            dirs.push(db.volume(vid).unwrap().root);
        }
        for i in 0..n {
            // (a recent folder more often than not, so the tree gets deep)
            let p = dirs[dirs.len() - 1 - rnd() as usize % dirs.len().min(12)];
            if rnd() % 4 == 0 {
                dirs.push(db.add(p, &format!("d{i}"), 0, f::DIR, 0));
            } else {
                db.add(p, &format!("f{i}"), rnd() % largest, 0, 0);
            }
        }
        (db, dirs)
    }

    /// The folder sizes summed on all cores are those of the plain way; `fast`: the index is
    /// in good order, so they are in fact summed that way (otherwise the plain way runs).
    fn check_folder_sizes(db: &mut Db, fast: bool, what: &str) {
        let before = db.meta.clone();
        db.recompute_folder_sizes_plain();
        let expected = db.meta.clone();
        // (the folders start out with sizes that are wrong)
        let wrong = |m: &u64| if (*m as u16) & f::DIR != 0 { *m | 77 << 16 } else { *m };
        db.meta = before.iter().map(wrong).collect();
        assert_eq!(db.sum_folder_sizes(), fast, "{what}");
        if fast {
            assert!(db.meta == expected, "{what}");
        }
        db.meta = before.iter().map(wrong).collect();
        db.recompute_folder_sizes();
        assert!(db.meta == expected, "{what}: recompute_folder_sizes");
        db.meta = before;
    }

    #[test]
    fn folder_sizes_on_all_cores_match_the_plain_way() {
        for seed in 1..4u64 {
            // Files so large that the folders near the roots hold more than a size can: those
            // are cut to the largest size, the ones further down are not.
            let (mut db, _) = size_tree(seed + 10, 30_000, MAX_SIZE / 1000);
            check_folder_sizes(&mut db, true, "sums beyond the largest size");
            db.recompute_folder_sizes();
            let cut = (0..db.len() as u32).filter(|&i| db.is_dir(i) && db.size(i) == MAX_SIZE).count();
            let whole = (0..db.len() as u32).filter(|&i| db.is_dir(i) && db.size(i) > 0 && db.size(i) < MAX_SIZE).count();
            assert!(cut >= 2 && whole > 1000, "{cut} folders cut, {whole} not");

            let (mut db, dirs) = size_tree(seed, 30_000, 5000);
            let n = db.len();
            check_folder_sizes(&mut db, true, "a tree in good order");
            db.recompute_folder_sizes();
            let files: u64 = (0..n).filter(|&i| !db.is_dir(i as u32)).map(|i| db.size(i as u32)).sum();
            assert_eq!(db.volumes.iter().map(|v| db.size(v.root)).sum::<u64>(), files, "the roots hold every file's size");

            // Deleted files, and a folder deleted with everything in it.
            let gone = dirs[dirs.len() / 3];
            for i in 0..n {
                let mut cur = i as u32;
                let mut under = false;
                while cur != NONE {
                    under |= cur == gone;
                    cur = db.parent[cur as usize];
                }
                if under || (i % 7 == 0 && !db.is_dir(i as u32)) {
                    db.meta[i] |= f::DELETED as u64;
                }
            }
            check_folder_sizes(&mut db, true, "deleted files and a deleted tree");

            // Folders whose chain ends without a root: nothing above them to add to.
            let old = db.parent.clone();
            db.parent[dirs[dirs.len() / 2] as usize] = NONE;
            db.parent[dirs[dirs.len() / 2 + 1] as usize] = n as u32 + 5;
            check_folder_sizes(&mut db, true, "detached folders");
            db.parent = old;

            // What the plain way must do: a parent that is a file or deleted, a loop.
            let file = (0..n as u32).rev().find(|&i| !db.is_dir(i) && db.is_live(i) && db.size(i) > 0).unwrap();
            let other = (0..n as u32).find(|&i| !db.is_dir(i) && db.is_live(i) && i != file).unwrap();
            let old = db.parent[file as usize];
            db.parent[file as usize] = other;
            check_folder_sizes(&mut db, false, "a file in a file");
            db.parent[file as usize] = old;

            let holder = db.parent[file as usize];
            if db.flags(holder) & f::ROOT == 0 {
                db.meta[holder as usize] |= f::DELETED as u64;
                check_folder_sizes(&mut db, false, "a live file in a deleted folder");
                db.meta[holder as usize] &= !(f::DELETED as u64);
            }

            let (a, b) = (db.add(dirs[0], "loop a", 0, f::DIR, 0), db.add(dirs[0], "loop b", 0, f::DIR, 0));
            db.add(a, "in the loop", 10, 0, 0);
            db.parent[a as usize] = b;
            db.parent[b as usize] = a;
            check_folder_sizes(&mut db, false, "folders in a loop");
        }
    }

    #[test]
    fn folder_sizes_at_the_limits() {
        // As deep as the plain way follows a chain, and one folder deeper.
        let mut db = Db::new();
        let vid = db.add_volume(VolKind::Folder, r"D:\deep");
        let mut cur = db.volume(vid).unwrap().root;
        for i in 0..16383 {
            cur = db.add(cur, &format!("{i}"), 0, f::DIR, 0);
        }
        let leaf = db.add(cur, "leaf", 123, 0, 0);
        check_folder_sizes(&mut db, true, "16383 folders deep");
        db.recompute_folder_sizes();
        assert_eq!((db.size(db.volume(vid).unwrap().root), db.size(cur)), (123, 123));
        let deeper = db.add(cur, "deeper", 0, f::DIR, 0);
        db.parent[leaf as usize] = deeper;
        check_folder_sizes(&mut db, false, "16384 folders deep");

        // A total that a size can just hold, and one that it can't (sizes stop at the largest).
        let mut db = Db::new();
        let vid = db.add_volume(VolKind::Folder, r"D:\big");
        let root = db.volume(vid).unwrap().root;
        let sub = db.add(root, "sub", 0, f::DIR, 0);
        db.add(sub, "huge", MAX_SIZE - 5, 0, 0);
        db.add(root, "five", 5, 0, 0);
        check_folder_sizes(&mut db, true, "the largest total");
        db.recompute_folder_sizes();
        assert_eq!((db.size(root), db.size(sub)), (MAX_SIZE, MAX_SIZE - 5));
        db.add(root, "one more", 1, 0, 0);
        check_folder_sizes(&mut db, true, "more than a size can hold");
        db.recompute_folder_sizes();
        assert_eq!((db.size(root), db.size(sub)), (MAX_SIZE, MAX_SIZE - 5));
        let below = db.add(sub, "below", 0, f::DIR, 0);
        for i in 0..40 {
            db.add(if i % 2 == 0 { sub } else { below }, &format!("huge {i}"), MAX_SIZE, 0, 0);
        }
        check_folder_sizes(&mut db, true, "many times what a size can hold");
        db.recompute_folder_sizes();
        assert_eq!((db.size(root), db.size(sub), db.size(below)), (MAX_SIZE, MAX_SIZE, MAX_SIZE));
    }

    /// The child table in its sixteen parts finds what one table found.
    #[test]
    fn child_table_built_on_all_cores() {
        let (mut db, _) = size_tree(9, 60_000, 5000);
        let n = db.len() as u32;
        // An NTFS volume next to the folder volumes: its entries are not in the table.
        let nt = db.add_volume(VolKind::Ntfs, "C:");
        let nt_root = db.volume(nt).unwrap().root;
        let nt_file = db.add(nt_root, "on ntfs.txt", 1, 0, 0);
        db.meta[7] |= f::DELETED as u64;
        db.invalidate_children();
        db.ensure_children();
        let t = db.children.as_ref().unwrap();
        assert_eq!(t.parts.len(), CHILD_PARTS);
        let live = (0..n).filter(|&i| db.is_live(i)).count();
        assert_eq!(t.parts.iter().map(|p| p.len()).sum::<usize>(), live, "every live entry of the folder volumes, once");
        assert!(t.parts.iter().all(|p| p.len() > live / CHILD_PARTS / 2), "spread over the parts");
        for id in 0..n {
            let (p, name) = (db.parent(id), db.name(id).to_string());
            if p == NONE {
                continue;
            }
            let found = db.find_child(p, &name.to_uppercase());
            assert_eq!(found, db.is_live(id).then_some(id), "{name}");
        }
        assert_eq!(db.find_child(nt_root, "on ntfs.txt"), None);
        assert!(db.is_live(nt_file));
        // Additions after the build go to the part their hash names.
        let root = db.volumes[0].root;
        let added = db.add_child(root, "Added Later.txt", 3, 0, 0);
        assert_eq!(db.find_child(root, "added later.TXT"), Some(added));
    }

    #[test]
    fn time_columns() {
        let mut db = Db::new();
        db.set_time_columns(true, false);
        let v = db.add_volume(VolKind::Folder, r"C:\t");
        let root = db.volume(v).unwrap().root;
        let b = db.add_child(root, "b", 1, 0, 10);
        let a = db.add_child(root, "a", 1, 0, 20);
        db.set_extra_times(b, 111, 999);
        db.set_extra_times(a, 222, 999);
        db.commit();
        assert_eq!((db.ctime(b), db.atime(b)), (111, 0));
        db.compact(); // renumbers in name order: a, b, root
        let ids: Vec<u32> = db.by_name.clone();
        assert_eq!(ids.iter().map(|&i| db.ctime(i)).collect::<Vec<_>>(), vec![222, 111, 0]);
        // Turning accessed on later: unknown (0) until re-indexed.
        assert!(db.set_time_columns(true, true));
        assert_eq!(db.atime(ids[0]), 0);
        // Absorbing a build that has no dates keeps the arrays aligned.
        let mut other = Db::new();
        let ov = other.add_volume(VolKind::Ntfs, "E:");
        let oroot = other.volume(ov).unwrap().root;
        other.add(oroot, "x", 1, 0, 0);
        other.commit();
        db.absorb(other, None);
        assert_eq!(db.ctime.len(), db.len());
        assert_eq!(db.atime.len(), db.len());
        assert!(!db.set_time_columns(false, false));
        assert!(db.ctime.is_empty() && db.ctime(0) == 0);
    }

    #[test]
    fn path_rank_matches_a_plain_walk() {
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut db = Db::new();
        let mut dirs = Vec::new();
        for vol in [r"C:\b", "A:", r"\\srv\share"] {
            let v = db.add_volume(VolKind::Folder, vol);
            dirs.push(db.volume(v).unwrap().root);
        }
        for i in 0..3000u32 {
            let parent = dirs[(rnd() % dirs.len() as u64) as usize];
            let name = format!("{}{}", ["x", "Y", "z", "ä"][(rnd() % 4) as usize], rnd() % 40);
            if i % 3 == 0 {
                db.add_child(parent, &name, 1, 0, 0);
            } else {
                dirs.push(db.add_child(parent, &name, 0, f::DIR, 0));
            }
        }
        // A folder cut off from every root (not swept yet) has no rank, nor has what is in it.
        let lost = db.add(NONE, "lost", 0, f::DIR, 0);
        let lost_child = db.add(lost, "child", 0, f::DIR, 0);
        for &d in &dirs[300..340] {
            db.delete(d);
        }
        db.commit();
        // The walk: roots in name order, each folder followed by its folders in name order.
        let mut want = vec![0u32; db.len()];
        let mut next = 1;
        let mut stack: Vec<u32> = db.by_name.iter().copied().filter(|&i| db.flags(i) & f::ROOT != 0).rev().collect();
        while let Some(d) = stack.pop() {
            want[d as usize] = next;
            next += 1;
            let sub: Vec<u32> = db.by_name.iter().copied().filter(|&i| db.is_dir(i) && db.parent(i) == d).collect();
            stack.extend(sub.into_iter().rev());
        }
        let rank = db.dir_path_rank();
        assert!(*rank == want);
        assert!(rank[lost as usize] == 0 && rank[lost_child as usize] == 0 && next > 300, "{next} ranked");
        // Cached for this generation; dropped as soon as the index changes.
        assert!(Arc::ptr_eq(&rank, &db.dir_path_rank()));
        drop(rank);
        db.add_child(dirs[0], "new", 0, f::DIR, 0);
        assert!(db.path_rank.lock().is_some());
        db.commit();
        assert!(db.path_rank.lock().is_none());
        assert_eq!(db.dir_path_rank().iter().filter(|&&r| r != 0).count() as u32, next);
    }

    #[test]
    fn path_rank_order() {
        let mut db = Db::new();
        let v = db.add_volume(VolKind::Folder, r"C:\r");
        let root = db.volume(v).unwrap().root;
        let b = db.add_child(root, "b", 0, f::DIR, 0);
        let a = db.add_child(root, "a", 0, f::DIR, 0);
        let ab = db.add_child(a, "z", 0, f::DIR, 0);
        db.commit();
        let r = db.dir_path_rank();
        assert!(r[root as usize] < r[a as usize]);
        assert!(r[a as usize] < r[ab as usize]);
        assert!(r[ab as usize] < r[b as usize]);
    }
}
