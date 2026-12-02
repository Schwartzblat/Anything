//! What to leave out of the index, like Everything's Exclude options:
//! * excluded folders given as full paths (`C:\Windows\WinSxS`, `\\nas\share\tmp`);
//! * excluded folder *names*, with wildcards (`node_modules`, `.git`, `*.cache`): any folder
//!   with that name, anywhere;
//! * excluded file names, with wildcards (`*.tmp`, `~$*`, `Thumbs.db`);
//! * hidden and/or system files and folders.
//!
//! An excluded folder takes its whole subtree with it.

use crate::config::Config;
use crate::db::f;

#[derive(Clone, Default)]
pub struct Excluder {
    /// Full folder paths as lower-cased extended-length UTF-16 keys (see `walk::exclude_keys`).
    pub path_keys: Vec<Vec<u16>>,
    /// The same full paths as given (for NTFS record resolution).
    pub paths: Vec<String>,
    folder_pats: Vec<String>,
    file_pats: Vec<String>,
    hidden: bool,
    system: bool,
}

/// `C:\x` or `\\server\share\x` (as opposed to a bare folder name pattern).
pub fn is_full_path(s: &str) -> bool {
    s.starts_with(r"\\") || (s.len() >= 2 && s.as_bytes()[1] == b':' && s.as_bytes()[0].is_ascii_alphabetic())
}

fn fold(s: &str) -> String {
    if s.is_ascii() {
        s.to_ascii_lowercase()
    } else {
        crate::util::fold_str(s)
    }
}

/// Does `name` match one of the (folded) patterns? An ASCII name is matched as it is: the
/// wildcard match ignores ASCII case anyway, so folding it first (an allocation for every
/// entry of a scan) makes no difference.
fn matches_any(pats: &[String], name: &str) -> bool {
    if name.is_ascii() {
        pats.iter().any(|p| crate::util::wild_match_ci(p.as_bytes(), name.as_bytes()))
    } else {
        let n = fold(name);
        pats.iter().any(|p| crate::util::wild_match_ci(p.as_bytes(), n.as_bytes()))
    }
}

/// Split a `;`-separated pattern list ("*.tmp; ~$*") into folded patterns.
pub fn split_patterns(s: &str) -> Vec<String> {
    s.split([';', '\n', '\r']).map(|p| p.trim().trim_matches('"')).filter(|p| !p.is_empty()).map(fold).collect()
}

impl Excluder {
    pub fn from_config(cfg: &Config) -> Excluder {
        let paths: Vec<String> = cfg.exclude.iter().filter(|p| is_full_path(p)).cloned().collect();
        let folder_pats: Vec<String> = cfg.exclude.iter().filter(|p| !is_full_path(p)).map(|p| fold(p.trim_matches('\\'))).filter(|p| !p.is_empty()).collect();
        Excluder { path_keys: super::walk::exclude_keys(&paths), paths, folder_pats, file_pats: split_patterns(&cfg.exclude_files), hidden: cfg.exclude_hidden, system: cfg.exclude_system }
    }

    /// Only full-path exclusions.
    #[cfg(test)]
    pub fn paths_only(paths: &[String]) -> Excluder {
        Excluder { path_keys: super::walk::exclude_keys(paths), paths: paths.to_vec(), ..Default::default() }
    }

    /// Any name/attribute based rule?
    pub fn has_entry_rules(&self) -> bool {
        self.hidden || self.system || !self.folder_pats.is_empty() || !self.file_pats.is_empty()
    }

    pub fn is_empty(&self) -> bool {
        self.path_keys.is_empty() && !self.has_entry_rules()
    }

    /// Should this entry (name + index flags, `f::DIR` set for folders) be left out?
    pub fn excludes(&self, name: &str, flags: u16) -> bool {
        if flags & f::ROOT != 0 {
            return false;
        }
        if (self.hidden && flags & f::HIDDEN != 0) || (self.system && flags & f::SYSTEM != 0) {
            return true;
        }
        let pats = if flags & f::DIR != 0 { &self.folder_pats } else { &self.file_pats };
        !pats.is_empty() && matches_any(pats, name)
    }

    /// Does a folder name match an excluded folder-name pattern?
    pub fn excludes_folder_name(&self, name: &str) -> bool {
        !self.folder_pats.is_empty() && matches_any(&self.folder_pats, name)
    }

    /// Is this (extended-length UTF-16, no NUL) folder path one of the excluded full paths?
    pub fn excludes_path_key(&self, p: &[u16]) -> bool {
        self.path_keys.iter().any(|k| k.len() == p.len() && k.iter().zip(p.iter()).all(|(&a, &b)| a == if b < 128 { (b as u8).to_ascii_lowercase() as u16 } else { b }))
    }

    /// Is a path below `root_path` (relative, `a\b\c`) inside an excluded folder? Checks full
    /// path exclusions and excluded folder names of the parent components (the last component
    /// can be a file, so it is checked separately once its attributes are known).
    pub fn excludes_rel(&self, root_path: &str, rel: &str) -> bool {
        if !self.folder_pats.is_empty() {
            // Every component but the last.
            let mut comps = rel.split('\\').filter(|c| !c.is_empty()).peekable();
            while let Some(c) = comps.next() {
                if comps.peek().is_some() && self.excludes_folder_name(c) {
                    return true;
                }
            }
        }
        // Only an excluded path inside this root, or one that holds it, can apply (decided
        // without building the key below, which takes half a dozen allocations).
        if !self.paths.iter().any(|ex| super::within(ex, root_path) || super::within(root_path, ex)) {
            return false;
        }
        let keys = super::walk::exclude_keys(&[format!("{root_path}\\{rel}")]);
        let k = &keys[0];
        self.path_keys.iter().any(|e| k.len() >= e.len() && k[..e.len()] == e[..] && (k.len() == e.len() || k[e.len()] == b'\\' as u16))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A benchmark, not a test: what do the exclusion rules cost per entry of a scan and per
    /// change notification?
    ///   cargo test --release --lib bench_exclusion_rules -- --ignored --nocapture
    /// ANY_BENCH_INDEX=<index.db> takes the names from that index instead of made-up ones.
    #[test]
    #[ignore = "benchmark: run with --ignored --nocapture"]
    fn bench_exclusion_rules() {
        let cfg = Config {
            exclude: vec![r"D:\Backup\Old".into(), r"C:\Windows\WinSxS".into(), "node_modules".into(), ".git".into(), "*.cache".into()],
            exclude_files: "*.tmp;~$*;Thumbs.db;desktop.ini".into(),
            ..Default::default()
        };
        let x = Excluder::from_config(&cfg);
        let mut names: Vec<(String, u16)> = Vec::new();
        let mut rels: Vec<String> = Vec::new();
        match std::env::var("ANY_BENCH_INDEX") {
            Ok(p) => {
                let db = crate::db::persist::load(std::path::Path::new(&p)).expect("load ANY_BENCH_INDEX");
                let mut path = String::new();
                for (k, &id) in db.by_name.iter().enumerate() {
                    names.push((db.name(id).to_string(), db.flags(id)));
                    if k % 8 == 0 {
                        db.path_into(id, &mut path);
                        if let Some(r) = path.get(3..) {
                            rels.push(r.to_string());
                        }
                    }
                }
            }
            Err(_) => {
                for i in 0..400_000u32 {
                    let dir = i % 7 == 0;
                    let name = match i % 5 {
                        0 => format!("Report {i}.docx"),
                        1 => format!("amd64_microsoft-windows-component-{i:08x}_none"),
                        2 => format!("résumé {i}.pdf"),
                        3 => format!("IMG_{i:05}.jpg"),
                        _ => format!("file{i}.tmp2"),
                    };
                    names.push((name, if dir { f::DIR } else { 0 }));
                    if i % 8 == 0 {
                        rels.push(format!("Users\\someone\\Documents\\project {}\\src\\file{i}.rs", i % 100));
                    }
                }
            }
        }
        for round in 0..3 {
            let t = std::time::Instant::now();
            let hits = names.iter().filter(|(n, fl)| x.excludes(n, *fl)).count();
            let per_entry = t.elapsed().as_nanos() as f64 / names.len() as f64;
            let t = std::time::Instant::now();
            let hits_rel = rels.iter().filter(|r| x.excludes_rel("C:", r)).count();
            let per_rel = t.elapsed().as_nanos() as f64 / rels.len().max(1) as f64;
            let t = std::time::Instant::now();
            let hits_other = rels.iter().filter(|r| x.excludes_rel(r"E:\Media", r)).count();
            let per_other = t.elapsed().as_nanos() as f64 / rels.len().max(1) as f64;
            println!(
                "round {round}: per scanned entry {per_entry:.0} ns ({hits} of {} excluded); per notification on a volume with an excluded path {per_rel:.0} ns ({hits_rel} of {}), on a volume without {per_other:.0} ns ({hits_other})",
                names.len(),
                rels.len()
            );
        }
    }

    #[test]
    fn rules() {
        let cfg = Config {
            exclude: vec![r"C:\Windows\WinSxS".into(), "node_modules".into(), "*.cache".into(), ".GIT".into()],
            exclude_files: "*.tmp; ~$*;Thumbs.db".into(),
            exclude_hidden: true,
            ..Default::default()
        };
        let x = Excluder::from_config(&cfg);
        assert_eq!(x.paths, vec![r"C:\Windows\WinSxS".to_string()]);
        assert!(x.excludes("node_modules", f::DIR));
        assert!(x.excludes("Node_Modules", f::DIR));
        assert!(!x.excludes("node_modules", 0)); // a file with that name is fine
        assert!(x.excludes("pip.cache", f::DIR));
        assert!(x.excludes(".git", f::DIR));
        assert!(x.excludes("a.TMP", 0));
        assert!(x.excludes("~$report.docx", 0));
        assert!(x.excludes("thumbs.db", 0));
        assert!(!x.excludes("report.docx", 0));
        assert!(x.excludes("secret", f::HIDDEN));
        assert!(!x.excludes("C:", f::DIR | f::HIDDEN | f::ROOT));
        assert!(!x.excludes("sys", f::SYSTEM));
        assert!(x.excludes_rel(r"D:\src", r"proj\node_modules\lib\a.js"));
        assert!(!x.excludes_rel(r"D:\src", r"proj\node_modules"));
        assert!(x.excludes_rel(r"C:", r"Windows\WinSxS\x\y.dll"));
        assert!(x.excludes_rel(r"C:", r"Windows\WinSxS"));
        assert!(!x.excludes_rel(r"C:", r"Windows\WinSxS2"));
        assert!(Excluder::default().is_empty());
        assert!(!x.is_empty());
    }

    #[test]
    fn names_match_whatever_their_case_or_script() {
        let cfg = Config { exclude: vec!["Été*".into(), "B?ld".into(), r"D:\Data\Privé".into(), r"\\nas\share\tmp".into()], exclude_files: "*.TMP;résumé*.DOC;~$*".into(), ..Default::default() };
        let x = Excluder::from_config(&cfg);
        // ASCII names are matched without folding them first; others are folded as before.
        for (name, fl, want) in [
            ("a.tmp", 0, true),
            ("A.TmP", 0, true),
            ("a.tmp2", 0, false),
            ("~$Budget.xlsx", 0, true),
            ("RÉSUMÉ 2024.doc", 0, true),
            ("résumé.docx", 0, false),
            ("éTÉ 2023", f::DIR, true),
            ("été", f::DIR, true),
            ("ete", f::DIR, false),
            ("BOLD", f::DIR, true),
            ("build", f::DIR, false),
            ("bold", 0, false),
        ] {
            assert_eq!(x.excludes(name, fl), want, "{name}");
            if fl & f::DIR != 0 {
                assert_eq!(x.excludes_folder_name(name), want, "{name}");
            }
        }
        // Folder names of the components above the last one.
        assert!(x.excludes_rel(r"C:\src", r"a\BoLd\x\y.txt"));
        assert!(x.excludes_rel(r"C:\src", r"ÉTÉ 2023\photo.jpg"));
        assert!(!x.excludes_rel(r"C:\src", r"a\b\bold"));
        // Full paths: only where the path lies in the watched root, or the root in the path.
        assert!(x.excludes_rel(r"D:", r"data\Privé\x.txt"));
        assert!(x.excludes_rel(r"D:\Data", r"Privé"));
        assert!(!x.excludes_rel(r"D:\Data", r"Private\x.txt"));
        assert!(x.excludes_rel(r"D:\Data\Privé\deeper", r"x.txt"));
        assert!(!x.excludes_rel(r"E:\Data", r"Privé\x.txt"));
        assert!(x.excludes_rel(r"\\NAS\Share", r"TMP\a\b"));
        assert!(!x.excludes_rel(r"\\nas\other", r"tmp\a"));
    }
}
