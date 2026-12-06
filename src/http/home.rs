//! Web page customization, modelled on Everything's HTTP server options:
//!
//! * **Home folder** ("HTTP server root"): files in it are served at `/<name>` and override the
//!   built-in ones (`/main.css`, `/main.js`, `/favicon.ico`, images, …). When no folder is
//!   configured, `<data folder>\HTTP Server` is used if it exists — like Everything.
//! * **Default page**: a page in the home folder served at `/` instead of the built-in page.
//! * Lighter-weight tweaks on top of the built-in page: a page **title**, and `header.html` /
//!   `footer.html` snippets from the home folder inserted at the top/bottom of every page.
//!
//! Pages (built-in or custom) may use these placeholders: `{{TITLE}}`, `{{HOST}}`,
//! `<!--INIT-->` (required by the built-in script), `<!--HEADER-->`, `<!--FOOTER-->`.

use std::path::{Path, PathBuf};

pub const BUILTIN_PAGE: &str = include_str!("index.html");

pub fn default_home_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("HTTP Server")
}

pub struct Home {
    pub dir: Option<PathBuf>,
    pub default_page: String,
    pub title: String,
}

impl Home {
    /// From the settings `http_home`, `http_default_page` and `http_title`. Looks at the disk
    /// (is the folder there?), so call it without holding the settings lock.
    pub fn new(home: &str, default_page: &str, title: &str, data_dir: &Path) -> Home {
        let dir = if home.trim().is_empty() {
            let d = default_home_dir(data_dir);
            d.is_dir().then_some(d)
        } else {
            let d = PathBuf::from(home.trim());
            d.is_dir().then_some(d)
        };
        let title = if title.trim().is_empty() { "Anything".to_string() } else { title.trim().to_string() };
        Home { dir, default_page: default_page.trim().to_string(), title }
    }

    /// Map a URL path (already percent-decoded) to a file inside the home folder.
    /// Rejects anything that could escape the folder.
    pub fn file(&self, url_path: &str) -> Option<PathBuf> {
        let dir = self.dir.as_ref()?;
        let rel = url_path.trim_start_matches('/');
        if rel.is_empty() || rel.len() > 1024 {
            return None;
        }
        let mut p = dir.clone();
        for seg in rel.split('/') {
            if seg.is_empty() || seg == "." || seg == ".." || seg.contains(['\\', ':', '*', '?', '"', '<', '>', '|']) || seg.ends_with('.') {
                return None;
            }
            p.push(seg);
        }
        p.is_file().then_some(p)
    }

    /// The custom default page, if one is configured and exists.
    pub fn default_page_file(&self) -> Option<PathBuf> {
        if self.default_page.is_empty() {
            return None;
        }
        self.file(&self.default_page.replace('\\', "/"))
    }

    /// Contents of a small snippet file from the home folder ("" if absent).
    pub fn snippet(&self, name: &str) -> String {
        let Some(p) = self.file(name) else { return String::new() };
        match std::fs::metadata(&p) {
            Ok(m) if m.len() <= 256 * 1024 => std::fs::read_to_string(&p).unwrap_or_default(),
            _ => String::new(),
        }
    }

    /// Fill in the placeholders of a page template.
    pub fn render(&self, template: &str, init_script: &str, host: &str) -> String {
        template
            .replace("{{TITLE}}", &html_escape(&self.title))
            .replace("{{HOST}}", &html_escape(host))
            .replacen("<!--INIT-->", init_script, 1)
            .replacen("<!--HEADER-->", &self.snippet("header.html"), 1)
            .replacen("<!--FOOTER-->", &self.snippet("footer.html"), 1)
    }
}

pub fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

const MAIN_CSS: &str = r#"/* Anything - web page customization.
   This file is loaded after the built-in styles, so whatever you put here wins.
   Uncomment and edit the examples, save, and refresh the browser. */

/* Colors (the built-in page is driven by these variables). The page is light or dark as the
   visitor's system is, or as they chose with the button: <html data-theme="light|dark">. */
/*
:root {
  --accent: #0f7b3f;
  --accent-soft: #e2f3e8;
  --bg: #f6f7f2;
  --panel: #ffffff;
  --fg: #1d2330;
}
:root[data-theme=dark] { --accent: #5ccf8a; --accent-soft: #173524; --bg: #101512; --panel: #18201b; --fg: #e6ebe7; }
*/

/* Font */
/* body { font-family: "Segoe UI Variable", Georgia, serif; font-size: 15px; } */

/* Your own logo: put logo.png in this folder */
/*
.logo svg { display: none; }
.logo::before { content: url("/logo.png"); height: 24px; }
*/

/* Hide the Folder or Date modified column */
/* .c-path, td.path, th.c-path { display: none; } */
/* .c-date, td.date, th.c-date { display: none; } */

/* Taller rows, striped rows */
/* td { padding-top: 10px; padding-bottom: 10px; } */
/* :root { --rowalt: #f7f8fb; } :root[data-theme=dark] { --rowalt: #1c2027; } */

/* Hide the type buttons */
/* .chips { display: none; } */
"#;

const HEADER_HTML: &str = r#"<!-- header.html: HTML here is inserted at the top of every page. Example:
<div style="padding:8px 16px;background:#fde68a;color:#1d2330;font-weight:600">
  Contoso file search - files are read-only
</div>
-->
"#;

const FOOTER_HTML: &str = r#"<!-- footer.html: HTML here is inserted at the bottom of every page. Example:
<div style="padding:16px;text-align:center;color:gray">Questions? Contact IT.</div>
-->
"#;

const MAIN_JS: &str = r#"// main.js: loaded at the end of every built-in page. Remove the comment markers to try:
// document.title = "Files on " + (window.ANY_INIT && window.ANY_INIT.host);
"#;

const README: &str = r#"Anything - HTTP server home folder
============================================

Files in this folder are served by the built-in web server at http://<host>:<port>/<file name>
and take precedence over the built-in ones. Changes apply immediately (just refresh the browser).

  main.css         Extra styles, loaded after the built-in styles. Start here.
  main.js          Extra script, loaded at the end of every built-in page.
  header.html      HTML inserted at the top of every page.
  footer.html      HTML inserted at the bottom of every page.
  favicon.ico      Replaces the browser tab icon.
  (any file)       Logos, images, fonts, extra pages... e.g. /logo.png

To replace the whole page, edit default-page-template.html (a copy of the built-in page), and
set it as "Default page" in Tools > HTTP server (or default_page= in the [http] section of
Anything.ini). Placeholders available in pages:

  {{TITLE}}        the page title from the settings
  {{HOST}}         this computer's name
  <!--INIT-->      required by the built-in script (folder being browsed, download permission)
  <!--HEADER-->    contents of header.html
  <!--FOOTER-->    contents of footer.html

Your own page can also use the JSON API directly:
  /api/search?search=<query>&offset=0&count=100&sort=name|path|size|date_modified&ascending=1
  more options: folder=<path> (what is in a folder; with subfolders=1 all below it),
  filter=folder|file|pic|video|audio|doc|zip|exe, case=1, wholeword=1, path=1, regex=1
"#;

/// Create the customization starter files in `dir` (existing files are left alone).
/// Returns the names of the files that were created.
pub fn write_templates(dir: &Path) -> std::io::Result<Vec<String>> {
    std::fs::create_dir_all(dir)?;
    let mut created = Vec::new();
    for (name, body) in [("main.css", MAIN_CSS), ("main.js", MAIN_JS), ("header.html", HEADER_HTML), ("footer.html", FOOTER_HTML), ("default-page-template.html", BUILTIN_PAGE), ("README.txt", README)]
    {
        let p = dir.join(name);
        if !p.exists() {
            std::fs::write(&p, body)?;
            created.push(name.to_string());
        }
    }
    Ok(created)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn home_files_and_render() {
        let dir = std::env::temp_dir().join(format!("any_home_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let created = write_templates(&dir).unwrap();
        assert_eq!(created.len(), 6);
        assert!(write_templates(&dir).unwrap().is_empty(), "never overwrites");
        std::fs::write(dir.join("header.html"), "<b>HELLO</b>").unwrap();
        let home = Home { dir: Some(dir.clone()), default_page: "default-page-template.html".into(), title: "A & B".into() };
        assert!(home.file("/main.css").is_some());
        assert!(home.file("/../secret.txt").is_none());
        assert!(home.file("/sub/..\\x").is_none());
        assert!(home.file("/C:/Windows/win.ini").is_none());
        assert!(home.file("/main.css.").is_none());
        assert!(home.default_page_file().is_some());
        let page = home.render(BUILTIN_PAGE, "<script>INIT</script>", "pc");
        assert!(page.contains("<title>A &amp; B</title>"));
        assert!(page.contains("<b>HELLO</b>"));
        assert!(page.contains("<script>INIT</script>"));
        assert!(!page.contains("{{TITLE}}"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A class the page's script puts on `<body>` for a state must be styled only as that
    /// state (`body.busy .progress`). A rule for the bare class applies to the body itself:
    /// `.busy` once hid the whole page, which also took the keyboard from the search box,
    /// whenever a search took a moment.
    #[test]
    fn body_states_are_not_styled_on_their_own() {
        let css = BUILTIN_PAGE.split("<style>").nth(1).unwrap().split("</style>").next().unwrap();
        let states: Vec<&str> = BUILTIN_PAGE.split("document.body.classList.").skip(1).map(|call| call.split('"').nth(1).unwrap()).collect();
        assert!(states.contains(&"busy") && states.contains(&"browse"), "{states:?}");
        for state in states {
            let class = format!(".{state}");
            for (at, _) in css.match_indices(&class) {
                let longer_name = css[at + class.len()..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_');
                assert!(longer_name || css[..at].ends_with("body"), "{class} is styled on its own: {}", &css[at..at + 60]);
            }
        }
    }
}
