# Anything

Instant file-name search for Windows. Anything is a from-scratch Rust take on the idea behind
voidtools *Everything*: it reads NTFS drives straight from the Master File Table, keeps up with
changes through the USN journal, also indexes folders and network shares, and comes with a web
interface and an Everything-compatible JSON API.

Measured against Everything 1.4 on the same 1.5-million-file C: drive, Anything indexed the
drive in 1.7 s instead of 6.5 s and used about half the memory (95 MB against 192 MB). Most
searches finish in a few milliseconds, and a restart loads the saved index in 33 ms.

## Features

* **NTFS drives** are read from the MFT on all cores (names, sizes, dates, attributes, hard
  links) and kept current by the USN journal. After a restart it resumes where the journal
  left off, with no rescan.
* **Folders and network shares**: any path, including `\\server\share`, mapped drives and
  non-NTFS drives. They are watched live and can be rescanned on a schedule. Very large shares
  get auto-tuned parallel requests, quick catch-up checks instead of full rescans, retries
  through network trouble, and first scans that resume after a reboot.
* **Everything-style search**: operators, wildcards, regex, `ext:`, `size:`, `dm:`, `dupe:`,
  `content:` and more (see [Search syntax](#search-syntax)).
* **Native Windows interface**: a virtual result list that handles millions of results, the
  real Explorer context menu, drag and drop, rename in place, bookmarks, export to TXT/CSV, a
  tray icon and a global hotkey. File icons are optional (*View → Show icons*).
* **Web server**: live search, folder browsing, previews and downloads in the browser, on a
  phone too, plus a JSON API compatible with Everything's.
* **Exclusions**: folders by path or by name (`node_modules`, `*.cache`), file name wildcards,
  hidden and system files.
* **`any.exe`**: search from the command line, or run the indexer and web server on a machine
  without a desktop session.

## Install

Run `Anything-Setup-<version>.exe` from the
[releases page](https://github.com/Schwartzblat/Anything/releases). It installs for all users
and offers shortcuts, start at sign-in, and the background service (recommended, see
[The service](#the-service)). Unattended: `Anything-Setup.exe /S`, with `--no-service`,
`--no-autostart`, `--no-start-menu`, `--desktop`, `--no-launch`.

* **Update** with *Help → Check for updates* or by running a newer setup. Settings and indexes
  are kept. An update is installed only if it came over HTTPS and its SHA-256 matches, and, if
  your copy is signed, only if it is signed by the same publisher.
* **Remove** it from *Settings → Apps*, or with `Anything.exe --uninstall`.
* **Portable**: `Anything.exe` and `any.exe` also run without installing. An empty
  `portable.txt` next to them keeps settings and index in the same folder.

Windows 10, 11 and Server 2016 or later, 64-bit. Nothing else is needed.

## Using it

Reading NTFS drives needs administrator rights. With the service installed, the app runs as a
normal user without a prompt. Without it, the app asks for elevation at start; if you decline,
it indexes local drives by walking folders (slower). Add network shares and other folders in
*Index → Folders and network shares…*; a bare server name (`\\nas`) adds all of its disk
shares. An elevated app can't see drive letters mapped in your normal session, so add shares
by UNC path. *Index → Health…* shows what each drive and share is doing: its last scan,
whether changes are followed live, and the folders that couldn't be read.

Settings and the index live in `%LOCALAPPDATA%\Anything` (or the `--data-dir` folder), with one
running instance per data folder.

Keys: **Enter** opens, **Ctrl+Shift+C** copies the path, **F2** renames, **Delete** sends to the
Recycle Bin, **Ctrl+I / B / U / R** toggle match case, whole word, path and regex, **Ctrl+D**
bookmarks the search, **Esc** clears the search or hides the window.

## Search syntax

```
foo bar              both words (AND)          foo | bar         either (OR)
!foo                 not containing foo        <a | b> c         grouping
"a b"                phrase with spaces        *.mp3   a?c       wildcards (whole name)
dir\name             a term with \ matches against the full path

case: path: ww: regex: file: folder: wfn:     modifiers (also nocase:, nopath:)
ext:jpg;png          size:>10mb  size:1kb..1mb  size:huge
dm:today  dm:lastmonth  dm:2024-05..2024-06    date modified (dc: created, da: accessed)
parent:C:\path       attrib:H   len:>100   depth:<3   startwith:abc   endwith:xyz   empty:
child:*.sln          folders containing a match; childcount:>100 childfilecount:0
content:text         files containing the text (slow: combine it, as in ext:log content:error)
audio: video: pic: doc: zip: exe:             extension macros
dupe:  sizedupe:  count:100                   duplicate names, duplicate sizes, first 100
```

## Web server and API

Turn it on in *Tools → HTTP server…* (port 8080 by default) and open `http://<host>:8080/`. It
serves only files that are in the index, answers only requests addressed to this computer's
names or addresses (or names you list), limits each client, and can require a password. The
password travels in plain text, so use it only on networks you trust.

The page lists the indexed drives and shares to browse. Typing searches all of them, or on a
folder's page that folder and everything below it; the buttons under the search box keep one
type (pictures, video, documents…), and **?** shows the search syntax. The lightning button
turns searching while you type off, so that a search starts only when you press Enter (the
browser remembers the choice). Pictures, video, audio,
PDF and text open in a preview over the list; HTML, SVG and XML files are always downloaded, so
a page from the index can't run scripts on the server's site. A folder downloads as one .zip,
made while it is sent (files are stored, not compressed), up to 10 GB: the size is worked out
from the index first, and a bigger folder is refused (the limit is set in the same dialog). A
home folder can override the page's CSS, scripts and HTML; *Create starter files* writes
examples.

```
GET /?search=<query>&json=1&offset=0&count=100&sort=name|path|size|date_modified|...&ascending=1
GET /api/search?...     the same, always JSON (folders_first=1 lists folders first;
                        folder=<path> lists a folder, with subfolders=1 all below it;
                        filter=folder|file|pic|video|audio|doc|zip|exe)
GET /api/status         entry count, index generation, status text
```

A file or folder has the address `/C:/folder/name`, or `/UNC/server/share/name` on a share.
Links made for Everything's HTTP server work too, as they are (`/C%3A/folder/name`,
`/%5C%5Cserver/share/name`, a share's path with `%2F` for its separators).

AI agents (Claude and others) get the same in plain text that costs them little context:
`http://<host>:8080/agent` explains it all (searches with the full syntax and regex, numbered
lines or `grep` of a text file, downloads of files and folders). It is also an MCP server:
`claude mcp add --transport http anything http://<host>:8080/mcp`.

To have Claude Code find files on a share through an Anything server instead of listing the
share's folders (slow over the network), add these lines to a `CLAUDE.md` (a project's, or
`~/.claude/CLAUDE.md` for all projects), replacing `<anything-server>` and `\\<nas>\<share>`:

```markdown
## Finding files on \\<nas>\<share>
\\<nas>\<share> is indexed by Anything, running on http://<anything-server>:8080. Search it
there instead of listing folders on the share (Glob, find and dir /s are slow over the
network), and read and download files through it, with the paths it returns. Use curl
(curl.exe in PowerShell):
- Search: `curl -sG http://<anything-server>:8080/agent/search --data-urlencode "q=<query>"`
  gives one full path per line. Anything's search syntax: `ext:pdf`, `size:>10mb`, `dm:lastweek`,
  `regex:<re>`, and a term with `\` matches the path. Options: `-d n=100`, `-d offset=100`,
  `-d group=1`, `-d sort=date_modified -d descending=1`.
- Read a text file: `curl -sG http://<anything-server>:8080/agent/read --data-urlencode "path=<full path>"`,
  adding `--data-urlencode "grep=<regex>"` for only the matching lines.
- Download a file: `curl -fG http://<anything-server>:8080/agent/file --data-urlencode "path=<full path>" -o <name>`.
- Download a folder: the same with the folder's path and `-o <name>.zip` gives one .zip of
  everything in it, quicker than its files one by one. A folder over the server's size limit
  (10 GB unless changed) is refused and curl fails with 403: download its subfolders instead.
- All the options and the full syntax: `curl -s http://<anything-server>:8080/agent`
```

## The service

`Anything.exe --service` runs as LocalSystem and does only what needs administrator rights: it
reads NTFS metadata (names, sizes, dates, change records, never file contents) and streams it
to the app over a local named pipe. It serves only users signed in to the PC, and only for
local NTFS drives. Install, update or remove it in *Tools → Options*.

Like the Everything Service, it lets every user signed in to the PC list the names of all files
on its NTFS drives, including in folders they can't open. Don't install it where users must not
see each other's file names.

## Settings

Most settings are in *Tools → Options*. They are stored in `Anything.ini`, which can be edited
while the program runs (useful with `any serve` on a server). A value is everything after
`=`; comments go on their own line, starting with `;`.

```ini
[general]
index_ntfs=1
elevate_on_start=1
index_date_created=1
index_date_accessed=0
show_icons=0
hotkey=Ctrl+Alt+F
[folders]
; <path>|<watch 0/1>|<rescan every N minutes, 0 = never>|<daily rescan HH:MM>
folder=\\nas\media|1|0|03:00
[exclude]
path=node_modules
files=*.tmp;~$*
[http]
enabled=0
port=8080
username=
password=
zip_max_gb=10
```

## Command line

```
any search <query> [-n N] [--sort name|path|size|dm|dc|da|ext] [--desc] [--regex] [--count]
any serve [--data-dir DIR]                 indexer and web server without a window
any remote <http://host:port> <query>      search another Anything or Everything server
any shares \\server                        list a server's disk shares
```

`any` without arguments lists every command, including diagnostics and benchmarks.

## Differences from Everything

* ReFS and FAT drives are indexed by walking folders (add them as folders).
* No FTP/ETP server, and no SDK or IPC for third-party launchers.
* `content:` reads files at search time; there is no content index.
* Folder and share indexing ignores case in names, like Windows.

## Building

Needs the Rust toolchain for `x86_64-pc-windows-msvc` (the version is pinned in
`rust-toolchain.toml`) and the MSVC build tools.

```
powershell -ExecutionPolicy Bypass -File scripts\test.ps1       # formatting, build, tests, clippy
powershell -ExecutionPolicy Bypass -File scripts\release.ps1    # setup, portable zip, latest.json in dist\
powershell -ExecutionPolicy Bypass -File scripts\notices.ps1    # after changing dependencies
```

Pushing a tag such as `v0.2.0` (matching the version in `Cargo.toml`) makes the GitHub workflow
test, build and publish a release, where the programs look for updates. For signed releases,
add a code-signing certificate as the repository secrets `SIGN_PFX_BASE64` and
`SIGN_PFX_PASSWORD` (see the top of `.github/workflows/release.yml`); local builds read
`signing.env` (see the top of `scripts\release.ps1`).

## License

MIT: see [LICENSE](LICENSE). The libraries built into the programs keep their own licenses,
listed in `THIRD-PARTY-NOTICES.txt`.
