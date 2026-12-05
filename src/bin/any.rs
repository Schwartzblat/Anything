//! `any` — command line interface for Anything: searches a saved index, runs the indexer and
//! the HTTP server without a window, and holds the diagnostic and benchmark commands. `USAGE`
//! below lists them.

use anything::db::{persist, Db, VolKind};
use anything::index::{ntfs, walk, Shared};
use anything::search::{search, Options, SortKey};
use anything::util::{format_bytes, process_memory, thousands};
use rayon::prelude::*;
use std::path::PathBuf;
use std::time::Instant;

/// What `any` prints when it doesn't know the command (the README shows only the main ones).
const USAGE: &str = r"usage:
  any search <query> [-n N] [--sort name|path|size|dm|dc|da|ext] [--desc] [--case] [--ww] [--path] [--regex] [--count] [--db FILE]
  any serve [--data-dir DIR] [--no-index]         run the indexer and the HTTP server without a window
  any remote <http://host:port> <query> [-n N]    query an Anything or Everything HTTP server
  any shares \\server                             list a server's indexable disk shares
  any stats [--detail] [--db FILE]                what the index holds and what it costs in memory
  any verify [-n N] [--db FILE]                   compare a random sample of the index with the disk
  any service-status                              is the service installed, running, up to date?
  any service-test <drive letter> [--pipe NAME]   exercise the running service
  any shell-menu <path>...                        list the Explorer context menu the window shows
  any update <latest.json URL> [--download DIR]   check an update (and its download) without installing it
developer tools:
  any index <folder>... [--ntfs C] [--threads N] [--rescan full|quick] [--db FILE]        build an index file
  any bench [<query>...] [--iters N] [--all-sorts | --sort KEY] [--compact] [--db FILE]   time searches
  any compact --out FILE [--db FILE]              write a copy of an index with repeated names shared
  any procmem [<query>...] [--compact] [--wait SECS] [--db FILE]   process memory at each stage of a session
  any dbbench <operation>... [--iters N] [--db FILE]               time the index's own operations
  any ntfs-bench gen|run|...                      NTFS indexing of a synthetic volume (it prints its own usage)
Without --db, the index in the program's data folder is read.
";

struct Args {
    pos: Vec<String>,
    flags: Vec<(String, Option<String>)>,
}

impl Args {
    fn parse() -> Args {
        let mut pos = Vec::new();
        let mut flags = Vec::new();
        let mut it = std::env::args().skip(1).peekable();
        const WITH_VALUE: &[&str] = &["-n", "--sort", "--db", "--threads", "--ntfs", "--iters", "--data-dir", "--pipe", "--download", "--wait", "--out", "--rescan"];
        while let Some(a) = it.next() {
            if a.starts_with('-') && a.len() > 1 && !a.starts_with("--=") {
                if WITH_VALUE.contains(&a.as_str()) {
                    flags.push((a, it.next()));
                } else {
                    flags.push((a, None));
                }
            } else {
                pos.push(a);
            }
        }
        Args { pos, flags }
    }
    fn has(&self, f: &str) -> bool {
        self.flags.iter().any(|(k, _)| k == f)
    }
    fn val(&self, f: &str) -> Option<&str> {
        self.flags.iter().find(|(k, _)| k == f).and_then(|(_, v)| v.as_deref())
    }
    fn all(&self, f: &str) -> Vec<String> {
        self.flags.iter().filter(|(k, _)| k == f).filter_map(|(_, v)| v.clone()).collect()
    }
}

fn db_path(a: &Args) -> PathBuf {
    a.val("--db").map(PathBuf::from).unwrap_or_else(|| anything::config::default_data_dir().join("index.db"))
}

fn load_db(a: &Args) -> Db {
    let p = db_path(a);
    let t0 = Instant::now();
    match persist::load(&p) {
        Ok(mut db) => {
            eprintln!("loaded {} ({} entries) in {:.0} ms", p.display(), thousands(db.live() as u64), t0.elapsed().as_secs_f64() * 1000.0);
            // The app compacts an index with unshared names when it starts (App::start), which
            // also puts the entries in name order: --compact measures that state.
            if a.has("--compact") {
                db.compact();
                db.shrink();
            }
            db
        }
        Err(e) => {
            eprintln!("cannot load index {}: {e}", p.display());
            std::process::exit(2);
        }
    }
}

fn opts(a: &Args) -> Options {
    Options { case: a.has("--case"), whole_word: a.has("--ww"), path: a.has("--path"), regex: a.has("--regex"), allow_content: true, within: None, deep: false, filter: None }
}

fn mem_line(db: &Db) -> String {
    let st = db.mem_stats();
    let (ws, private) = process_memory();
    format!(
        "{} entries ({} live), index structures {} ({:.1} bytes/entry, names {}), process working set {}, private {}",
        thousands(st.entries as u64),
        thousands(st.live as u64),
        format_bytes(st.total_bytes as u64),
        st.total_bytes as f64 / st.live.max(1) as f64,
        format_bytes(st.names_bytes as u64),
        format_bytes(ws),
        format_bytes(private)
    )
}

fn main() {
    // Print non-ASCII names (and "…") correctly in the console.
    unsafe { windows_sys::Win32::System::Console::SetConsoleOutputCP(65001) };
    let a = Args::parse();
    let cmd = a.pos.first().cloned().unwrap_or_default();
    match cmd.as_str() {
        "search" | "s" => cmd_search(&a),
        "index" => cmd_index(&a),
        "bench" => cmd_bench(&a),
        "stats" => {
            let db = load_db(&a);
            println!("{}", mem_line(&db));
            for v in &db.volumes {
                println!("  volume {} [{:?}] root={} complete={} usn={}", v.path, v.kind, v.root, v.complete, v.next_usn);
            }
            if a.has("--detail") {
                stats_detail(&db);
            }
        }
        "procmem" => cmd_procmem(&a),
        // Benchmark aid: write a compacted copy of an index (see --compact).
        "compact" => {
            let mut db = load_db(&a);
            db.compact();
            db.shrink();
            let out = PathBuf::from(a.val("--out").expect("--out FILE"));
            persist::save(&db, &out).expect("save");
            println!("{}", mem_line(&db));
        }
        "serve" => cmd_serve(&a),
        "verify" => cmd_verify(&a),
        "dbbench" => cmd_dbbench(&a),
        "shares" => {
            let server = a.pos.get(1).map(|s| s.as_str()).unwrap_or(r"\\localhost");
            match walk::list_shares(server) {
                Ok(v) if v.is_empty() => println!("{server}: no indexable disk shares"),
                Ok(v) => v.iter().for_each(|s| println!("{s}")),
                Err(e) => {
                    eprintln!("{server}: error {e}");
                    std::process::exit(2);
                }
            }
        }
        "remote" => cmd_remote(&a),
        "update" => cmd_update(&a),
        "service-test" => cmd_service_test(&a),
        // Benchmark of the NTFS indexing code against a synthetic volume (no elevation needed).
        "ntfs-bench" => std::process::exit(ntfs::synth::bench_main(&a.pos[1..])),
        // Diagnostic: list the Explorer context menu the GUI would show for these paths.
        "shell-menu" => match anything::gui::shellmenu::probe(&a.pos[1..]) {
            Ok(items) => items.iter().for_each(|i| println!("{i}")),
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(2);
            }
        },
        "service-status" => {
            println!("state: {:?}", anything::service::state());
            println!("usable: {}", anything::service::usable());
            println!("installed binary: {} (outdated: {})", anything::service::installed_exe().display(), anything::service::installed_is_outdated());
        }
        _ => {
            eprint!("{USAGE}");
            std::process::exit(1);
        }
    }
}

fn cmd_search(a: &Args) {
    let q = a.pos[1..].join(" ");
    let db = load_db(a);
    let sort = SortKey::parse(a.val("--sort").unwrap_or("name"));
    let r = search(&db, &q, &opts(a), sort, !a.has("--desc"), &|| false).expect("search");
    for e in &r.errors {
        eprintln!("warning: {e}");
    }
    if a.has("--count") {
        println!("{}", r.ids.len());
    } else {
        let n: usize = a.val("-n").and_then(|v| v.parse().ok()).unwrap_or(usize::MAX);
        let mut out = String::new();
        let mut path = String::new();
        for &id in r.ids.iter().take(n) {
            db.path_into(id, &mut path);
            out.push_str(&path);
            out.push('\n');
            if out.len() > 1 << 20 {
                print!("{out}");
                out.clear();
            }
        }
        print!("{out}");
    }
    eprintln!("{} results in {:.2} ms", thousands(r.ids.len() as u64), r.elapsed_ms);
}

fn cmd_bench(a: &Args) {
    let db = load_db(a);
    eprintln!("{}", mem_line(&db));
    let iters: usize = a.val("--iters").and_then(|v| v.parse().ok()).unwrap_or(5);
    let queries: Vec<String> = if a.pos.len() > 1 {
        a.pos[1..].to_vec()
    } else {
        ["a", "e", "foo", "dll", "*.txt", "ext:jpg;png", "size:>10mb", "windows\\system32", "regex:^[a-f0-9]{8}", "dm:thisyear", "!e", "a b c"].iter().map(|s| s.to_string()).collect()
    };
    // `--sort KEY` times that one order (any that `search --sort` takes) instead.
    let sorts: Vec<(SortKey, &str)> = match a.val("--sort") {
        Some(k) => vec![(SortKey::parse(k), k)],
        None => vec![(SortKey::Name, "name"), (SortKey::Size, "size"), (SortKey::Path, "path")],
    };
    for (sort, label) in sorts {
        for q in &queries {
            let mut best = f64::MAX;
            let mut total = 0.0;
            let mut n = 0;
            for _ in 0..iters {
                let t0 = Instant::now();
                let r = search(&db, q, &opts(a), sort, !a.has("--desc"), &|| false).unwrap();
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                best = best.min(ms);
                total += ms;
                n = r.ids.len();
            }
            println!("{label:>5} | {:<24} {:>12} results  best {:>8.2} ms  avg {:>8.2} ms", q, thousands(n as u64), best, total / iters as f64);
        }
        if !a.has("--all-sorts") && a.val("--sort").is_none() {
            break;
        }
    }
}

fn cmd_index(a: &Args) {
    let folders: Vec<String> = a.pos[1..].iter().map(|p| anything::util::normalize_folder_path(p)).collect();
    let ntfs_vols = a.all("--ntfs");
    let threads: usize = a.val("--threads").and_then(|v| v.parse().ok()).unwrap_or(16);
    anything::log::init(std::env::temp_dir().join("any-cli.log"), true);
    let mut db0 = Db::new();
    // Date created/accessed are indexed by default, as in the app (--no-dates leaves them out).
    let defaults = anything::config::Config::default();
    db0.set_time_columns(defaults.index_date_created && !a.has("--no-dates"), defaults.index_date_accessed && !a.has("--no-dates"));
    let shared = Shared::new(std::env::temp_dir(), anything::config::Config::default(), db0);
    let t_all = Instant::now();
    for v in &ntfs_vols {
        let letter = v.chars().next().unwrap_or('C').to_ascii_uppercase();
        let t0 = Instant::now();
        // Direct when elevated, otherwise through the Anything service (or a test
        // pipe served by `Anything.exe --service-console NAME`).
        let mut builder = ntfs::MftBuilder::new(letter, {
            let db = shared.db.read();
            (db.has_ctime, db.has_atime)
        });
        let (serial, how) = if let Some(pipe) = a.val("--pipe") {
            let mut c = anything::service::Client::connect_to(pipe, std::time::Duration::from_secs(5), false).unwrap_or_else(|e| {
                eprintln!("cannot connect to {pipe}: {e}");
                std::process::exit(3)
            });
            let serial = c.open(letter).unwrap_or_else(|e| {
                eprintln!("{letter}: {e}");
                std::process::exit(3)
            });
            c.read_mft(&mut builder, &|_, _| {}, &|| false).expect("read mft");
            (serial, format!(" via {pipe}"))
        } else {
            let acc = anything::index::access::NtfsAccess::open(letter).unwrap_or_else(|e| {
                eprintln!("{letter}: {e}. Run elevated or install the service.");
                std::process::exit(3)
            });
            let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(16);
            acc.read_mft(cores, &mut builder, &|_, _| {}, &|| false).expect("read mft");
            (acc.serial(), if acc.via_service() { " via the service".to_string() } else { String::new() })
        };
        let t_read = t0.elapsed();
        let built = builder.finish(serial);
        let n = built.live();
        shared.db.write().absorb(built, None);
        eprintln!("{letter}: {} entries: MFT read+parse {:.2}s, total {:.2}s{how}", thousands(n as u64), t_read.as_secs_f64(), t0.elapsed().as_secs_f64());
    }
    for f in &folders {
        let t0 = Instant::now();
        let started_unix = anything::util::now_unix();
        let network = anything::util::is_network_path(f);
        let root = {
            let mut db = shared.db.write();
            let id = db.add_volume(VolKind::Folder, f);
            db.volume(id).unwrap().root
        };
        let epoch = shared.db.read().epoch;
        let none = anything::index::exclude::Excluder::default();
        // Network shares (or --adaptive): auto-tune the parallel requests up to --threads.
        let adaptive = network || a.has("--adaptive");
        let params = walk::ScanParams { threads, max_buf: if network { 1 << 20 } else { 256 << 10 }, mode: walk::ScanMode::Full, adaptive, exclude: &none, status_key: f };
        let r = walk::scan_tree(&shared, root, epoch, f, &params, &|| false);
        let secs = t0.elapsed().as_secs_f64();
        eprintln!(
            "{f}: {} entries, {} folders, {} errors, {} unreadable in {:.2}s ({:.0} entries/s{}){}",
            thousands(r.entries),
            thousands(r.dirs),
            r.errors,
            r.failed,
            secs,
            r.entries as f64 / secs.max(0.001),
            if adaptive { format!(", up to {} parallel requests", r.peak_parallel) } else { String::new() },
            r.root_error.map(|e| format!(" ROOT ERROR {e}")).unwrap_or_default()
        );
        // The scan's own peak (the compaction below has one of its own).
        eprintln!("{f}: after the scan: private {}, peak private so far {}", format_bytes(process_memory().1), format_bytes(peak_private()));
        // --rescan full|quick (repeatable): scan the folder again over the index just built,
        // to measure what a rescan or a catch-up of an unchanged tree costs.
        for kind in a.all("--rescan") {
            let mode = if kind == "quick" { walk::ScanMode::Quick { since: started_unix } } else { walk::ScanMode::Full };
            let (root, epoch) = {
                let db = shared.db.read();
                (db.volume_by_path(f).map(|v| v.root).unwrap_or(root), db.epoch)
            };
            let t0 = Instant::now();
            let r = walk::scan_tree(&shared, root, epoch, f, &walk::ScanParams { mode, ..params }, &|| false);
            eprintln!(
                "{f}: {kind} rescan: {} folders read, {} skipped, {} entries, {} removed, rescan took {:.3}s",
                thousands(r.dirs),
                thousands(r.skipped),
                thousands(r.entries),
                r.removed,
                t0.elapsed().as_secs_f64()
            );
        }
    }
    {
        let mut db = shared.db.write();
        db.commit();
        db.compact();
        db.shrink();
    }
    let db = shared.db.read();
    eprintln!("total {:.2}s; {}", t_all.elapsed().as_secs_f64(), mem_line(&db));
    let p = db_path(a);
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let t0 = Instant::now();
    persist::save(&db, &p).expect("save");
    let size = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
    eprintln!("saved {} ({}) in {:.2}s", p.display(), format_bytes(size), t0.elapsed().as_secs_f64());
}

/// Peak private bytes (commit charge) of this process so far.
fn peak_private() -> u64 {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
    c.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    if unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) } != 0 {
        c.PeakPagefileUsage as u64
    } else {
        0
    }
}

/// Compare a random sample of indexed entries against the live file system.
fn cmd_verify(a: &Args) {
    let db = load_db(a);
    let n: usize = a.val("-n").and_then(|v| v.parse().ok()).unwrap_or(5000);
    let mut seed: u64 = 0x9E37_79B9_7F4A_7C15 ^ anything::util::now_unix();
    let mut rnd = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let (mut ok, mut missing, mut size_bad, mut time_bad, mut type_bad) = (0, 0, 0, 0, 0);
    // NTFS volumes: does the file's MFT record number lead back to this entry? (Live changes
    // from the USN journal are applied through that table.)
    let (mut rec_ok, mut rec_bad) = (0u64, 0u64);
    let volume_of = |id: u32| {
        let mut cur = id;
        for _ in 0..16384 {
            if db.flags(cur) & anything::db::f::ROOT != 0 {
                return db.volumes.iter().find(|v| v.root == cur);
            }
            let p = db.parent(cur);
            if p == anything::db::NONE {
                return None;
            }
            cur = p;
        }
        None
    };
    let mut shown = 0;
    // Apart from `shown`: a few changed files must not hide record table problems.
    let mut rec_shown = 0;
    for _ in 0..n {
        let id = db.by_name[(rnd() % db.by_name.len() as u64) as usize];
        if db.flags(id) & anything::db::f::ROOT != 0 {
            continue;
        }
        let p = db.path(id);
        match walk::stat(&p) {
            None => {
                missing += 1;
                if shown < 5 {
                    eprintln!("  missing/inaccessible: {p}");
                    shown += 1;
                }
            }
            Some(st) => {
                let is_dir = st.attrs & 0x10 != 0;
                if is_dir != db.is_dir(id) {
                    type_bad += 1;
                } else if !is_dir && st.size != db.size(id) {
                    size_bad += 1;
                    if shown < 10 {
                        eprintln!("  size differs: {p}: index {} vs fs {}", db.size(id), st.size);
                        shown += 1;
                    }
                } else if st.mtime.abs_diff(db.mtime(id)) > 2 {
                    time_bad += 1;
                    if shown < 10 {
                        eprintln!("  mtime differs: {p}: index {} vs fs {}", db.mtime(id), st.mtime);
                        shown += 1;
                    }
                } else {
                    ok += 1;
                }
                if let (Some(v), Some(rec)) = (volume_of(id).filter(|v| !v.frn.is_empty()), file_record(&p)) {
                    let mapped = v.frn.get(rec as usize) == Some(&id) || v.links.get(rec as u32).contains(&id);
                    if mapped {
                        rec_ok += 1;
                    } else {
                        rec_bad += 1;
                        if rec_shown < 10 {
                            let other = v.frn.get(rec as usize).filter(|&&x| (x as usize) < db.len()).map(|&x| db.path(x)).unwrap_or_default();
                            eprintln!("  record {rec} of {p} maps to another entry: {other}");
                            rec_shown += 1;
                        }
                    }
                }
            }
        }
    }
    println!("sampled {n}: ok {ok}, missing/inaccessible {missing}, size mismatch {size_bad}, mtime mismatch {time_bad}, type mismatch {type_bad}");
    if rec_ok + rec_bad > 0 {
        println!("NTFS record table: {rec_ok} records map to their entry, {rec_bad} to another entry");
    }
}

/// The MFT record number of a file or folder (low 48 bits of its file id).
fn file_record(path: &str) -> Option<u64> {
    use windows_sys::Win32::Storage::FileSystem::*;
    let w = anything::util::long_path_w(path);
    unsafe {
        let h = CreateFileW(
            w.as_ptr(),
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        );
        if h == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
            return None;
        }
        let h = anything::util::OwnedHandle(h);
        let mut info: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
        if GetFileInformationByHandle(h.0, &mut info) == 0 {
            return None;
        }
        Some((((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64) & 0xFFFF_FFFF_FFFF)
    }
}

/// `any procmem [query]... [--compact] [--wait SECS] --db FILE`: what the process costs beyond
/// the index at each stage of a session (threads, private bytes, working set, peaks), and
/// whether memory comes back after big searches. --compact asks the heap to release its free
/// memory before each line (what is left is in use); --wait pauses before the last line (the
/// heap releases free memory on its own after about a second).
fn cmd_procmem(a: &Args) {
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32};
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetCurrentProcessId};
    let threads = || unsafe {
        let snap = anything::util::OwnedHandle(CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0));
        let mut e: THREADENTRY32 = std::mem::zeroed();
        e.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
        let (mut n, pid) = (0, GetCurrentProcessId());
        let mut ok = Thread32First(snap.0, &mut e);
        while ok != 0 {
            n += (e.th32OwnerProcessID == pid) as u32;
            ok = Thread32Next(snap.0, &mut e);
        }
        n
    };
    let mb = |b: usize| b as f64 / 1048576.0;
    let compact = a.has("--compact");
    let stage = |what: &str, index: usize| unsafe {
        if compact {
            windows_sys::Win32::System::Memory::HeapCompact(windows_sys::Win32::System::Memory::GetProcessHeap(), 0);
        }
        let mut c: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
        c.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c as *mut _ as *mut _, c.cb);
        println!(
            "{what:<44} threads {:>3}  private {:>7.1} MB (index +{:>5.1})  ws {:>7.1}  peak private {:>7.1}  peak ws {:>7.1}",
            threads(),
            mb(c.PrivateUsage),
            mb(c.PrivateUsage) - mb(index),
            mb(c.WorkingSetSize),
            mb(c.PeakPagefileUsage),
            mb(c.PeakWorkingSetSize)
        );
    };
    stage("process start", 0);
    let db = load_db(a);
    let index = db.mem_stats().total_bytes;
    println!("index structures {:.1} MB", mb(index));
    stage("index loaded", index);
    let run = |q: &str, sort: SortKey| search(&db, q, &opts(a), sort, true, &|| false).unwrap();
    drop(run("zzqq", SortKey::Name));
    stage("after a first small search (pool started)", index);
    let queries: Vec<String> = if a.pos.len() > 1 { a.pos[1..].to_vec() } else { vec!["a".into(), String::new()] };
    for q in &queries {
        for (sort, label) in [(SortKey::Name, "name"), (SortKey::Size, "size"), (SortKey::Path, "path")] {
            let r = run(q, sort);
            stage(&format!("holding {} results of '{q}' by {label}", thousands(r.ids.len() as u64)), index);
            if r.ids.capacity() > r.ids.len() {
                println!("  (result ids: capacity {} for {} ids)", r.ids.capacity(), r.ids.len());
            }
            drop(r);
            stage("  dropped", index);
        }
    }
    std::thread::sleep(std::time::Duration::from_secs(a.val("--wait").and_then(|v| v.parse().ok()).unwrap_or(0)));
    stage("end", index);
    drop(db);
    stage("index dropped", 0);
}

fn cmd_serve(a: &Args) {
    let dir = a.val("--data-dir").map(PathBuf::from).unwrap_or_else(anything::config::default_data_dir);
    // --no-index: serve the saved index as it is (benchmarks: nothing scanned, no volume dropped).
    let app = anything::app::App::start(dir, !a.has("--no-index"));
    eprintln!("Anything running headless. HTTP server: {}. Press Ctrl+C to stop.", app.http_status());
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let s = stop.clone();
        anything::app::on_ctrl_c(move || s.store(true, std::sync::atomic::Ordering::SeqCst));
    }
    let mut last = String::new();
    while !stop.load(std::sync::atomic::Ordering::SeqCst) {
        std::thread::sleep(std::time::Duration::from_millis(500));
        // Without a window, editing Anything.ini is how settings are changed.
        if app.reload_config_if_edited().is_some() {
            eprintln!("Anything.ini was edited: settings applied");
        }
        let st = app.shared.status_text();
        if st != last {
            if !st.is_empty() {
                eprintln!("{st}");
            }
            last = st;
        }
    }
    eprintln!("stopping…");
    app.shutdown();
}

/// `any update <latest.json URL> [--download DIR]`: check an update description, optionally
/// download the setup and run the same checks the app does (without installing it).
fn cmd_update(a: &Args) {
    let Some(url) = a.pos.get(1) else {
        eprintln!("usage: any update <latest.json URL> [--download DIR]");
        std::process::exit(2)
    };
    let m = anything::update::fetch_manifest(url).unwrap_or_else(|e| {
        eprintln!("update description: {e}");
        std::process::exit(1)
    });
    let current = env!("CARGO_PKG_VERSION");
    println!("version {} ({}), {}", m.version, if anything::update::is_newer(&m.version, current) { "newer" } else { "not newer" }, m.url);
    let Some(dir) = a.val("--download") else { return };
    let dest = std::path::Path::new(dir).join(download_name(&m.url));
    if let Err(e) = anything::update::download(&m, &dest, &|_, _| {}) {
        eprintln!("download refused: {e}");
        std::process::exit(1)
    }
    println!("downloaded {} (SHA-256 matches)", dest.display());
    match anything::update::check_signature(&dest) {
        Ok(()) => println!("signature check passed: {}", anything::update::signer(&dest, false).ok().flatten().unwrap_or_else(|| "not signed (allowed: this copy isn't signed either)".into())),
        Err(e) => {
            eprintln!("refused: {e}");
            std::process::exit(1)
        }
    }
}

/// A file name for a download: the last part of the address's path (not its query, as in a
/// signed download link), without characters Windows doesn't allow in names.
fn download_name(url: &str) -> String {
    let last = url.split(['?', '#']).next().unwrap_or("").rsplit('/').next().unwrap_or("");
    let name: String = last.chars().map(|c| if c.is_control() || r#"\:*?"<>|"#.contains(c) { '_' } else { c }).collect();
    if name.trim_matches(['.', ' ']).is_empty() {
        "setup.exe".into()
    } else {
        name
    }
}

fn cmd_remote(a: &Args) {
    let (Some(url), q) = (a.pos.get(1), a.pos.get(2..).map(|v| v.join(" ")).unwrap_or_default()) else {
        eprintln!("usage: any remote <http://host:port> <query>");
        std::process::exit(1);
    };
    let n: usize = a.val("-n").and_then(|v| v.parse().ok()).unwrap_or(100);
    match anything::http::client_search(url, &q, n) {
        Ok((total, rows)) => {
            for r in rows {
                println!("{r}");
            }
            eprintln!("{} total results", thousands(total));
        }
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    }
}

/// Exercise a running service (or a `--service-console` test pipe): handshake, journal query,
/// record reads and a journal read, timing each.
fn cmd_service_test(a: &Args) {
    use std::time::Duration;
    let letter = a.pos.get(1).and_then(|s| s.chars().next()).unwrap_or('C').to_ascii_uppercase();
    let t0 = Instant::now();
    let c = match a.val("--pipe") {
        Some(p) => anything::service::Client::connect_to(p, Duration::from_secs(5), false),
        None => anything::service::Client::connect(Duration::from_secs(5)),
    };
    let mut c = c.unwrap_or_else(|e| {
        eprintln!("connect failed: {e}");
        std::process::exit(3)
    });
    println!("connected to service {} in {:.1} ms", c.server_version, t0.elapsed().as_secs_f64() * 1000.0);
    let serial = c.open(letter).unwrap_or_else(|e| {
        eprintln!("{letter}: {e}");
        std::process::exit(3)
    });
    println!("{letter}: opened, serial {serial:08x}");
    let j = c.journal_query();
    match &j {
        Ok(j) => println!("journal id {:x}, next usn {}", j.id, j.next_usn),
        Err(e) => println!("journal query failed: error {e}"),
    }
    let t = Instant::now();
    let recs = c.read_records(&[5, 16, 17, 18, 19, 20, 4_000_000_000]).expect("records");
    for (r, st) in &recs {
        match st {
            Ok(Some(fr)) => println!("  record {r}: dir={} size={} names={:?}", fr.is_dir, fr.size, fr.names.iter().map(|n| &n.2).collect::<Vec<_>>()),
            Ok(None) => println!("  record {r}: not in use"),
            Err(e) => println!("  record {r}: error {e}"),
        }
    }
    println!("records read in {:.1} ms", t.elapsed().as_secs_f64() * 1000.0);
    if let Ok(j) = j {
        let t = Instant::now();
        match c.usn_read(j.next_usn, j.id, 300) {
            Ok(anything::index::usn::ReadResult::Timeout) => println!("journal read: no changes within 300 ms"),
            Ok(anything::index::usn::ReadResult::Records(next, v)) => println!("journal read: {} records, next usn {next}", v.len()),
            Err(e) => println!("journal read failed: error {e}"),
        }
        println!("journal read took {:.1} ms", t.elapsed().as_secs_f64() * 1000.0);
        c.usn_cancel();
    }
    let t = Instant::now();
    let mut builder = ntfs::MftBuilder::new(letter, (false, false));
    c.read_mft(&mut builder, &|_, _| {}, &|| false).expect("read mft");
    println!("MFT: {} names in {:.2}s", builder.len() - 1, t.elapsed().as_secs_f64());
}

/// Where the index memory goes (`any stats --detail`): per-array sizes and what a few
/// space-saving ideas would gain on this particular index.
fn stats_detail(db: &Db) {
    use std::collections::HashMap;
    let n = db.len();
    let live = db.live();
    let mb = |b: usize| format!("{:7.1} MB", b as f64 / 1048576.0);
    let per = |b: usize| format!("{:5.1} B/entry", b as f64 / live.max(1) as f64);
    println!("\narrays (allocated capacity):");
    let rows: Vec<(&str, usize)> = vec![
        ("names (arena)", db.names.capacity()),
        ("name_off", 4 * db.name_off.capacity()),
        ("parent", 4 * db.parent.capacity()),
        ("meta (size+flags)", 8 * db.meta.capacity()),
        ("mtime", 4 * db.mtime.capacity()),
        ("ctime", 4 * db.ctime.capacity()),
        ("atime", 4 * db.atime.capacity()),
        ("by_name", 4 * db.by_name.capacity()),
        ("NTFS record tables", db.volumes.iter().map(|v| v.frn.mem_bytes() + v.links.mem_bytes()).sum()),
    ];
    for (name, b) in &rows {
        println!("  {name:<22} {}  {}", mb(*b), per(*b));
    }
    let slack: usize = 4 * (db.name_off.capacity() - db.name_off.len() + db.parent.capacity() - db.parent.len() + db.mtime.capacity() - db.mtime.len() + db.by_name.capacity() - db.by_name.len())
        + 8 * (db.meta.capacity() - db.meta.len())
        + (db.names.capacity() - db.names.len());
    println!("  unused capacity (slack) {}", mb(slack));
    for v in &db.volumes {
        if v.frn.is_empty() {
            continue;
        }
        // How sparse is the MFT record table, and would leaving out empty pages of it pay?
        let frn = v.frn.to_vec();
        let used = frn.iter().filter(|&&x| x != anything::db::NONE).count();
        let last = frn.iter().rposition(|&x| x != anything::db::NONE).map_or(0, |i| i + 1);
        print!(
            "  {} record table: {} slots ({} up to the last used one), {} used, {} hard-link records ({} many-name);",
            v.path,
            thousands(v.frn.len() as u64),
            thousands(last as u64),
            thousands(used as u64),
            thousands(v.links.len() as u64),
            thousands(v.links.iter().filter(|(_, ids)| ids.len() > 1).count() as u64)
        );
        for page in [8usize, 16, 32, 64, 256, 1024, 4096] {
            let empty = frn.chunks(page).filter(|c| c.iter().all(|&x| x == anything::db::NONE)).count();
            print!(" empty {page}-pages {:.0}%", empty as f64 * 100.0 / frn.len().div_ceil(page).max(1) as f64);
        }
        println!(" table {}, links {}", mb(v.frn.mem_bytes()), mb(v.links.mem_bytes()));
    }
    println!("  tombstones {} ({} entries total), garbage name bytes {}", thousands(db.tombstones as u64), thousands(n as u64), mb(db.garbage));
    // Names: repeated names are adjacent in name order (identical bytes sort together).
    let (mut total, mut dup, mut ascii, mut ext_bytes) = (0usize, 0usize, 0usize, 0usize);
    let mut counts: HashMap<&[u8], u32> = HashMap::new();
    let mut prev: &[u8] = &[];
    for &id in &db.by_name {
        let nb = db.name_bytes(id);
        let enc = nb.len() + if nb.len() < 128 { 1 } else { 2 };
        total += enc;
        if nb == prev {
            dup += enc;
        }
        prev = nb;
        if nb.is_ascii() {
            ascii += 1;
        }
        if !db.is_dir(id) {
            if let Some(p) = memchr::memrchr(b'.', nb) {
                ext_bytes += nb.len() - p;
            }
        }
        *counts.entry(nb).or_insert(0) += 1;
    }
    println!(
        "\nnames: {} live, {} distinct, average {:.1} bytes, {:.0}% ASCII",
        thousands(live as u64),
        thousands(counts.len() as u64),
        total as f64 / live.max(1) as f64,
        ascii as f64 * 100.0 / live.max(1) as f64
    );
    println!("  live name bytes {}; repeated names {} = {:.0}%, of which still stored more than once {}", mb(total), mb(dup), dup as f64 * 100.0 / total.max(1) as f64, mb(db.unshared_name_bytes()));
    println!("  extension bytes (after the last dot, files) {}", mb(ext_bytes));
    let mut top: Vec<(&[u8], u32)> = counts.into_iter().collect();
    top.sort_by_key(|x| std::cmp::Reverse(x.1));
    let shown: Vec<String> = top.iter().take(8).map(|(k, c)| format!("{} x{}", String::from_utf8_lossy(k), thousands(*c as u64))).collect();
    println!("  most repeated: {}", shown.join(", "));
    // Sizes: how many need more than 32 bits.
    println!(
        "
folders: {} of {} entries",
        thousands(db.by_name.iter().filter(|&&id| db.is_dir(id)).count() as u64),
        thousands(live as u64)
    );
    let big = db.by_name.iter().filter(|&&id| db.size(id) >= 1 << 32).count();
    let big_dirs = db.by_name.iter().filter(|&&id| db.is_dir(id) && db.size(id) >= 1 << 32).count();
    println!("\nsizes >= 4 GB: {} entries ({} of them folders)", thousands(big as u64), thousands(big_dirs as u64));
    let same_ct = if db.has_ctime { db.by_name.iter().filter(|&&id| db.ctime(id) == db.mtime(id)).count() } else { 0 };
    if db.has_ctime {
        println!("date created == date modified: {:.0}% of entries", same_ct as f64 * 100.0 / live.max(1) as f64);
    }
}

/// (peak working set, peak private bytes) of this process so far.
fn peak_memory() -> (u64, u64) {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    unsafe {
        let mut c: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        c.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        if K32GetProcessMemoryInfo(windows_sys::Win32::System::Threading::GetCurrentProcess(), &mut c, c.cb) != 0 {
            (c.PeakWorkingSetSize as u64, c.PeakPagefileUsage as u64)
        } else {
            (0, 0)
        }
    }
}

/// A hash of everything the index holds, independent of how it is laid out in memory (names
/// are read per entry, hard links in record order), to compare two builds' results.
fn db_digest(db: &Db) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    let mut mix = |v: u64| h = (h ^ v).wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(31);
    for id in 0..db.len() as u32 {
        for &b in db.name_bytes(id) {
            mix(b as u64);
        }
        mix(db.parent(id) as u64);
        mix(db.size(id) << 16 | db.flags(id) as u64);
        mix(((db.ctime(id) as u64) << 32 | db.mtime(id) as u64) ^ (db.atime(id) as u64) << 13);
    }
    db.by_name.iter().for_each(|&id| mix(id as u64));
    for v in &db.volumes {
        mix(v.root as u64);
        v.frn.iter().for_each(|&id| mix(id as u64));
        let mut links: Vec<(u32, Vec<u32>)> = v.links.iter().map(|(r, ids)| (r, ids.to_vec())).collect();
        links.sort();
        for (r, ids) in links {
            mix(r as u64);
            ids.iter().for_each(|&id| mix(id as u64));
        }
    }
    mix(db.tombstones as u64);
    h
}

/// `any dbbench <op>... --db FILE [--iters N] [--out DIR] [--digest]`: time the index's own operations
/// (not searches) on a copy of an index file. The process peak memory is printed at the end, so
/// run one operation per process to learn its peak. Nothing but `--out` is written to.
///   load save compact export appload commit sort paths rank resolve children absorb absorb-replace sizes orphans
fn cmd_dbbench(a: &Args) {
    let p = db_path(a);
    let iters: usize = a.val("--iters").and_then(|v| v.parse().ok()).unwrap_or(5).max(1);
    let out_dir = a.val("--out").map(PathBuf::from).unwrap_or_else(|| std::env::temp_dir().join(format!("any_dbbench_{}", std::process::id())));
    let load = || {
        persist::load(&p).unwrap_or_else(|e| {
            eprintln!("cannot load index {}: {e}", p.display());
            std::process::exit(2)
        })
    };
    let ms = |t: Instant| t.elapsed().as_secs_f64() * 1000.0;
    // --digest: also print a hash of the index contents (it allocates, so not with peak runs).
    let digest = |db: &Db| if a.has("--digest") { format!(", digest {:016x}", db_digest(db)) } else { String::new() };
    let report = |what: &str, mut times: Vec<f64>| {
        times.sort_by(|a, b| a.total_cmp(b));
        println!("{what:<34} best {:>9.2} ms  median {:>9.2} ms  ({} runs)", times[0], times[times.len() / 2], times.len());
    };
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut rnd = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for op in &a.pos[1..] {
        match op.as_str() {
            "load" => {
                let mut times = Vec::new();
                for _ in 0..iters {
                    let t = Instant::now();
                    let db = load();
                    times.push(ms(t));
                    if times.len() == 1 {
                        println!("{}{}", mem_line(&db), digest(&db));
                    }
                }
                report("load", times);
            }
            "save" => {
                let db = load();
                let _ = std::fs::create_dir_all(&out_dir);
                let f = out_dir.join("dbbench.db");
                let mut times = Vec::new();
                for _ in 0..iters {
                    let t = Instant::now();
                    persist::save(&db, &f).expect("save");
                    times.push(ms(t));
                }
                println!("saved file: {} bytes", std::fs::metadata(&f).map(|m| m.len()).unwrap_or(0));
                report("save", times);
                let (ws, private) = peak_memory();
                println!("process peak after saving: working set {}, private {}", format_bytes(ws), format_bytes(private));
                let t = Instant::now();
                let back = persist::load(&f).expect("load what was saved");
                println!("{:<34} {:>14.2} ms  ({} entries)", "load of the saved file", ms(t), back.live());
                assert!(back.by_name.len() == db.by_name.len() && back.by_name.iter().zip(&db.by_name).all(|(&x, &y)| back.name_bytes(x) == db.name_bytes(y)));
                let _ = std::fs::remove_file(&f);
                let _ = std::fs::remove_dir(&out_dir);
            }
            "compact" => {
                let mut times = Vec::new();
                for i in 0..iters {
                    let mut db = load();
                    let t = Instant::now();
                    db.compact();
                    times.push(ms(t));
                    if i == 0 {
                        println!("after compact: {}{}", mem_line(&db), digest(&db));
                    }
                }
                report("compact", times);
            }
            // Process memory once the thread pool has run searches, as in the app (the pool's
            // threads and their heap share cost a few MB whichever operation starts them).
            "mem" => {
                let db = load();
                for q in ["a", "e", "windows\\system32"] {
                    let _ = search(&db, q, &opts(a), SortKey::Path, true, &|| false);
                }
                println!("after 3 searches: {}", mem_line(&db));
                // The heap gives freed blocks back to the system a moment later.
                std::thread::sleep(std::time::Duration::from_secs(3));
                println!("3 seconds later:  {}", mem_line(&db));
            }
            // A compacted copy (ids in name order, names shared: what the app holds) in --out.
            "export" => {
                let mut db = load();
                db.compact();
                db.shrink();
                let _ = std::fs::create_dir_all(&out_dir);
                let f = out_dir.join("compacted.db");
                persist::save(&db, &f).expect("save");
                println!("wrote {}: {}", f.display(), mem_line(&db));
            }
            // What the app does at start: load, then share repeated names if that pays.
            "appload" => {
                let mut times = Vec::new();
                for i in 0..iters {
                    let t = Instant::now();
                    let mut db = load();
                    let unshared = db.unshared_name_bytes();
                    if unshared > (4 << 20).max(db.names.len() / 10) {
                        db.compact();
                    }
                    times.push(ms(t));
                    if i == 0 {
                        println!("after app load: {}{}", mem_line(&db), digest(&db));
                    }
                }
                report("load + share names (app start)", times);
            }
            "commit" => {
                let mut db = load();
                db.no_compact += 1; // time the commits alone
                let root = db.volumes[0].root;
                for k in [1usize, 100, 10_000, 200_000] {
                    let (mut add, mut ren, mut del) = (Vec::new(), Vec::new(), Vec::new());
                    for _ in 0..iters.min(3) {
                        let picks: Vec<u32> = (0..k).map(|_| db.by_name[(rnd() % db.by_name.len() as u64) as usize]).collect();
                        let names: Vec<String> = picks.iter().map(|&id| format!("{}~{}", db.name(id), rnd() % 1000)).collect();
                        let new: Vec<u32> = names.iter().map(|n| db.add(root, n, 1, 0, 1)).collect();
                        let t = Instant::now();
                        db.commit();
                        add.push(ms(t));
                        for (&id, n) in new.iter().zip(&names) {
                            db.rename(id, &format!("r{n}"));
                        }
                        let t = Instant::now();
                        db.commit();
                        ren.push(ms(t));
                        for &id in &new {
                            db.delete(id);
                        }
                        let t = Instant::now();
                        db.commit();
                        del.push(ms(t));
                    }
                    report(&format!("commit after {k} additions"), add);
                    report(&format!("commit after {k} renames"), ren);
                    report(&format!("commit after {k} deletions"), del);
                }
                println!("after the commits: {}{}", mem_line(&db), digest(&db));
            }
            "sort" => {
                let db = load();
                let mut times = Vec::new();
                for _ in 0..iters {
                    let mut ids = db.by_name.clone();
                    for i in (1..ids.len()).rev() {
                        ids.swap(i, (rnd() % (i as u64 + 1)) as usize);
                    }
                    let t = Instant::now();
                    db.sort_ids(&mut ids);
                    times.push(ms(t));
                    assert!(ids == db.by_name, "sort_ids disagrees with the stored order");
                }
                report("sort_ids (all, shuffled)", times);
            }
            "paths" => {
                let db = load();
                let mut times = Vec::new();
                let mut bytes = 0usize;
                for _ in 0..iters {
                    let (mut s, mut chain) = (String::new(), Vec::new());
                    bytes = 0;
                    let t = Instant::now();
                    for &id in &db.by_name {
                        db.path_into_with(id, &mut s, &mut chain);
                        bytes += s.len();
                    }
                    times.push(ms(t));
                }
                println!("paths: {} entries, {} path bytes", thousands(db.by_name.len() as u64), thousands(bytes as u64));
                report("path_into_with (all, 1 thread)", times);
            }
            "rank" => {
                let mut db = load();
                let mut times = Vec::new();
                let mut sum = 0u64;
                for _ in 0..iters {
                    db.generation += 1; // drops the cached ranks
                    let t = Instant::now();
                    let r = db.dir_path_rank();
                    times.push(ms(t));
                    sum = r.iter().map(|&x| x as u64).sum();
                }
                println!("rank checksum {sum}");
                report("dir_path_rank (cold)", times);
            }
            "resolve" => {
                let db = load();
                let picks: Vec<u32> = (0..20_000).map(|_| db.by_name[(rnd() % db.by_name.len() as u64) as usize]).collect();
                let paths: Vec<String> = picks.iter().map(|&id| db.path(id)).collect();
                let mut times = Vec::new();
                for _ in 0..iters {
                    let t = Instant::now();
                    let found = paths.iter().filter(|p| db.resolve_path_exact(p).is_some()).count();
                    times.push(ms(t));
                    assert!(found == paths.len(), "{found} of {} paths resolved", paths.len());
                }
                report("resolve_path_exact x 20,000", times);
                // Single calls: random entries, then the folders with the most common names
                // (the worst case: every entry of that name is a candidate).
                let mut each: Vec<f64> = paths
                    .iter()
                    .map(|p| {
                        let t = Instant::now();
                        let _ = db.resolve_path_exact(p);
                        ms(t) * 1000.0
                    })
                    .collect();
                each.sort_by(|a, b| a.total_cmp(b));
                println!("  one call, random entries: median {:.1} us, 99% {:.1} us, slowest {:.1} us", each[each.len() / 2], each[each.len() * 99 / 100], each[each.len() - 1]);
                let mut count: std::collections::HashMap<&[u8], (u32, u32)> = Default::default();
                for &id in db.by_name.iter().filter(|&&id| db.is_dir(id)) {
                    let e = count.entry(db.name_bytes(id)).or_insert((0, id));
                    *e = (e.0 + 1, id);
                }
                let mut common: Vec<(u32, u32)> = count.into_values().collect();
                common.sort_by_key(|x| std::cmp::Reverse(x.0));
                let mut sum = 0.0;
                for &(n, id) in common.iter().take(5) {
                    let p = db.path(id);
                    let t = Instant::now();
                    let found = db.resolve_path_exact(&p);
                    let us = ms(t) * 1000.0;
                    sum += us;
                    assert!(found.is_some_and(|f| db.path(f).eq_ignore_ascii_case(&p)));
                    println!("  a folder whose name {} folders share: {us:.1} us", thousands(n as u64));
                }
                println!("  the 5 most common folder names: {:.1} us per call", sum / 5.0);
            }
            // The child lookup table of folder volumes (the copy's volumes are treated as such).
            "children" => {
                let mut db = load();
                for v in db.volumes.iter_mut() {
                    v.kind = VolKind::Folder;
                }
                let before = db.mem_stats().total_bytes;
                let mut times = Vec::new();
                for _ in 0..iters {
                    db.invalidate_children();
                    let t = Instant::now();
                    db.ensure_children();
                    times.push(ms(t));
                }
                report("ensure_children (build)", times);
                println!("child table: {}", format_bytes((db.mem_stats().total_bytes - before) as u64));
                let picks: Vec<u32> = (0..200_000).map(|_| db.by_name[(rnd() % db.by_name.len() as u64) as usize]).filter(|&id| db.parent(id) != anything::db::NONE).collect();
                let names: Vec<String> = picks.iter().map(|&id| db.name(id).to_string()).collect();
                let mut times = Vec::new();
                for _ in 0..iters {
                    let t = Instant::now();
                    let mut found = 0;
                    for (&id, n) in picks.iter().zip(&names) {
                        found += db.find_child(db.parent(id), n).is_some() as usize;
                    }
                    times.push(ms(t));
                    assert!(found == picks.len());
                }
                report(&format!("find_child x {}", picks.len()), times);
            }
            // A freshly built volume joining an index that keeps another one / replacing the only one.
            "absorb" | "absorb-replace" => {
                let mut times = Vec::new();
                for i in 0..iters.min(3) {
                    let mut db = load();
                    let other = load();
                    let replace = if op == "absorb-replace" { Some(db.volumes[0].id) } else { None };
                    let t = Instant::now();
                    db.absorb(other, replace);
                    times.push(ms(t));
                    if i == 0 {
                        println!("after {op}: {}{}", mem_line(&db), digest(&db));
                    }
                }
                report(op, times);
            }
            // A volume of a two-volume index read again: its entries are dropped, the new build
            // joins. (The peak printed at the end is this step's: it needs more than the first.)
            "absorb-reread" => {
                let mut db = load();
                let second = db.absorb(load(), None);
                let (ws, private) = peak_memory();
                println!("two volumes: {}; peak so far: working set {}, private {}", mem_line(&db), format_bytes(ws), format_bytes(private));
                let other = load();
                let t = Instant::now();
                db.absorb(other, Some(second));
                println!("{:<34} {:>14.2} ms", "absorb replacing the second volume", ms(t));
                println!("after: {}{}", mem_line(&db), digest(&db));
                let names: usize = db.by_name.par_windows(2).filter(|w| db.cmp_ids(w[0], w[1]) != std::cmp::Ordering::Less).count();
                assert!(names == 0 && db.by_name.len() == db.live(), "sorted list out of order");
            }
            // Temporary files coming and going (2 million created, each deleted two batches
            // later): how much the index grows between compactions, and what they cost.
            "churn" => {
                let mut db = load();
                let root = db.volumes[0].root;
                let start = db.mem_stats().total_bytes;
                let (mut sum, mut max, mut commits, mut slowest) = (0usize, 0usize, 0.0f64, 0.0f64);
                let mut batches: std::collections::VecDeque<Vec<u32>> = Default::default();
                let epoch = db.epoch;
                const BATCHES: usize = 400;
                for _ in 0..BATCHES {
                    let new: Vec<u32> = (0..5000).map(|_| db.add(root, &format!("tmp{:x}-{}.tmp", rnd() & 0xff_ffff, rnd() % 100), 4096, 0, 1)).collect();
                    batches.push_back(new);
                    if batches.len() > 2 {
                        for id in batches.pop_front().unwrap() {
                            db.delete(id);
                        }
                    }
                    let e = db.epoch;
                    let t = Instant::now();
                    db.commit();
                    commits += ms(t);
                    slowest = slowest.max(ms(t));
                    if db.epoch != e {
                        batches.clear(); // ids changed (the files still there stay: a few thousand entries)
                    }
                    let now = db.mem_stats().total_bytes;
                    sum += now;
                    max = max.max(now);
                }
                let mbf = |b: usize| b as f64 / 1048576.0;
                println!(
                    "churn: index structures {:.1} MB at the start, {:.1} MB on average, {:.1} MB at most; {} compactions; commits {:.0} ms in all, slowest {:.1} ms",
                    mbf(start),
                    mbf(sum / BATCHES),
                    mbf(max),
                    db.epoch - epoch,
                    commits,
                    slowest
                );
            }
            // A folder scan's side of the index: every entry of the copy added one at a time to
            // an empty index (in name order, a commit every 50,000), as a first scan does.
            "bulkadd" => {
                let src = load();
                let mut times = Vec::new();
                for i in 0..iters.min(3) {
                    let mut db = Db::new();
                    let v = db.add_volume(VolKind::Folder, r"X:\scan");
                    let root = db.volume(v).unwrap().root;
                    db.no_compact += 1;
                    let t = Instant::now();
                    for (k, &id) in src.by_name.iter().enumerate() {
                        db.add_child(root, src.name(id), src.size(id), 0, src.mtime(id));
                        if k % 50_000 == 49_999 {
                            db.commit();
                        }
                    }
                    db.commit();
                    times.push(ms(t));
                    if i == 0 {
                        println!("after adding: {}", mem_line(&db));
                    }
                }
                report("add every entry one by one", times);
            }
            "sizes" => {
                let mut db = load();
                let mut times = Vec::new();
                for _ in 0..iters {
                    let t = Instant::now();
                    db.recompute_folder_sizes();
                    times.push(ms(t));
                }
                println!("root size {}{}", db.size(db.volumes[0].root), digest(&db));
                report("recompute_folder_sizes", times);
            }
            "orphans" => {
                let mut db = load();
                let mut times = Vec::new();
                let mut killed = 0;
                for _ in 0..iters {
                    // Deleting a folder makes the next sweep a full pass.
                    let dir = loop {
                        let id = db.by_name[(rnd() % db.by_name.len() as u64) as usize];
                        if db.is_dir(id) && db.is_live(id) && id != db.volumes[0].root {
                            break id;
                        }
                    };
                    db.delete(dir);
                    let t = Instant::now();
                    killed += db.delete_orphans();
                    times.push(ms(t));
                }
                println!("orphans deleted: {killed}");
                report("delete_orphans (full sweep)", times);
            }
            other => {
                eprintln!("unknown dbbench operation: {other}");
                std::process::exit(1);
            }
        }
    }
    let (ws, private) = peak_memory();
    println!("process peak: working set {}, private {}", format_bytes(ws), format_bytes(private));
}

#[cfg(test)]
mod tests {
    #[test]
    fn download_names() {
        use super::download_name;
        assert_eq!(download_name("https://e.com/r/Anything-Setup-0.2.0.exe"), "Anything-Setup-0.2.0.exe");
        assert_eq!(download_name("https://e.blob.core.windows.net/r/Setup.exe?sv=2024&sig=a%2Fb"), "Setup.exe");
        assert_eq!(download_name("https://e.com/r/a:b*.exe#x"), "a_b_.exe");
        assert_eq!(download_name("https://e.com/r/"), "setup.exe");
        assert_eq!(download_name("https://e.com/.."), "setup.exe");
    }
}
