//! Query language parser (a practical subset of Everything's syntax).
//!
//! * `foo bar`          AND (space)
//! * `foo | bar`        OR (binds tighter than AND, like Everything)
//! * `!foo`             NOT
//! * `<a | b> c`        grouping
//! * `"a b"`            phrase (keeps spaces)
//! * `*.txt`, `a?c`     wildcards (match the whole name)
//! * `dir\name`         a term containing `\` matches against the full path
//! * modifiers: `case:` `nocase:` `path:` `nopath:` `ww:` `wholeword:` `regex:` `file:` `folder:`
//!   `wfn:` / `wholefilename:` / `exact:`
//! * functions: `ext:jpg;png` `size:>1mb` `size:1kb..1mb` `size:empty|tiny|small|medium|large|huge|gigantic`
//!   `dm:today` `dm:2024` `dm:2024-05..2024-06` `dm:>2024-01-01` `dm:last3days`
//!   `dc:` (date created) and `da:` (date accessed) take the same values as `dm:`
//!   `parent:C:\path` (direct children) `infolder:` `attrib:HS` `len:>100`
//!   `startwith:` `endwith:` `root:` `depth:` `empty:`
//!   `child:name` (folders containing a match) `childcount:` `childfilecount:` `childfoldercount:`
//!   `content:text` (searches inside files; slow, evaluated last)
//! * macros: `audio:` `video:` `pic:` `doc:` `zip:` `exe:` (extension lists, like Everything)
//! * whole-result functions: `dupe:` (duplicate names) `sizedupe:` (duplicate sizes) `count:N`

/// Everything's built-in macros (also the GUI's filters): name, extension list.
pub const MACROS: [(&str, &str); 6] = [
    ("audio", "aac;ac3;aif;aifc;aiff;ape;au;cda;dts;fla;flac;it;m1a;m2a;m3u;m4a;mid;midi;mka;mod;mp2;mp3;mpa;ogg;opus;ra;rmi;spc;snd;umx;voc;wav;wma;xm"),
    ("zip", "7z;ace;arj;bz2;cab;gz;gzip;jar;lz;lzma;r00;r01;rar;tar;tbz;tgz;txz;xz;z;zip;zst"),
    ("doc", "c;chm;cpp;cs;csv;cxx;doc;docm;docx;dot;dotm;dotx;epub;h;hpp;htm;html;hxx;ini;java;js;json;log;lua;md;mht;mhtml;odp;ods;odt;pdf;potx;ppt;pptm;pptx;py;rs;rtf;sldx;sql;toml;ts;tsx;txt;vsd;vsdx;wpd;wps;wri;xls;xlsb;xlsm;xlsx;xltm;xltx;xml;yaml;yml"),
    ("exe", "appx;bat;cmd;com;cpl;exe;msi;msix;msc;ps1;reg;scr;vbs"),
    ("pic", "ani;avif;bmp;cr2;dng;gif;heic;heif;ico;jfif;jpe;jpeg;jpg;nef;pcx;png;psd;raw;svg;tga;tif;tiff;webp;wmf"),
    ("video", "3g2;3gp;asf;asx;avi;flv;m2t;m2ts;m4v;mkv;mov;mp4;mpeg;mpg;mts;ogm;ogv;qt;rm;rmvb;vob;webm;wmv"),
];

pub fn macro_exts(name: &str) -> Option<&'static str> {
    let key = match name {
        "audio" | "music" | "sound" => "audio",
        "zip" | "compressed" | "archive" => "zip",
        "doc" | "document" | "documents" => "doc",
        "exe" | "executable" | "executables" => "exe",
        "pic" | "picture" | "pictures" | "image" | "images" => "pic",
        "video" | "videos" | "movie" => "video",
        _ => return None,
    };
    MACROS.iter().find(|m| m.0 == key).map(|m| m.1)
}

/// Whole-result duplicate filters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dupe {
    /// Same name (case-insensitive).
    Name,
    /// Same size (files only).
    Size,
}

#[derive(Debug, Clone, Default)]
pub struct Mods {
    pub case: Option<bool>,
    pub path: Option<bool>,
    pub whole_word: Option<bool>,
    pub regex: bool,
    pub whole_name: bool,
    pub file_only: bool,
    pub folder_only: bool,
}

#[derive(Debug, Clone)]
pub enum Node {
    All,
    Nothing,
    And(Vec<Node>),
    Or(Vec<Node>),
    Not(Box<Node>),
    Leaf(Leaf),
}

#[derive(Debug, Clone)]
pub struct Leaf {
    pub kind: LeafKind,
    pub mods: Mods,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Cmp {
    /// inclusive range
    Range(i64, i64),
}

#[derive(Debug, Clone)]
pub enum LeafKind {
    Text(String),
    Regex(String),
    Ext(Vec<String>),
    Size(Cmp),
    DateModified(Cmp),
    DateCreated(Cmp),
    DateAccessed(Cmp),
    Parent(String),
    Attrib {
        set: u16,
        unset: u16,
    },
    Len(Cmp),
    Depth(Cmp),
    StartWith(String),
    EndWith(String),
    Root,
    EmptyFolder,
    FileOnly,
    FolderOnly,
    /// Folders with a child whose name matches.
    Child(String),
    /// Folders by number of children: (range, count files, count folders).
    ChildCount(Cmp, bool, bool),
    /// File contents contain the text.
    Content(String),
}

impl LeafKind {
    /// The range of a comparison (`size:`, `dm:`, `len:`…).
    fn range_mut(&mut self) -> Option<&mut Cmp> {
        match self {
            LeafKind::Size(c) | LeafKind::DateModified(c) | LeafKind::DateCreated(c) | LeafKind::DateAccessed(c) | LeafKind::Len(c) | LeafKind::Depth(c) | LeafKind::ChildCount(c, ..) => Some(c),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Word(String, bool), // text, had quotes
    Or,
    Not,
    Open,
    Close,
}

fn tokenize(q: &str) -> Vec<Tok> {
    let mut toks = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut in_q = false;
    // Groups opened and not yet closed.
    let mut open = 0usize;
    let chars: Vec<char> = q.chars().collect();
    let mut i = 0;
    let flush = |cur: &mut String, quoted: &mut bool, toks: &mut Vec<Tok>| {
        if !cur.is_empty() || *quoted {
            toks.push(Tok::Word(std::mem::take(cur), *quoted));
        }
        *quoted = false;
    };
    while i < chars.len() {
        let c = chars[i];
        if in_q {
            if c == '"' {
                in_q = false;
            } else {
                cur.push(c);
            }
            i += 1;
            continue;
        }
        match c {
            '"' => {
                in_q = true;
                // Only a token that *starts* with a quote is a literal phrase; a quote after a
                // function prefix just protects spaces in its value: parent:"C:\Program Files"
                if cur.is_empty() {
                    quoted = true;
                }
            }
            ' ' | '\t' | '\r' | '\n' => flush(&mut cur, &mut quoted, &mut toks),
            '|' => {
                flush(&mut cur, &mut quoted, &mut toks);
                toks.push(Tok::Or);
            }
            '!' if cur.is_empty() && !quoted => toks.push(Tok::Not),
            '<' | '>' if !cur.contains(':') => {
                flush(&mut cur, &mut quoted, &mut toks);
                if c == '<' {
                    open += 1;
                    toks.push(Tok::Open);
                } else {
                    open = open.saturating_sub(1);
                    toks.push(Tok::Close);
                }
            }
            // After a ':' (a function, or a drive letter) '<' and '>' are comparisons
            // (size:>1mb), except a '>' ending the term inside a group: it closes the group
            // (<ext:jpg>, <C:\Users>, and the window's filter + search: pic: <size:>1mb>).
            '>' if open > 0 && chars.get(i + 1).is_none_or(|n| matches!(n, ' ' | '\t' | '\r' | '\n' | '|' | '>')) => {
                flush(&mut cur, &mut quoted, &mut toks);
                open -= 1;
                toks.push(Tok::Close);
            }
            _ => cur.push(c),
        }
        i += 1;
    }
    flush(&mut cur, &mut quoted, &mut toks);
    // Uppercase keywords
    toks.into_iter()
        .map(|t| match &t {
            Tok::Word(w, false) if w == "OR" => Tok::Or,
            Tok::Word(w, false) if w == "NOT" => Tok::Not,
            _ => t,
        })
        .filter(|t| !matches!(t, Tok::Word(w, false) if w == "AND"))
        .collect()
}

struct Parser {
    toks: Vec<Tok>,
    pos: usize,
    errors: Vec<String>,
    count: Option<usize>,
    dupe: Option<Dupe>,
    /// Current nesting of `!`, `< >`, modifiers and macros (see `nested`; the parser, and
    /// everything after it, recurses on it).
    depth: u32,
    /// The search went deeper than `MAX_DEPTH`: it is refused as a whole.
    too_deep: bool,
}

/// Deepest nesting (`!`, `< >`, modifiers, macros) accepted. Deeper queries would recurse far enough to
/// overflow a thread's stack (a crash no error handling can catch); no real search needs it.
pub const MAX_DEPTH: u32 = 64;
/// Most words and operators accepted in one search.
pub const MAX_TOKENS: usize = 1024;

pub struct Parsed {
    pub root: Node,
    pub errors: Vec<String>,
    /// `count:N`: keep only the first N results (after sorting).
    pub count: Option<usize>,
    /// `dupe:` / `sizedupe:`: keep only results that have a duplicate.
    pub dupe: Option<Dupe>,
}

pub fn parse(q: &str) -> Parsed {
    let toks = tokenize(q);
    if toks.len() > MAX_TOKENS {
        return Parsed { root: Node::Nothing, errors: vec![format!("the search has too many terms (more than {MAX_TOKENS})")], count: None, dupe: None };
    }
    let mut p = Parser { toks, pos: 0, errors: Vec::new(), count: None, dupe: None, depth: 0, too_deep: false };
    let root = p.parse_and(&Mods::default(), false);
    // Not just the innermost part: `!` around it would otherwise turn the refusal into "all".
    let root = if p.too_deep { Node::Nothing } else { simplify(root) };
    Parsed { root, errors: p.errors, count: p.count, dupe: p.dupe }
}

impl Parser {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos)
    }

    fn parse_and(&mut self, mods: &Mods, in_group: bool) -> Node {
        let mut items = Vec::new();
        while let Some(t) = self.peek() {
            if *t == Tok::Close {
                if in_group {
                    break;
                }
                self.pos += 1; // stray '>'
                continue;
            }
            if *t == Tok::Or {
                self.pos += 1; // leading/double '|'
                continue;
            }
            let n = self.parse_or(mods);
            items.push(n);
        }
        match items.len() {
            0 => Node::All,
            1 => items.pop().unwrap(),
            _ => Node::And(items),
        }
    }

    fn parse_or(&mut self, mods: &Mods) -> Node {
        let mut items = vec![self.parse_unary(mods)];
        while self.peek() == Some(&Tok::Or) {
            self.pos += 1;
            match self.peek() {
                None | Some(Tok::Close) => break,
                // `a || b`: one OR (the second '|' parsed as "everything" made it just `b`).
                Some(Tok::Or) => {}
                _ => items.push(self.parse_unary(mods)),
            }
        }
        if items.len() == 1 {
            items.pop().unwrap()
        } else {
            Node::Or(items)
        }
    }

    /// Parse one level deeper. Every recursion of the parser goes through here: `!`, `< >`,
    /// a modifier applying to the next term (`case: case: …`) and a macro or `dupe:` followed
    /// by more in the same token (`pic:pic:…`), so no search can overflow the stack.
    fn nested(&mut self, f: impl FnOnce(&mut Self) -> Node) -> Node {
        if self.depth >= MAX_DEPTH {
            if !self.too_deep {
                self.errors.push(format!("the search is nested too deeply (more than {MAX_DEPTH} levels of !, < >, modifiers and macros)"));
                self.too_deep = true;
            }
            self.pos = self.toks.len();
            return Node::Nothing;
        }
        self.depth += 1;
        let n = f(self);
        self.depth -= 1;
        n
    }

    fn parse_unary(&mut self, mods: &Mods) -> Node {
        match self.peek() {
            Some(Tok::Not) => {
                self.pos += 1;
                // A '!' with nothing after it is ignored, also before '>' or '|': it must not
                // take them as its operand (`<abc !>`, typed while the window's filter is on).
                if matches!(self.peek(), None | Some(Tok::Close) | Some(Tok::Or)) {
                    return Node::All;
                }
                let n = self.nested(|p| p.parse_unary(mods));
                Node::Not(Box::new(n))
            }
            Some(Tok::Open) => {
                self.pos += 1;
                let n = self.nested(|p| p.parse_and(mods, true));
                if self.peek() == Some(&Tok::Close) {
                    self.pos += 1;
                }
                n
            }
            Some(Tok::Word(..)) => {
                let Some(Tok::Word(w, quoted)) = self.toks.get(self.pos).cloned() else { return Node::All };
                self.pos += 1;
                self.word(&w, quoted, mods.clone())
            }
            _ => {
                self.pos += 1;
                Node::All
            }
        }
    }

    fn word(&mut self, w: &str, quoted: bool, mut mods: Mods) -> Node {
        let mut rest = w;
        if !quoted {
            // A modifier other than file:/folder: in this token.
            let mut matching = false;
            // Peel off modifiers / functions: "case:path:foo", "ext:jpg"
            while let Some(colon) = rest.find(':') {
                let key = rest[..colon].to_ascii_lowercase();
                let val = &rest[colon + 1..];
                // A drive letter ("C:") is not a function.
                if key.len() == 1 && key.as_bytes()[0].is_ascii_alphabetic() {
                    break;
                }
                if !matches!(key.as_str(), "file" | "files" | "folder" | "folders") {
                    matching = true;
                }
                match key.as_str() {
                    "case" => mods.case = Some(true),
                    "nocase" => mods.case = Some(false),
                    "path" => mods.path = Some(true),
                    "nopath" => mods.path = Some(false),
                    "ww" | "wholeword" | "wholewords" => mods.whole_word = Some(true),
                    "noww" | "nowholeword" => mods.whole_word = Some(false),
                    "wfn" | "wholefilename" | "exact" => mods.whole_name = true,
                    "nowfn" | "nowholefilename" => mods.whole_name = false,
                    "file" | "files" => mods.file_only = true,
                    "folder" | "folders" => mods.folder_only = true,
                    "diacritics" | "nodiacritics" | "ascii" | "utf8" | "noregex" => {}
                    "regex" => {
                        mods.regex = true;
                        // Everything takes the rest of the token verbatim as the pattern.
                        if val.is_empty() {
                            return self.modifier_only(mods, true);
                        }
                        return Node::Leaf(Leaf { kind: LeafKind::Regex(val.to_string()), mods });
                    }
                    _ => return self.function(&key, val, mods),
                }
                rest = val;
                if rest.is_empty() {
                    return self.modifier_only(mods, matching);
                }
            }
        }
        if rest.is_empty() && !quoted {
            return Node::All;
        }
        if mods.regex {
            return Node::Leaf(Leaf { kind: LeafKind::Regex(rest.to_string()), mods });
        }
        Node::Leaf(Leaf { kind: LeafKind::Text(rest.to_string()), mods })
    }

    /// A modifier with nothing attached: applies to the following term/group, or acts as a
    /// filter on its own (`file:` / `folder:`). `file:` / `folder:` alone (`matching` false) is
    /// always a term of its own, ANDed with the rest like any other: `file: a|b` is files
    /// matching a or b, not (files matching a) or (anything matching b).
    fn modifier_only(&mut self, mods: Mods, matching: bool) -> Node {
        match self.peek() {
            Some(Tok::Open) | Some(Tok::Word(..)) | Some(Tok::Not) if matching => {
                let n = self.nested(|p| p.parse_unary(&mods));
                if mods.file_only || mods.folder_only {
                    let filt = if mods.file_only { LeafKind::FileOnly } else { LeafKind::FolderOnly };
                    return Node::And(vec![Node::Leaf(Leaf { kind: filt, mods: Mods::default() }), n]);
                }
                n
            }
            _ => {
                if mods.file_only {
                    Node::Leaf(Leaf { kind: LeafKind::FileOnly, mods: Mods::default() })
                } else if mods.folder_only {
                    Node::Leaf(Leaf { kind: LeafKind::FolderOnly, mods: Mods::default() })
                } else {
                    Node::All
                }
            }
        }
    }

    fn function(&mut self, key: &str, val: &str, mods: Mods) -> Node {
        if let Some(v) = val.strip_prefix("!=") {
            if matches!(key, "size" | "dm" | "datemodified" | "date" | "dc" | "datecreated" | "da" | "dateaccessed" | "len" | "depth" | "childcount" | "childfilecount" | "childfoldercount") {
                // `size:!=0`, `dm:!=2024`: the values on either side.
                return outside(self.function(key, v, mods));
            }
        }
        let leaf = |kind| Node::Leaf(Leaf { kind, mods: mods.clone() });
        match key {
            "ext" => {
                let exts: Vec<String> = val.split([';', ',']).map(|e| e.trim().trim_start_matches('.').to_lowercase()).filter(|e| !e.is_empty()).collect();
                if exts.is_empty() {
                    // "ext:" alone -> files without extension
                    return leaf(LeafKind::Ext(vec![String::new()]));
                }
                leaf(LeafKind::Ext(exts))
            }
            "size" => match parse_size(val) {
                Some(c) => leaf(LeafKind::Size(c)),
                None => self.err(format!("bad size: {val}")),
            },
            "dm" | "datemodified" | "date" => match parse_date(val) {
                Some(c) => leaf(LeafKind::DateModified(c)),
                None => self.err(format!("bad date: {val}")),
            },
            "dc" | "datecreated" => match parse_date(val) {
                Some(c) => leaf(LeafKind::DateCreated(c)),
                None => self.err(format!("bad date: {val}")),
            },
            "da" | "dateaccessed" => match parse_date(val) {
                Some(c) => leaf(LeafKind::DateAccessed(c)),
                None => self.err(format!("bad date: {val}")),
            },
            "parent" | "infolder" | "nosubfolders" => leaf(LeafKind::Parent(val.to_string())),
            "attrib" | "attributes" | "attr" => {
                let mut set = 0u16;
                let mut unset = 0u16;
                let mut neg = false;
                for c in val.chars() {
                    let bit = match c.to_ascii_uppercase() {
                        'R' => crate::db::f::READONLY,
                        'H' => crate::db::f::HIDDEN,
                        'S' => crate::db::f::SYSTEM,
                        'D' => crate::db::f::DIR,
                        'A' => crate::db::f::ARCHIVE,
                        'C' => crate::db::f::COMPRESSED,
                        'E' => crate::db::f::ENCRYPTED,
                        'L' => crate::db::f::REPARSE,
                        'O' => crate::db::f::OFFLINE,
                        'T' => crate::db::f::TEMPORARY,
                        '!' => {
                            neg = true;
                            continue;
                        }
                        _ => continue,
                    };
                    if neg {
                        unset |= bit;
                    } else {
                        set |= bit;
                    }
                    neg = false;
                }
                leaf(LeafKind::Attrib { set, unset })
            }
            "len" => match parse_num_cmp(val, |s| s.parse::<i64>().ok()) {
                Some(c) => leaf(LeafKind::Len(c)),
                None => self.err(format!("bad len: {val}")),
            },
            "depth" => match parse_num_cmp(val, |s| s.parse::<i64>().ok()) {
                Some(c) => leaf(LeafKind::Depth(c)),
                None => self.err(format!("bad depth: {val}")),
            },
            "startwith" => leaf(LeafKind::StartWith(val.to_string())),
            "endwith" => leaf(LeafKind::EndWith(val.to_string())),
            "root" => leaf(LeafKind::Root),
            "empty" => leaf(LeafKind::EmptyFolder),
            "child" => {
                if val.is_empty() {
                    return self.err("child: needs a name".into());
                }
                leaf(LeafKind::Child(val.to_string()))
            }
            "childcount" | "childfilecount" | "childfoldercount" => match parse_num_cmp(val, |s| s.parse::<i64>().ok()) {
                Some(c) => leaf(LeafKind::ChildCount(c, key != "childfoldercount", key != "childfilecount")),
                None => self.err(format!("bad {key}: {val}")),
            },
            "content" | "utf8content" | "ansicontent" | "utf16content" => {
                if val.is_empty() {
                    return Node::All;
                }
                leaf(LeafKind::Content(val.to_string()))
            }
            "count" => match val.trim().parse::<usize>() {
                Ok(n) => {
                    self.count = Some(self.count.map_or(n, |c| c.min(n)));
                    Node::All
                }
                Err(_) => self.err(format!("bad count: {val}")),
            },
            "dupe" | "namedupe" => {
                self.dupe = Some(Dupe::Name);
                self.and_rest(val, mods)
            }
            "sizedupe" => {
                self.dupe = Some(Dupe::Size);
                self.and_rest(val, mods)
            }
            k if macro_exts(k).is_some() => {
                let exts: Vec<String> = macro_exts(k).unwrap().split(';').map(|e| e.to_string()).collect();
                let ext = Node::Leaf(Leaf { kind: LeafKind::Ext(exts), mods: Mods::default() });
                // `audio:beatles` = audio files matching "beatles"
                if val.is_empty() {
                    ext
                } else {
                    Node::And(vec![ext, self.nested(|p| p.word(val, false, mods))])
                }
            }
            _ => {
                // Unknown function: treat the whole token as literal text (it can't match a
                // real file name since ':' is illegal there, but it may match a path).
                self.errors.push(format!("unknown function '{key}:'"));
                Node::Leaf(Leaf { kind: LeafKind::Text(format!("{key}:{val}")), mods })
            }
        }
    }

    fn err(&mut self, e: String) -> Node {
        self.errors.push(e);
        Node::Nothing
    }

    /// A whole-result function may carry a search term: `dupe:foo` = `dupe: foo`.
    fn and_rest(&mut self, val: &str, mods: Mods) -> Node {
        if val.is_empty() {
            Node::All
        } else {
            self.nested(|p| p.word(val, false, mods))
        }
    }
}

/// The values outside a comparison's range: `Range(a, b)` -> `Range(MIN, a-1) | Range(b+1, MAX)`.
/// Two ranges of the same test rather than `!`, which would also match what the test never
/// applies to (folders for `size:`, unknown dates for `dm:`).
fn outside(n: Node) -> Node {
    let Node::Leaf(mut leaf) = n else { return n };
    let Some(&mut Cmp::Range(a, b)) = leaf.kind.range_mut() else { return Node::Leaf(leaf) };
    let mut sides = Vec::new();
    for (lo, hi, nonempty) in [(i64::MIN, a.saturating_sub(1), a > i64::MIN), (b.saturating_add(1), i64::MAX, b < i64::MAX)] {
        if nonempty {
            let mut l = leaf.clone();
            if let Some(c) = l.kind.range_mut() {
                *c = Cmp::Range(lo, hi);
            }
            sides.push(Node::Leaf(l));
        }
    }
    Node::Or(sides)
}

fn simplify(n: Node) -> Node {
    match n {
        Node::And(v) => {
            let mut out = Vec::new();
            for c in v.into_iter().map(simplify) {
                match c {
                    Node::All => {}
                    Node::Nothing => return Node::Nothing,
                    Node::And(inner) => out.extend(inner),
                    c => out.push(c),
                }
            }
            match out.len() {
                0 => Node::All,
                1 => out.pop().unwrap(),
                _ => Node::And(out),
            }
        }
        Node::Or(v) => {
            let mut out = Vec::new();
            for c in v.into_iter().map(simplify) {
                match c {
                    Node::All => return Node::All,
                    Node::Nothing => {}
                    Node::Or(inner) => out.extend(inner),
                    c => out.push(c),
                }
            }
            match out.len() {
                0 => Node::Nothing,
                1 => out.pop().unwrap(),
                _ => Node::Or(out),
            }
        }
        Node::Not(b) => match simplify(*b) {
            Node::All => Node::Nothing,
            Node::Nothing => Node::All,
            Node::Not(inner) => *inner,
            c => Node::Not(Box::new(c)),
        },
        other => other,
    }
}

// ------------------------------------------------------------------ value parsers

fn split_cmp(val: &str) -> (&str, &str) {
    for op in [">=", "<=", "!=", ">", "<", "="] {
        if let Some(r) = val.strip_prefix(op) {
            return (op, r);
        }
    }
    ("", val)
}

fn parse_num_cmp(val: &str, num: impl Fn(&str) -> Option<i64>) -> Option<Cmp> {
    if let Some((a, b)) = val.split_once("..") {
        let lo = if a.is_empty() { i64::MIN } else { num(a)? };
        let hi = if b.is_empty() { i64::MAX } else { num(b)? };
        return Some(Cmp::Range(lo, hi));
    }
    if let Some((a, b)) = val.split_once('-') {
        if !a.is_empty() && !b.is_empty() {
            if let (Some(lo), Some(hi)) = (num(a), num(b)) {
                return Some(Cmp::Range(lo, hi));
            }
        }
    }
    let (op, rest) = split_cmp(val);
    let v = num(rest)?;
    Some(match op {
        ">" => Cmp::Range(v.saturating_add(1), i64::MAX),
        ">=" => Cmp::Range(v, i64::MAX),
        "<" => Cmp::Range(i64::MIN, v.saturating_sub(1)),
        "<=" => Cmp::Range(i64::MIN, v),
        _ => Cmp::Range(v, v),
    })
}

fn parse_size_value(s: &str) -> Option<i64> {
    let s = s.trim().to_ascii_lowercase();
    let idx = s.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(s.len());
    let (num, unit) = s.split_at(idx);
    let n: f64 = num.parse().ok()?;
    let mul: f64 = match unit.trim() {
        "" | "b" | "bytes" => 1.0,
        "k" | "kb" | "kib" => 1024.0,
        "m" | "mb" | "mib" => 1024.0 * 1024.0,
        "g" | "gb" | "gib" => 1024.0 * 1024.0 * 1024.0,
        "t" | "tb" | "tib" => 1024f64.powi(4),
        _ => return None,
    };
    Some((n * mul) as i64)
}

pub fn parse_size(val: &str) -> Option<Cmp> {
    const K: i64 = 1024;
    let named = match val.to_ascii_lowercase().as_str() {
        "empty" => Some((0, 0)),
        "tiny" => Some((1, 10 * K)),
        "small" => Some((10 * K + 1, 100 * K)),
        "medium" => Some((100 * K + 1, K * K)),
        "large" => Some((K * K + 1, 16 * K * K)),
        "huge" => Some((16 * K * K + 1, 128 * K * K)),
        "gigantic" => Some((128 * K * K + 1, i64::MAX)),
        _ => None,
    };
    if let Some((a, b)) = named {
        return Some(Cmp::Range(a, b));
    }
    parse_num_cmp(val, parse_size_value)
}

/// Parse a date value into an inclusive range of unix seconds (local time zone).
pub fn parse_date(val: &str) -> Option<Cmp> {
    let v = val.trim().to_ascii_lowercase();
    if let Some((a, b)) = v.split_once("..") {
        let lo = if a.is_empty() { i64::MIN } else { date_range(a)?.0 };
        let hi = if b.is_empty() { i64::MAX } else { date_range(b)?.1 };
        return Some(Cmp::Range(lo, hi));
    }
    let (op, rest) = split_cmp(&v);
    let (lo, hi) = date_range(rest)?;
    Some(match op {
        ">" => Cmp::Range(hi + 1, i64::MAX),
        ">=" => Cmp::Range(lo, i64::MAX),
        "<" => Cmp::Range(i64::MIN, lo - 1),
        "<=" => Cmp::Range(i64::MIN, hi),
        _ => Cmp::Range(lo, hi),
    })
}

fn today_local() -> (u16, u16, u16, u16) {
    let t = crate::util::now_unix() as u32;
    let s = crate::util::unix_to_local(t).expect("local time");
    (s.wYear, s.wMonth, s.wDay, s.wDayOfWeek)
}

fn day_start(y: i32, m: i32, d: i32) -> Option<i64> {
    // Normalize month/day overflow via a days-from-civil computation, then convert.
    let (y, m, d) = normalize_ymd(y, m, d);
    crate::util::local_to_unix(y as u16, m as u16, d as u16, 0, 0, 0)
}

fn days_from_civil(y: i32, m: i32, d: i32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y } as i64;
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn civil_from_days(z: i64) -> (i32, i32, i32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    ((if m <= 2 { y + 1 } else { y }) as i32, m as i32, d as i32)
}

fn normalize_ymd(y: i32, m: i32, d: i32) -> (i32, i32, i32) {
    // month overflow
    let mut y = y + (m - 1).div_euclid(12);
    let mut m = (m - 1).rem_euclid(12) + 1;
    let days = days_from_civil(y, m, 1) + (d as i64 - 1);
    let (ny, nm, nd) = civil_from_days(days);
    y = ny;
    m = nm;
    (y, m, nd)
}

fn date_range(s: &str) -> Option<(i64, i64)> {
    let (y, mo, d, dow) = today_local();
    let (y, mo, d) = (y as i32, mo as i32, d as i32);
    let day = |dy: i32, dm: i32, dd: i32, ndays: i32| -> Option<(i64, i64)> {
        let a = day_start(dy, dm, dd)?;
        let b = day_start(dy, dm, dd + ndays)?;
        Some((a, b - 1))
    };
    match s {
        "today" => return day(y, mo, d, 1),
        "yesterday" => return day(y, mo, d - 1, 1),
        "thisweek" => {
            let back = (dow as i32 + 6) % 7; // Monday start
            return day(y, mo, d - back, 7);
        }
        "lastweek" => {
            let back = (dow as i32 + 6) % 7 + 7;
            return day(y, mo, d - back, 7);
        }
        "thismonth" => {
            let a = day_start(y, mo, 1)?;
            let b = day_start(y, mo + 1, 1)?;
            return Some((a, b - 1));
        }
        "lastmonth" => {
            let a = day_start(y, mo - 1, 1)?;
            let b = day_start(y, mo, 1)?;
            return Some((a, b - 1));
        }
        "thisyear" => {
            let a = day_start(y, 1, 1)?;
            let b = day_start(y + 1, 1, 1)?;
            return Some((a, b - 1));
        }
        "lastyear" => {
            let a = day_start(y - 1, 1, 1)?;
            let b = day_start(y, 1, 1)?;
            return Some((a, b - 1));
        }
        _ => {}
    }
    // last<N><unit> / past<N><unit>
    for pre in ["last", "past"] {
        if let Some(r) = s.strip_prefix(pre) {
            let idx = r.find(|c: char| !c.is_ascii_digit()).unwrap_or(r.len());
            let n: i64 = if idx == 0 { 1 } else { r[..idx].parse().ok()? };
            let unit = r[idx..].trim_end_matches('s');
            let now = crate::util::now_unix() as i64;
            let secs = match unit {
                "sec" | "second" => 1,
                "min" | "minute" => 60,
                "hour" => 3600,
                "day" => 86400,
                "week" => 7 * 86400,
                "month" => 30 * 86400,
                "year" => 365 * 86400,
                _ => return None,
            };
            // Checked: last99999999999999years overflowed (a panic in debug builds).
            return Some((now - n.checked_mul(secs)?, now));
        }
    }
    // Absolute: YYYY, YYYY-MM, YYYY-MM-DD, also with '/' or '.' separators; DD/MM/YYYY.
    let parts: Vec<&str> = s.split(['-', '/', '.']).filter(|p| !p.is_empty()).collect();
    let nums: Option<Vec<i32>> = parts.iter().map(|p| p.parse::<i32>().ok()).collect();
    let nums = nums?;
    match nums.as_slice() {
        [yy] if *yy > 1600 => {
            let a = day_start(*yy, 1, 1)?;
            let b = day_start(*yy + 1, 1, 1)?;
            Some((a, b - 1))
        }
        [yy, mm] if *yy > 1600 && (1..=12).contains(mm) => {
            let a = day_start(*yy, *mm, 1)?;
            let b = day_start(*yy, *mm + 1, 1)?;
            Some((a, b - 1))
        }
        [yy, mm, dd] if *yy > 1600 => day(*yy, *mm, *dd, 1),
        [dd, mm, yy] if *yy > 1600 => day(*yy, *mm, *dd, 1),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn show(q: &str) -> String {
        format!("{:?}", parse(q).root)
    }

    #[test]
    fn precedence() {
        let s = show("a b|c");
        assert!(s.starts_with("And(["), "{s}");
        assert!(s.contains("Or(["), "{s}");
        let s = show("!foo");
        assert!(s.starts_with("Not("), "{s}");
        let s = show("<a | b> c");
        assert!(s.starts_with("And([Or("), "{s}");
        // Doubled or dangling operators.
        assert_eq!(show("a || b"), show("a | b"));
        assert_eq!(show("a | | b c"), show("a | b c"));
        assert_eq!(show("<a !> b"), show("a b"));
        assert_eq!(show("a ! | b"), show("a"));
        assert_eq!(show("a !"), show("a"));
    }

    #[test]
    fn functions() {
        assert!(show("ext:jpg;PNG").contains("Ext([\"jpg\", \"png\"])"));
        assert!(show("size:>1kb").contains("Range(1025"));
        assert!(show("size:1kb..2kb").contains("Range(1024, 2048)"));
        assert!(show("case:Foo").contains("case: Some(true)"));
        assert!(show("file:").contains("FileOnly"));
        assert!(show("folder: abc").contains("FolderOnly"));
        assert!(show("\"hello world\"").contains("Text(\"hello world\")"));
        assert!(show("C:\\Windows").contains("Text(\"C:\\\\Windows\")"));
        assert!(show("dm:today").contains("DateModified"));
        assert!(show("dm:2024-02").contains("DateModified"));
        assert!(show("dc:thisweek").contains("DateCreated"));
        assert!(show("dateaccessed:2024").contains("DateAccessed"));
        assert!(show("regex:^a.*b$").contains("Regex(\"^a.*b$\")"));
        assert!(show(r#"parent:"C:\Program Files""#).contains(r#"Parent("C:\\Program Files")"#));
        assert!(show(r#"ext:"jpg;png" x"#).contains("Ext("));
        assert!(show(r#""ext:jpg""#).contains(r#"Text("ext:jpg")"#));
        assert!(matches!(parse("").root, Node::All));
        assert!(matches!(parse("size:abc").root, Node::Nothing));
        assert!(show("audio:").contains("\"mp3\""));
        assert!(show("pic:holiday").contains("Text(\"holiday\")"));
        assert!(show("child:readme").contains("Child(\"readme\")"));
        assert!(show("childfilecount:>3").contains("ChildCount(Range(4, 9223372036854775807), true, false)"));
        assert!(show("content:\"hello world\"").contains("Content(\"hello world\")"));
        let p = parse("count:10 abc count:5");
        assert_eq!(p.count, Some(5));
        assert_eq!(parse("dupe: ext:mp3").dupe, Some(Dupe::Name));
        assert_eq!(parse("sizedupe:").dupe, Some(Dupe::Size));
        assert!(matches!(parse("count:10").root, Node::All));
        assert!(show("size:!=1kb").contains("Or([Leaf(Leaf { kind: Size(Range(-9223372036854775808, 1023))"), "{}", show("size:!=1kb"));
        assert!(show("size:!=1kb").contains("Size(Range(1025, 9223372036854775807))"));
        assert!(show("len:!=..5").contains("Len(Range(6, 9223372036854775807))") && !show("len:!=..5").contains("Or("));
        assert!(matches!(parse("size:!=").root, Node::Nothing));
        assert!(show("ext:!=jpg").contains("Ext([\"!=jpg\"])"));
    }

    #[test]
    fn group_closes_after_function_value() {
        // A '>' ending a function value or a drive path closes the open group...
        assert_eq!(show("<ext:jpg>"), show("ext:jpg"));
        assert_eq!(show("pic: <size:>1mb>"), show("pic: size:>1mb"));
        assert_eq!(show(r"folder: <C:\Users>"), show(r"folder: C:\Users"));
        assert_eq!(show(r#"<parent:"C:\a b">|x"#), show(r#"parent:"C:\a b"|x"#));
        assert_eq!(show("<ext:mp3|ext:flac> abc"), show("ext:mp3|ext:flac abc"));
        assert_eq!(show("<<dm:2024>> abc"), show("dm:2024 abc"));
        // ...but inside a value, and outside groups, '<' and '>' are still comparisons.
        assert!(show("<size:>1mb x>").contains("Range(1048577"));
        assert!(show("<len:<5>").contains("Len(Range(-9223372036854775808, 4))"));
        assert!(matches!(parse("size:>1mb>").root, Node::Nothing));
    }

    #[test]
    fn deep_queries_are_refused_not_crashing() {
        // A web server worker's stack. Each of these recursed once per repetition, so a
        // query that fits in a URL overflowed the stack and killed the whole program.
        let t = std::thread::Builder::new().stack_size(2 << 20).spawn(|| {
            for q in ["pic:".repeat(20_000) + "x", "dupe:".repeat(20_000) + "x", "case: ".repeat(1000) + "x", "file:case: ".repeat(1000) + "x", "!".repeat(1000) + "x"] {
                let p = parse(&q);
                assert!(matches!(p.root, Node::Nothing), "{}", &q[..12]);
                assert_eq!(p.errors.len(), 1, "{:?}", p.errors);
            }
            // Within the limit: still parsed.
            assert!(show(&("case: ".repeat(10) + "x")).contains("case: Some(true)"));
            assert!(show("pic:pic:holiday").contains("Text(\"holiday\")"));
        });
        t.unwrap().join().unwrap();
    }

    #[test]
    fn dates() {
        let Some(Cmp::Range(a, b)) = parse_date("2024") else { panic!() };
        assert!(b - a > 365 * 86400 - 7200 && b - a < 367 * 86400);
        let Some(Cmp::Range(a, b)) = parse_date("2024-02") else { panic!() };
        assert!((b - a + 1) / 86400 == 29);
        assert_eq!(normalize_ymd(2024, 13, 1), (2025, 1, 1));
        assert_eq!(normalize_ymd(2024, 3, 0), (2024, 2, 29));
        let Some(Cmp::Range(a, b)) = parse_date("last3days") else { panic!() };
        assert_eq!(b - a, 3 * 86400);
        assert!(parse_date("last99999999999999years").is_none());
    }
}
