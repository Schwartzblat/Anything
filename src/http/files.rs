//! Decide how a file is sent: displayed by the browser (images, video, audio, PDF, text, …)
//! or downloaded. Files with unknown extensions are sniffed: anything that looks like text
//! is shown as text. Formats that can run scripts (HTML, SVG, XML) are only ever downloaded.

/// How to serve one file.
#[derive(Debug, Clone, PartialEq)]
pub struct Kind {
    pub ctype: String,
    /// `Content-Disposition: inline` (browser shows it) vs `attachment` (download).
    pub inline: bool,
    /// Send `Content-Security-Policy: sandbox` (no scripts), in case a browser shows the file
    /// after all: for formats that can carry active content (HTML, SVG, XML).
    pub sandbox: bool,
}

/// Text larger than this is downloaded instead of rendered (browsers struggle with huge text).
const MAX_INLINE_TEXT: u64 = 32 << 20;

fn k(ctype: &str, inline: bool, sandbox: bool) -> Kind {
    Kind { ctype: ctype.to_string(), inline, sandbox }
}

/// Classify by extension, falling back to content sniffing (`head` = first bytes of the file).
/// `trusted` is for the site's own files (the HTTP home folder): their HTML runs normally.
pub fn classify(name: &str, head: &[u8], len: u64, trusted: bool) -> Kind {
    let ext = match name.rfind('.') {
        Some(p) if p + 1 < name.len() => name[p + 1..].to_ascii_lowercase(),
        _ => String::new(),
    };
    let media = match ext.as_str() {
        // images
        "jpg" | "jpeg" | "jpe" | "jfif" | "pjpeg" | "pjp" => Some("image/jpeg"),
        "png" | "apng" => Some("image/png"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "avif" => Some("image/avif"),
        "bmp" | "dib" => Some("image/bmp"),
        "ico" | "cur" => Some("image/x-icon"),
        // video (Chrome plays H.264 .mov files when labelled as MP4)
        "mp4" | "m4v" | "mov" => Some("video/mp4"),
        "webm" => Some("video/webm"),
        "ogv" => Some("video/ogg"),
        "mkv" => Some("video/x-matroska"),
        "3gp" => Some("video/3gpp"),
        "3g2" => Some("video/3gpp2"),
        // audio / recordings
        "mp3" => Some("audio/mpeg"),
        "wav" => Some("audio/wav"),
        "ogg" | "oga" | "opus" => Some("audio/ogg"),
        "flac" => Some("audio/flac"),
        "m4a" | "m4b" => Some("audio/mp4"),
        "aac" => Some("audio/aac"),
        "weba" => Some("audio/webm"),
        // documents the browser renders
        "pdf" => Some("application/pdf"),
        _ => None,
    };
    if let Some(m) = media {
        return k(m, true, false);
    }
    if active(&ext) {
        // Shown by the browser, a page from the index would run its scripts as part of this
        // site: it could search the index, read files and send them anywhere, with the
        // visitor's password (cross-site scripting). So these are downloaded, under a type no
        // browser renders. The home folder's own pages are the site itself and run.
        if !trusted {
            return k("application/octet-stream", false, true);
        }
        return match ext.as_str() {
            "svg" => k("image/svg+xml", true, false),
            "html" | "htm" | "xhtml" | "xht" | "shtml" | "shtm" => k("text/html", true, false),
            _ => k("text/xml", len <= MAX_INLINE_TEXT, true),
        };
    }
    match ext.as_str() {
        "css" if trusted => return k("text/css; charset=utf-8", true, false),
        "js" | "mjs" if trusted => return k("text/javascript; charset=utf-8", true, false),
        "json" | "geojson" | "webmanifest" => {
            return k(&text_type(head, "application/json"), len <= MAX_INLINE_TEXT, false);
        }
        _ => {}
    }
    if is_text_ext(&ext) || (!is_binary_ext(&ext) && looks_like_text(head)) {
        return k(&text_type(head, "text/plain"), len <= MAX_INLINE_TEXT, false);
    }
    k("application/octet-stream", false, false)
}

/// Formats in which a browser runs scripts: HTML, SVG and XML (whose style sheet can make it a
/// page). Other text, even HTML in a `.txt` file, goes out as `text/plain` with `nosniff`,
/// which browsers show as text.
fn active(ext: &str) -> bool {
    matches!(ext, "html" | "htm" | "xhtml" | "xht" | "shtml" | "shtm" | "mht" | "mhtml" | "svg" | "svgz" | "xml" | "xsl" | "xslt" | "rss" | "atom" | "plist")
}

/// Content type with a charset when the sample is UTF-8; for legacy code pages (e.g.
/// Windows-1255) the charset is left out so the browser detects it.
fn text_type(head: &[u8], base: &str) -> String {
    if head.starts_with(&[0xFF, 0xFE]) || head.starts_with(&[0xFE, 0xFF]) {
        return base.to_string(); // UTF-16 with BOM: browsers honour the BOM
    }
    let utf8 = match std::str::from_utf8(head) {
        Ok(_) => true,
        // only an incomplete character at the very end of the sample
        Err(e) => e.error_len().is_none(),
    };
    if utf8 {
        format!("{base}; charset=utf-8")
    } else {
        base.to_string()
    }
}

/// Heuristic: no NUL bytes (except UTF-16 with BOM) and very few control characters.
pub fn looks_like_text(head: &[u8]) -> bool {
    if head.is_empty() {
        return true;
    }
    if head.starts_with(&[0xFF, 0xFE]) || head.starts_with(&[0xFE, 0xFF]) || head.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return true;
    }
    if head.contains(&0) {
        return false;
    }
    let control = head.iter().filter(|&&b| b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r' | 0x0C | 0x1B)).count();
    control * 100 <= head.len()
}

fn is_text_ext(ext: &str) -> bool {
    matches!(
        ext,
        "txt"
            | "text"
            | "log"
            | "ini"
            | "cfg"
            | "conf"
            | "config"
            | "md"
            | "markdown"
            | "rst"
            | "csv"
            | "tsv"
            | "rs"
            | "py"
            | "pyw"
            | "c"
            | "h"
            | "cc"
            | "cpp"
            | "cxx"
            | "hpp"
            | "hxx"
            | "cs"
            | "java"
            | "kt"
            | "kts"
            | "go"
            | "rb"
            | "php"
            | "pl"
            | "pm"
            | "lua"
            | "r"
            | "swift"
            | "scala"
            | "dart"
            | "m"
            | "mm"
            | "js"
            | "mjs"
            | "cjs"
            | "tsx"
            | "jsx"
            | "vue"
            | "css"
            | "scss"
            | "sass"
            | "less"
            | "yaml"
            | "yml"
            | "toml"
            | "properties"
            | "env"
            | "gradle"
            | "cmake"
            | "mk"
            | "makefile"
            | "bat"
            | "cmd"
            | "ps1"
            | "psm1"
            | "psd1"
            | "sh"
            | "bash"
            | "zsh"
            | "fish"
            | "vbs"
            | "sql"
            | "graphql"
            | "proto"
            | "diff"
            | "patch"
            | "srt"
            | "vtt"
            | "ass"
            | "nfo"
            | "reg"
            | "inf"
            | "lst"
            | "sln"
            | "csproj"
            | "vcxproj"
            | "props"
            | "targets"
            | "manifest"
            | "gitignore"
            | "gitattributes"
            | "editorconfig"
            | "dockerfile"
            | "lock"
            | "tex"
            | "bib"
    )
}

fn is_binary_ext(ext: &str) -> bool {
    matches!(
        ext,
        "exe"
            | "dll"
            | "sys"
            | "drv"
            | "ocx"
            | "cpl"
            | "scr"
            | "msi"
            | "msix"
            | "appx"
            | "cab"
            | "com"
            | "zip"
            | "7z"
            | "rar"
            | "gz"
            | "tgz"
            | "bz2"
            | "xz"
            | "zst"
            | "tar"
            | "iso"
            | "img"
            | "vhd"
            | "vhdx"
            | "wim"
            | "doc"
            | "docx"
            | "xls"
            | "xlsx"
            | "ppt"
            | "pptx"
            | "odt"
            | "ods"
            | "odp"
            | "pub"
            | "vsd"
            | "vsdx"
            | "psd"
            | "ai"
            | "indd"
            | "raw"
            | "cr2"
            | "nef"
            | "dng"
            | "heic"
            | "heif"
            | "tif"
            | "tiff"
            | "avi"
            | "wmv"
            | "flv"
            | "mpg"
            | "mpeg"
            | "vob"
            | "m2ts"
            | "wma"
            | "amr"
            | "db"
            | "sqlite"
            | "mdb"
            | "accdb"
            | "pst"
            | "ost"
            | "bin"
            | "dat"
            | "pak"
            | "obj"
            | "lib"
            | "pdb"
            | "class"
            | "jar"
            | "pyc"
            | "o"
            | "a"
            | "so"
            | "dylib"
            | "apk"
            | "ipa"
            | "dmp"
            | "etl"
            | "evtx"
            | "ttf"
            | "otf"
            | "woff"
            | "woff2"
            | "eot"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn kinds() {
        assert_eq!(classify("a.JPG", b"", 10, false), k("image/jpeg", true, false));
        assert_eq!(classify("clip.mov", b"", 10, false).ctype, "video/mp4");
        assert!(classify("rec.m4a", b"", 10, false).inline);
        assert!(classify("doc.pdf", b"", 10, false).inline);
        assert!(!classify("doc.pdf", b"", 10, false).sandbox, "sandbox breaks Chrome's PDF viewer");
        assert!(!classify("setup.exe", b"MZ", 10, false).inline);
        assert!(!classify("report.docx", b"PK", 10, false).inline);
        // Formats that can run scripts are downloaded, under a type browsers don't render.
        for name in ["page.html", "PAGE.HTM", "doc.xhtml", "saved.mhtml", "logo.svg", "feed.xml", "style.xsl"] {
            assert_eq!(classify(name, b"<html><script>", 14, false), k("application/octet-stream", false, true), "{name}");
        }
        // HTML under another name goes out as text, which nosniff keeps browsers from rendering.
        assert_eq!(classify("notes.txt", b"<script>alert(1)</script>", 25, false).ctype, "text/plain; charset=utf-8");
        assert_eq!(classify("page", b"<html><script>", 14, false).ctype, "text/plain; charset=utf-8");
        // The home folder's own pages run.
        assert_eq!(classify("page.html", b"<html>", 10, true), k("text/html", true, false));
        assert_eq!(classify("logo.svg", b"<svg>", 5, true), k("image/svg+xml", true, false));
        // unknown extension: sniffed
        assert_eq!(classify("README", b"hello world\n", 12, false).ctype, "text/plain; charset=utf-8");
        assert!(!classify("blob.xyz", b"ab\0cd", 5, false).inline);
        // legacy code page (Windows-1255 Hebrew bytes): no charset, browser detects
        assert_eq!(classify("notes.txt", &[0xF9, 0xEC, 0xE5, 0xED], 4, false).ctype, "text/plain");
        // huge text is downloaded
        assert!(!classify("big.log", b"x", 1 << 40, false).inline);
        assert!(looks_like_text(&[0xFF, 0xFE, b'a', 0]));
    }
}
