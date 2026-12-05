//! Folders sent as one .zip file, made while it is sent: nothing is written to the server's
//! disk, and a reader thread keeps the next pieces coming while the last one goes out. Files
//! are stored, not compressed: most of what makes a folder big (video, pictures, archives) is
//! compressed already, and so the zip comes as fast as the disk or the network allows.
//!
//! Only what the index lists goes in, with the checks a single download gets (no links; the
//! file opened must be the one named). Before anything is sent, the zip's size is worked out
//! from the index, and a folder over the limit (`zip_max_gb` in [http]) is refused. A file that
//! can't be read is left out and named in a text file at the end of the zip.
//!
//! The format: ZIP with a data descriptor after each file (its CRC is known only once it has
//! been sent), and ZIP64 fields where sizes, offsets or the number of entries need them.

use super::{file_refusal, open_served, percent_encode, Request};
use crate::db::{f, Db, NONE};
use crate::util::{format_bytes, now_unix, thousands};
use crossbeam_channel::{bounded, Receiver, Sender};
use std::fmt::Write as _;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::ops::Range;

/// The most entries in one zip (each one's name is kept until the end, for the zip's directory).
const MAX_ENTRIES: usize = 1_000_000;
/// One read from a file.
const PIECE: usize = 1 << 20;
/// Pieces read ahead of the network.
const AHEAD: usize = 4;
const MAX32: u64 = 0xFFFF_FFFF;
/// General purpose flags: names are UTF-8 (bit 11); a data descriptor follows the data (bit 3).
const UTF8: u16 = 1 << 11;
const DESCRIPTOR: u16 = 1 << 3;
/// Record sizes, for the estimate: local header, central header, data descriptor, the
/// extended timestamp field (the time in UTC, which DOS times aren't), the end records.
const LOCAL: u64 = 30;
const CENTRAL: u64 = 46;
const DESC: u64 = 16;
const UT: u64 = 9;
const END: u64 = 22 + 56 + 20;
/// The text file that lists what was left out.
const LEFT_OUT: &str = "Anything - files left out.txt";
/// The most files it names.
const MAX_LEFT_OUT: usize = 10_000;

/// From which size or offset, and number of entries, ZIP64 fields are written (smaller in
/// tests, to reach that code without gigabytes of data).
#[derive(Clone, Copy)]
struct Zip64At {
    size: u64,
    entries: u64,
}

const ZIP64_AT: Zip64At = Zip64At { size: MAX32, entries: 0xFFFF };

struct Item {
    /// The path below the folder ('\' between names), in `Plan::names`.
    name: Range<usize>,
    dir: bool,
    mtime: u32,
    size: u64,
}

/// What a folder's zip will hold.
pub(super) struct Plan {
    /// The folder's path, as indexed.
    pub folder: String,
    names: String,
    items: Vec<Item>,
    pub files: usize,
    pub folders: usize,
    /// The zip's size if every file is as big as the index says.
    pub estimate: u64,
}

impl Plan {
    fn name(&self, i: usize) -> &str {
        &self.names[self.items[i].name.clone()]
    }
}

/// "10 GB" for a whole number of gigabytes.
fn limit_text(limit: u64) -> String {
    if limit.is_multiple_of(1 << 30) {
        format!("{} GB", limit >> 30)
    } else {
        format_bytes(limit)
    }
}

fn too_big(full: &str, size: u64, limit: u64) -> String {
    format!("{full} is about {} as a .zip, more than the {} this server sends as one .zip. Download its subfolders or files instead.", format_bytes(size), limit_text(limit))
}

/// The download's file name: the folder's name and ".zip".
pub(super) fn zip_name(folder: &str) -> String {
    let last = folder.trim_end_matches('\\').rsplit('\\').next().unwrap_or("");
    let name: String = last.chars().filter(|c| !matches!(c, ':' | '"' | '<' | '>' | '|' | '?' | '*' | '/')).collect();
    format!("{}.zip", if name.trim().is_empty() { "folder" } else { name.trim() })
}

/// Work out the zip of the indexed folder at `path`, or why it can't be sent (an HTTP status
/// and the reason). Up to `limit` bytes (0 = no folder is sent).
pub(super) fn prepare(db: &Db, path: &str, allow_dl: bool, limit: u64) -> Result<Plan, (&'static str, String)> {
    let forbid = |why: String| ("403 Forbidden", why);
    let Some(folder) = db.resolve_path_exact(path) else {
        return Err(("404 Not Found", format!("not in the index: {path}")));
    };
    let full = db.path(folder);
    if !db.is_dir(folder) {
        return Err(("400 Bad Request", format!("{full} is not a folder")));
    }
    if let Some(why) = file_refusal(allow_dl, db.flags(folder) & f::REPARSE != 0, &full) {
        return Err(forbid(format!("{full}: {why}")));
    }
    if limit == 0 {
        return Err(forbid(format!("{full}: this server doesn't send folders as .zip files")));
    }
    // The index keeps every folder's size: one far too big is refused before its entries are
    // gathered.
    if db.size(folder) > limit {
        return Err(forbid(too_big(&full, db.size(folder), limit)));
    }

    // The entries below the folder, in one pass over the index: each entry's place is decided
    // once, from its parent's. Links, and names Windows can't open, are left out with all that
    // is below them.
    const UNKNOWN: u8 = 0;
    const IN: u8 = 1;
    const OUT: u8 = 2;
    let n = db.len();
    let mut state = vec![UNKNOWN; n];
    state[folder as usize] = IN;
    let mut chain = Vec::new();
    let mut ids = Vec::new();
    let unservable = |id: u32| db.flags(id) & f::REPARSE != 0 || db.name(id).contains([':', '/']);
    for id in 0..n as u32 {
        if state[id as usize] != UNKNOWN || !db.is_live(id) {
            continue;
        }
        let mut cur = id;
        let mut s = loop {
            let s = state[cur as usize];
            if s != UNKNOWN {
                break s;
            }
            // Another volume's root, or (in an index out of order) an entry without a live folder.
            if db.flags(cur) & f::ROOT != 0 || !db.is_live(cur) || chain.len() > 16384 {
                break OUT;
            }
            chain.push(cur);
            let p = db.parent(cur);
            if p == NONE || p as usize >= n {
                break OUT;
            }
            cur = p;
        };
        for &c in chain.iter().rev() {
            if s == IN && unservable(c) {
                s = OUT;
            }
            state[c as usize] = s;
            if s == IN {
                ids.push(c);
            }
        }
        chain.clear();
        if ids.len() > MAX_ENTRIES {
            return Err(forbid(format!("{full} holds more than {} files and folders, more than this server puts in one .zip. Download its subfolders instead.", thousands(MAX_ENTRIES as u64))));
        }
    }
    drop(state);

    let base = full.trim_end_matches('\\').len();
    let mut names = String::new();
    let mut items = Vec::with_capacity(ids.len());
    let mut path_buf = String::new();
    for &id in &ids {
        db.path_into_with(id, &mut path_buf, &mut chain);
        let rel = path_buf.get(base..).unwrap_or("").trim_start_matches('\\');
        // A zip names an entry in at most 65,535 bytes.
        if rel.is_empty() || rel.len() >= 0xFFFF {
            continue;
        }
        let start = names.len();
        names.push_str(rel);
        let dir = db.is_dir(id);
        items.push(Item { name: start..names.len(), dir, mtime: db.mtime(id), size: if dir { 0 } else { db.size(id) } });
    }
    // In path order: each folder before what is in it, and the files of a folder together.
    items.sort_unstable_by(|a, b| names[a.name.clone()].cmp(&names[b.name.clone()]));
    let mut estimate = END;
    for it in &items {
        let name = (it.name.len() + it.dir as usize) as u64;
        estimate += LOCAL + CENTRAL + 2 * (name + UT);
        if !it.dir {
            estimate += DESC + it.size + if it.size >= MAX32 { 48 } else { 0 };
        }
    }
    if estimate > limit {
        return Err(forbid(too_big(&full, estimate, limit)));
    }
    let folders = items.iter().filter(|it| it.dir).count();
    Ok(Plan { folder: full, files: items.len() - folders, folders, names, items, estimate })
}

/// Send the zip of `plan` (`limit`: the most file data it may hold, should files have grown
/// since they were indexed). Ok(false): the connection is to be closed.
pub(super) fn send(w: &mut TcpStream, req: &Request, plan: &Plan, limit: u64) -> io::Result<bool> {
    // The length is known only at the end: the zip comes in chunks (HTTP/1.1), or until the
    // connection is closed.
    let chunked = req.http11;
    let keep = req.keep_alive && chunked;
    let h = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/zip\r\nContent-Disposition: attachment; filename*=UTF-8''{}\r\n{}Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: {}\r\n\r\n",
        percent_encode(&zip_name(&plan.folder), false),
        if chunked { "Transfer-Encoding: chunked\r\n" } else { "" },
        if keep { "keep-alive" } else { "close" }
    );
    w.write_all(h.as_bytes())?;
    if req.method == "HEAD" {
        return Ok(keep);
    }
    stream(w, plan, limit, chunked, ZIP64_AT)?;
    Ok(keep)
}

/// Write the zip of `plan` to `w` (in HTTP chunks if `chunked`).
fn stream<W: Write>(w: &mut W, plan: &Plan, limit: u64, chunked: bool, at: Zip64At) -> io::Result<()> {
    let (tx, rx) = bounded(AHEAD);
    let (free_tx, free_rx) = bounded(AHEAD + 2);
    std::thread::scope(|s| {
        let reader = s.spawn(move || read_files(plan, limit, tx, free_rx));
        // (When this returns, early or not, its receiver is gone and the reader stops.)
        let r = write_zip(w, plan, rx, free_tx, chunked, at);
        // A panic in the reader shows as an incomplete read in `write_zip`, not as a panic here.
        let _ = reader.join();
        r
    })
}

/// From the reader thread to the writer, in the order of the plan's items.
enum Msg {
    Dir(usize),
    /// A file was opened, with this length: its data follows.
    File(usize, u64),
    /// A piece of data (the first `usize` bytes); the buffer goes back for the next read.
    Data(Vec<u8>, usize),
    /// The end of the file: its CRC, the bytes read, and why it was cut short if it was.
    End(u32, u64, Option<String>),
    /// A file left out, and why.
    Skip(usize, String),
    /// Everything was read.
    Done,
}

fn read_files(plan: &Plan, limit: u64, tx: Sender<Msg>, free: Receiver<Vec<u8>>) {
    let mut path = String::new();
    let mut total = 0u64;
    for (i, it) in plan.items.iter().enumerate() {
        let msg = if it.dir {
            Msg::Dir(i)
        } else {
            path.clear();
            path.push_str(plan.folder.trim_end_matches('\\'));
            path.push('\\');
            path.push_str(plan.name(i));
            let opened = open_served(&path, false).and_then(|f| match f.metadata() {
                Ok(m) => Ok((f, m.len())),
                Err(e) => Err(format!("cannot read file: {e}")),
            });
            match opened {
                Err(why) => Msg::Skip(i, why),
                Ok((_, len)) if total + len > limit => Msg::Skip(i, format!("with it the zip would be over the limit of {} (it grew since it was indexed)", limit_text(limit))),
                Ok((mut file, len)) => {
                    total += len;
                    if tx.send(Msg::File(i, len)).is_err() {
                        return;
                    }
                    // Only the length it had when opened (the zip's header for it is written).
                    let (mut crc, mut got, mut cut) = (0u32, 0u64, None);
                    while got < len {
                        let mut buf = free.try_recv().unwrap_or_else(|_| vec![0; PIECE]);
                        let want = (len - got).min(PIECE as u64) as usize;
                        match read_full(&mut file, &mut buf[..want]) {
                            Ok(0) => break, // shorter now
                            Ok(n) => {
                                crc = crc32(crc, &buf[..n]);
                                got += n as u64;
                                if tx.send(Msg::Data(buf, n)).is_err() {
                                    return;
                                }
                            }
                            Err(e) => {
                                cut = Some(format!("cut short after {}: {e}", format_bytes(got)));
                                break;
                            }
                        }
                    }
                    Msg::End(crc, got, cut)
                }
            }
        };
        if tx.send(msg).is_err() {
            return;
        }
    }
    let _ = tx.send(Msg::Done);
}

/// Fill `buf` (less only at the end of the file).
fn read_full(f: &mut std::fs::File, buf: &mut [u8]) -> io::Result<usize> {
    let mut got = 0;
    while got < buf.len() {
        match f.read(&mut buf[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) if got > 0 => break, // the error comes again with the next read
            Err(e) => return Err(e),
        }
    }
    Ok(got)
}

/// An entry written: where its local header is, its CRC and size.
struct Entry {
    /// The plan's item, or `usize::MAX` for the list of what was left out.
    item: usize,
    offset: u64,
    crc: u32,
    size: u64,
    /// Its local header has the ZIP64 field (and its data descriptor 8-byte sizes).
    zip64: bool,
}

fn write_zip<W: Write>(w: &mut W, plan: &Plan, rx: Receiver<Msg>, free: Sender<Vec<u8>>, chunked: bool, at: Zip64At) -> io::Result<()> {
    let mut out = Out { w, chunked, small: Vec::with_capacity(80 << 10), pos: 0, crlf_due: false };
    let mut entries = Vec::with_capacity(plan.items.len() + 1);
    let mut left_out: Vec<(usize, String)> = Vec::new();
    let mut open: Option<Entry> = None;
    let mut name = Vec::new();
    let mut complete = false;
    for msg in rx {
        match msg {
            Msg::Dir(i) => {
                zip_path(plan.name(i), true, &mut name);
                entries.push(Entry { item: i, offset: out.pos, crc: 0, size: 0, zip64: false });
                out.put(&local_header(&name, plan.items[i].mtime, Kind::Dir))?;
            }
            Msg::File(i, len) => {
                zip_path(plan.name(i), false, &mut name);
                let zip64 = len >= at.size;
                open = Some(Entry { item: i, offset: out.pos, crc: 0, size: 0, zip64 });
                out.put(&local_header(&name, plan.items[i].mtime, Kind::Streamed { zip64 }))?;
            }
            Msg::Data(buf, n) => {
                out.send(&buf[..n])?;
                let _ = free.try_send(buf);
            }
            Msg::End(crc, size, cut) => {
                let Some(mut e) = open.take() else { break };
                out.put(&descriptor(crc, size, e.zip64))?;
                (e.crc, e.size) = (crc, size);
                if let Some(why) = cut {
                    left_out.push((e.item, why));
                }
                entries.push(e);
            }
            Msg::Skip(i, why) => left_out.push((i, why)),
            Msg::Done => {
                complete = true;
                break;
            }
        }
    }
    if !complete || open.is_some() {
        // A zip that looks whole must not be made of what was read before the reader failed.
        return Err(io::Error::other("the folder was not read to the end"));
    }
    let now = now_unix() as u32;
    if !left_out.is_empty() {
        let mut text = format!("Files of {} that are not in this zip:\r\n", plan.folder);
        for (i, why) in left_out.iter().take(MAX_LEFT_OUT) {
            let _ = write!(text, "{}: {why}\r\n", plan.name(*i));
        }
        if left_out.len() > MAX_LEFT_OUT {
            let _ = write!(text, "and {} more\r\n", thousands((left_out.len() - MAX_LEFT_OUT) as u64));
        }
        let (crc, size) = (crc32(0, text.as_bytes()), text.len() as u64);
        entries.push(Entry { item: usize::MAX, offset: out.pos, crc, size, zip64: false });
        out.put(&local_header(LEFT_OUT.as_bytes(), now, Kind::Known { crc, size }))?;
        out.put(text.as_bytes())?;
    }
    let cd_start = out.pos;
    for e in &entries {
        let (dir, mtime, flags) = match plan.items.get(e.item) {
            Some(it) => {
                zip_path(plan.name(e.item), it.dir, &mut name);
                (it.dir, it.mtime, if it.dir { UTF8 } else { UTF8 | DESCRIPTOR })
            }
            None => {
                name.clear();
                name.extend_from_slice(LEFT_OUT.as_bytes());
                (false, now, UTF8)
            }
        };
        out.put(&central_header(&name, mtime, dir, flags, e, at))?;
    }
    let cd_size = out.pos - cd_start;
    out.put(&end_records(entries.len() as u64, cd_start, cd_size, at))?;
    out.finish()
}

/// What goes out, with its position in the zip: small records are gathered, file data is sent
/// as it comes (as HTTP chunks if `chunked`).
struct Out<'a, W: Write> {
    w: &'a mut W,
    chunked: bool,
    small: Vec<u8>,
    pos: u64,
    /// The CRLF that ends the last chunk is still to be sent (with the next one).
    crlf_due: bool,
}

impl<W: Write> Out<'_, W> {
    fn put(&mut self, b: &[u8]) -> io::Result<()> {
        self.small.extend_from_slice(b);
        self.pos += b.len() as u64;
        if self.small.len() >= 64 << 10 {
            self.send(&[])?;
        }
        Ok(())
    }

    /// What was gathered and then `data`, as one chunk.
    fn send(&mut self, data: &[u8]) -> io::Result<()> {
        self.pos += data.len() as u64;
        let n = self.small.len() + data.len();
        if n == 0 {
            return Ok(());
        }
        if self.chunked {
            let mut head = Vec::with_capacity(12 + self.small.len());
            if self.crlf_due {
                head.extend_from_slice(b"\r\n");
            }
            let _ = write!(head, "{n:x}\r\n");
            head.extend_from_slice(&self.small);
            self.w.write_all(&head)?;
            self.crlf_due = true;
        } else {
            self.w.write_all(&self.small)?;
        }
        self.small.clear();
        if !data.is_empty() {
            self.w.write_all(data)?;
        }
        Ok(())
    }

    fn finish(&mut self) -> io::Result<()> {
        self.send(&[])?;
        if self.chunked {
            self.w.write_all(if self.crlf_due { b"\r\n0\r\n\r\n" } else { b"0\r\n\r\n" })?;
        }
        self.w.flush()
    }
}

/// A path below the folder as a zip names it: '/' between names, '/' at the end of a folder.
fn zip_path(rel: &str, dir: bool, out: &mut Vec<u8>) {
    out.clear();
    // ('\' is never part of a longer UTF-8 character)
    out.extend(rel.bytes().map(|b| if b == b'\\' { b'/' } else { b }));
    if dir {
        out.push(b'/');
    }
}

fn put16(h: &mut Vec<u8>, v: u16) {
    h.extend_from_slice(&v.to_le_bytes());
}

fn put32(h: &mut Vec<u8>, v: u32) {
    h.extend_from_slice(&v.to_le_bytes());
}

fn put64(h: &mut Vec<u8>, v: u64) {
    h.extend_from_slice(&v.to_le_bytes());
}

/// The extended timestamp field: the modification time in UTC.
fn put_ut(h: &mut Vec<u8>, mtime: u32) {
    put16(h, 0x5455);
    put16(h, 5);
    h.push(1);
    put32(h, mtime);
}

/// MS-DOS time and date, in local time (as zip tools show them): 1980 at the earliest.
fn dos_time(t: u32) -> (u16, u16) {
    match crate::util::unix_to_local(t) {
        Some(s) if (1980..=2107).contains(&s.wYear) => ((s.wHour << 11) | (s.wMinute << 5) | (s.wSecond / 2), ((s.wYear - 1980) << 9) | (s.wMonth << 5) | s.wDay),
        _ => (0, (1 << 5) | 1),
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Dir,
    /// A file whose CRC and size come after its data.
    Streamed {
        zip64: bool,
    },
    /// A file whose CRC and size are known.
    Known {
        crc: u32,
        size: u64,
    },
}

fn local_header(name: &[u8], mtime: u32, kind: Kind) -> Vec<u8> {
    let (flags, crc, size, zip64) = match kind {
        Kind::Dir => (UTF8, 0, 0, false),
        Kind::Streamed { zip64 } => (UTF8 | DESCRIPTOR, 0, 0, zip64),
        Kind::Known { crc, size } => (UTF8, crc, size, false),
    };
    let (time, date) = dos_time(mtime);
    let mut h = Vec::with_capacity(LOCAL as usize + name.len() + 29);
    put32(&mut h, 0x0403_4b50);
    put16(&mut h, if zip64 { 45 } else { 20 });
    put16(&mut h, flags);
    put16(&mut h, 0); // stored
    put16(&mut h, time);
    put16(&mut h, date);
    put32(&mut h, crc);
    let s = if zip64 { MAX32 as u32 } else { size as u32 };
    put32(&mut h, s);
    put32(&mut h, s);
    put16(&mut h, name.len() as u16);
    put16(&mut h, UT as u16 + if zip64 { 20 } else { 0 });
    h.extend_from_slice(name);
    if zip64 {
        // The sizes are in the data descriptor (as 8 bytes, because this field is here).
        put16(&mut h, 1);
        put16(&mut h, 16);
        put64(&mut h, 0);
        put64(&mut h, 0);
    }
    put_ut(&mut h, mtime);
    h
}

fn descriptor(crc: u32, size: u64, zip64: bool) -> Vec<u8> {
    let mut h = Vec::with_capacity(24);
    put32(&mut h, 0x0807_4b50);
    put32(&mut h, crc);
    if zip64 {
        put64(&mut h, size);
        put64(&mut h, size);
    } else {
        put32(&mut h, size as u32);
        put32(&mut h, size as u32);
    }
    h
}

fn central_header(name: &[u8], mtime: u32, dir: bool, flags: u16, e: &Entry, at: Zip64At) -> Vec<u8> {
    let (time, date) = dos_time(mtime);
    // The ZIP64 field holds, in this order, the values too big for their places.
    let (big_size, big_offset) = (e.size >= at.size, e.offset >= at.size);
    let mut z = Vec::new();
    if big_size {
        z.extend([e.size, e.size]);
    }
    if big_offset {
        z.push(e.offset);
    }
    let mut h = Vec::with_capacity(CENTRAL as usize + name.len() + 37);
    put32(&mut h, 0x0201_4b50);
    put16(&mut h, 45); // made by: MS-DOS attributes, version 4.5
    put16(&mut h, if e.zip64 || !z.is_empty() { 45 } else { 20 });
    put16(&mut h, flags);
    put16(&mut h, 0);
    put16(&mut h, time);
    put16(&mut h, date);
    put32(&mut h, e.crc);
    let s = if big_size { MAX32 as u32 } else { e.size as u32 };
    put32(&mut h, s);
    put32(&mut h, s);
    put16(&mut h, name.len() as u16);
    put16(&mut h, UT as u16 + if z.is_empty() { 0 } else { 4 + 8 * z.len() as u16 });
    put16(&mut h, 0); // comment
    put16(&mut h, 0); // disk
    put16(&mut h, 0); // internal attributes
    put32(&mut h, if dir { 0x10 } else { 0 });
    put32(&mut h, if big_offset { MAX32 as u32 } else { e.offset as u32 });
    h.extend_from_slice(name);
    if !z.is_empty() {
        put16(&mut h, 1);
        put16(&mut h, 8 * z.len() as u16);
        for v in z {
            put64(&mut h, v);
        }
    }
    put_ut(&mut h, mtime);
    h
}

fn end_records(count: u64, cd_start: u64, cd_size: u64, at: Zip64At) -> Vec<u8> {
    let mut h = Vec::with_capacity(END as usize);
    let (mut count16, mut size32, mut start32) = (count as u16, cd_size as u32, cd_start as u32);
    if count >= at.entries || cd_size >= at.size || cd_start >= at.size {
        let record = cd_start + cd_size;
        put32(&mut h, 0x0606_4b50);
        put64(&mut h, 44); // the size of the rest of this record
        put16(&mut h, 45);
        put16(&mut h, 45);
        put32(&mut h, 0);
        put32(&mut h, 0);
        put64(&mut h, count);
        put64(&mut h, count);
        put64(&mut h, cd_size);
        put64(&mut h, cd_start);
        // Where that record is.
        put32(&mut h, 0x0706_4b50);
        put32(&mut h, 0);
        put64(&mut h, record);
        put32(&mut h, 1);
        (count16, size32, start32) = (0xFFFF, MAX32 as u32, MAX32 as u32);
    }
    put32(&mut h, 0x0605_4b50);
    put16(&mut h, 0);
    put16(&mut h, 0);
    put16(&mut h, count16);
    put16(&mut h, count16);
    put32(&mut h, size32);
    put32(&mut h, start32);
    put16(&mut h, 0);
    h
}

/// CRC-32 tables for 8 bytes at a time (slicing-by-8: about 2 GB/s, more than a 10 Gbit/s
/// network carries; a byte at a time is a fifth of that).
const CRC_TABLES: [[u32; 256]; 8] = {
    let mut t = [[0u32; 256]; 8];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            k += 1;
        }
        t[0][i] = c;
        i += 1;
    }
    let mut i = 0;
    while i < 256 {
        let mut s = 1;
        while s < 8 {
            t[s][i] = (t[s - 1][i] >> 8) ^ t[0][(t[s - 1][i] & 0xFF) as usize];
            s += 1;
        }
        i += 1;
    }
    t
};

/// The CRC-32 zip files use, continued from `crc` (0 to start) over `data`.
fn crc32(crc: u32, data: &[u8]) -> u32 {
    static T: [[u32; 256]; 8] = CRC_TABLES;
    let mut c = !crc;
    let (blocks, rest) = data.as_chunks::<8>();
    for b in blocks {
        let lo = u32::from_le_bytes([b[0], b[1], b[2], b[3]]) ^ c;
        c = T[7][(lo & 0xFF) as usize]
            ^ T[6][((lo >> 8) & 0xFF) as usize]
            ^ T[5][((lo >> 16) & 0xFF) as usize]
            ^ T[4][(lo >> 24) as usize]
            ^ T[3][b[4] as usize]
            ^ T[2][b[5] as usize]
            ^ T[1][b[6] as usize]
            ^ T[0][b[7] as usize];
    }
    for &b in rest {
        c = T[0][((c ^ b as u32) & 0xFF) as usize] ^ (c >> 8);
    }
    !c
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::db::VolKind;

    /// The entries of a zip, (name, data), each checked against its CRC (and its data
    /// descriptor, if it has one).
    pub(in crate::http) fn unzip(z: &[u8]) -> Vec<(String, Vec<u8>)> {
        let u16_at = |p: usize| u16::from_le_bytes([z[p], z[p + 1]]) as u64;
        let u32_at = |p: usize| u32::from_le_bytes(z[p..p + 4].try_into().unwrap()) as u64;
        let u64_at = |p: usize| u64::from_le_bytes(z[p..p + 8].try_into().unwrap());
        let eocd = z.len() - 22;
        assert_eq!(u32_at(eocd), 0x0605_4b50);
        let (mut count, mut cd) = (u16_at(eocd + 10), u32_at(eocd + 16));
        if count == 0xFFFF || cd == MAX32 {
            let loc = eocd - 20;
            assert_eq!(u32_at(loc), 0x0706_4b50);
            let z64 = u64_at(loc + 8) as usize;
            assert_eq!(u32_at(z64), 0x0606_4b50);
            (count, cd) = (u64_at(z64 + 32), u64_at(z64 + 48));
        }
        let mut p = cd as usize;
        let mut out = Vec::new();
        for _ in 0..count {
            assert_eq!(u32_at(p), 0x0201_4b50);
            let (flags, crc) = (u16_at(p + 8), u32_at(p + 16) as u32);
            let (mut size, n, x, c) = (u32_at(p + 24), u16_at(p + 28) as usize, u16_at(p + 30) as usize, u16_at(p + 32) as usize);
            let mut off = u32_at(p + 42);
            let name = String::from_utf8(z[p + 46..p + 46 + n].to_vec()).unwrap();
            let mut e = p + 46 + n;
            while e < p + 46 + n + x {
                if u16_at(e) == 1 {
                    let mut v = e + 4;
                    if size == MAX32 {
                        size = u64_at(v);
                        v += 16;
                    }
                    if off == MAX32 {
                        off = u64_at(v);
                    }
                }
                e += 4 + u16_at(e + 2) as usize;
            }
            let o = off as usize;
            assert_eq!(u32_at(o), 0x0403_4b50, "{name}");
            let at = o + 30 + u16_at(o + 26) as usize + u16_at(o + 28) as usize;
            let data = z[at..at + size as usize].to_vec();
            assert_eq!(crc32(0, &data), crc, "{name}");
            if flags & DESCRIPTOR as u64 != 0 {
                let d = at + size as usize;
                assert_eq!((u32_at(d), u32_at(d + 4) as u32), (0x0807_4b50, crc), "{name}");
            }
            out.push((name, data));
            p += 46 + n + x + c;
        }
        out
    }

    /// An HTTP chunked body, put back together.
    pub(in crate::http) fn unchunk(mut b: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            let line = b.iter().position(|&c| c == b'\n').unwrap();
            let n = usize::from_str_radix(std::str::from_utf8(&b[..line]).unwrap().trim(), 16).unwrap();
            b = &b[line + 1..];
            if n == 0 {
                assert_eq!(b, b"\r\n");
                return out;
            }
            out.extend_from_slice(&b[..n]);
            assert_eq!(&b[n..n + 2], b"\r\n");
            b = &b[n + 2..];
        }
    }

    #[test]
    fn crc_is_the_one_zip_files_use() {
        assert_eq!(crc32(0, b"123456789"), 0xCBF4_3926);
        let data: Vec<u8> = (0..1000u32).map(|i| (i * 7 + i / 13) as u8).collect();
        let bytewise = |d: &[u8]| !d.iter().fold(!0u32, |c, &b| CRC_TABLES[0][((c ^ b as u32) & 0xFF) as usize] ^ (c >> 8));
        for len in [0, 1, 7, 8, 9, 63, 1000] {
            assert_eq!(crc32(0, &data[..len]), bytewise(&data[..len]), "{len}");
        }
        // In pieces, as files are read.
        assert_eq!(crc32(crc32(0, &data[..333]), &data[333..]), crc32(0, &data));
    }

    #[test]
    fn folders_are_zipped_as_they_are_indexed() {
        let base = std::env::temp_dir().join(format!("any_zip_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("sub")).unwrap();
        std::fs::create_dir_all(base.join("empty")).unwrap();
        let big: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(base.join("a.txt"), "caf\u{e9}").unwrap();
        std::fs::write(base.join(r"sub\b.bin"), &big).unwrap();
        std::fs::write(base.join("not indexed.txt"), "x").unwrap();
        let path = crate::util::normalize_folder_path(&base.display().to_string());
        let mut db = Db::new();
        let v = db.add_volume(VolKind::Folder, &path);
        let root = db.volume(v).unwrap().root;
        db.add_child(root, "a.txt", 5, 0, 1_700_000_000);
        db.add_child(root, "empty", 0, f::DIR, 1_700_000_000);
        // Gone since it was indexed: left out, and said so.
        db.add_child(root, "gone.txt", 3, 0, 1_700_000_000);
        let sub = db.add_child(root, "sub", 0, f::DIR, 1_700_000_000);
        db.add_child(sub, "b.bin", big.len() as u64, 0, 1_700_000_000);
        db.add_child(sub, "link", 0, f::REPARSE, 1_700_000_000);
        db.commit();

        let plan = prepare(&db, &path, true, 1 << 30).unwrap_or_else(|e| panic!("{}", e.1));
        assert_eq!((plan.files, plan.folders), (3, 2));
        let want = |z: &[(String, Vec<u8>)]| {
            let names: Vec<&str> = z.iter().map(|e| e.0.as_str()).collect();
            assert_eq!(names, ["a.txt", "empty/", "sub/", "sub/b.bin", LEFT_OUT]);
            assert_eq!(z[0].1, "caf\u{e9}".as_bytes());
            assert_eq!(z[3].1, big);
            let list = String::from_utf8_lossy(&z[4].1);
            assert!(list.contains("gone.txt: cannot open file") && !list.contains("link"), "{list}");
        };
        // As sent over HTTP/1.1.
        let mut body = Vec::new();
        stream(&mut body, &plan, 1 << 30, true, ZIP64_AT).unwrap();
        want(&unzip(&unchunk(&body)));
        // With ZIP64 fields for sizes, offsets and the number of entries.
        let mut zip = Vec::new();
        stream(&mut zip, &plan, 1 << 30, false, Zip64At { size: 4096, entries: 2 }).unwrap();
        want(&unzip(&zip));
        let _ = std::fs::remove_dir_all(&base);

        // Too big for the limit, folders not sent at all, downloads off.
        let refused = |limit: u64, dl: bool| prepare(&db, &path, dl, limit).err().map(|e| e.1).unwrap_or_default();
        assert!(refused(4000, true).contains("as a .zip, more than the 3.9 KB this server sends as one .zip"), "{}", refused(4000, true));
        assert!(refused(0, true).contains("doesn't send folders"));
        assert!(refused(1 << 30, false).contains("file download is disabled"));
        assert_eq!(zip_name(&path), format!("{}.zip", base.file_name().unwrap().to_string_lossy()));
        assert_eq!(zip_name("C:"), "C.zip");
    }
}
