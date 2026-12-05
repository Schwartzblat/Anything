//! Query compilation and parallel evaluation.
//!
//! The index keeps every live id in `by_name` order, so the engine scans that array in
//! parallel chunks and concatenates per-chunk matches: results arrive already sorted by name.
//! Other sort orders are a stable integer-key sort over the matches.

use super::query::{self, Cmp, Dupe, LeafKind, Mods, Node};
use crate::db::{f, Db, NONE};
use memchr::memmem;
use rayon::prelude::*;
use std::sync::Arc;
use std::time::Instant;

#[derive(Clone, Debug, Default)]
pub struct Options {
    pub case: bool,
    pub whole_word: bool,
    pub path: bool,
    pub regex: bool,
    /// Allow `content:` (reads files). Off for remote (HTTP) searches.
    pub allow_content: bool,
    /// Only entries directly in this folder (a full path), e.g. a folder page. Kept apart
    /// from the query text so it also applies when the text is one regular expression.
    pub within: Option<String>,
    /// With `within`: also what is in its subfolders, at any depth (a search on a folder page).
    pub deep: bool,
    /// A further search in the normal syntax that results must also match, such as the
    /// window's file-type filter (`ext:mp3;wav…`). Kept apart from the query text like
    /// `within`: with Regex on, the text is one regular expression and can't carry it.
    pub filter: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum SortKey {
    #[default]
    Name,
    Path,
    Size,
    DateModified,
    Extension,
    DateCreated,
    DateAccessed,
}

impl SortKey {
    pub fn parse(s: &str) -> SortKey {
        match s.to_ascii_lowercase().as_str() {
            "path" => SortKey::Path,
            "size" => SortKey::Size,
            "date_modified" | "dm" | "date" | "datemodified" => SortKey::DateModified,
            "extension" | "ext" | "type" => SortKey::Extension,
            "date_created" | "dc" | "datecreated" | "created" => SortKey::DateCreated,
            "date_accessed" | "da" | "dateaccessed" | "accessed" => SortKey::DateAccessed,
            _ => SortKey::Name,
        }
    }
    pub fn as_str(&self) -> &'static str {
        match self {
            SortKey::Name => "name",
            SortKey::Path => "path",
            SortKey::Size => "size",
            SortKey::DateModified => "date_modified",
            SortKey::Extension => "extension",
            SortKey::DateCreated => "date_created",
            SortKey::DateAccessed => "date_accessed",
        }
    }
}

pub struct Results {
    pub ids: Vec<u32>,
    pub epoch: u64,
    pub generation: u64,
    pub elapsed_ms: f64,
    pub errors: Vec<String>,
    /// The query reads file contents (`content:`): don't re-run it on every index change.
    pub expensive: bool,
}

impl Results {
    pub fn empty() -> Results {
        Results { ids: Vec::new(), epoch: 0, generation: 0, elapsed_ms: 0.0, errors: Vec::new(), expensive: false }
    }
}

// ------------------------------------------------------------------ text matchers

#[derive(Clone, Copy, PartialEq, Eq)]
enum TMode {
    /// ASCII needle, case-insensitive
    AsciiCi,
    /// Non-ASCII needle with cased letters, case-insensitive: fold the haystack
    FoldCi,
    /// Byte exact (case-sensitive, or caseless needle)
    Exact,
}

struct TextMatcher {
    mode: TMode,
    needle: Vec<u8>,
    finder: memmem::Finder<'static>,
    whole_word: bool,
}

#[inline]
fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b >= 0x80
}

#[inline]
fn ascii_ci_find(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    let n = needle.len();
    if n == 0 {
        return Some(from);
    }
    if hay.len() < n || from > hay.len() - n {
        return None;
    }
    let first = needle[0];
    let up = first.to_ascii_uppercase();
    let last = hay.len() - n;
    let rest = &needle[1..];
    let mut i = from;
    while i <= last {
        let window = &hay[i..=last];
        let pos = if first != up { memchr::memchr2(first, up, window)? } else { memchr::memchr(first, window)? };
        let p = i + pos;
        if hay[p + 1..p + n].eq_ignore_ascii_case(rest) {
            return Some(p);
        }
        i = p + 1;
    }
    None
}

impl TextMatcher {
    fn new(text: &str, case: bool, whole_word: bool) -> Self {
        let (mode, needle) = if case {
            (TMode::Exact, text.as_bytes().to_vec())
        } else if text.is_ascii() {
            (TMode::AsciiCi, text.to_ascii_lowercase().into_bytes())
        } else {
            let folded = crate::util::fold_str(text);
            let caseless = text.chars().all(|c| {
                let mut l = c.to_lowercase();
                let mut u = c.to_uppercase();
                l.next() == Some(c) && l.next().is_none() && u.next() == Some(c) && u.next().is_none()
            });
            if caseless {
                (TMode::Exact, text.as_bytes().to_vec())
            } else {
                (TMode::FoldCi, folded.into_bytes())
            }
        };
        let finder = memmem::Finder::new(&needle).into_owned();
        TextMatcher { mode, needle, finder, whole_word }
    }

    #[inline]
    fn word_ok(hay: &[u8], p: usize, n: usize) -> bool {
        (p == 0 || !is_word_byte(hay[p - 1])) && (p + n >= hay.len() || !is_word_byte(hay[p + n]))
    }

    #[inline]
    fn find_raw(&self, hay: &[u8], from: usize) -> Option<usize> {
        match self.mode {
            TMode::AsciiCi => ascii_ci_find(hay, &self.needle, from),
            _ => self.finder.find(&hay[from.min(hay.len())..]).map(|p| p + from),
        }
    }

    /// `hay` as it is compared with the needle: itself, or folded.
    #[inline]
    fn prep<'h>(&self, hay: &'h [u8], fold: &'h mut String) -> &'h [u8] {
        if self.mode == TMode::FoldCi {
            crate::util::fold_str_into(std::str::from_utf8(hay).unwrap_or(""), fold);
            fold.as_bytes()
        } else {
            hay
        }
    }

    /// Is `hay` (from `prep`) the same as `part`, a piece of the needle?
    #[inline]
    fn same(&self, hay: &[u8], part: &[u8]) -> bool {
        if self.mode == TMode::AsciiCi {
            hay.eq_ignore_ascii_case(part)
        } else {
            hay == part
        }
    }

    #[inline]
    fn is_match(&self, hay: &[u8], hay_ascii: bool, fold: &mut String) -> bool {
        let hay: &[u8] = if self.mode == TMode::FoldCi {
            if hay_ascii {
                // needle contains non-ASCII letters; can't occur in an ASCII haystack
                return false;
            }
            crate::util::fold_str_into(std::str::from_utf8(hay).unwrap_or(""), fold);
            fold.as_bytes()
        } else {
            hay
        };
        let n = self.needle.len();
        if !self.whole_word {
            return self.find_raw(hay, 0).is_some();
        }
        let mut from = 0;
        while let Some(p) = self.find_raw(hay, from) {
            if Self::word_ok(hay, p, n) {
                return true;
            }
            from = p + 1;
        }
        false
    }

    fn equals(&self, hay: &[u8], fold: &mut String) -> bool {
        match self.mode {
            TMode::AsciiCi => hay.eq_ignore_ascii_case(&self.needle),
            TMode::Exact => hay == self.needle.as_slice(),
            TMode::FoldCi => {
                crate::util::fold_str_into(std::str::from_utf8(hay).unwrap_or(""), fold);
                fold.as_bytes() == self.needle.as_slice()
            }
        }
    }

    fn starts(&self, hay: &[u8], fold: &mut String) -> bool {
        let n = self.needle.len();
        match self.mode {
            TMode::AsciiCi => hay.len() >= n && hay[..n].eq_ignore_ascii_case(&self.needle),
            TMode::Exact => hay.starts_with(&self.needle),
            TMode::FoldCi => {
                crate::util::fold_str_into(std::str::from_utf8(hay).unwrap_or(""), fold);
                fold.as_bytes().starts_with(&self.needle)
            }
        }
    }

    fn ends(&self, hay: &[u8], fold: &mut String) -> bool {
        let n = self.needle.len();
        match self.mode {
            TMode::AsciiCi => hay.len() >= n && hay[hay.len() - n..].eq_ignore_ascii_case(&self.needle),
            TMode::Exact => hay.ends_with(&self.needle),
            TMode::FoldCi => {
                crate::util::fold_str_into(std::str::from_utf8(hay).unwrap_or(""), fold);
                fold.as_bytes().ends_with(&self.needle)
            }
        }
    }
}

/// Whole-string wildcard matcher with fast paths for `*x`, `x*`, `*x*`.
enum Wild {
    Prefix(TextMatcher),
    Suffix(TextMatcher),
    Contains(TextMatcher),
    General { pat: Vec<u8>, case: bool, ascii: bool },
}

fn wild_general(pat: &[u8], s: &[u8], ci: bool) -> bool {
    let eq = |a: u8, b: u8| if ci { a.eq_ignore_ascii_case(&b) } else { a == b };
    let char_len = |b: u8| -> usize {
        if b < 0x80 {
            1
        } else if b >= 0xF0 {
            4
        } else if b >= 0xE0 {
            3
        } else {
            2
        }
    };
    let (mut p, mut i) = (0usize, 0usize);
    let (mut star, mut mark) = (usize::MAX, 0usize);
    while i < s.len() {
        if p < pat.len() && pat[p] == b'?' {
            p += 1;
            i += char_len(s[i]);
        } else if p < pat.len() && pat[p] != b'*' && eq(pat[p], s[i]) {
            p += 1;
            i += 1;
        } else if p < pat.len() && pat[p] == b'*' {
            star = p;
            mark = i;
            p += 1;
        } else if star != usize::MAX {
            p = star + 1;
            mark += char_len(s[mark]);
            i = mark;
        } else {
            return false;
        }
    }
    while p < pat.len() && pat[p] == b'*' {
        p += 1;
    }
    p == pat.len() && i >= s.len()
}

impl Wild {
    fn new(pat: &str, case: bool) -> Wild {
        let inner = pat.trim_matches('*');
        let simple = !inner.contains(['*', '?']) && !inner.is_empty();
        if simple {
            let starts = pat.starts_with('*');
            let ends = pat.ends_with('*');
            let tm = TextMatcher::new(inner, case, false);
            return match (starts, ends) {
                (true, true) => Wild::Contains(tm),
                (true, false) => Wild::Suffix(tm),
                (false, true) => Wild::Prefix(tm),
                (false, false) => Wild::General { pat: pat.as_bytes().to_vec(), case, ascii: pat.is_ascii() },
            };
        }
        let p = if case || pat.is_ascii() { pat.to_string() } else { crate::util::fold_str(pat) };
        Wild::General { pat: p.into_bytes(), case, ascii: pat.is_ascii() }
    }

    fn is_match(&self, hay: &[u8], hay_ascii: bool, fold: &mut String) -> bool {
        match self {
            Wild::Prefix(t) => t.starts(hay, fold),
            Wild::Suffix(t) => t.ends(hay, fold),
            Wild::Contains(t) => t.is_match(hay, hay_ascii, fold),
            Wild::General { pat, case, ascii } => {
                if *case {
                    wild_general(pat, hay, false)
                } else if *ascii && hay_ascii {
                    wild_general(pat, hay, true)
                } else {
                    crate::util::fold_str_into(std::str::from_utf8(hay).unwrap_or(""), fold);
                    wild_general(pat, fold.as_bytes(), true)
                }
            }
        }
    }
}

// ------------------------------------------------------------------ compiled query

#[allow(clippy::large_enum_variant)]
enum Test {
    Sub(TextMatcher),
    Whole(TextMatcher),
    /// (pattern, what the name must end with when the pattern is on the path)
    Wild(Wild, Option<TextMatcher>),
    /// (regex, per-thread clone slot)
    Regex(regex::bytes::Regex, usize),
    /// Substring of the full path, from what is remembered of each folder (see `PathSub`).
    PathSub(Box<PathSub>),
    Ext(Vec<Vec<u8>>),
    Size(i64, i64),
    Date(i64, i64),
    DateC(i64, i64),
    DateA(i64, i64),
    Parent(u32),
    Attrib {
        set: u16,
        unset: u16,
    },
    Len(i64, i64),
    Depth(i64, i64),
    StartWith(TextMatcher),
    EndWith(TextMatcher),
    Root,
    Empty(Arc<Vec<u64>>),
    FileOnly,
    FolderOnly,
    /// Folders whose bit is set (precomputed, e.g. `child:`).
    DirBits(Arc<Vec<u64>>),
    /// Entries whose parent folder's bit is set (precomputed: a folder and all below it).
    Under(Arc<Vec<u64>>),
    /// Folders by child count (precomputed counts).
    ChildCount(Arc<Vec<u32>>, i64, i64),
    Content(ContentMatcher),
}

/// `content:` — looks for the text in the file as UTF-8/ANSI bytes and as UTF-16LE.
struct ContentMatcher {
    utf8: Vec<u8>,
    utf16: Vec<u8>,
    /// ASCII needle searched case-insensitively.
    ci: bool,
}

impl ContentMatcher {
    fn new(text: &str, case: bool) -> ContentMatcher {
        let ci = !case && text.is_ascii();
        let t = if ci { text.to_ascii_lowercase() } else { text.to_string() };
        let utf16 = t.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        ContentMatcher { utf8: t.into_bytes(), utf16, ci }
    }

    fn find(&self, hay: &[u8], needle: &[u8]) -> bool {
        if self.ci {
            ascii_ci_find(hay, needle, 0).is_some()
        } else {
            memmem::find(hay, needle).is_some()
        }
    }

    /// Read the file in blocks (keeping an overlap so matches across blocks are found).
    /// Cloud placeholders and offline files are skipped rather than downloaded.
    fn file_matches(&self, path: &str, cancel: Option<&(dyn Fn() -> bool + Sync)>) -> bool {
        use std::io::Read;
        const SKIP: u32 = 0x1000 /*OFFLINE*/ | 0x40000 /*RECALL_ON_OPEN*/ | 0x400000 /*RECALL_ON_DATA_ACCESS*/ | 0x10 /*DIRECTORY*/;
        let w = crate::util::long_path_w(path);
        let attrs = unsafe { windows_sys::Win32::Storage::FileSystem::GetFileAttributesW(w.as_ptr()) };
        if attrs == u32::MAX || attrs & SKIP != 0 {
            return false;
        }
        let Ok(mut f) = std::fs::File::open(path) else { return false };
        let keep = self.utf8.len().max(self.utf16.len()).saturating_sub(1);
        let mut buf = vec![0u8; (1 << 20) + keep];
        let mut have = 0usize;
        loop {
            if cancel.is_some_and(|c| c()) {
                return false;
            }
            let n = match f.read(&mut buf[have..]) {
                Ok(0) | Err(_) => return false,
                Ok(n) => n,
            };
            let hay = &buf[..have + n];
            if self.find(hay, &self.utf8) || self.find(hay, &self.utf16) {
                return true;
            }
            let tail = keep.min(hay.len());
            let start = hay.len() - tail;
            buf.copy_within(start..start + tail, 0);
            have = tail;
        }
    }
}

struct CLeaf {
    test: Test,
    on_path: bool,
    file_only: bool,
    folder_only: bool,
    /// For a test that reads only the name: where `Scratch` keeps its last answer (`Seen`).
    memo: Option<usize>,
}

#[allow(clippy::large_enum_variant)]
enum CNode {
    All,
    Nothing,
    And(Vec<CNode>),
    Or(Vec<CNode>),
    Not(Box<CNode>),
    Leaf(CLeaf),
}

pub struct Compiled {
    root: CNode,
    /// The search reads nothing of an entry but its name: one answer per distinct name.
    names_only: bool,
    /// The first test of every entry reads its name (see `scan_chunk`).
    name_first: bool,
    pub errors: Vec<String>,
    pub count: Option<usize>,
    pub dupe: Option<Dupe>,
    /// Reads file contents.
    pub expensive: bool,
}

/// The last name a name-only test saw, as the address and length of its bytes, and its answer.
///
/// In name order equal names are neighbours, and after a compaction they share one copy in
/// the name storage (two thirds of the entries of a Windows drive repeat the name before
/// them): a name at the same place as the last one has the same answer, without reading it.
#[derive(Clone, Copy, Default)]
struct Seen {
    at: (usize, usize),
    hit: bool,
}

/// Per-thread state of one search over one index (it remembers answers by where names are
/// stored: not to be kept across searches or changes of the index).
pub struct Scratch<'a> {
    path: String,
    path_id: u32,
    chain: Vec<u32>,
    fold: String,
    /// The last answer of each name-only test (`CLeaf::memo`, `PathSub::memo`).
    seen: Vec<Seen>,
    /// The matches of the chunk being scanned (see `scan_chunk`).
    out: Vec<u32>,
    /// Per-thread regex clones: a shared Regex's cache pool contends badly across 32 threads.
    regexes: Vec<Option<regex::bytes::Regex>>,
    /// Polled by slow tests (content search) so a new keystroke cancels promptly.
    cancel: Option<&'a (dyn Fn() -> bool + Sync)>,
}

impl Scratch<'static> {
    pub fn new() -> Self {
        Scratch::with_cancel(None)
    }
}

impl<'a> Scratch<'a> {
    pub fn with_cancel(cancel: Option<&'a (dyn Fn() -> bool + Sync)>) -> Self {
        // Nothing is allocated before it is used: one of these is made per parallel task.
        Scratch { path: String::new(), path_id: NONE, chain: Vec::new(), fold: String::new(), seen: Vec::new(), out: Vec::new(), regexes: Vec::new(), cancel }
    }

    /// The answer name test `slot` gave last, if that was for this same stored name.
    #[inline]
    fn recall(&mut self, slot: usize, name: &[u8]) -> Option<bool> {
        if self.seen.len() <= slot {
            self.seen.resize(slot + 1, Seen::default());
        }
        let last = self.seen[slot];
        (last.at == (name.as_ptr() as usize, name.len())).then_some(last.hit)
    }

    /// Keep the answer of name test `slot` for `name` (after `recall`).
    #[inline]
    fn keep(&mut self, slot: usize, name: &[u8], hit: bool) {
        self.seen[slot] = Seen { at: (name.as_ptr() as usize, name.len()), hit };
    }
}

impl Default for Scratch<'static> {
    fn default() -> Self {
        Self::new()
    }
}

fn cost(n: &CNode) -> u32 {
    match n {
        CNode::All | CNode::Nothing => 0,
        CNode::Leaf(l) => {
            let base = match l.test {
                Test::FileOnly | Test::FolderOnly | Test::Root | Test::Attrib { .. } | Test::Size(..) | Test::Date(..) | Test::DateC(..) | Test::DateA(..) | Test::Parent(..) => 1,
                Test::Ext(_) | Test::Len(..) | Test::Empty(_) | Test::DirBits(_) | Test::Under(_) | Test::ChildCount(..) => 2,
                Test::Content(_) => 100_000,
                Test::Sub(_) | Test::Whole(_) | Test::StartWith(_) | Test::EndWith(_) => 4,
                Test::PathSub(..) => 12,
                Test::Wild(..) => 5,
                Test::Depth(..) => 8,
                Test::Regex(..) => 10,
            };
            if l.on_path {
                base + 20
            } else {
                base
            }
        }
        CNode::Not(b) => cost(b),
        CNode::And(v) | CNode::Or(v) => v.iter().map(cost).sum(),
    }
}

impl Compiled {
    pub fn new(db: &Db, q: &str, opts: &Options) -> Compiled {
        REGEX_SLOTS.with(|c| c.set(0));
        let mut cx = Cx::default();
        let (mut count, mut dupe) = (None, None);
        let root = if opts.regex && !q.trim().is_empty() {
            // Whole query is one regular expression.
            let mods = Mods { regex: true, ..Default::default() };
            let leaf = query::Leaf { kind: LeafKind::Regex(q.to_string()), mods };
            compile_node(db, &Node::Leaf(leaf), opts, &mut cx)
        } else {
            let parsed = query::parse(q);
            cx.errors.extend(parsed.errors);
            count = parsed.count;
            dupe = parsed.dupe;
            compile_node(db, &parsed.root, opts, &mut cx)
        };
        let root = match opts.filter.as_deref().map(str::trim).filter(|f| !f.is_empty()) {
            None => root,
            Some(filter) => {
                let parsed = query::parse(filter);
                cx.errors.extend(parsed.errors);
                let f = compile_node(db, &parsed.root, opts, &mut cx);
                both(f, root)
            }
        };
        let root = match &opts.within {
            None => root,
            // A full path from the index (folder page): spaces at its ends belong to the name,
            // so "x\trail " must not list "x\trail".
            Some(folder) => match db.resolve_path_exact(folder) {
                Some(pid) => {
                    let test = if opts.deep { Test::Under(Arc::new(dirs_under(db, pid))) } else { Test::Parent(pid) };
                    both(CNode::Leaf(CLeaf { test, on_path: false, file_only: false, folder_only: false, memo: None }), root)
                }
                None => CNode::Nothing,
            },
        };
        let expensive = has_content(&root);
        let names_only = names_only(&root);
        let name_first = name_first(&root);
        Compiled { root, names_only, name_first, errors: cx.errors, count, dupe, expensive }
    }

    pub fn is_all(&self) -> bool {
        matches!(self.root, CNode::All)
    }
    pub fn is_nothing(&self) -> bool {
        matches!(self.root, CNode::Nothing)
    }

    #[inline]
    pub fn matches(&self, db: &Db, id: u32, s: &mut Scratch) -> bool {
        // Size and flags as one word (one read of the entry, where the index stores them so).
        let m = db.size(id) << 16 | db.flags(id) as u64;
        eval(&self.root, db, id, m, s)
    }
}

/// `a` AND `b`, with `a` tested first (it is the cheaper, narrower test).
fn both(a: CNode, b: CNode) -> CNode {
    match (a, b) {
        (CNode::Nothing, _) | (_, CNode::Nothing) => CNode::Nothing,
        (CNode::All, x) | (x, CNode::All) => x,
        (CNode::And(mut v), CNode::And(w)) => {
            v.extend(w);
            CNode::And(v)
        }
        (a, CNode::And(mut v)) => {
            v.insert(0, a);
            CNode::And(v)
        }
        (CNode::And(mut v), b) => {
            v.push(b);
            CNode::And(v)
        }
        (a, b) => CNode::And(vec![a, b]),
    }
}

/// Does this search read file contents (`content:`)? Such a search can hold the index for a
/// long time, so callers let other readers go first meanwhile.
pub fn reads_files(q: &str, opts: &Options) -> bool {
    fn has(n: &Node) -> bool {
        match n {
            Node::Leaf(l) => matches!(l.kind, LeafKind::Content(_)),
            Node::Not(b) => has(b),
            Node::And(v) | Node::Or(v) => v.iter().any(has),
            Node::All | Node::Nothing => false,
        }
    }
    opts.allow_content && ((!opts.regex && has(&query::parse(q).root)) || opts.filter.as_deref().is_some_and(|f| has(&query::parse(f).root)))
}

thread_local! {
    static REGEX_SLOTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn zeroed_atomics(n: usize) -> Vec<std::sync::atomic::AtomicU8> {
    let mut v = std::mem::ManuallyDrop::new(vec![0u8; n]);
    // Safety: AtomicU8 has the same size, alignment and bit validity as u8.
    unsafe { Vec::from_raw_parts(v.as_mut_ptr() as *mut std::sync::atomic::AtomicU8, v.len(), v.capacity()) }
}

/// Compilation state: errors, and limits on what one query may allocate. A term like
/// `childcount:` or `empty:` builds a table over the whole index; one search repeating it
/// thousands of times (easily done in a URL) must not exhaust memory.
#[derive(Default)]
struct Cx {
    errors: Vec<String>,
    /// Terms that build a per-index table or compile a regular expression.
    costly: usize,
    /// Tests that keep their last answer in `Scratch::seen`.
    name_tests: usize,
    /// Tables shared by all terms of the query that need the same one.
    child_counts: Vec<(ChildKind, Arc<Vec<u32>>)>,
    nonempty: Option<Arc<Vec<u64>>>,
}

/// Which children a `childcount:` table counts: (files, folders).
type ChildKind = (bool, bool);

/// Most costly terms (regular expressions, `child:`, `empty:`, path searches…) in one search.
const MAX_COSTLY: usize = 32;

fn compile_node(db: &Db, n: &Node, opts: &Options, cx: &mut Cx) -> CNode {
    match n {
        Node::All => CNode::All,
        Node::Nothing => CNode::Nothing,
        Node::And(v) => {
            let mut c: Vec<CNode> = v.iter().map(|x| compile_node(db, x, opts, cx)).collect();
            if c.iter().any(|x| matches!(x, CNode::Nothing)) {
                return CNode::Nothing;
            }
            c.retain(|x| !matches!(x, CNode::All));
            c.sort_by_key(cost);
            match c.len() {
                0 => CNode::All,
                1 => c.pop().unwrap(),
                _ => CNode::And(c),
            }
        }
        Node::Or(v) => {
            let mut c: Vec<CNode> = v.iter().map(|x| compile_node(db, x, opts, cx)).collect();
            if c.iter().any(|x| matches!(x, CNode::All)) {
                return CNode::All;
            }
            c.retain(|x| !matches!(x, CNode::Nothing));
            c.sort_by_key(cost);
            match c.len() {
                0 => CNode::Nothing,
                1 => c.pop().unwrap(),
                _ => CNode::Or(c),
            }
        }
        Node::Not(b) => match compile_node(db, b, opts, cx) {
            CNode::All => CNode::Nothing,
            CNode::Nothing => CNode::All,
            c => CNode::Not(Box::new(c)),
        },
        Node::Leaf(l) => compile_leaf(db, l, opts, cx),
    }
}

fn compile_leaf(db: &Db, l: &query::Leaf, opts: &Options, cx: &mut Cx) -> CNode {
    let m = &l.mods;
    let costly = match &l.kind {
        LeafKind::Regex(_) | LeafKind::EmptyFolder | LeafKind::Child(_) | LeafKind::ChildCount(..) | LeafKind::Parent(_) => true,
        LeafKind::Text(t) => t.contains('\\') || m.path.unwrap_or(opts.path),
        _ => false,
    };
    if costly {
        cx.costly += 1;
        if cx.costly > MAX_COSTLY {
            if cx.costly == MAX_COSTLY + 1 {
                cx.errors.push(format!("the search has too many path, regex, parent:, child: or empty: terms (more than {MAX_COSTLY})"));
            }
            return CNode::Nothing;
        }
    }
    let errors = &mut cx.errors;
    let case = m.case.unwrap_or(opts.case);
    let ww = m.whole_word.unwrap_or(opts.whole_word);
    let mut on_path = m.path.unwrap_or(opts.path);
    let test = match &l.kind {
        LeafKind::Text(t) => {
            if t.contains('\\') && m.path != Some(false) {
                on_path = true;
            }
            if t.contains(['*', '?']) {
                // On the path, the literal end after the last '*' (`C:\Windows\*.dll`) must end
                // the name too: checked first, it saves building most entries' paths.
                let name_end = match t.rfind('*') {
                    Some(i) if on_path && i + 1 < t.len() && !t[i + 1..].contains(['?', '\\']) => Some(TextMatcher::new(&t[i + 1..], case, false)),
                    _ => None,
                };
                Test::Wild(Wild::new(t, case), name_end)
            } else if m.whole_name {
                Test::Whole(TextMatcher::new(t, case, false))
            } else {
                let tm = TextMatcher::new(t, case, ww);
                if on_path && !ww && !tm.needle.is_empty() {
                    on_path = false; // handled inside PathSub
                    cx.name_tests += 1;
                    Test::PathSub(Box::new(PathSub::new(tm, db.len(), cx.name_tests - 1)))
                } else {
                    Test::Sub(tm)
                }
            }
        }
        LeafKind::Regex(r) => match regex::bytes::RegexBuilder::new(r).case_insensitive(!case).size_limit(8 << 20).build() {
            Ok(re) => {
                let slot = REGEX_SLOTS.with(|c| {
                    let v = c.get();
                    c.set(v + 1);
                    v
                });
                Test::Regex(re, slot)
            }
            Err(e) => {
                errors.push(format!("regex: {e}"));
                return CNode::Nothing;
            }
        },
        LeafKind::Ext(list) => Test::Ext(list.iter().map(|e| e.as_bytes().to_vec()).collect()),
        LeafKind::Size(Cmp::Range(a, b)) => Test::Size(*a, *b),
        LeafKind::DateModified(Cmp::Range(a, b)) => Test::Date(*a, *b),
        LeafKind::DateCreated(Cmp::Range(a, b)) => {
            if !db.has_ctime {
                errors.push("date created is not indexed (Tools → Options → Index date created)".into());
                return CNode::Nothing;
            }
            Test::DateC(*a, *b)
        }
        LeafKind::DateAccessed(Cmp::Range(a, b)) => {
            if !db.has_atime {
                errors.push("date accessed is not indexed (Tools → Options → Index date accessed)".into());
                return CNode::Nothing;
            }
            Test::DateA(*a, *b)
        }
        LeafKind::Parent(p) => match db.resolve_path(p) {
            Some(id) => Test::Parent(id),
            None => return CNode::Nothing,
        },
        LeafKind::Attrib { set, unset } => Test::Attrib { set: *set, unset: *unset },
        LeafKind::Len(Cmp::Range(a, b)) => Test::Len(*a, *b),
        LeafKind::Depth(Cmp::Range(a, b)) => Test::Depth(*a, *b),
        LeafKind::StartWith(t) => Test::StartWith(TextMatcher::new(t, case, false)),
        LeafKind::EndWith(t) => Test::EndWith(TextMatcher::new(t, case, false)),
        LeafKind::Root => Test::Root,
        LeafKind::EmptyFolder => Test::Empty(cx.nonempty.get_or_insert_with(|| Arc::new(nonempty_dirs(db))).clone()),
        LeafKind::FileOnly => Test::FileOnly,
        LeafKind::FolderOnly => Test::FolderOnly,
        LeafKind::Child(pat) => Test::DirBits(Arc::new(dirs_with_child(db, pat, case))),
        LeafKind::ChildCount(Cmp::Range(a, b), files, folders) => {
            let k = (*files, *folders);
            let counts = match cx.child_counts.iter().find(|(key, _)| *key == k) {
                Some((_, c)) => c.clone(),
                None => {
                    let c = Arc::new(child_counts(db, *files, *folders));
                    cx.child_counts.push((k, c.clone()));
                    c
                }
            };
            Test::ChildCount(counts, *a, *b)
        }
        LeafKind::Content(t) => {
            if !opts.allow_content {
                errors.push("content: searches are not available here".into());
                return CNode::Nothing;
            }
            Test::Content(ContentMatcher::new(t, case))
        }
    };
    // Only text tests read the path; for the others (size:, ext:…, with Match path on) it
    // would only add the path's cost and order them after the text tests.
    let on_path = on_path && matches!(test, Test::Sub(_) | Test::Whole(_) | Test::Wild(..) | Test::Regex(..) | Test::StartWith(_) | Test::EndWith(_));
    // `ext:` never matches a folder. Said here, the test itself reads only the name.
    let file_only = m.file_only || matches!(test, Test::Ext(_));
    // The tests on the name alone that cost more than looking up their last answer.
    let memo = if !on_path && matches!(test, Test::Sub(_) | Test::Wild(..) | Test::Regex(..) | Test::Ext(_)) {
        cx.name_tests += 1;
        Some(cx.name_tests - 1)
    } else {
        None
    };
    CNode::Leaf(CLeaf { test, on_path, file_only, folder_only: m.folder_only, memo })
}

/// Is the name of (nearly) every entry read, whatever the other tests say? True when the
/// test tried first reads names.
fn name_first(n: &CNode) -> bool {
    match n {
        CNode::All | CNode::Nothing => false,
        CNode::Not(b) => name_first(b),
        // Children are tried in order: the first one sees every entry.
        CNode::And(v) | CNode::Or(v) => v.first().is_some_and(name_first),
        CNode::Leaf(l) => match &l.test {
            Test::Sub(_) | Test::Whole(_) | Test::Wild(..) | Test::Regex(..) | Test::StartWith(_) | Test::EndWith(_) | Test::Ext(_) | Test::Len(..) => !l.on_path,
            // Without a backslash the needle is looked for in every name not below a match.
            Test::PathSub(p) => p.split.is_none(),
            _ => false,
        },
    }
}

/// Does the search read nothing of an entry but its name (and whether that is ASCII)?
fn names_only(n: &CNode) -> bool {
    match n {
        CNode::All | CNode::Nothing => true,
        CNode::Not(b) => names_only(b),
        CNode::And(v) | CNode::Or(v) => v.iter().all(names_only),
        CNode::Leaf(l) => {
            !l.on_path && !l.file_only && !l.folder_only && matches!(l.test, Test::Sub(_) | Test::Whole(_) | Test::Wild(..) | Test::Regex(..) | Test::StartWith(_) | Test::EndWith(_) | Test::Len(..))
        }
    }
}

fn has_content(n: &CNode) -> bool {
    match n {
        CNode::Leaf(l) => matches!(l.test, Test::Content(_)),
        CNode::Not(b) => has_content(b),
        CNode::And(v) | CNode::Or(v) => v.iter().any(has_content),
        _ => false,
    }
}

/// Bits of the folders that have at least one child whose name matches `pat`.
/// A pass over every name, so in parallel like the search itself.
fn dirs_with_child(db: &Db, pat: &str, case: bool) -> Vec<u64> {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    let bits: Vec<AtomicU64> = (0..db.len() / 64 + 1).map(|_| AtomicU64::new(0)).collect();
    let wild = pat.contains(['*', '?']);
    let w = if wild { Some(Wild::new(pat, case)) } else { None };
    let tm = TextMatcher::new(pat, case, false);
    db.by_name.par_chunks(CHUNK).for_each_init(String::new, |fold, chunk| {
        for &id in chunk {
            let p = db.parent(id);
            if p == NONE || db.flags(id) & f::ROOT != 0 {
                continue;
            }
            let (word, bit) = (&bits[p as usize / 64], 1u64 << (p % 64));
            if word.load(Relaxed) & bit != 0 {
                continue;
            }
            let name = db.name_bytes(id);
            let ascii = db.flags(id) & f::ASCII != 0;
            let hit = match &w {
                Some(w) => w.is_match(name, ascii, fold),
                None => tm.is_match(name, ascii, fold),
            };
            if hit {
                word.fetch_or(bit, Relaxed);
            }
        }
    });
    bits.into_iter().map(AtomicU64::into_inner).collect()
}

/// Bits of `top` and of every folder below it, at any depth. A folder's way up is walked only
/// until a folder whose answer is known, so the whole pass visits each folder once.
fn dirs_under(db: &Db, top: u32) -> Vec<u64> {
    let bit = |v: &[u64], id: u32| v[id as usize / 64] & (1 << (id % 64)) != 0;
    let set = |v: &mut [u64], id: u32| v[id as usize / 64] |= 1 << (id % 64);
    let n = db.len();
    let mut under = vec![0u64; n / 64 + 1];
    let mut seen = under.clone();
    if top as usize >= n {
        return under;
    }
    set(&mut under, top);
    set(&mut seen, top);
    let mut chain: Vec<u32> = Vec::new();
    for id in 0..n as u32 {
        if !db.is_dir(id) || bit(&seen, id) {
            continue;
        }
        chain.clear();
        let mut cur = id;
        let inside = loop {
            if bit(&seen, cur) {
                break bit(&under, cur);
            }
            chain.push(cur);
            let p = db.parent(cur);
            if p as usize >= n || db.flags(cur) & f::ROOT != 0 || chain.len() > 16384 {
                break false;
            }
            cur = p;
        };
        for &c in &chain {
            set(&mut seen, c);
            if inside {
                set(&mut under, c);
            }
        }
    }
    under
}

fn child_counts(db: &Db, files: bool, folders: bool) -> Vec<u32> {
    use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
    // Counted on several threads (it was the one part of a `childcount:` search that ran on
    // one: 4 of its 4.5 ms). In at most 8 pieces: with more, the threads mostly wait for each
    // other's counters. (No count can pass u32::MAX: there are fewer entries than that.)
    let counts: Vec<AtomicU32> = vec![0u32; db.len()].into_iter().map(AtomicU32::new).collect();
    db.by_name.par_iter().with_min_len((db.by_name.len() / 8).max(16384)).for_each(|&id| {
        let p = db.parent(id);
        if p == NONE || db.flags(id) & f::ROOT != 0 {
            return;
        }
        let d = db.is_dir(id);
        if (d && folders) || (!d && files) {
            counts[p as usize].fetch_add(1, Relaxed);
        }
    });
    counts.into_iter().map(AtomicU32::into_inner).collect()
}

fn nonempty_dirs(db: &Db) -> Vec<u64> {
    let mut bits = vec![0u64; db.len() / 64 + 1];
    for &id in &db.by_name {
        let p = db.parent(id);
        if p != NONE {
            bits[p as usize / 64] |= 1 << (p % 64);
        }
    }
    bits
}

#[inline]
fn eval(n: &CNode, db: &Db, id: u32, m: u64, s: &mut Scratch) -> bool {
    match n {
        CNode::All => true,
        CNode::Nothing => false,
        CNode::And(v) => v.iter().all(|c| eval(c, db, id, m, s)),
        CNode::Or(v) => v.iter().any(|c| eval(c, db, id, m, s)),
        CNode::Not(b) => !eval(b, db, id, m, s),
        CNode::Leaf(l) => leaf_match(l, db, id, m, s),
    }
}

#[inline]
fn ext_of(name: &[u8]) -> &[u8] {
    match memchr::memrchr(b'.', name) {
        Some(p) => &name[p + 1..],
        None => &[],
    }
}

#[inline]
fn in_range(v: i64, a: i64, b: i64) -> bool {
    v >= a && v <= b
}

#[inline]
fn leaf_match(l: &CLeaf, db: &Db, id: u32, m: u64, s: &mut Scratch) -> bool {
    let is_dir = m as u16 & f::DIR != 0;
    if (l.file_only && is_dir) || (l.folder_only && !is_dir) {
        return false;
    }
    let Some(slot) = l.memo else { return leaf_test(l, db, id, m, s) };
    // A test on the name alone: its last answer holds for the same stored name (see `Seen`).
    let name = db.name_bytes(id);
    if let Some(hit) = s.recall(slot, name) {
        return hit;
    }
    let hit = leaf_test(l, db, id, m, s);
    s.keep(slot, name, hit);
    hit
}

#[inline(always)]
fn leaf_test(l: &CLeaf, db: &Db, id: u32, m: u64, s: &mut Scratch) -> bool {
    let fl = m as u16;
    let is_dir = fl & f::DIR != 0;
    // Choose the haystack: the name, or the full path (computed lazily, once per entry).
    macro_rules! hay {
        () => {{
            if l.on_path {
                if s.path_id != id {
                    db.path_into_with(id, &mut s.path, &mut s.chain);
                    s.path_id = id;
                }
                (s.path.as_bytes(), false)
            } else {
                (db.name_bytes(id), fl & f::ASCII != 0)
            }
        }};
    }
    match &l.test {
        Test::Sub(t) => {
            let (h, a) = hay!();
            t.is_match(h, a, &mut s.fold)
        }
        Test::Whole(t) => {
            let (h, _) = hay!();
            t.equals(h, &mut s.fold)
        }
        Test::Wild(w, name_end) => {
            if name_end.as_ref().is_some_and(|e| !e.ends(db.name_bytes(id), &mut s.fold)) {
                return false;
            }
            let (h, a) = hay!();
            w.is_match(h, a, &mut s.fold)
        }
        Test::Regex(re, slot) => {
            let (h, _) = hay!();
            if s.regexes.len() <= *slot {
                s.regexes.resize(*slot + 1, None);
            }
            s.regexes[*slot].get_or_insert_with(|| re.clone()).is_match(h)
        }
        Test::PathSub(p) => p.is_match(db, id, fl, s),
        Test::StartWith(t) => {
            let (h, _) = hay!();
            t.starts(h, &mut s.fold)
        }
        Test::EndWith(t) => {
            let (h, _) = hay!();
            t.ends(h, &mut s.fold)
        }
        Test::Ext(list) => {
            // (Files only: `file_only` is set for this test.)
            let e = ext_of(db.name_bytes(id));
            list.iter().any(|x| x.len() == e.len() && (x.eq_ignore_ascii_case(e) || crate::util::eq_fold(x, e)))
        }
        Test::Size(a, b) => !is_dir && in_range((m >> 16) as i64, *a, *b),
        Test::Date(a, b) => {
            let t = db.mtime(id);
            t != 0 && in_range(t as i64, *a, *b)
        }
        Test::DateC(a, b) => {
            let t = db.ctime(id);
            t != 0 && in_range(t as i64, *a, *b)
        }
        Test::DateA(a, b) => {
            let t = db.atime(id);
            t != 0 && in_range(t as i64, *a, *b)
        }
        Test::Parent(p) => db.parent(id) == *p && fl & f::ROOT == 0,
        Test::Attrib { set, unset } => fl & set == *set && fl & unset == 0,
        Test::Len(a, b) => {
            let n = db.name_bytes(id);
            let len = if fl & f::ASCII != 0 { n.len() } else { std::str::from_utf8(n).map(|s| s.chars().count()).unwrap_or(n.len()) };
            in_range(len as i64, *a, *b)
        }
        Test::Depth(a, b) => in_range(db.depth(id) as i64, *a, *b),
        Test::Root => fl & f::ROOT != 0,
        Test::Empty(bits) => is_dir && bits.get(id as usize / 64).map(|w| w & (1 << (id % 64)) == 0).unwrap_or(true),
        Test::FileOnly => !is_dir,
        Test::FolderOnly => is_dir,
        Test::DirBits(bits) => is_dir && bits.get(id as usize / 64).is_some_and(|w| w & (1 << (id % 64)) != 0),
        Test::Under(bits) => {
            let p = db.parent(id);
            fl & f::ROOT == 0 && bits.get(p as usize / 64).is_some_and(|w| w & (1 << (p % 64)) != 0)
        }
        Test::ChildCount(counts, a, b) => is_dir && in_range(counts.get(id as usize).copied().unwrap_or(0) as i64, *a, *b),
        Test::Content(cm) => {
            if is_dir || fl & f::OFFLINE != 0 {
                return false;
            }
            if s.path_id != id {
                db.path_into_with(id, &mut s.path, &mut s.chain);
                s.path_id = id;
            }
            let path = std::mem::take(&mut s.path);
            let r = cm.file_matches(&path, s.cancel);
            s.path = path;
            r
        }
    }
}

// ------------------------------------------------------------------ path substring matching

/// What a path search knows about a folder (one byte per entry, 0 = not looked at yet).
const DIR_KNOWN: u8 = 1;
/// The folder's path contains the needle, so every path below it does.
const DIR_HAS: u8 = 2;
/// The folder's path ends with what the needle has before its last backslash.
const DIR_ENDS: u8 = 4;

/// Substring test on the full path that builds no paths.
///
/// A path is the parent folder's path, a backslash and the name. So the needle is found in it
/// when it is in the parent's path, or (having no backslash) in the name, or across the two:
/// then its last backslash is the one between them, the parent's path ends with what the needle
/// has before that backslash and the name starts with what it has after. All that matters of a
/// folder is therefore two bits, worked out once per folder and shared by the threads; an
/// entry costs a look at its parent's bits and at most one comparison with its name.
struct PathSub {
    tm: TextMatcher,
    /// The needle before and after its last backslash, when it has one.
    split: Option<(Vec<u8>, Vec<u8>)>,
    /// One byte per entry: the `DIR_*` bits of the folders.
    dirs: Vec<std::sync::atomic::AtomicU8>,
    /// Where `Scratch` keeps the last answer of the test of the name itself (`Seen`).
    memo: usize,
}

impl PathSub {
    fn new(tm: TextMatcher, entries: usize, memo: usize) -> PathSub {
        let split = memchr::memrchr(b'\\', &tm.needle).map(|k| (tm.needle[..k].to_vec(), tm.needle[k + 1..].to_vec()));
        PathSub { tm, split, dirs: zeroed_atomics(entries), memo }
    }

    /// Does the full path of `id` contain the needle?
    fn is_match(&self, db: &Db, id: u32, fl: u16, s: &mut Scratch) -> bool {
        let p = db.parent(id);
        let name = db.name_bytes(id);
        let ascii = fl & f::ASCII != 0;
        if fl & f::ROOT != 0 || p == NONE {
            // A root's name is its whole path.
            return self.tm.is_match(name, ascii, &mut s.fold);
        }
        let above = self.dir(db, p, s);
        if above & DIR_HAS != 0 {
            return true;
        }
        if self.split.is_some() {
            return self.joins(above, name, ascii, &mut s.fold);
        }
        // In the name itself: one answer per distinct name (see `Seen`).
        if let Some(hit) = s.recall(self.memo, name) {
            return hit;
        }
        let hit = self.tm.is_match(name, ascii, &mut s.fold);
        s.keep(self.memo, name, hit);
        hit
    }

    /// Does the needle end in `name`, an entry in a folder with the bits `above`?
    #[inline]
    fn joins(&self, above: u8, name: &[u8], ascii: bool, fold: &mut String) -> bool {
        match &self.split {
            None => self.tm.is_match(name, ascii, fold),
            Some((_, after)) => {
                above & DIR_ENDS != 0 && {
                    let name = self.tm.prep(name, fold);
                    name.len() >= after.len() && self.tm.same(&name[..after.len()], after)
                }
            }
        }
    }

    /// The bits of folder `d`.
    #[inline]
    fn dir(&self, db: &Db, d: u32, s: &mut Scratch) -> u8 {
        match self.dirs.get(d as usize).map(|c| c.load(std::sync::atomic::Ordering::Relaxed)) {
            Some(0) => self.dir_new(db, d, s),
            Some(bits) => bits,
            None => DIR_KNOWN,
        }
    }

    /// Work out the bits of `d`, which has none yet, and of its ancestors that have none:
    /// up to the nearest folder that has them (or a root), then back down.
    fn dir_new(&self, db: &Db, d: u32, s: &mut Scratch) -> u8 {
        use std::sync::atomic::Ordering::Relaxed;
        let mut chain = std::mem::take(&mut s.chain);
        chain.clear();
        let mut cur = d;
        let mut above = loop {
            let fl = db.flags(cur);
            let p = db.parent(cur);
            let root = fl & f::ROOT != 0 || p == NONE;
            if root || chain.len() >= 16384 {
                let bits = if root {
                    let has = self.tm.is_match(db.name_bytes(cur), fl & f::ASCII != 0, &mut s.fold);
                    DIR_KNOWN
                        | if has {
                            DIR_HAS
                        } else if self.ends(db, cur, &mut s.fold) {
                            DIR_ENDS
                        } else {
                            0
                        }
                } else {
                    // Absurdly deep (or a loop, in a damaged index): from the path as shown.
                    let mut full = String::new();
                    db.path_into(cur, &mut full);
                    let has = self.tm.is_match(full.as_bytes(), false, &mut s.fold);
                    let ends = !has
                        && self.split.as_ref().is_some_and(|(before, _)| {
                            let full = self.tm.prep(full.as_bytes(), &mut s.fold);
                            full.len() >= before.len() && self.tm.same(&full[full.len() - before.len()..], before)
                        });
                    DIR_KNOWN
                        | if has {
                            DIR_HAS
                        } else if ends {
                            DIR_ENDS
                        } else {
                            0
                        }
                };
                if let Some(cell) = self.dirs.get(cur as usize) {
                    cell.store(bits, Relaxed);
                }
                break bits;
            }
            chain.push(cur);
            match self.dirs.get(p as usize).map(|c| c.load(Relaxed)) {
                Some(0) => cur = p,
                Some(bits) => break bits,
                None => break DIR_KNOWN,
            }
        };
        for &c in chain.iter().rev() {
            let has = above & DIR_HAS != 0 || self.joins(above, db.name_bytes(c), db.flags(c) & f::ASCII != 0, &mut s.fold);
            above = DIR_KNOWN
                | if has {
                    DIR_HAS
                } else if self.ends(db, c, &mut s.fold) {
                    DIR_ENDS
                } else {
                    0
                };
            if let Some(cell) = self.dirs.get(c as usize) {
                cell.store(above, Relaxed);
            }
        }
        s.chain = chain;
        above
    }

    /// Does the path of folder `d` end with what the needle has before its last backslash?
    /// Compared name by name from the end, like `Db::path_is`: nearly always decided by `d`'s
    /// own name.
    fn ends(&self, db: &Db, d: u32, fold: &mut String) -> bool {
        let Some((before, _)) = &self.split else { return false };
        let mut want: &[u8] = before;
        let mut cur = d;
        for _ in 0..16384 {
            if cur as usize >= self.dirs.len() {
                return false;
            }
            let p = db.parent(cur);
            let name = self.tm.prep(db.name_bytes(cur), fold);
            // A root's name is its whole path: whatever is left must end it.
            let sep = if db.flags(cur) & f::ROOT != 0 || p == NONE { None } else { memchr::memrchr(b'\\', want) };
            let Some(k) = sep else {
                return name.len() >= want.len() && self.tm.same(&name[name.len() - want.len()..], want);
            };
            if !self.tm.same(name, &want[k + 1..]) {
                return false;
            }
            want = &want[..k];
            cur = p;
        }
        false
    }
}

// ------------------------------------------------------------------ search + sort

const CHUNK: usize = 16 * 1024;
/// From this many results on, the chunks' matches are joined in parallel,
const JOIN_PAR: usize = 128 * 1024;
/// by this many tasks: measured on 32 threads, 4 are quicker than one and than all of them.
const JOIN_TASKS: usize = 4;

/// Entries whose names are read ahead of testing them, where that helps (see `scan_chunk`).
const AHEAD: usize = 32;

/// Are the ids of this stretch of `by_name` out of order? After a compaction they count up
/// by one, and the names lie in that order too.
fn scattered(chunk: &[u32]) -> bool {
    match (chunk.first(), chunk.last()) {
        (Some(&a), Some(&b)) => b.wrapping_sub(a) as usize >= 2 * chunk.len(),
        _ => false,
    }
}

/// Read the ends of the names of `ids`. Nothing is done with them: it brings them into the
/// processor's cache, several at a time instead of one after the other as the tests get to
/// them.
fn read_ahead(db: &Db, ids: &[u32]) {
    let mut ends = 0u8;
    for &id in ids {
        let name = db.name_bytes(id);
        ends ^= name.first().copied().unwrap_or(0) ^ name.last().copied().unwrap_or(0);
    }
    std::hint::black_box(ends);
}

/// The matches of one chunk of `by_name`, in order.
fn scan_chunk(c: &Compiled, db: &Db, chunk: &[u32], s: &mut Scratch) -> Vec<u32> {
    // Collected in a buffer kept from chunk to chunk and returned at their exact size: one
    // allocation per chunk, none when it has no match.
    let mut out = std::mem::take(&mut s.out);
    out.clear();
    // In an index not compacted since it was built or loaded (ids in the order the entries
    // were found, names stored in that order), going through the names in name order is a
    // cache miss per entry, and waiting for those is most of the search. Reading the names of
    // the next few entries first lets the misses overlap; in a compacted index it would only
    // cost time, so it is done for stretches of ids that are out of order.
    let step = if c.name_first && scattered(chunk) { AHEAD } else { chunk.len().max(1) };
    let (mut last, mut hit) = ((0usize, 0usize), false);
    for group in chunk.chunks(step) {
        if step == AHEAD {
            read_ahead(db, group);
        }
        if c.names_only {
            // One answer per distinct name (see `Seen`): the neighbours with the same stored
            // name take it without being looked at.
            for &id in group {
                let name = db.name_bytes(id);
                let at = (name.as_ptr() as usize, name.len());
                if at != last {
                    last = at;
                    hit = c.matches(db, id, s);
                }
                if hit {
                    out.push(id);
                }
            }
        } else {
            for &id in group {
                if c.matches(db, id, s) {
                    out.push(id);
                }
            }
        }
    }
    let found = out.to_vec();
    s.out = out;
    found
}

/// Join the chunks' matches. Most of the cost of a large result is the fresh memory it goes
/// to, which a few threads take up together.
fn join(parts: Vec<Vec<u32>>) -> Vec<u32> {
    let total: usize = parts.iter().map(|p| p.len()).sum();
    if total < JOIN_PAR {
        let mut ids = Vec::with_capacity(total);
        for p in &parts {
            ids.extend_from_slice(p);
        }
        return ids;
    }
    let mut ids = vec![0u32; total];
    let mut slots = Vec::with_capacity(parts.len());
    let mut rest = &mut ids[..];
    for p in &parts {
        let (head, tail) = std::mem::take(&mut rest).split_at_mut(p.len());
        slots.push(head);
        rest = tail;
    }
    slots.into_par_iter().zip(parts.par_iter()).with_min_len(parts.len().div_ceil(JOIN_TASKS)).for_each(|(to, from)| to.copy_from_slice(from));
    ids
}

/// Run a search. `cancel` is polled between chunks; returns None when cancelled.
pub fn search(db: &Db, q: &str, opts: &Options, sort: SortKey, ascending: bool, cancel: &(dyn Fn() -> bool + Sync)) -> Option<Results> {
    let t0 = Instant::now();
    let c = Compiled::new(db, q, opts);
    // Content searches do disk I/O per candidate: small chunks keep cancellation prompt and
    // spread the I/O over all workers.
    let chunk_len = if c.expensive { 64 } else { CHUNK };
    let mut ids: Vec<u32> = if c.is_all() {
        db.by_name.clone()
    } else if c.is_nothing() {
        Vec::new()
    } else {
        let parts: Vec<Vec<u32>> =
            db.by_name.par_chunks(chunk_len).map_init(|| Scratch::with_cancel(Some(cancel)), |s, chunk| if cancel() { Vec::new() } else { scan_chunk(&c, db, chunk, s) }).collect();
        if cancel() {
            return None;
        }
        join(parts)
    };
    if cancel() {
        return None;
    }
    match c.dupe {
        // Names: equal (case-insensitive) names are adjacent in name order.
        Some(Dupe::Name) => retain_runs(&mut ids, |a, b| crate::util::eq_fold(db.name_bytes(a), db.name_bytes(b))),
        Some(Dupe::Size) => {
            ids.retain(|&id| !db.is_dir(id));
            if sort == SortKey::Name {
                // Group equal sizes together (largest first), names within a group.
                sort_by_key(&mut ids, |id| u64::MAX - db.size(id));
                retain_runs(&mut ids, |a, b| db.size(a) == db.size(b));
            } else {
                // Keep name order for the sort below (its ties). foldhash, not std's SipHash.
                let mut n: hashbrown::HashMap<u64, u32> = hashbrown::HashMap::new();
                for &id in &ids {
                    *n.entry(db.size(id)).or_insert(0) += 1;
                }
                ids.retain(|&id| n.get(&db.size(id)).copied().unwrap_or(0) > 1);
            }
        }
        None => {}
    }
    if !(c.dupe == Some(Dupe::Size) && sort == SortKey::Name) {
        sort_results(db, &mut ids, sort, ascending);
    }
    if let Some(n) = c.count {
        ids.truncate(n);
    }
    Some(Results { ids, epoch: db.epoch, generation: db.generation, elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0, errors: c.errors, expensive: c.expensive })
}

/// Keep the ids equal to a neighbour (`same`), in a list where equal ones are adjacent: the
/// groups of two or more. Neighbours are compared in parallel.
fn retain_runs(ids: &mut Vec<u32>, same: impl Fn(u32, u32) -> bool + Sync) {
    let eq: Vec<bool> = ids.par_windows(2).map(|w| same(w[0], w[1])).collect();
    let mut i = 0;
    ids.retain(|_| {
        let keep = (i > 0 && eq[i - 1]) || eq.get(i).copied().unwrap_or(false);
        i += 1;
        keep
    });
}

// ------------------------------------------------------------------ sorting by an integer key
//
// Results arrive in name order; another order is a stable sort by one integer key per result
// (ties keep name order). Done as a least-significant-digit radix sort: the keys are reduced
// to their range and moved a digit at a time, a few linear passes where a comparison sort
// needs ~20 for a million results, and each pass splits evenly over the threads.

/// Below this many results a comparison sort is quicker than setting up radix passes.
const RADIX_MIN: usize = 4096;
/// Bits per radix digit: 11 sort a path rank or a date in two or three passes. Each task of
/// a pass sets up a slice per digit value, which is why they are not wider still.
const RADIX_BITS: u32 = 11;
/// Results per parallel task of a sort: fewer are not worth another thread.
const SORT_TASK: usize = 32 * 1024;
/// Most parallel tasks of a sort. Every pass has to get all of them going twice; measured on
/// 32 threads, more than 8 cost more in that than they return (and the passes are bound by
/// memory, not by the processor).
const SORT_MAX_TASKS: usize = 8;

fn sort_tasks(n: usize) -> usize {
    (n / SORT_TASK).clamp(1, rayon::current_num_threads().min(SORT_MAX_TASKS))
}

/// Stable sort of name-ordered ids by a 64-bit key (sizes, extensions).
fn sort_by_key(ids: &mut [u32], key: impl Fn(u32) -> u64 + Sync) {
    let tasks = sort_tasks(ids.len());
    sort_by_key_in(ids, key, tasks);
}

/// Stable sort of name-ordered ids by a 32-bit key (dates, path ranks).
fn sort_by_key32(ids: &mut [u32], key: impl Fn(u32) -> u32 + Sync) {
    let tasks = sort_tasks(ids.len());
    sort_by_key32_in(ids, key, tasks);
}

/// Comparison sort of (key, position) pairs: for few results, and for keys too wide to pack.
fn sort_pairs(ids: &mut [u32], mut idx: Vec<(u64, u32)>, parallel: bool) {
    // The position makes the unstable sort stable.
    if parallel {
        idx.par_sort_unstable();
    } else {
        idx.sort_unstable();
    }
    // The key slot then holds the id: no third array.
    for e in idx.iter_mut() {
        e.0 = ids[e.1 as usize] as u64;
    }
    for (d, e) in ids.iter_mut().zip(&idx) {
        *d = e.0 as u32;
    }
}

/// Run `f` over `out` and `src` in pieces of `per` elements, in parallel when there is more
/// than one piece; `f` also gets the index of its piece's first element.
fn for_pieces<A: Send, B: Sync, R: Send>(out: &mut [A], src: &[B], per: usize, f: impl Fn(usize, &mut [A], &[B]) -> R + Sync) -> Vec<R> {
    if src.len() <= per {
        vec![f(0, out, src)]
    } else {
        out.par_chunks_mut(per).zip(src.par_chunks(per)).enumerate().map(|(t, (o, s))| f(t * per, o, s)).collect()
    }
}

/// `sort_by_key` on `tasks` parallel tasks (1 = on this thread alone).
///
/// Each key is packed above the result's position, which the last pass turns back into the id.
fn sort_by_key_in(ids: &mut [u32], key: impl Fn(u32) -> u64 + Sync, tasks: usize) {
    let n = ids.len();
    if n < 2 {
        return;
    }
    if n < RADIX_MIN {
        let idx = ids.iter().zip(0u32..).map(|(&id, i)| (key(id), i)).collect();
        return sort_pairs(ids, idx, false);
    }
    let per = n.div_ceil(tasks.clamp(1, n));
    // Keys, and their range.
    let mut a = vec![0u64; n];
    let ranges = for_pieces(&mut a, ids, per, |_, out, src| {
        let (mut lo, mut hi) = (u64::MAX, 0u64);
        for (o, &id) in out.iter_mut().zip(src) {
            let k = key(id);
            *o = k;
            lo = lo.min(k);
            hi = hi.max(k);
        }
        (lo, hi)
    });
    let lo = ranges.iter().map(|r| r.0).min().unwrap_or(0);
    let hi = ranges.iter().map(|r| r.1).max().unwrap_or(0);
    if lo == hi {
        return; // one key: the name order stands
    }
    let key_bits = 64 - (hi - lo).leading_zeros();
    let pos_bits = 64 - ((n - 1) as u64).leading_zeros();
    if key_bits + pos_bits > 64 {
        let idx = a.iter().zip(0u32..).map(|(&k, i)| (k, i)).collect();
        drop(a);
        return sort_pairs(ids, idx, true);
    }
    let passes = key_bits.div_ceil(RADIX_BITS);
    let bits = key_bits.div_ceil(passes);
    let mut b = vec![0u64; n];
    let (mut src, mut dst) = (&mut a[..], &mut b[..]);
    for p in 0..passes {
        // The first pass packs the keys as it reads them.
        let prep = if p == 0 { Prep { sub: lo, shl: pos_bits, index: true } } else { Prep::NONE };
        radix_pass(src, dst, pos_bits + p * bits, bits, per, prep, Emit::SAME);
        std::mem::swap(&mut src, &mut dst);
    }
    // `src` is sorted. Positions back to ids: by way of `dst`, as `ids` is still being read.
    let mask = (1u64 << pos_bits) - 1;
    let old: &[u32] = ids;
    for_pieces(dst, src, per, |_, out, sorted| {
        for (d, &e) in out.iter_mut().zip(sorted) {
            *d = old[(e & mask) as usize] as u64;
        }
    });
    for_pieces(ids, dst, per, |_, out, src| {
        for (d, &e) in out.iter_mut().zip(src) {
            *d = e as u32;
        }
    });
}

/// `sort_by_key32` on `tasks` parallel tasks (1 = on this thread alone).
///
/// Key and id fit one u64 together, so the last pass writes the ids straight back.
fn sort_by_key32_in(ids: &mut [u32], key: impl Fn(u32) -> u32 + Sync, tasks: usize) {
    let n = ids.len();
    if n < 2 {
        return;
    }
    if n < RADIX_MIN {
        let idx = ids.iter().zip(0u32..).map(|(&id, i)| (key(id) as u64, i)).collect();
        return sort_pairs(ids, idx, false);
    }
    let per = n.div_ceil(tasks.clamp(1, n));
    let mut a = vec![0u64; n];
    // Keys with their range, and the highest id.
    let ranges = for_pieces(&mut a, ids, per, |_, out, src| {
        let (mut lo, mut hi, mut top) = (u32::MAX, 0u32, 0u32);
        for (o, &id) in out.iter_mut().zip(src) {
            let k = key(id);
            *o = (k as u64) << 32 | id as u64;
            lo = lo.min(k);
            hi = hi.max(k);
            top = top.max(id);
        }
        (lo, hi, top)
    });
    let lo = ranges.iter().map(|r| r.0).min().unwrap_or(0);
    let hi = ranges.iter().map(|r| r.1).max().unwrap_or(0);
    if lo == hi {
        return;
    }
    let key_bits = 32 - (hi - lo).leading_zeros();
    let passes = key_bits.div_ceil(RADIX_BITS);
    let bits = key_bits.div_ceil(passes);
    // The first pass takes the lowest key off them all.
    let rebase = Prep { sub: (lo as u64) << 32, shl: 0, index: false };
    let id_bits = 32 - ranges.iter().map(|r| r.2).max().unwrap_or(0).leading_zeros();
    if passes == 2 && key_bits - bits + id_bits <= 32 {
        // Two digits (path ranks): without the first digit, what is left of the key fits a
        // u32 with the id. `ids` itself then holds the half-sorted elements and no second
        // buffer is needed, which matters: fresh memory costs more here than the passes do.
        let id_mask = (1u64 << id_bits) - 1;
        let narrow = Emit { high: !((1u64 << (32 + bits)) - 1), shr: 32 + bits - id_bits, low: id_mask };
        radix_pass(&a, ids, 32, bits, per, rebase, narrow);
        radix_pass(ids, &mut a, id_bits, key_bits - bits, per, Prep::NONE, Emit { high: 0, shr: 0, low: id_mask });
        for_pieces(ids, &a, per, |_, out, src| {
            for (d, &e) in out.iter_mut().zip(src) {
                *d = e as u32;
            }
        });
        return;
    }
    let mut b = if passes > 1 { vec![0u64; n] } else { Vec::new() };
    let (mut src, mut dst) = (&mut a[..], &mut b[..]);
    for p in 0..passes {
        let prep = if p == 0 { rebase } else { Prep::NONE };
        if p + 1 == passes {
            radix_pass(src, ids, 32 + p * bits, bits, per, prep, Emit::SAME);
        } else {
            radix_pass(src, dst, 32 + p * bits, bits, per, prep, Emit::SAME);
            std::mem::swap(&mut src, &mut dst);
        }
    }
}

/// How a radix pass reads an element: `(x - sub) << shl`, with the element's index in the
/// freed low bits when `index` is set. The first pass packs or rebases the raw keys this way.
#[derive(Clone, Copy)]
struct Prep {
    sub: u64,
    shl: u32,
    index: bool,
}

impl Prep {
    const NONE: Prep = Prep { sub: 0, shl: 0, index: false };

    #[inline]
    fn apply(self, i: usize, x: u64) -> u64 {
        (x - self.sub) << self.shl | if self.index { i as u64 } else { 0 }
    }
}

/// What a radix pass writes for an element `x`: `(x & high) >> shr | x & low`. That is the
/// element itself, or its id alone, or the element with the digits already sorted by cut out
/// from between key and id.
#[derive(Clone, Copy)]
struct Emit {
    high: u64,
    shr: u32,
    low: u64,
}

impl Emit {
    const SAME: Emit = Emit { high: !0, shr: 0, low: 0 };

    #[inline]
    fn apply(self, x: u64) -> u64 {
        (x & self.high) >> self.shr | x & self.low
    }
}

/// An element of a radix pass: a whole u64, or (once it fits) its low half.
trait Packed: Copy + Send + Sync {
    fn get(self) -> u64;
    fn of(x: u64) -> Self;
}
impl Packed for u64 {
    #[inline]
    fn get(self) -> u64 {
        self
    }
    #[inline]
    fn of(x: u64) -> u64 {
        x
    }
}
impl Packed for u32 {
    #[inline]
    fn get(self) -> u64 {
        self as u64
    }
    #[inline]
    fn of(x: u64) -> u32 {
        x as u32
    }
}

/// One stable radix pass: move `src` (read through `prep`) to `dst` (written through `emit`)
/// ordered by the `bits` bits above `shift`, `per` elements to a parallel task.
fn radix_pass<S: Packed, T: Packed>(src: &[S], dst: &mut [T], shift: u32, bits: u32, per: usize, prep: Prep, emit: Emit) {
    let buckets = 1usize << bits;
    let mask = buckets as u64 - 1;
    let digit = |x: u64| ((x >> shift) & mask) as usize;
    let single = src.len() <= per;
    let count = |(t, part): (usize, &[S])| {
        let mut h = vec![0u32; buckets];
        for (i, &x) in part.iter().enumerate() {
            h[digit(prep.apply(t * per + i, x.get()))] += 1;
        }
        h
    };
    let hists: Vec<Vec<u32>> = if single { vec![count((0, src))] } else { src.par_chunks(per).enumerate().map(count).collect() };
    // Carve `dst` into one slice per (digit, task), in that order: each task then fills its
    // own slices, and the elements of a digit stay in input order.
    let mut outs: Vec<Vec<&mut [T]>> = hists.iter().map(|_| Vec::with_capacity(buckets)).collect();
    let mut rest = dst;
    for d in 0..buckets {
        for (h, out) in hists.iter().zip(outs.iter_mut()) {
            let (head, tail) = std::mem::take(&mut rest).split_at_mut(h[d] as usize);
            out.push(head);
            rest = tail;
        }
    }
    let scatter = |((t, part), mut out): ((usize, &[S]), Vec<&mut [T]>)| {
        for (i, &x) in part.iter().enumerate() {
            let x = prep.apply(t * per + i, x.get());
            let slot = &mut out[digit(x)];
            // Never empty: the histogram counted exactly these elements.
            if let Some((first, tail)) = std::mem::take(slot).split_first_mut() {
                *first = T::of(emit.apply(x));
                *slot = tail;
            }
        }
    };
    if single {
        scatter(((0, src), outs.pop().unwrap_or_default()));
    } else {
        src.par_chunks(per).enumerate().zip(outs).for_each(scatter);
    }
}

/// Stable sort of name-ordered ids by extension, folders first.
///
/// The key (the first 8 bytes of the folded extension) is too wide for the radix sort, but in
/// name order neighbours often have the same extension, above all the many entries with the
/// same name: those runs are sorted instead of the results one by one, and the extension is
/// read once per distinct name (equal names share their storage after a compaction).
fn sort_by_extension(db: &Db, ids: &mut [u32], ascending: bool) {
    let n = ids.len();
    if n < 2 {
        return;
    }
    // Reading the names is the larger part, and all threads help with that.
    let per = n.div_ceil((n / SORT_TASK).clamp(1, rayon::current_num_threads()));
    // (key, first position, length) of each run of equal keys.
    let scan = |(t, part): (usize, &[u32])| {
        let mut runs: Vec<(u64, u32, u32)> = Vec::new();
        let mut last = (0usize, 0usize, 0u64); // a file name (address, length) and its key
        for (i, &id) in part.iter().enumerate() {
            let key = if db.is_dir(id) {
                0 // folders first
            } else {
                let name = db.name_bytes(id);
                if (name.as_ptr() as usize, name.len()) != (last.0, last.1) {
                    last = (name.as_ptr() as usize, name.len(), crate::util::fold_prefix_key(ext_of(name)).saturating_add(1));
                }
                last.2
            };
            let key = if ascending { key } else { u64::MAX - key };
            match runs.last_mut() {
                Some(r) if r.0 == key => r.2 += 1,
                _ => runs.push((key, (t * per + i) as u32, 1)),
            }
        }
        runs
    };
    let mut runs: Vec<(u64, u32, u32)> = if per >= n { scan((0, ids)) } else { ids.par_chunks(per).enumerate().map(scan).collect::<Vec<_>>().concat() };
    if runs.len() < 2 {
        return;
    }
    // Runs of one key keep their order: the position is part of what is compared.
    if runs.len() < RADIX_MIN {
        runs.sort_unstable();
    } else {
        runs.par_sort_unstable();
    }
    let old = ids.to_vec();
    let mut at = 0;
    for &(_, start, len) in &runs {
        let (start, len) = (start as usize, len as usize);
        ids[at..at + len].copy_from_slice(&old[start..start + len]);
        at += len;
    }
}

pub fn sort_results(db: &Db, ids: &mut [u32], sort: SortKey, ascending: bool) {
    match sort {
        SortKey::Name => {
            if !ascending {
                ids.reverse();
            }
        }
        SortKey::Size => {
            if ascending {
                sort_by_key(ids, |id| db.size(id));
            } else {
                sort_by_key(ids, |id| u64::MAX - db.size(id));
            }
        }
        SortKey::DateModified | SortKey::DateCreated | SortKey::DateAccessed => {
            let t = |id: u32| -> u32 {
                match sort {
                    SortKey::DateCreated => db.ctime(id),
                    SortKey::DateAccessed => db.atime(id),
                    _ => db.mtime(id),
                }
            };
            if ascending {
                sort_by_key32(ids, t);
            } else {
                sort_by_key32(ids, |id| u32::MAX - t(id));
            }
        }
        SortKey::Extension => sort_by_extension(db, ids, ascending),
        SortKey::Path => {
            let rank = db.dir_path_rank();
            let k = |id: u32| {
                let p = db.parent(id);
                if p == NONE {
                    0
                } else {
                    rank.get(p as usize).copied().unwrap_or(0)
                }
            };
            sort_by_key32(ids, k);
            if !ascending {
                ids.reverse();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{f, VolKind};

    fn sample() -> Db {
        let mut db = Db::new();
        let v = db.add_volume(VolKind::Folder, r"C:\root");
        let r = db.volume(v).unwrap().root;
        let docs = db.add_child(r, "Documents", 0, f::DIR, 1_700_000_000);
        let pics = db.add_child(r, "Pictures", 0, f::DIR, 1_700_000_000);
        db.add_child(docs, "report.docx", 50_000, 0, 1_700_000_000);
        db.add_child(docs, "Report Final.PDF", 2_000_000, 0, 1_600_000_000);
        db.add_child(pics, "holiday.jpg", 3_000_000, f::HIDDEN, 1_650_000_000);
        db.add_child(pics, "école.png", 10, 0, 1_650_000_000);
        db.add_child(pics, "ÉCOLE2.png", 10, 0, 1_650_000_000);
        db.add_child(pics, "שלום.txt", 5, 0, 1_650_000_000);
        db.commit();
        db
    }

    fn names(db: &Db, q: &str) -> Vec<String> {
        names_opts(db, q, &Options::default(), SortKey::Name, true)
    }

    fn names_opts(db: &Db, q: &str, o: &Options, s: SortKey, asc: bool) -> Vec<String> {
        let r = search(db, q, o, s, asc, &|| false).unwrap();
        r.ids.iter().map(|&i| db.name(i).to_string()).collect()
    }

    #[test]
    fn basic() {
        let db = sample();
        assert_eq!(names(&db, "report"), vec!["Report Final.PDF", "report.docx"]);
        assert_eq!(names(&db, "REPORT pdf"), vec!["Report Final.PDF"]);
        assert_eq!(names(&db, "report !pdf"), vec!["report.docx"]);
        assert_eq!(names(&db, "docx | jpg"), vec!["holiday.jpg", "report.docx"]);
        assert_eq!(names(&db, "*.png"), vec!["école.png", "ÉCOLE2.png"]);
        assert_eq!(names(&db, "école"), vec!["école.png", "ÉCOLE2.png"]);
        assert_eq!(names(&db, "case:école"), vec!["école.png"]);
        assert_eq!(names(&db, "שלום"), vec!["שלום.txt"]);
        assert_eq!(names(&db, "ext:pdf;JPG"), vec!["holiday.jpg", "Report Final.PDF"]);
        assert_eq!(names(&db, "size:>1mb"), vec!["holiday.jpg", "Report Final.PDF"]);
        assert_eq!(names(&db, "folder:"), vec![r"C:\root", "Documents", "Pictures"]);
        assert_eq!(names(&db, r"pictures\ jpg"), vec!["holiday.jpg"]);
        assert_eq!(names(&db, "attrib:H"), vec!["holiday.jpg"]);
        assert_eq!(names(&db, r"root\documents\rep"), vec!["Report Final.PDF", "report.docx"]);
        assert_eq!(names(&db, r"t\Doc"), vec!["Documents", "Report Final.PDF", "report.docx"]);
        assert_eq!(names(&db, r"case:t\doc"), Vec::<String>::new());
        assert_eq!(names(&db, "path:pictures holiday"), vec!["holiday.jpg"]);
        assert_eq!(names(&db, "path:ROOT ext:png"), vec!["école.png", "ÉCOLE2.png"]);
        assert_eq!(names(&db, r"C:\root\"), names(&db, r"path:c:\root\"));
        assert_eq!(names(&db, r"C:\root\").len(), 8);
        assert_eq!(names(&db, "parent:C:\\root\\Documents"), vec!["Report Final.PDF", "report.docx"]);
        assert_eq!(names(&db, "ww:report"), vec!["Report Final.PDF", "report.docx"]);
        assert_eq!(names(&db, "ww:repor"), Vec::<String>::new());
        assert_eq!(names(&db, "regex:^rep.*x$"), vec!["report.docx"]);
        assert_eq!(names(&db, "wfn:holiday.JPG"), vec!["holiday.jpg"]);
        assert_eq!(names(&db, "rep*.pdf"), vec!["Report Final.PDF"]);
        assert_eq!(names(&db, "\"report final\""), vec!["Report Final.PDF"]);
        assert_eq!(names(&db, "len:<=8 file:"), vec!["שלום.txt"]);
        assert_eq!(names(&db, "empty:"), Vec::<String>::new());
        assert_eq!(names(&db, "root:"), vec![r"C:\root"]);
        assert_eq!(names(&db, "dm:2023"), vec!["Documents", "Pictures", "report.docx"]);
        assert_eq!(names(&db, "pic:"), vec!["holiday.jpg", "école.png", "ÉCOLE2.png"]);
        assert_eq!(names(&db, "doc:report"), vec!["Report Final.PDF", "report.docx"]);
        assert_eq!(names(&db, "child:holiday"), vec!["Pictures"]);
        assert_eq!(names(&db, "child:*.docx"), vec!["Documents"]);
        assert_eq!(names(&db, "childfilecount:4"), vec!["Pictures"]);
        assert_eq!(names(&db, "childfoldercount:2"), vec![r"C:\root"]);
        assert_eq!(names(&db, "count:2 file:").len(), 2);
        assert_eq!(names(&db, "sizedupe:"), vec!["école.png", "ÉCOLE2.png"]);
        // The window's filters wrap the search in < >: "pic: <size:>1mb>".
        assert_eq!(names(&db, "pic: <size:>1mb>"), vec!["holiday.jpg"]);
        assert_eq!(names(&db, r"folder: <C:\root\>"), vec!["Documents", "Pictures"]);
        assert_eq!(names(&db, "<ext:pdf|ext:jpg>"), vec!["holiday.jpg", "Report Final.PDF"]);
        // Wildcards on the path (the name is checked for the literal end first).
        assert_eq!(names(&db, r"*\pictures\*.png"), vec!["école.png", "ÉCOLE2.png"]);
        assert_eq!(names(&db, r"C:\root\*\*.PDF"), vec!["Report Final.PDF"]);
        assert_eq!(names(&db, r"*\pictures\*2.PNG"), vec!["ÉCOLE2.png"]);
        assert_eq!(names(&db, r"case:*\Pictures\*.png"), vec!["école.png", "ÉCOLE2.png"]);
        assert_eq!(names(&db, r"case:*\Pictures\*.PNG"), Vec::<String>::new());
        assert_eq!(names(&db, "path:*s"), vec!["Documents", "Pictures"]);
        assert_eq!(names(&db, r"*\*Ole2.png"), vec!["ÉCOLE2.png"]);
        // "||" is one OR (it found only "jpg"); a '!' typed last (inside the filter's < >).
        assert_eq!(names(&db, "docx || jpg"), vec!["holiday.jpg", "report.docx"]);
        assert_eq!(names(&db, "pic: <holiday !>"), vec!["holiday.jpg"]);
        // file: / folder: alone filter the whole search, not just the next term.
        assert_eq!(names(&db, "file: holiday|pictures"), vec!["holiday.jpg"]);
        assert_eq!(names(&db, "folder: holiday|pictures"), vec!["Pictures"]);
        assert_eq!(names(&db, "!file: o"), vec![r"C:\root", "Documents"]);
        assert_eq!(names(&db, "case:folder: <P | D>"), vec!["Documents", "Pictures"]);
        // != is "not equal" (it matched only the equal ones); folders and unknown dates stay out.
        assert_eq!(names(&db, "size:!=10"), vec!["holiday.jpg", "Report Final.PDF", "report.docx", "שלום.txt"]);
        assert_eq!(names(&db, "dm:!=2023"), vec!["holiday.jpg", "Report Final.PDF", "école.png", "ÉCOLE2.png", "שלום.txt"]);
        assert_eq!(names(&db, "childfilecount:!=0"), vec!["Documents", "Pictures"]);
    }

    #[test]
    fn cheap_tests_first_with_match_path() {
        let db = sample();
        let o = Options { path: true, ..Default::default() };
        let c = Compiled::new(&db, "documents size:>1mb", &o);
        let CNode::And(v) = &c.root else { panic!() };
        assert!(matches!(&v[0], CNode::Leaf(CLeaf { test: Test::Size(..), on_path: false, .. })));
        assert_eq!(names_opts(&db, "documents size:>1mb", &o, SortKey::Name, true), vec!["Report Final.PDF"]);
        assert_eq!(names_opts(&db, "startwith:c:\\root\\p", &o, SortKey::Name, true).len(), 5);
    }

    #[test]
    fn dupes_and_content() {
        let mut db = Db::new();
        let v = db.add_volume(VolKind::Folder, r"C:\x");
        let r = db.volume(v).unwrap().root;
        let a = db.add_child(r, "a", 0, f::DIR, 0);
        let b = db.add_child(r, "b", 0, f::DIR, 0);
        db.add_child(a, "Same.txt", 1, 0, 0);
        db.add_child(b, "same.TXT", 2, 0, 0);
        db.add_child(b, "unique.txt", 3, 0, 0);
        db.commit();
        assert_eq!(names(&db, "dupe:"), vec!["Same.txt", "same.TXT"]);
        assert_eq!(names(&db, "dupe: ext:txt").len(), 2);
        // Runs of three, and runs at both ends of the list.
        let mut db2 = Db::new();
        let v = db2.add_volume(VolKind::Folder, r"C:\y");
        let r = db2.volume(v).unwrap().root;
        let dirs: Vec<u32> = (0..3).map(|i| db2.add_child(r, &format!("d{i}"), 0, f::DIR, 0)).collect();
        for &d in &dirs {
            db2.add_child(d, "aaa", 7, 0, 0);
            db2.add_child(d, "zzz", 9, 0, 0);
        }
        db2.add_child(dirs[0], "mmm", 8, 0, 0);
        db2.commit();
        assert_eq!(names(&db2, "dupe:"), vec!["aaa", "aaa", "aaa", "zzz", "zzz", "zzz"]);
        assert_eq!(names(&db2, "sizedupe:"), vec!["zzz", "zzz", "zzz", "aaa", "aaa", "aaa"]);
        assert_eq!(names_opts(&db2, "sizedupe:", &Options::default(), SortKey::Size, true), vec!["aaa", "aaa", "aaa", "zzz", "zzz", "zzz"]);
        // content: needs a real file
        let dir = std::env::temp_dir().join(format!("any_content_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("u8.txt"), b"first line\nthe Needle is here\n").unwrap();
        let u16: Vec<u8> = "xx needle yy".encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        std::fs::write(dir.join("u16.txt"), u16).unwrap();
        std::fs::write(dir.join("none.txt"), b"nothing").unwrap();
        let mut db = Db::new();
        let base = crate::util::normalize_folder_path(&dir.display().to_string());
        let v = db.add_volume(VolKind::Folder, &base);
        let r = db.volume(v).unwrap().root;
        for n in ["u8.txt", "u16.txt", "none.txt"] {
            db.add_child(r, n, 1, 0, 0);
        }
        db.commit();
        let o = Options { allow_content: true, ..Default::default() };
        assert_eq!(names_opts(&db, "content:needle", &o, SortKey::Name, true), vec!["u16.txt", "u8.txt"]);
        assert_eq!(names_opts(&db, "case:content:Needle", &o, SortKey::Name, true), vec!["u8.txt"]);
        assert!(search(&db, "content:needle", &o, SortKey::Name, true, &|| false).unwrap().expensive);
        // Not allowed (e.g. over HTTP): no results and an error.
        let r = search(&db, "content:needle", &Options::default(), SortKey::Name, true, &|| false).unwrap();
        assert!(r.ids.is_empty() && !r.errors.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sorting() {
        let db = sample();
        let o = Options::default();
        let s = names_opts(&db, "file:", &o, SortKey::Size, false);
        assert_eq!(s[0], "holiday.jpg");
        assert_eq!(s[1], "Report Final.PDF");
        let s = names_opts(&db, "file:", &o, SortKey::Extension, true);
        assert_eq!(s[0], "report.docx");
        let s = names_opts(&db, "", &o, SortKey::Path, true);
        assert_eq!(s[0], r"C:\root");
        let s = names_opts(&db, "", &o, SortKey::DateModified, true);
        assert_eq!(s[0], r"C:\root"); // mtime 0 sorts first
        let s = names_opts(&db, "", &o, SortKey::Name, false);
        assert_eq!(s[0], "שלום.txt");
        // Ties keep name order, both ways.
        let s = names_opts(&db, "file:", &o, SortKey::DateModified, true);
        assert_eq!(s, vec!["Report Final.PDF", "holiday.jpg", "école.png", "ÉCOLE2.png", "שלום.txt", "report.docx"]);
        let s = names_opts(&db, "file:", &o, SortKey::DateModified, false);
        assert_eq!(s, vec!["report.docx", "holiday.jpg", "école.png", "ÉCOLE2.png", "שלום.txt", "Report Final.PDF"]);
        let s = names_opts(&db, "file:", &o, SortKey::Size, true);
        assert_eq!(s, vec!["שלום.txt", "école.png", "ÉCOLE2.png", "report.docx", "Report Final.PDF", "holiday.jpg"]);
        let s = names_opts(&db, "", &o, SortKey::Path, true);
        assert_eq!(s, vec![r"C:\root", "Documents", "Pictures", "Report Final.PDF", "report.docx", "holiday.jpg", "école.png", "ÉCOLE2.png", "שלום.txt"]);
    }

    #[test]
    fn within_folder() {
        let mut db = Db::new();
        let v = db.add_volume(VolKind::Folder, r"C:\w");
        let r = db.volume(v).unwrap().root;
        let a = db.add_child(r, "trail", 0, f::DIR, 0);
        let b = db.add_child(r, "trail ", 0, f::DIR, 0);
        db.add_child(a, "in_plain.txt", 1, 0, 0);
        db.add_child(b, "in_spaced.txt", 1, 0, 0);
        db.commit();
        let o = |f: &str| Options { within: Some(f.to_string()), ..Default::default() };
        assert_eq!(names_opts(&db, "", &o(r"C:\w\trail "), SortKey::Name, true), vec!["in_spaced.txt"]);
        assert_eq!(names_opts(&db, "", &o(r"C:\w\trail"), SortKey::Name, true), vec!["in_plain.txt"]);
        assert_eq!(names_opts(&db, "", &o(r"c:\W\TRAIL\"), SortKey::Name, true), vec!["in_plain.txt"]);
        assert!(names_opts(&db, "", &o(r"C:\w\missing"), SortKey::Name, true).is_empty());
    }

    #[test]
    fn within_folder_and_below() {
        let mut db = Db::new();
        let v = db.add_volume(VolKind::Folder, r"C:\w");
        let r = db.volume(v).unwrap().root;
        let a = db.add_child(r, "a", 0, f::DIR, 0);
        let deep = db.add_child(a, "deep", 0, f::DIR, 0);
        let other = db.add_child(r, "other", 0, f::DIR, 0);
        db.add_child(a, "one.txt", 1, 0, 0);
        db.add_child(deep, "two.txt", 1, 0, 0);
        db.add_child(deep, "pic.jpg", 1, 0, 0);
        db.add_child(other, "three.txt", 1, 0, 0);
        // A second volume: nothing of it is below a folder of the first.
        let v2 = db.add_volume(VolKind::Folder, r"D:\x");
        let r2 = db.volume(v2).unwrap().root;
        db.add_child(r2, "four.txt", 1, 0, 0);
        db.commit();
        let o = |f: &str| Options { within: Some(f.to_string()), deep: true, ..Default::default() };
        assert_eq!(names_opts(&db, "", &o(r"C:\w\a"), SortKey::Name, true), vec!["deep", "one.txt", "pic.jpg", "two.txt"]);
        assert_eq!(names_opts(&db, "txt", &o(r"C:\w\a"), SortKey::Name, true), vec!["one.txt", "two.txt"]);
        assert_eq!(names_opts(&db, "txt", &o(r"C:\w"), SortKey::Name, true), vec!["one.txt", "three.txt", "two.txt"]);
        assert_eq!(names_opts(&db, "", &o(r"C:\w\a\deep"), SortKey::Name, true), vec!["pic.jpg", "two.txt"]);
        // With Regex on and a type filter: both stay apart from the folder.
        let re = Options { regex: true, filter: Some("ext:txt".into()), ..o(r"C:\w\a") };
        assert_eq!(names_opts(&db, "^t", &re, SortKey::Name, true), vec!["two.txt"]);
        assert!(names_opts(&db, "", &o(r"C:\w\missing"), SortKey::Name, true).is_empty());
        // Without `deep`, only the folder's own entries.
        let flat = Options { within: Some(r"C:\w\a".into()), ..Default::default() };
        assert_eq!(names_opts(&db, "", &flat, SortKey::Name, true), vec!["deep", "one.txt"]);
    }

    #[test]
    fn filter_apart_from_text() {
        let db = sample();
        let o = |regex: bool, filter: &str| Options { regex, filter: Some(filter.to_string()), ..Default::default() };
        // The window's file-type filter with Regex on: the text is one regular expression,
        // the filter still applies in the normal syntax.
        assert_eq!(names_opts(&db, "^r.*", &o(true, "ext:pdf;docx"), SortKey::Name, true), vec!["Report Final.PDF", "report.docx"]);
        assert_eq!(names_opts(&db, "^r.*", &o(true, "ext:docx"), SortKey::Name, true), vec!["report.docx"]);
        assert_eq!(names_opts(&db, "", &o(true, "ext:png"), SortKey::Name, true), vec!["école.png", "ÉCOLE2.png"]);
        assert_eq!(names_opts(&db, "report | holiday", &o(false, "ext:jpg"), SortKey::Name, true), vec!["holiday.jpg"]);
        assert_eq!(names_opts(&db, "o", &o(false, "folder:"), SortKey::Name, true), vec![r"C:\root", "Documents"]);
        assert!(names_opts(&db, "zzz", &o(true, "ext:png"), SortKey::Name, true).is_empty());
        // Content searches are recognised in the text and in the filter.
        let c = Options { allow_content: true, ..Default::default() };
        assert!(reads_files("a content:x", &c));
        assert!(!reads_files("content:x", &Options { regex: true, ..c.clone() }));
        assert!(reads_files("a", &Options { filter: Some("content:x".into()), ..c.clone() }));
        assert!(!reads_files("content:x", &Options::default()));
    }

    #[test]
    fn created_accessed() {
        let mut db = Db::new();
        db.set_time_columns(true, true);
        let v = db.add_volume(VolKind::Folder, r"C:\d");
        let r = db.volume(v).unwrap().root;
        let old = db.add_child(r, "old.txt", 1, 0, 1_700_000_000);
        let new = db.add_child(r, "new.txt", 1, 0, 1_600_000_000);
        db.set_extra_times(old, 1_000_000_000, 1_700_000_500);
        db.set_extra_times(new, 1_650_000_000, 1_600_000_500);
        db.commit();
        let o = Options::default();
        assert_eq!(names_opts(&db, "file:", &o, SortKey::DateCreated, true), vec!["old.txt", "new.txt"]);
        assert_eq!(names_opts(&db, "file:", &o, SortKey::DateCreated, false), vec!["new.txt", "old.txt"]);
        assert_eq!(names_opts(&db, "file:", &o, SortKey::DateAccessed, true), vec!["new.txt", "old.txt"]);
        assert_eq!(names(&db, "dc:2001"), vec!["old.txt"]);
        assert_eq!(names(&db, "da:<2021"), vec!["new.txt"]);
        assert_eq!(SortKey::parse("date_created"), SortKey::DateCreated);
        assert_eq!(SortKey::parse("da"), SortKey::DateAccessed);
        // Not indexed: an error instead of silently matching nothing.
        db.set_time_columns(false, false);
        let res = search(&db, "dc:2001", &o, SortKey::Name, true, &|| false).unwrap();
        assert!(res.ids.is_empty() && !res.errors.is_empty());
    }

    /// Deterministic pseudo-random numbers for the tests.
    fn rng(mut seed: u64) -> impl FnMut() -> u64 {
        move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        }
    }

    #[test]
    fn key_sorts_match_a_stable_sort() {
        let mut rnd = rng(0x9E37_79B9_7F4A_7C15);
        // Around the limits where the method changes, and enough for several parallel tasks.
        // (Ids of any size: with small ones a two-digit key is sorted without a second buffer.)
        for (n, any_id) in [0usize, 1, 2, 3, 100, RADIX_MIN - 1, RADIX_MIN, 5000, 70_000].into_iter().flat_map(|n| [(n, false), (n, true)]) {
            let ids: Vec<u32> = (0..n).map(|_| if any_id { rnd() as u32 } else { (rnd() % 1_000_000) as u32 }).collect();
            let mix = |id: u32| (id as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
            type Key = Box<dyn Fn(u32) -> u64 + Sync>;
            let keys: [(&str, Key); 11] = [
                ("all equal", Box::new(|_| 7)),
                ("three values", Box::new(|id| id as u64 % 3)),
                ("one digit", Box::new(|id| 1000 + id as u64 % 700)),
                ("two digits", Box::new(|id| 5 + id as u64 % 300_000)),
                ("two full digits", Box::new(move |id| mix(id) >> 42)),
                ("32 bits", Box::new(move |id| mix(id) >> 32)),
                ("40 bits", Box::new(move |id| mix(id) >> 24)),
                ("descending", Box::new(|id| u64::MAX - id as u64 % 1000)),
                // Like sizes: nearly all small, a few huge.
                ("skewed", Box::new(|id| if id % 97 == 0 { (id as u64) << 24 } else { id as u64 % 4096 })),
                ("top bits only", Box::new(|id| (id as u64 % 5) << 43)),
                // Too wide to pack with a position: compared instead.
                ("64 bits", Box::new(mix)),
            ];
            for (what, key) in &keys {
                let mut want = ids.clone();
                want.sort_by_key(|&id| key(id));
                let mut want32 = ids.clone();
                want32.sort_by_key(|&id| key(id) as u32);
                for tasks in [1, 2, 3, 8, 32] {
                    let mut got = ids.clone();
                    sort_by_key_in(&mut got, key, tasks);
                    assert!(got == want, "{what}: {n} ids (any {any_id}) on {tasks} tasks");
                    let mut got = ids.clone();
                    sort_by_key32_in(&mut got, |id| key(id) as u32, tasks);
                    assert!(got == want32, "{what} (32-bit): {n} ids (any {any_id}) on {tasks} tasks");
                }
            }
        }
    }

    /// Many entries with few distinct names, extensions of all kinds, in `dirs` folders.
    fn big(entries: usize, dirs: usize) -> Db {
        let mut rnd = rng(0x2545_F491_4F6C_DD1D);
        let mut db = Db::new();
        let v = db.add_volume(VolKind::Folder, r"C:\big");
        let r = db.volume(v).unwrap().root;
        let folders: Vec<u32> = (0..dirs).map(|i| db.add_child(r, &format!("dir{}.d", i % 7), 0, f::DIR, 0)).collect();
        let exts = ["", ".txt", ".TXT", ".Txt", ".dll", ".manifest", ".manifesto", ".manifests", ".é", ".É", ".écolier", ".שלום", ".a", ".b.c", ".", ".tar.gz", ".GZ"];
        for i in 0..entries {
            let name = format!("n{}{}", rnd() % 50, exts[(rnd() % exts.len() as u64) as usize]);
            db.add_child(folders[i % dirs], &name, rnd() % 5000, 0, (rnd() % 100_000) as u32);
        }
        db.commit();
        db
    }

    #[test]
    fn extension_sort_matches_a_stable_sort() {
        // Few entries (one thread) and enough for several tasks; as built, and compacted
        // (names in order, equal names sharing their storage).
        for entries in [0usize, 1, 50, 6000, 150_000] {
            let mut db = big(entries, 9);
            for compacted in [false, true] {
                if compacted {
                    db.compact();
                }
                let by_name = search(&db, "", &Options::default(), SortKey::Name, true, &|| false).unwrap().ids;
                let key = |id: u32| if db.is_dir(id) { 0 } else { crate::util::fold_prefix_key(ext_of(db.name_bytes(id))).saturating_add(1) };
                for asc in [true, false] {
                    let mut want = by_name.clone();
                    want.sort_by_key(|&id| if asc { key(id) } else { u64::MAX - key(id) });
                    let got = search(&db, "", &Options::default(), SortKey::Extension, asc, &|| false).unwrap().ids;
                    assert!(got == want, "{entries} entries, compacted {compacted}, ascending {asc}");
                }
            }
        }
    }

    /// Ids whose full path contains `needle`, found the plain way: build each path and
    /// search it.
    fn paths_with(db: &Db, needle: &str, case: bool) -> Vec<u32> {
        let tm = TextMatcher::new(needle, case, false);
        let (mut path, mut fold) = (String::new(), String::new());
        let all = search(db, "", &Options::default(), SortKey::Name, true, &|| false).unwrap().ids;
        all.into_iter()
            .filter(|&id| {
                db.path_into(id, &mut path);
                tm.is_match(path.as_bytes(), false, &mut fold)
            })
            .collect()
    }

    #[test]
    fn path_search_matches_searching_whole_paths() {
        // Folders four deep under three roots (two of them with backslashes of their own, as
        // folder and share volumes have), with names the needles' pieces start, end or equal.
        let names = ["win", "Windows", "system32", "System32", "sys", "32", "a", "b", "é", "ÉCOLE", "école", "שלום", "x y", "m32", "s", "ws", "Data", "root"];
        let mut rnd = rng(0xD1B5_4A32_D192_ED03);
        let mut db = Db::new();
        let mut level: Vec<u32> = Vec::new();
        for root in [r"C:\Data\Root", r"\\server\share", "E:"] {
            let v = db.add_volume(VolKind::Folder, root);
            level.push(db.volume(v).unwrap().root);
        }
        for _ in 0..4 {
            let mut next = Vec::new();
            for &d in &level {
                let first = (rnd() % names.len() as u64) as usize;
                for k in 0..6 {
                    let name = names[(first + k * 5) % names.len()];
                    if k < 4 {
                        next.push(db.add_child(d, name, 0, f::DIR, 0));
                    } else {
                        db.add_child(d, &format!("{name}.txt"), 1, 0, 0);
                    }
                }
            }
            level = next;
        }
        db.commit();
        assert!(db.live() > 1000);
        let needles = [
            r"windows\system32",
            r"\windows\",
            r"s\s",
            r"\",
            r"\\",
            r"c:\",
            "c:",
            "e:",
            r"e:\",
            r":\",
            r"root\win",
            r"a\root",
            r"data\root\",
            r"\data\root",
            r"C:\Data\Root",
            r"\\server",
            r"server\share\a",
            r"share\",
            r"e\share",
            r"r\share\s",
            r"é\",
            r"É\é",
            r"école\a",
            r"e\é",
            r"שלום\",
            r"\שלום",
            r"ם\a",
            r"x y\a",
            r" y\",
            r"win\win",
            r"win\win\win",
            r"32\",
            r"\32",
            r"\32\",
            r"m32\s",
            r"2\s",
            r"a\b\a",
            r"s\sys\s",
            r"ws\system32\",
            r"ws\s",
            r"\a.txt",
            r"a\a.txt",
            r"32\a.t",
            r".txt",
            r"txt\",
            r"\é.txt",
            r"École\É",
            "win",
            "é",
            "É",
            "שלום",
            "32",
            r"c:\data\root\windows",
            r"c:\data\root\a\",
            r"oot\a\b",
            r"zzz\",
            r"\zzz",
            r"a\\b",
        ];
        for needle in needles {
            for case in [false, true] {
                let want = paths_with(&db, needle, case);
                // As a term with a backslash, as `path:` and with "Match path" on.
                let quoted = format!("{}\"{needle}\"", if case { "case:" } else { "" });
                let got = search(&db, &format!("{}path:\"{needle}\"", if case { "case:" } else { "" }), &Options::default(), SortKey::Name, true, &|| false).unwrap().ids;
                assert!(got == want, "path:{needle} (case {case}): {} results, {} expected", got.len(), want.len());
                let o = Options { path: true, case, ..Default::default() };
                let got = search(&db, &format!("\"{needle}\""), &o, SortKey::Name, true, &|| false).unwrap().ids;
                assert!(got == want, "{needle} with Match path (case {case})");
                if needle.contains('\\') {
                    let got = search(&db, &quoted, &Options::default(), SortKey::Name, true, &|| false).unwrap().ids;
                    assert!(got == want, "{needle} (case {case})");
                }
            }
        }
        // Something must have been found, or the comparisons above prove little.
        assert!(paths_with(&db, r"windows\system32", false).len() > 5);
        assert!(paths_with(&db, r"école\", false).len() > paths_with(&db, r"école\", true).len());
        assert!(!paths_with(&db, r"r\share\s", false).is_empty());
    }

    #[test]
    fn path_search_in_a_very_deep_tree() {
        // Deeper than the longest chain of folders the engine follows in one go, and named
        // so that the deepest come first in name order (nothing is known of their ancestors).
        let depth = 17_000;
        let mut db = Db::new();
        let v = db.add_volume(VolKind::Folder, r"C:\deep");
        let mut cur = db.volume(v).unwrap().root;
        for i in 0..depth {
            cur = db.add_child(cur, &format!("d{:05}", depth - i), 0, f::DIR, 0);
        }
        db.add_child(cur, "file.txt", 1, 0, 0);
        db.commit();
        let count = |q: &str| search(&db, q, &Options::default(), SortKey::Name, true, &|| false).unwrap().ids.len();
        assert_eq!(count(r"\"), depth + 2); // everything: the root's own name has one
        assert_eq!(count(r"deep\d17000"), depth + 1);
        assert_eq!(count(r"d00001\file"), 1);
        assert_eq!(count(r"d00002\d00001"), 2);
        assert_eq!(count(r"d00002\file"), 0);
    }

    /// The matches of `q` with every entry tested on its own: no answer is carried over
    /// from one name to the next.
    fn one_by_one(db: &Db, q: &str, o: &Options) -> Vec<u32> {
        let c = Compiled::new(db, q, o);
        db.by_name.iter().copied().filter(|&id| c.matches(db, id, &mut Scratch::new())).collect()
    }

    #[test]
    fn repeated_names_take_the_answer_of_the_first() {
        // 850 distinct names over 20,000 entries (more than one chunk), as built and compacted
        // (only then do equal names share their storage, which is what the engine goes by).
        let mut db = big(20_000, 9);
        let queries = [
            "n1",
            "N1",
            "txt",
            "n1 txt",
            "n1|n2",
            "!txt",
            "!n1 !n2",
            "n1 !txt",
            "*.dll",
            "n?.t*",
            "*1*",
            "n4*",
            "*.GZ",
            r"regex:^n[0-4]\.",
            "regex:é$",
            "case:regex:TXT",
            "ext:txt;dll",
            "ext:",
            "ext:é;שלום",
            "ext:manifest;manifesto",
            "ext:c;gz",
            "doc:",
            "zip:n1",
            "file: n1",
            "folder: dir",
            "folder: 1",
            "file:n1|folder:dir1",
            "n1 size:>2000",
            "size:<100 | txt",
            "ext:txt !n1 size:<3000",
            "é",
            "É",
            "case:TXT",
            "case:é",
            "ww:n1",
            "ww:txt",
            "wfn:n1.txt",
            "wfn:N1.TXT",
            "case:wfn:n1.TXT",
            "startwith:n1",
            "endwith:.gz",
            "endwith:É",
            "len:<4",
            "len:4 n1",
            "path:dir1 txt",
            "path:n1",
            "path:é",
            r"dir1.d\n1",
            r"dir1.d\n1 ext:txt",
            r"big\ dll",
            "dm:>1970-01-02 manifest",
            "<n1|n2> <txt|dll>",
            "!<n1|txt>",
            "dupe: n1",
            "sizedupe: ext:dll",
            "count:7 n1",
            "child:n1.txt",
            "n1 | size:>4990",
            "*.txt | *.a",
            "n10 n1 0",
            "שלום",
            ".b.c",
            "tar.gz ext:gz",
        ];
        for compacted in [false, true] {
            if compacted {
                db.compact();
            }
            for q in queries {
                for o in [Options::default(), Options { case: true, ..Default::default() }, Options { path: true, ..Default::default() }, Options { whole_word: true, ..Default::default() }] {
                    let c = Compiled::new(&db, q, &o);
                    if c.dupe.is_some() || c.count.is_some() {
                        continue; // whole-result functions: not a per-entry answer
                    }
                    let got = search(&db, q, &o, SortKey::Name, true, &|| false).unwrap().ids;
                    assert!(got == one_by_one(&db, q, &o), "{q} (compacted {compacted}, {o:?})");
                }
            }
            // The queries must find something, some of it in repeated names.
            assert!(search(&db, "n1 txt", &Options::default(), SortKey::Name, true, &|| false).unwrap().ids.len() > 300);
        }
        // Which searches read only names (one answer per distinct name for the whole search).
        let names_only = |q: &str| Compiled::new(&db, q, &Options::default()).names_only;
        for q in ["n1", "n1 txt", "n1|!txt", "*.dll", "regex:x", "wfn:n1.txt", "startwith:n endwith:t", "len:3", "case:N ww:n1"] {
            assert!(names_only(q), "{q}");
        }
        for q in ["n1 size:>1", "ext:txt", "file: n1", "file:n1", "folder:n1", r"dir1.d\n1", "path:n1", "dm:today n1", "n1 | attrib:H", "parent:C:\\big n1"] {
            assert!(!names_only(q), "{q}");
        }
    }

    #[test]
    fn joining_chunks_keeps_their_order() {
        let mut rnd = rng(0x0123_4567_89AB_CDEF);
        // Below and above the size from which the copy is parallel, with empty chunks.
        for total in [0usize, 10, JOIN_PAR - 1, JOIN_PAR + 5, 3 * JOIN_PAR] {
            let mut parts: Vec<Vec<u32>> = Vec::new();
            let mut left = total;
            while left > 0 {
                let n = (rnd() as usize % 9000).min(left);
                parts.push((0..n).map(|_| rnd() as u32).collect());
                left -= n;
            }
            parts.push(Vec::new());
            let want = parts.concat();
            assert!(join(parts) == want, "{total} results");
        }
    }

    #[test]
    fn a_cancelled_search_returns_nothing() {
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
        let db = big(20_000, 9);
        // Cancelled from the start, and part way (the callback is polled once per chunk and
        // again before and after the results are put together).
        for after in [0usize, 1, 2, 3] {
            let polls = AtomicUsize::new(0);
            let cancel = || polls.fetch_add(1, Relaxed) >= after;
            assert!(search(&db, "n1", &Options::default(), SortKey::Size, true, &cancel).is_none(), "cancelled after {after} polls");
        }
        assert!(search(&db, "n1", &Options::default(), SortKey::Size, true, &|| false).is_some());
    }
}
