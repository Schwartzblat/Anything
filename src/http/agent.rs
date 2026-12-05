//! The interface for AI agents (Claude and others): answers in plain text that cost an agent's
//! context little, and the same as MCP tools (Model Context Protocol, over HTTP).
//!
//!   GET  /agent, /llms.txt     how to use it
//!   GET  /agent/search?q=…     results, one full path per line
//!   GET  /agent/read?path=…    numbered lines of a text file, or only those matching grep=…
//!   GET  /agent/file?path=…    the file itself, as a download (a folder: one .zip of it all)
//!   POST /mcp                  MCP: the tools search, read_file and download
//!
//! Searches take the whole query syntax (filters, regex, …) as the web page does; `content:`
//! stays off, as for every search over HTTP. Reading a file needs file download allowed, and
//! the checks that apply to downloads apply to it.

use super::json::{self, Json};
use super::zip::{self, Plan};
use super::{cached_search, file_refusal, host_allowed, json_str, open_served, path_to_url_into, respond, send_file, Ctx, Request, SearchSpec, SEARCH_LIMIT};
use crate::search::{Options, SortKey};
use crate::util::{format_bytes, format_local_time, thousands};
use std::fmt::Write as _;
use std::io::{self, Read};
use std::net::TcpStream;
use std::time::Instant;

/// What the agent interface needs from the server's settings.
pub(super) struct Env {
    pub allow_dl: bool,
    /// A user name or password is set (downloads then need it too).
    pub auth: bool,
    /// This server's address as the agent reached it ("http://host:port").
    pub base: String,
    /// The extra names this server answers to (`hosts=`), to check where MCP requests come from.
    pub hosts: String,
    /// The largest folder sent as one .zip, in bytes (0 = none).
    pub zip_max: u64,
}

const DEFAULT_COUNT: usize = 20;
const MAX_COUNT: usize = 1000;
const DEFAULT_LINES: usize = 200;
const MAX_LINES: usize = 2000;
const MAX_CONTEXT: usize = 20;
/// The most of a file that is read (bigger files: download them).
const MAX_READ: u64 = 16 << 20;
/// Longer lines are cut (one line of minified code would fill a context).
const MAX_LINE: usize = 500;
/// The most text in one answer.
const MAX_OUT: usize = 64 << 10;

/// A request that can't be answered: the HTTP status and why (also the text of an MCP tool
/// error).
pub(super) struct Fail(&'static str, String);

impl Fail {
    fn bad(why: impl Into<String>) -> Fail {
        Fail("400 Bad Request", why.into())
    }
}

pub(super) fn route(ctx: &Ctx, req: &Request, w: &mut TcpStream, env: &Env) -> io::Result<bool> {
    let keep = req.keep_alive;
    let head = req.method == "HEAD";
    let args = Args::Query(req);
    let answer = match req.path.as_str() {
        "/mcp" => return mcp_http(ctx, req, w, env),
        "/agent/search" => Find::parse(&args).map(|f| search_text(ctx, &f)),
        "/agent/read" => ReadFile::parse(&args).and_then(|r| read_text(ctx, &r, env)),
        "/agent/health" => Ok(crate::index::health::report(&ctx.shared)),
        "/agent/file" => {
            let path = args.str(&["path"]).unwrap_or_default();
            match folder_zip(ctx, &path, env) {
                Some(Ok(plan)) => return zip::send(w, req, &plan, env.zip_max),
                Some(Err(f)) => Err(f),
                None => match resolve_file(ctx, &path, env) {
                    Ok((full, _)) => return send_file(w, req, &full, head, false, true),
                    Err(f) => Err(f),
                },
            }
        }
        _ => Ok(guide(ctx, env)),
    };
    let (status, text) = match answer {
        Ok(t) => ("200 OK", t),
        Err(Fail(s, t)) => (s, t + "\n"),
    };
    respond(w, status, "text/plain; charset=utf-8", text.as_bytes(), keep, "", head)?;
    Ok(keep)
}

/// Arguments as they come: in the URL (GET) or as JSON (an MCP tool call).
enum Args<'a> {
    Query(&'a Request),
    Json(Option<&'a Json>),
}

impl Args<'_> {
    fn str(&self, names: &[&str]) -> Option<String> {
        match self {
            Args::Query(r) => r.q(names).map(str::to_string),
            Args::Json(j) => names.iter().find_map(|n| j.and_then(|j| j.get(n))).and_then(|v| match v {
                Json::Str(s) => Some(s.clone()),
                Json::Arr(a) => Some(a.iter().filter_map(Json::str).collect::<Vec<_>>().join(",")),
                Json::Num(_) | Json::Bool(_) => Some(v.to_text()),
                _ => None,
            }),
        }
    }

    fn num(&self, names: &[&str], default: usize) -> Result<usize, Fail> {
        match self.str(names).as_deref().map(str::trim) {
            None | Some("") => Ok(default),
            Some(v) => v.parse::<f64>().ok().filter(|n| *n >= 0.0 && n.is_finite()).map(|n| n as usize).ok_or_else(|| Fail::bad(format!("{} must be a number", names[0]))),
        }
    }

    fn flag(&self, names: &[&str]) -> bool {
        matches!(self.str(names).as_deref(), Some("1" | "true" | "yes" | "on"))
    }
}

// ------------------------------------------------------------------ search

#[derive(Clone, Copy, PartialEq, Debug)]
enum Col {
    Size,
    Modified,
    Created,
    Accessed,
}

/// A search as an agent asks for it.
struct Find {
    query: String,
    count: usize,
    offset: usize,
    sort: SortKey,
    descending: bool,
    opts: Options,
    columns: Vec<Col>,
    /// Each folder once, its entries' names indented under it (paths share long prefixes).
    group: bool,
}

impl Find {
    fn parse(a: &Args) -> Result<Find, Fail> {
        let mut columns = Vec::new();
        for c in a.str(&["columns", "cols"]).unwrap_or_default().split([',', ' ']).filter(|c| !c.is_empty()) {
            columns.push(match c.to_ascii_lowercase().as_str() {
                "size" => Col::Size,
                "date_modified" | "dm" | "modified" | "date" => Col::Modified,
                "date_created" | "dc" | "created" => Col::Created,
                "date_accessed" | "da" | "accessed" => Col::Accessed,
                _ => return Err(Fail::bad(format!("unknown column {c:?}: use size, date_modified, date_created, date_accessed"))),
            });
        }
        let group = a.flag(&["group"]);
        Ok(Find {
            query: a.str(&["query", "q", "search", "s"]).unwrap_or_default(),
            count: a.num(&["count", "n", "limit"], DEFAULT_COUNT)?.clamp(1, MAX_COUNT),
            offset: a.num(&["offset", "o"], 0)?,
            // Grouped results come by path unless another order is asked for, so that each
            // folder's entries are together.
            sort: match a.str(&["sort"]).filter(|s| !s.is_empty()) {
                Some(s) => SortKey::parse(&s),
                None if group => SortKey::Path,
                None => SortKey::Name,
            },
            descending: a.flag(&["descending", "desc"]),
            opts: Options {
                case: a.flag(&["match_case", "case"]),
                whole_word: a.flag(&["whole_word", "ww"]),
                path: a.flag(&["match_path", "path"]),
                regex: a.flag(&["regex"]),
                // Remote users must not be able to make this machine read every file.
                allow_content: false,
                within: a.str(&["folder"]).map(|f| f.trim().trim_matches('"').trim_end_matches('\\').to_string()).filter(|f| !f.is_empty()),
                deep: false,
                filter: None,
            },
            columns,
            group,
        })
    }
}

/// Size in few characters: "870B", "4.2K", "16M", "1.3G".
fn short_size(n: u64) -> String {
    const UNITS: [&str; 5] = ["K", "M", "G", "T", "P"];
    if n < 1024 {
        return format!("{n}B");
    }
    let mut v = n as f64 / 1024.0;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if v < 10.0 {
        format!("{v:.1}{}", UNITS[u])
    } else {
        format!("{v:.0}{}", UNITS[u])
    }
}

fn search_text(ctx: &Ctx, f: &Find) -> String {
    let spec = SearchSpec { q: f.query.clone(), opts: f.opts.clone(), sort: f.sort, asc: !f.descending, folders_first: false };
    let db = ctx.shared.read_db();
    let deadline = Instant::now() + SEARCH_LIMIT;
    let (ids, _, _, errors) = cached_search(ctx, &db, &spec, None, &|| Instant::now() > deadline, deadline);
    let total = ids.len();
    let page = ids.get(f.offset..).unwrap_or(&[]);
    let page = &page[..f.count.min(page.len())];
    let mut out = String::with_capacity(page.len() * 100 + 200);
    let _ = write!(out, "{} result{}", thousands(total as u64), if total == 1 { "" } else { "s" });
    if !page.is_empty() {
        let _ = write!(out, "; {}-{} shown", f.offset + 1, f.offset + page.len());
    }
    if f.offset + page.len() < total {
        let _ = write!(out, "; more with offset={}", f.offset + page.len());
    }
    if !f.columns.is_empty() {
        out.push_str("; columns: path");
        for c in &f.columns {
            out.push_str(match c {
                Col::Size => ", size",
                Col::Modified => ", date_modified",
                Col::Created => ", date_created",
                Col::Accessed => ", date_accessed",
            });
        }
        out.push_str(" (local time)");
    }
    if f.group {
        out.push_str("; grouped: a folder, then its entries indented");
    }
    out.push('\n');
    for e in &errors {
        let _ = writeln!(out, "error: {e}");
    }
    let status = ctx.shared.status_text();
    if !status.is_empty() {
        // Results may be missing while folders are still being indexed.
        let _ = writeln!(out, "note: {}", status.chars().take(200).collect::<String>());
    }
    let mut full = String::new();
    let mut chain = Vec::new();
    // The folder of the current group, ending with '\'.
    let mut group = String::new();
    for &id in page {
        if !db.is_live(id) {
            continue;
        }
        db.path_into_with(id, &mut full, &mut chain);
        // A full path is its folder's path, '\' and the name (a volume has no folder).
        let name = db.name(id);
        let folder = full.get(..full.len().saturating_sub(name.len())).unwrap_or("");
        if f.group && !folder.is_empty() {
            if folder != group {
                group.clear();
                group.push_str(folder);
                out.push_str(folder);
                out.push('\n');
            }
            out.push_str("  ");
            out.push_str(name);
        } else {
            out.push_str(&full);
        }
        let dir = db.is_dir(id);
        if dir && !out.ends_with('\\') {
            out.push('\\');
        }
        for c in &f.columns {
            out.push('\t');
            match c {
                Col::Size if dir && db.size(id) == 0 => {}
                Col::Size => out.push_str(&short_size(db.size(id))),
                Col::Modified => out.push_str(&format_local_time(db.mtime(id))),
                Col::Created => out.push_str(&format_local_time(db.ctime(id))),
                Col::Accessed => out.push_str(&format_local_time(db.atime(id))),
            }
        }
        out.push('\n');
    }
    out
}

// ------------------------------------------------------------------ files

/// The indexed file at `path` if it may be sent: (its path as indexed, size).
fn resolve_file(ctx: &Ctx, path: &str, env: &Env) -> Result<(String, u64), Fail> {
    let path = path.trim().trim_matches('"');
    if path.is_empty() {
        return Err(Fail::bad("path is required (a full path, as search returns it)"));
    }
    let db = ctx.shared.read_db();
    let Some(id) = db.resolve_path_exact(path) else {
        return Err(Fail("404 Not Found", format!("not in the index: {path}")));
    };
    if db.is_dir(id) {
        return Err(Fail::bad(format!("{path} is a folder: search with folder={path} to list it (a download of it is one .zip)")));
    }
    let (full, size, reparse) = (db.path(id), db.size(id), db.flags(id) & crate::db::f::REPARSE != 0);
    drop(db);
    match file_refusal(env.allow_dl, reparse, &full) {
        Some(why) => Err(Fail("403 Forbidden", format!("{full}: {why}"))),
        None => Ok((full, size)),
    }
}

/// A command that downloads the file to the agent's own disk.
fn download_command(full: &str, env: &Env) -> String {
    let mut url = env.base.clone();
    path_to_url_into(&mut url, full);
    curl_command(&url, full.rsplit('\\').next().unwrap_or("file"), env)
}

fn curl_command(url: &str, name: &str, env: &Env) -> String {
    // In single quotes for any shell (bash, PowerShell); a quote in the name is left out.
    format!("curl {}-o '{}' '{url}'", if env.auth { "-u USER:PASSWORD " } else { "" }, name.replace('\'', "_"))
}

/// The zip of the indexed folder at `path`, or why it can't be sent; None if `path` is not an
/// indexed folder.
fn folder_zip(ctx: &Ctx, path: &str, env: &Env) -> Option<Result<Plan, Fail>> {
    let path = path.trim().trim_matches('"');
    let db = ctx.shared.read_db();
    if !db.resolve_path_exact(path).is_some_and(|id| db.is_dir(id)) {
        return None;
    }
    Some(zip::prepare(&db, path, env.allow_dl, env.zip_max).map_err(|(status, why)| Fail(status, why)))
}

/// Which lines of a file to read.
struct ReadFile {
    path: String,
    /// First line (1-based) shown, or searched with `grep`.
    from: usize,
    /// Most lines shown (matching lines with `grep`).
    lines: usize,
    grep: Option<String>,
    context: usize,
}

impl ReadFile {
    fn parse(a: &Args) -> Result<ReadFile, Fail> {
        let lines = a.num(&["lines", "limit"], DEFAULT_LINES)?;
        Ok(ReadFile {
            path: a.str(&["path"]).unwrap_or_default(),
            from: a.num(&["from", "from_line", "offset"], 1)?.max(1),
            lines: if lines == 0 { DEFAULT_LINES } else { lines.min(MAX_LINES) },
            grep: a.str(&["grep"]).filter(|g| !g.is_empty()),
            context: a.num(&["context"], 0)?.min(MAX_CONTEXT),
        })
    }
}

/// One numbered line, cut if long. `sep` is ':' for a line asked for (or matching), '-' for a
/// context line, as grep writes them.
fn push_line(out: &mut String, n: usize, sep: char, line: &str) {
    let _ = write!(out, "{n}{sep}");
    match line.char_indices().nth(MAX_LINE) {
        Some((cut, _)) => {
            let _ = writeln!(out, "{} …[{} more characters]", &line[..cut], line[cut..].chars().count());
        }
        None => {
            out.push_str(line);
            out.push('\n');
        }
    }
}

fn read_text(ctx: &Ctx, r: &ReadFile, env: &Env) -> Result<String, Fail> {
    let (full, size) = resolve_file(ctx, &r.path, env)?;
    let f = open_served(&full, false).map_err(|e| Fail("403 Forbidden", format!("{full}: {e}")))?;
    let len = f.metadata().map(|m| m.len()).unwrap_or(size);
    let mut buf = Vec::with_capacity(len.min(MAX_READ) as usize);
    f.take(MAX_READ).read_to_end(&mut buf).map_err(|e| Fail("403 Forbidden", format!("can't read {full}: {e}")))?;
    if !super::files::looks_like_text(&buf[..buf.len().min(8192)]) {
        return Err(Fail("415 Unsupported Media Type", format!("{full} is not a text file ({}). Download it: {}", short_size(len), download_command(&full, env))));
    }
    let cut = len > MAX_READ;
    let mut bytes = &buf[..];
    if cut {
        // A character cut in two at the end of what was read is not a reason to read the
        // file as another encoding.
        if let Err(e) = std::str::from_utf8(bytes) {
            if e.error_len().is_none() {
                bytes = &bytes[..e.valid_up_to()];
            }
        }
    }
    let text = crate::util::decode_text(bytes);
    let mut lines: Vec<&str> = text.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    let n = lines.len();
    let start = (r.from - 1).min(n);
    let mut head = format!("{full}: {}, {} lines", short_size(len), thousands(n as u64));
    if cut {
        let _ = write!(head, " in the first {} MB read (download it for the rest)", MAX_READ >> 20);
    }
    let mut body = String::new();
    // Where to go on from, if not everything was shown.
    let mut next: Option<usize> = None;
    match &r.grep {
        None => {
            let mut end = start;
            while end < n && end - start < r.lines {
                if body.len() >= MAX_OUT {
                    break;
                }
                push_line(&mut body, end + 1, ':', lines[end]);
                end += 1;
            }
            if end > start {
                let _ = write!(head, "; lines {}-{end} shown", start + 1);
            } else if n > 0 {
                let _ = write!(head, "; no line {}", r.from);
            }
            if end < n {
                next = Some(end + 1);
            }
        }
        Some(pattern) => {
            let re = regex::RegexBuilder::new(pattern).size_limit(1 << 20).build().map_err(|e| Fail::bad(format!("grep: {e}")))?;
            let (mut matches, mut shown) = (0usize, 0usize);
            // The last line written, and how many context lines are still to follow it.
            let (mut last, mut after): (Option<usize>, usize) = (None, 0);
            for (i, line) in lines.iter().enumerate().skip(start) {
                let hit = re.is_match(line);
                matches += hit as usize;
                if next.is_some() {
                    continue; // only counting now
                }
                if hit && (shown == r.lines || body.len() >= MAX_OUT) {
                    next = Some(i + 1);
                } else if hit {
                    let lo = i.saturating_sub(r.context).max(last.map_or(0, |l| l + 1));
                    if r.context > 0 && last.is_some_and(|l| lo > l + 1) {
                        body.push_str("--\n");
                    }
                    for (j, l) in lines.iter().enumerate().take(i).skip(lo) {
                        push_line(&mut body, j + 1, '-', l);
                    }
                    push_line(&mut body, i + 1, ':', line);
                    (shown, last, after) = (shown + 1, Some(i), r.context);
                } else if after > 0 {
                    push_line(&mut body, i + 1, '-', line);
                    (last, after) = (Some(i), after - 1);
                }
            }
            let _ = write!(head, "; {} matching line{}", thousands(matches as u64), if matches == 1 { "" } else { "s" });
            if start > 0 {
                let _ = write!(head, " from line {}", start + 1);
            }
            if next.is_some() {
                let _ = write!(head, "; the first {shown} shown");
            }
        }
    }
    let mut out = head;
    out.push('\n');
    out.push_str(&body);
    if let Some(from) = next {
        let _ = writeln!(out, "more with from={from}");
    }
    Ok(out)
}

fn download_text(ctx: &Ctx, a: &Args, env: &Env) -> Result<String, Fail> {
    let path = a.str(&["path"]).unwrap_or_default();
    if let Some(plan) = folder_zip(ctx, &path, env) {
        let plan = plan?;
        let mut url = env.base.clone();
        path_to_url_into(&mut url, &plan.folder);
        url.push_str("/?zip=1");
        let count = |n: usize, what: &str| format!("{} {what}{}", thousands(n as u64), if n == 1 { "" } else { "s" });
        return Ok(format!(
            "{}\\ (a folder: {}, {}; about {} as one .zip)\n{}\n",
            plan.folder.trim_end_matches('\\'),
            count(plan.files, "file"),
            count(plan.folders, "folder"),
            format_bytes(plan.estimate),
            curl_command(&url, &zip::zip_name(&plan.folder), env)
        ));
    }
    let (full, size) = resolve_file(ctx, &path, env)?;
    Ok(format!("{full} ({})\n{}\n", short_size(size), download_command(&full, env)))
}

// ------------------------------------------------------------------ guide

/// What `GET /agent` answers: everything an agent needs, in one read.
fn guide(ctx: &Ctx, env: &Env) -> String {
    let base = &env.base;
    let entries = thousands(ctx.shared.read_db().live() as u64);
    let read = if env.allow_dl { "" } else { "  (turned off on this server: file download is disabled)" };
    let folders = match env.zip_max {
        _ if !env.allow_dl => String::new(),
        0 => "\n  Folders can't be downloaded from this server.".to_string(),
        max => format!("\n  A folder comes as one .zip of all that is in it, up to {} GB (search with columns=size shows a folder's size).", max >> 30),
    };
    let auth =
        if env.auth { "\nThis server needs a user name and password (HTTP Basic auth): curl -u USER:PASSWORD; for MCP add --header \"Authorization: Basic <base64 of USER:PASSWORD>\".\n" } else { "" };
    format!(
        r#"Anything: instant search of file and folder names on this computer ({entries} indexed). Plain-text API for agents.
{auth}
SEARCH    {base}/agent/search?q=<query>
  One full path per line (folders end with \). The first line: the total, what is shown, the offset for more.
  n=20 (up to 1000)  offset=0  sort=name|path|size|date_modified|date_created|date_accessed|extension  descending=1
  columns=size,date_modified,date_created,date_accessed  (tab-separated after the path)
  group=1  each folder once, its entries indented under it (much shorter; sorts by path unless sort= is given)
  regex=1 (the whole query is one regular expression)  match_case=1  match_path=1  whole_word=1
  folder=<full path>  (only the entries directly in that folder)
READ      {base}/agent/read?path=<full path>{read}
  Numbered lines of a text file. from=1  lines=200 (up to 2000)
  grep=<regex>  only the matching lines (add (?i) to ignore case), context=0..20 lines around them
DOWNLOAD  {base}/agent/file?path=<full path>{read}
  curl -fG --data-urlencode "path=C:\dir\a b.pdf" -o "a b.pdf" {base}/agent/file{folders}
HEALTH    {base}/agent/health  what each indexed drive and folder is doing, and recent problems
MCP       {base}/mcp  (Streamable HTTP; tools: search, read_file, download)
  Claude Code: claude mcp add --transport http anything {base}/mcp

QUERY SYNTAX
  foo bar      both words              foo | bar    either             !foo    not
  "a b"        exact phrase            *.mp3  a?c   wildcards (whole name)
  src\main     a term with \ matches the full path, not just the name
  <a | b> c    grouping                 case: path: ww: regex:   modifiers for one term (nocase: nopath:)
  ext:jpg;png  file:  folder:           size:>10mb  size:1kb..1mb  size:huge  size:empty
  dm:today  dm:yesterday  dm:lastweek  dm:last3days  dm:2024-05..2024-06   date modified (dc: created, da: accessed)
  parent:C:\dir  (only directly in it)  child:*.sln (folders containing a match)  childcount:>100
  depth:<3  len:>100  attrib:H  startwith:abc  endwith:xyz  empty:
  dupe:  sizedupe:  count:100           duplicate names, duplicate sizes, first 100
  audio: video: pic: doc: zip: exe:     file type groups
  regex:^IMG_\d{{4}}\.jpe?g$              one term as a regular expression
  Searching inside files (content:) is off over HTTP: use READ with grep= on a file.

Tips: narrow with filters (ext:, size:, dm:, part of the path) instead of paging; a small n first;
group=1 when many results share folders; sort=size&descending=1 for the biggest,
sort=date_modified&descending=1 for the newest.
"#
    )
}

// ------------------------------------------------------------------ MCP

/// Protocol versions answered as asked; to others, the first is offered (the tools work the
/// same in all of them).
const MCP_VERSIONS: [&str; 4] = ["2025-06-18", "2025-11-25", "2025-03-26", "2024-11-05"];

const MCP_INSTRUCTIONS: &str = "Search this computer's files by name in milliseconds (Everything's query syntax: filters, wildcards, regex), \
read text files in parts, and get download commands. Narrow searches with filters and keep counts small rather than paging.";

const MCP_TOOLS: &str = r#"{"tools":[
{"name":"search","title":"Search file names","description":"Search the names of the files and folders on this computer (an index like Everything's). Answers one full path per line (folders end with \\), after a line with the total and the offset for more.\nQuery: words are ANDed; a | b  OR; !x  NOT; \"exact phrase\"; wildcards *.pdf; a term with \\ matches the full path (src\\main).\nFilters: ext:jpg;png  size:>10mb  size:1kb..1mb  dm:today  dm:last3days  dm:2024-05..2024-06 (dc: created, da: accessed)  file:  folder:  parent:C:\\dir  child:*.sln  depth:<3  dupe:  regex:^\\d+\\.log$  case:  ww:\nNarrow with filters and a small count rather than paging; group saves space. Searching inside files is not available: use read_file with grep.","inputSchema":{"type":"object","properties":{
"query":{"type":"string","description":"The query (empty: everything)"},
"count":{"type":"integer","description":"Results to return (default 20, at most 1000)"},
"offset":{"type":"integer","description":"Results to skip (paging)"},
"sort":{"type":"string","enum":["name","path","size","date_modified","date_created","date_accessed","extension"]},
"descending":{"type":"boolean"},
"regex":{"type":"boolean","description":"The whole query is one regular expression"},
"match_case":{"type":"boolean"},
"match_path":{"type":"boolean","description":"Match terms against full paths, not just names"},
"whole_word":{"type":"boolean"},
"folder":{"type":"string","description":"Only the entries directly in this folder (full path)"},
"columns":{"type":"array","items":{"type":"string","enum":["size","date_modified","date_created","date_accessed"]},"description":"Columns after the path (tab-separated)"},
"group":{"type":"boolean","description":"Each folder once, its entries' names indented under it: much shorter when results share folders (sorts by path unless sort is given)"}},"required":["query"]},
"annotations":{"readOnlyHint":true,"openWorldHint":false}},
{"name":"read_file","title":"Read a text file","description":"Read a text file from the index: numbered lines (from, lines), or with grep only the lines matching a regular expression, with context lines. A big file costs little this way. Long lines are cut. For other files use download.","inputSchema":{"type":"object","properties":{
"path":{"type":"string","description":"Full path, as search returns it"},
"from":{"type":"integer","description":"First line (default 1)"},
"lines":{"type":"integer","description":"Most lines (or matching lines) to return (default 200, at most 2000)"},
"grep":{"type":"string","description":"Regular expression: only matching lines (prefix (?i) to ignore case)"},
"context":{"type":"integer","description":"Lines of context around each match (0-20)"}},"required":["path"]},
"annotations":{"readOnlyHint":true,"openWorldHint":false}},
{"name":"download","title":"Download a file or folder","description":"Get a curl command that downloads a file from the index to your own disk (its content does not pass through the conversation). A folder comes as one .zip of all that is in it: the answer gives its number of files and size, or why it is refused (folders over the server's limit are).","inputSchema":{"type":"object","properties":{
"path":{"type":"string","description":"Full path of a file or folder, as search returns it"}},"required":["path"]},
"annotations":{"readOnlyHint":true,"openWorldHint":false}}]}"#;

fn mcp_http(ctx: &Ctx, req: &Request, w: &mut TcpStream, env: &Env) -> io::Result<bool> {
    let keep = req.keep_alive;
    // A web page can't send JSON here without asking first (and isn't told yes), and the
    // Origin of any page that tries must be this server's own name.
    if let Some(origin) = req.header("origin") {
        let host = origin.split_once("://").map_or("", |(_, h)| h).split('/').next().unwrap_or("");
        if host.is_empty() || !host_allowed(host, &env.hosts) {
            respond(w, "403 Forbidden", "text/plain", b"requests from web pages of other sites are not answered", false, "", false)?;
            return Ok(false);
        }
    }
    if !req.header("content-type").is_some_and(|t| t.trim().to_ascii_lowercase().starts_with("application/json")) {
        respond(w, "415 Unsupported Media Type", "text/plain", b"send JSON-RPC (Content-Type: application/json)", keep, "", false)?;
        return Ok(keep);
    }
    match mcp_answer(ctx, &req.body, env) {
        Some(body) => respond(w, "200 OK", "application/json", body.as_bytes(), keep, "", false)?,
        // Only notifications (or responses): nothing to answer.
        None => respond(w, "202 Accepted", "text/plain", b"", keep, "", false)?,
    }
    Ok(keep)
}

fn rpc_result(id: &str, result: &str) -> String {
    format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{result}}}")
}

fn rpc_error(id: &str, code: i32, message: &str) -> String {
    format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"error\":{{\"code\":{code},\"message\":{}}}}}", json_str(message))
}

/// The answer to one MCP request body (a message or a batch of them); None when there is
/// nothing to answer.
fn mcp_answer(ctx: &Ctx, body: &[u8], env: &Env) -> Option<String> {
    let v = match std::str::from_utf8(body).map_err(|e| e.to_string()).and_then(json::parse) {
        Ok(v) => v,
        Err(e) => return Some(rpc_error("null", -32700, &format!("parse error: {e}"))),
    };
    match &v {
        Json::Arr(items) => {
            let out: Vec<String> = items.iter().filter_map(|m| mcp_message(ctx, m, env)).collect();
            (!out.is_empty()).then(|| format!("[{}]", out.join(",")))
        }
        _ => mcp_message(ctx, &v, env),
    }
}

fn mcp_message(ctx: &Ctx, msg: &Json, env: &Env) -> Option<String> {
    let Some(method) = msg.get("method").and_then(Json::str) else {
        // A response to a request of ours (there are none), or not a message at all.
        let reply = msg.get("result").is_none() && msg.get("error").is_none();
        return reply.then(|| rpc_error(&msg.get("id").map_or("null".into(), Json::to_text), -32600, "invalid request"));
    };
    // Without an id it is a notification (such as notifications/initialized): no answer.
    let id = msg.get("id")?.to_text();
    let params = msg.get("params");
    match method {
        "initialize" => {
            let asked = params.and_then(|p| p.get("protocolVersion")).and_then(Json::str);
            let version = asked.filter(|a| MCP_VERSIONS.contains(a)).unwrap_or(MCP_VERSIONS[0]);
            let result = format!(
                "{{\"protocolVersion\":\"{version}\",\"capabilities\":{{\"tools\":{{}}}},\"serverInfo\":{{\"name\":\"anything\",\"title\":\"Anything\",\"version\":\"{}\"}},\"instructions\":{}}}",
                env!("CARGO_PKG_VERSION"),
                json_str(MCP_INSTRUCTIONS)
            );
            Some(rpc_result(&id, &result))
        }
        "ping" => Some(rpc_result(&id, "{}")),
        "tools/list" => Some(rpc_result(&id, MCP_TOOLS)),
        "tools/call" => {
            let name = params.and_then(|p| p.get("name")).and_then(Json::str).unwrap_or("");
            let args = Args::Json(params.and_then(|p| p.get("arguments")));
            let r = match name {
                "search" => Find::parse(&args).map(|f| search_text(ctx, &f)),
                "read_file" => ReadFile::parse(&args).and_then(|r| read_text(ctx, &r, env)),
                "download" => download_text(ctx, &args, env),
                _ => return Some(rpc_error(&id, -32602, &format!("unknown tool: {name}"))),
            };
            let (text, is_error) = match r {
                Ok(t) => (t, false),
                Err(Fail(_, t)) => (t, true),
            };
            Some(rpc_result(&id, &format!("{{\"content\":[{{\"type\":\"text\",\"text\":{}}}],\"isError\":{is_error}}}", json_str(&text))))
        }
        _ => Some(rpc_error(&id, -32601, &format!("method not found: {method}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_lines_are_cut() {
        let mut out = String::new();
        push_line(&mut out, 7, ':', "short");
        push_line(&mut out, 8, '-', &"é".repeat(MAX_LINE + 3));
        assert!(out.starts_with("7:short\n8-é"));
        assert!(out.ends_with(" …[3 more characters]\n"), "{out}");
    }

    #[test]
    fn tool_list_is_valid_json() {
        let v = json::parse(MCP_TOOLS).unwrap();
        let Some(Json::Arr(tools)) = v.get("tools") else { panic!() };
        let names: Vec<&str> = tools.iter().filter_map(|t| t.get("name").and_then(Json::str)).collect();
        assert_eq!(names, ["search", "read_file", "download"]);
    }
}
