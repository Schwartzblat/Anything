# Anything

A fast, low-memory file-name search engine for Windows, written in Rust. It's a from-scratch
re-implementation of the idea behind voidtools *Everything*: instant search over every file and
folder name on your drives. On top of local NTFS volumes, it indexes folders and SMB network
shares and has a built-in HTTP server.

## Measured against the original (Everything 1.4.1.1032)

Same machine, same C: volume (NTFS, ~1.5–1.8 M files and folders, 32 cores), both elevated,
both measured from outside the process:

| | Everything 1.4.1 | Anything |
|---|---|---|
| First full index of C: | ~6.5 s | **1.7 s** |
| CPU time for that index | 8.7 s | **1.5–2.0 s** |
| RAM after indexing (private bytes) | 192 MB | **about 95 MB** (with the date created column) |
| Peak RAM while indexing (peak working set) | ~292 MB | **243 MB** |
| Restart with saved index | – | **70 ms** to load 1.54 M entries |
| Search latency, 13 queries × 2 sort orders (sum of medians, uncached, via each program's HTTP JSON API) | 666 ms | **148 ms (4.5× faster)** |

Result counts were identical for all 26 query/sort combinations that were compared (`a`, `dll`,
`*.txt`, `ext:jpg;png`, `size:>10mb`, `windows\system32`, `regex:^[a-f0-9]{8}`,
`dm:thisyear`, `!e`, `a b c`, …).

The table was measured before the latest round of speed and memory work and has not been
repeated against Everything since. The first three items below were measured after it.

Other measurements:
* Memory, C: drive, 1.55 M entries: index 70.0 MB (47.4 bytes per entry) without the date
  created column, which adds 4 bytes per entry. Each distinct file name is stored once
  (68 MB of names became 25 MB: only 450,000 of the 1.55 M names are distinct), the
  hard-link table is compact and the MFT record table skips stretches of free records. The
  `any` process holding that index settles at about 80 MB of private bytes.
  `any stats --detail` shows the breakdown for your own index.
* Searches on that index (12 queries, best of 9): 0.3–1.7 ms in name order on 32 threads,
  and up to 7 ms when a million results are sorted by size; on 4 threads 1.2–4.3 ms and up
  to 8.4 ms. A fresh index is kept in name order, a name stored once is tested once, and
  path terms such as `windows\system32` need no paths to be built (1.6 ms on 32 threads,
  4.1 ms on 4).
* Restart with that index saved: 33 ms to load it. Loading a file saved by an older build
  (names not yet shared) and sharing its names takes 73 ms.
* Through the Anything service (no admin rights in the app): the whole C: MFT
  (2.3 M records, 1.55 M names) arrived in 1.96 s, against 1.6 s when read directly. That
  was before the index was built while the MFT is read and the service sent the table as
  it reads it. A real volume has not been measured since (it needs administrator rights);
  on a synthetic volume of that size (`any ntfs-bench`) a first index now takes 0.76 s
  either way, was 0.94 s directly and 1.05 s through the service, with a peak of 150 MB
  instead of 216 MB, and the service's own peak fell from 216 MB to 14 MB.
* Without admin rights (folder walk instead of MFT): whole C: drive (1.04 M entries) in 5.9 s.
* SMB share (`\\localhost\C$\Windows`, 409 K entries): 6.2 s with 64 parallel requests.
* A single folder with 300,000 files: indexed in 0.23 s locally and 0.28 s over SMB. Searches
  across it take < 1 ms. A headless server holding it uses 25 MB of RAM.
* A sample of 20,000 random index entries checked against the live file system: 0 size
  mismatches and 0 file/folder type mismatches.

## Features

* **NTFS MFT indexing**. The raw Master File Table is read with large unbuffered parallel
  reads (unused records are skipped via the `$MFT` bitmap) and parsed on all cores. You get
  names, sizes, dates (modified, created, accessed) and attributes for every file in one pass,
  including hard links.
* **Date created and date accessed** columns, in the window and the web page, sortable and
  searchable (`dc:`, `da:`). Each costs 4 bytes per entry (about 6 MB for 1.5 M files). Date
  created is on by default; date accessed is off by default (Windows rarely records access
  times on large drives and file servers usually don't either). Both in *Tools → Options*.
* **Anything service**, the counterpart of the Everything Service. Install it once
  (*Tools → Options → Install service*, one administrator prompt) and the app runs as a normal
  user, without a UAC prompt at every start, while NTFS drives are still indexed through the MFT
  and USN journal. See [The service](#the-service).
* **Live updates through the NTFS USN journal**. After a restart the index resumes from the
  saved journal position, so there's no rescan.
* **Folder and network share indexing** for any path: UNC shares (`\\server\share`), mapped
  drives, non-NTFS drives, and subfolders. OneDrive and other cloud-file folders are walked
  too; only junctions and symbolic links are skipped (they point elsewhere and can loop).
  * Built for very large shares: auto-tuned parallel requests, quick catch-up checks instead
    of full rescans, resumable first scans, retries through network hiccups, and live
    monitoring that keeps up with bursts of changes. See
    [Very large network shares](#very-large-network-shares).
  * Live monitoring uses `ReadDirectoryChangesW`, which works over SMB. Optional full rescans
    every N minutes and/or daily at a set time (like Everything's "Update daily at") cover
    servers that don't send change notifications. New network shares get a nightly rescan at
    03:00 by default instead of an hourly one.
  * Rescans are diffs: an offline share or a folder that can't be listed keeps its previous
    index instead of being wiped.
* **HTTP server**: a web UI with live search, sorting, infinite scroll, folder browsing and
  file download (with Range/resume). It also has a JSON API compatible with Everything's HTTP
  server, optional Basic authentication, and a choice of bind addresses.
* **Exclusions**, like Everything's Exclude options: folders by full path, folders by *name*
  with wildcards anywhere (`node_modules`, `.git`, `*.cache`), file names with wildcards
  (`*.tmp;~$*`), and hidden and/or system files. An excluded folder takes its subtree with it,
  for NTFS drives and folder/share indexing alike.
* **Native Win32 GUI**, about 2.7 MB with no runtime dependencies:
  * The result list is virtual, so millions of results cost nothing.
  * The current search is cancelled on every keystroke.
  * Sort by name, path, size, date modified, date created, date accessed or extension.
  * Choose the columns by right-clicking the column headers (or *View → Columns*).
  * File icons in the list are optional (*View → Show icons*) and off by default: without
    them the list asks the shell for nothing, at start or while scrolling.
  * Filters (audio, documents, pictures, …), match case / whole word / path / regex.
  * The real **Explorer context menu** on results (Open with, Send to, 7-Zip, Cut/Copy,
    Properties…), with Open path, Search in this folder and the copy commands added.
  * **Drag results** into Explorer, an email, an editor or any other program.
  * **F2** renames in place; **Delete** sends to the Recycle Bin (Shift+Delete deletes).
  * **Bookmarks** (search text plus options, filter and sort) and **recent searches**.
  * Copy path, export to TXT/CSV (the CSV includes the date columns).
  * Tray icon, global hotkey, start with Windows, per-monitor DPI aware.
* **Everything-style search syntax**:
  * Operators: AND (space), OR (`|`), NOT (`!`), `< >` grouping, `"phrases"`, wildcards.
  * Modifiers: `case:`, `path:`, `ww:`, `regex:`, `file:`, `folder:`, `wfn:`.
  * Functions: `ext:`, `size:`, `dm:`, `parent:`, `attrib:`, `len:`, `depth:`, `startwith:`,
    `endwith:`, `root:`, `empty:`, `child:`, `childcount:`, `childfilecount:`,
    `childfoldercount:`, `content:`.
  * Macros: `audio:`, `video:`, `pic:`, `doc:`, `zip:`, `exe:`.
  * Whole-result functions: `dupe:`, `sizedupe:`, `count:`.
* **Built for stability**:
  * Each volume and share is indexed by its own supervised thread, restarted if it fails.
  * Network errors are retried with backoff.
  * Every blocking wait has a timeout.
  * The index file is checksummed, structurally validated and replaced atomically.
  * The HTTP server uses a bounded worker pool with timeouts. Its threads start when
    connections need them and end when idle, and cached results unused for 5 minutes are
    dropped.

## Installing, updating and removing

* **Install:** run `Anything-Setup-<version>.exe` (one administrator prompt). It
  installs for all users in `C:\Program Files\Anything` and offers: Start menu and
  desktop shortcuts, starting at sign-in, and the background service (recommended: NTFS drives
  are then indexed instantly without administrator prompts). It adds an entry to *Settings →
  Apps → Installed apps*. For unattended installs: `Anything-Setup.exe /S`
  (options `--no-service --no-autostart --no-start-menu --desktop --no-launch`). A silent
  setup doesn't replace a newer installed version unless given `--allow-downgrade`.
* **Update:** run a newer setup, or use *Help → Check for updates* (see below). Setup closes
  copies running from the program folder, replaces the files, restarts the service, starts the
  app again and keeps your options. Settings and indexes are never touched.
* **Remove:** *Installed apps → Anything → Uninstall* (or
  `Anything.exe --uninstall [--quiet]`). It removes the program, the service, the
  shortcuts and the start-at-sign-in entry, and asks whether to delete your settings and
  indexes too.
* **Portable use:** `Anything.exe` and `any.exe` also run without installing.
* **Updates:** releases built by the GitHub workflow check their GitHub releases page; other
  builds need `update_url=` (in `[general]`) set to the address of the `latest.json` that
  `scripts\release.ps1` writes for each release. *Help → Check for updates* then offers newer
  versions, and a daily check shows a hint in the status bar. An update is only installed if it
  came over HTTPS, its SHA-256 matches, and (when your copy is signed) it is signed by the same
  publisher: the certificate's whole subject (name, organization, place, country) must match,
  and no certificate in its chain may be revoked. A broken signature is always refused, and
  setup refuses to run unless it is the newer version that was announced.
  `any update <url> --download <dir>` runs the same checks without installing.
* **Windows versions:** Windows 10 and 11 (64-bit), Windows Server 2016 and later. Nothing else
  is needed: the C runtime is built in (earlier builds needed `VCRUNTIME140.dll`, which a clean
  Windows doesn't have, and didn't start there). Tested on Windows 11 24H2 (a clean Windows
  Sandbox) and build 26300.

## Running

1. Run `Anything.exe`. Reading the MFT and USN journal (the fast path) needs
   administrator rights. There are two ways to get them:
   * **Recommended:** the service, installed by Setup or with *Tools → Options → Install
     service* (one administrator prompt). From then on the app starts as a normal user with no
     prompt, and NTFS drives are read through the service.
   * Without the service, the app asks for administrator rights at each start
     (`elevate_on_start=1`). If you decline, local drives are indexed by walking folders
     instead (slower, and rescanned at each start).
2. When elevated, files are opened through Explorer, so documents don't inherit admin rights.
   (With the service the app isn't elevated, so dragging to Explorer and mapped drive letters
   work normally.)
3. Add network shares or extra folders in *Index → Folders and network shares…*. If you enter
   a bare server name (`\\nas`), it's expanded into all of that server's disk shares (admin
   shares like `C$` are skipped).
4. To enable the web server, use *Tools → HTTP server…*.

Settings and the index live in `%LOCALAPPDATA%\Anything` (`Anything.ini`,
`index.db`, `Anything.log`). Put an empty `portable.txt` next to the exe to keep them
next to the exe instead, or pass `--data-dir <folder>`. (Before 0.1 the program was called
Better Everything: the first start copies settings and index from
`%LOCALAPPDATA%\BetterEverything`, or from `BetterEverything.ini` in a portable folder.)

There is one running instance per data folder. Starting it again just shows the existing window.
Copies with different data folders run side by side, like Everything's `-instance`.

**Network shares and elevation:** an elevated process doesn't see drive letters mapped by
your normal session. Add shares by UNC path (`\\server\share`), not by drive letter.

### Keyboard

| Key | Action |
|---|---|
| Enter / double-click | open |
| Ctrl+Shift+C | copy full path(s) |
| Ctrl+F / Ctrl+E | focus the search box |
| ↓ | from the search box, move to the results |
| Ctrl+I / Ctrl+B / Ctrl+U / Ctrl+R | match case / whole word / path / regex |
| F2 | rename the selected file in place |
| Delete / Shift+Delete | Recycle Bin / delete permanently (Windows confirms) |
| Ctrl+D | add the current search to the bookmarks |
| right-click / drag | Explorer context menu / drag files to another program |
| F5 | refresh |
| Esc | clear the search, or hide the window |
| Ctrl+S | export results |
| Ctrl+Q | exit |

## Search syntax

```
foo bar              both words (AND)          foo | bar         either (OR)
!foo                 not containing foo        <a | b> c         grouping
"a b"                phrase with spaces        *.mp3   a?c       wildcards (whole name)
dir\name             a term with \ matches against the full path

case: nocase: path: nopath: ww: regex: file: folder: wfn:      modifiers (prefix a term or <group>)

ext:jpg;png          size:>10mb  size:1kb..1mb  size:empty|tiny|small|medium|large|huge|gigantic
dm:today  dm:yesterday  dm:thisweek  dm:lastmonth  dm:2024  dm:2024-05..2024-06  dm:last3days
dc:<value>  da:<value>   date created / date accessed, same values as dm: (dc:thisweek, da:>2024-06)
parent:C:\path       direct children           attrib:H  attrib:RS  attrib:!H
len:>100  depth:<3  startwith:abc  endwith:xyz  root:  empty:
child:readme         folders that contain a matching file or folder (wildcards work: child:*.sln)
childcount:>100  childfilecount:0  childfoldercount:<3
content:text         files containing the text (UTF-8/ANSI and UTF-16); slow, so combine it with
                     other terms (ext:log content:error). Not available over HTTP.

audio: video: pic: doc: zip: exe:    macros (extension lists): pic:holiday = pictures matching "holiday"
dupe:                results whose name occurs more than once (dupe: ext:mp3)
sizedupe:            files whose size occurs more than once, grouped by size
count:100            only the first 100 results
```

`content:` skips cloud placeholders and offline files instead of downloading them, and a
content search isn't re-run automatically on every index change.

## HTTP server and JSON API

When enabled (default port 8080), browse to `http://<host>:8080/`. The web page searches as you
type. Only paths that exist in the index are served.

* **Columns:** Name, Path, Size, Date Modified, Date Created and Date Accessed; click a header
  to sort. The two extra date columns are hidden on narrow screens and when they aren't indexed.
* **Opening files:** clicking a file opens it in the same tab. The browser displays what it
  can and downloads the rest:
  * Displayed: images, video (mp4/mov/webm/mkv…), audio and recordings (mp3/m4a/wav/ogg/flac…),
    PDF, text and source files, and HTML with scripts disabled.
  * Files with unknown extensions are checked: if they contain text, they're shown as text, with
    the encoding detected (UTF-8, UTF-16, or legacy code pages such as Windows-1255).
  * Everything else (exe, zip, Office documents…) downloads without leaving the page.
  * Opening and downloading files can be turned off.
* **Browsing folders:** every folder is its own page (`/C:/Users/`). Back and Forward work as on
  any website and return you to the same scroll position. Folder pages list subfolders first,
  show a `..` row, and have a breadcrumb. Typing in the search box filters inside the folder.
* **Security:**
  * The server only answers requests addressed to an IP address, `localhost`, this computer's
    names, or names listed in `hosts=`. That stops other websites from reading it through
    their own domain name ("DNS rebinding"); no cross-site reads are allowed either.
  * Five wrong passwords in a row lock that address out, with growing waits.
  * Searches are limited (nesting depth, number of terms, 15 s of work), slow or idle
    connections are closed, and one address can hold at most 8 connections, so a single
    client can't crash or block the server.
  * Only files that are in the index are served, and only if the path still leads to that
    file (not through a link created since).
  * The password travels in plain text (HTTP Basic): use it only on networks you trust.

### Customizing the web page

This works like Everything's HTTP server options:

* **Home folder:** files in it are served at `/<name>` and take precedence over the built-in ones.
  When no folder is configured, `<data folder>\HTTP Server` is used if it exists, as in
  Everything. You can override these files:
  * `main.css`: extra styles loaded after the built-in ones. The page uses CSS variables, so
    `:root { --accent: green }` recolours everything.
  * `main.js`: extra script loaded at the end of every page.
  * `header.html` / `footer.html`: HTML inserted at the top or bottom of every page.
  * `favicon.ico`, logos, images, fonts, and extra pages of your own.
* **Default page:** a page in the home folder served at `/` instead of the built-in page.
  Pages can use these placeholders: `{{TITLE}}`, `{{HOST}}`, `<!--INIT-->`, `<!--HEADER-->`
  and `<!--FOOTER-->`.
* **Page title:** shown in the browser tab and the page header.

*Tools → HTTP server… → Create starter files* writes commented examples of all of these into the
home folder, plus `default-page-template.html` (a copy of the built-in page) to start a full
custom page from. Changes apply on the next browser refresh, with no restart needed.

The JSON API is compatible with Everything's:

```
GET /?search=<query>&json=1&offset=0&count=100
     &sort=name|path|size|date_modified|date_created|date_accessed|extension
     &ascending=1&case=0&wholeword=0&path=0&regex=0
GET /api/search?...     (same parameters, always JSON; add folders_first=1 to list folders first)
GET /api/status         {"entries":..., "generation":..., "status":"...", "date_created":true, "date_accessed":true}
```

Short parameter names (`s`/`q`, `o`, `c`, `j`, `i`, `w`, `p`, `r`, `a`) also work, and so do
`dc`/`da` for the sort. Each result contains `type`, `name`, `path`, `size`, `date_modified`,
`date_created` and `date_accessed` (FILETIME values; the last two only while indexed; 0 =
unknown) and a download `url`.

## Command line (`any.exe`)

```
any search <query> [-n N] [--sort name|path|size|dm|dc|da|ext] [--desc] [--case] [--ww] [--path] [--regex] [--count] [--db FILE]
any serve [--data-dir DIR] [--no-index]         run the indexer and the HTTP server without a window (e.g. on
                                                a server); --no-index serves the saved index as it is
any remote <http://host:port> <query> [-n N]    query an Anything or Everything HTTP server
any shares \\server                             list a server's indexable disk shares
any stats [--detail] [--db FILE]                what the index holds and what it costs in memory
any verify [-n N] [--db FILE]                   compare a random sample of the index with the disk
any service-status                              is the service installed, running, up to date?
any service-test <drive letter> [--pipe NAME]   exercise the running service (handshake, journal, records, MFT)
any shell-menu <path>...                        list the Explorer context menu the window shows (diagnostic)
any update <latest.json URL> [--download DIR]   check an update (and its download) without installing it
```

Developer tools:

```
any index <folder>... [--ntfs C] [--threads N] [--rescan full|quick] [--db FILE]        build an index file
any bench [<query>...] [--iters N] [--all-sorts | --sort KEY] [--compact] [--db FILE]   time searches
any compact --out FILE [--db FILE]              write a copy of an index with repeated names shared
any procmem [<query>...] [--compact] [--wait SECS] [--db FILE]   process memory at each stage of a session
any dbbench <operation>... [--iters N] [--db FILE]               time the index's own operations
any ntfs-bench gen|run|...                      NTFS indexing of a synthetic volume (it prints its own usage)
```

`any search` reads the saved index file directly. Without `--db`, it uses the GUI's index.
`any bench` searches the file as it was saved; the app shares repeated names when it loads
an index saved without that (`--compact` does the same for the benchmark).

## Configuration (`Anything.ini`)

Everything after `=` is the value (paths and passwords are taken as written), so comments go
on their own line, starting with `;`. The file may be edited while the program runs: it picks
the change up within a couple of seconds.

```ini
[general]
; index local NTFS drives
index_ntfs=1
index_removable=0
elevate_on_start=1
rescan_folders_on_start=1
save_interval_minutes=10
; most parallel requests per network share (auto-tuned up to this)
network_threads=64
; catch up after startup/overflow by re-reading only changed folders
quick_rescans=1
local_threads=8
; latest.json published with each release (empty = no update checks)
update_url=
; daily automatic check when update_url is set
check_updates=1
; date created / date accessed columns (4 bytes per entry each; date accessed is off by default)
index_date_created=1
index_date_accessed=0
close_to_tray=1
; file icons in the result list (View > Show icons)
show_icons=0
hotkey=Ctrl+Alt+F

[folders]
; folder=<path>|<monitor 0/1>|<rescan every N minutes, 0 = never>|<daily rescan HH:MM, empty = none>
folder=\\nas\media|1|0|03:00
folder=D:\Archive|1|0|

[exclude]
; a full path, or a folder name (wildcards allowed) excluded everywhere
path=C:\Windows\WinSxS
path=node_modules
; file names, wildcards separated by ;
files=*.tmp;~$*
hidden=0
system=0

[bookmarks]
; bookmark=<name><TAB><search><TAB><flags c w p r d><TAB><filter><TAB><sort>
bookmark=Big videos	video: size:>1gb	d	0	size

[history]
keep=1
search=report final

[http]
enabled=0
; comma-separated list
bind=0.0.0.0
port=8080
username=
password=
allow_download=1
; other names the page is reached by (comma-separated, * = any)
hosts=
; web page home folder (empty = <data folder>\HTTP Server if it exists)
home=
; e.g. index.html inside the home folder (empty = built-in page)
default_page=
title=Anything
```

## Building

Requires a Rust toolchain for `x86_64-pc-windows-msvc` and the MSVC build tools (and the
Windows SDK's `signtool` for signing).

```
powershell -ExecutionPolicy Bypass -File scripts\test.ps1      # formatting, build, unit tests, clippy
powershell -ExecutionPolicy Bypass -File scripts\release.ps1 [-BaseUrl https://host/folder/] [-UpdateUrl https://host/folder/latest.json]
powershell -ExecutionPolicy Bypass -File scripts\notices.ps1   # after changing dependencies
```

`release.ps1` runs the tests, builds, signs (if configured), builds
`Anything-Setup-<version>.exe` and the portable zip and, with `-BaseUrl`, writes `latest.json`
for the updater. `-UpdateUrl` builds that address into the programs as their default
`update_url`. Everything lands in `dist\`. The Rust version is pinned in `rust-toolchain.toml`,
and `cargo fmt` formats the code as `rustfmt.toml` says (`test.ps1` checks it).

**Releases on GitHub:** `.github/workflows/release.yml` does all of this when a version tag is
pushed and attaches the setup, the portable zip and `latest.json` to a GitHub release:

```
git tag v0.2.0            # the version in Cargo.toml
git push origin v0.2.0
```

Its builds check `https://github.com/<owner>/<repo>/releases/latest/download/latest.json`
for updates, so publishing a release offers it to everyone. Tags like `v0.2.0-rc.1` become
pre-releases, which the update check ignores. For signed releases, add the certificate as the
repository secrets `SIGN_PFX_BASE64` and `SIGN_PFX_PASSWORD` (see the top of the workflow).

`THIRD-PARTY-NOTICES.txt` lists the libraries built into the programs with their licenses;
Setup installs it and the portable zip includes it, next to the program's own license
(`LICENSE.txt`). `scripts\notices.ps1` regenerates it, and `test.ps1` fails if it is out of date.

**Code signing:** unsigned programs get SmartScreen warnings ("Windows protected your PC") and
are more likely to be flagged by antivirus, especially one that reads raw disks and installs a
service. Signing needs a code-signing certificate from a certificate authority; the cheapest
current option is Azure Trusted Signing (a monthly subscription, identity verification
required). Configure it once in `signing.env` next to `Cargo.toml` (never committed; see the top
of `release.ps1`): a certificate thumbprint, a `.pfx` file, or Azure Trusted Signing. The
program files are signed before they go into the setup, then the setup itself, all with a
timestamp so signatures stay valid after the certificate expires.

The scripts put build output in `%USERPROFILE%\.cache\anything_target` (unless
`CARGO_TARGET_DIR` says otherwise), because a build folder inside a synced folder such as
OneDrive gets uploaded constantly.

## Very large network shares

Over SMB every folder costs round trips to the server (open, list, confirm the end), so on a
share with hundreds of thousands of folders, latency and the number of folders decide the
time, not the number of files. What Anything does about it:

* **Many requests in flight, auto-tuned.** Folders are listed in parallel. On network shares
  the number of parallel requests starts at 32 and keeps growing while throughput improves
  (up to *Options → Most parallel requests per network share*, default 64, max 128), and
  steps back when it doesn't. With 30 ms of simulated latency, a 10,000-folder tree took
  13.8 s instead of 29 s with the old fixed 32.
* **Quick catch-up instead of full rescans.** Adding, deleting or renaming anything in a folder
  changes that folder's modification time. After a gap in monitoring (at startup, after a
  change-buffer overflow, when monitoring restarts), a quick check asks every known folder for
  its time with one cheap request and re-reads only the folders that changed. In a test with
  10,000 folders and 10 ms of simulated latency it found every change (added, deleted and
  renamed items) in 3.3 s, against 6.9 s for a full scan, re-reading 5 folders. On long scans
  the gain approaches 3x (one round trip per unchanged folder instead of three or four).
  Files edited in place don't change their folder's time: live monitoring catches those while
  running, and the nightly full rescan catches what happened while the PC was off. Turn
  *Options → Quick catch-up* off to always do full rescans.
* **Folder times taken from the folder itself.** The time a parent's listing shows for a
  subfolder is a copy that NTFS updates lazily (it can lag until the folder is opened), so
  folder times are read from the folder's own handle when it's listed. That makes quick checks
  reliable, and folders' Date Modified accurate.
* **Monitoring that keeps up with bursts.** Change notifications are read on their own thread,
  so the next request is always waiting at the server while earlier changes are applied, and
  the changed paths are checked in parallel. (Between two requests an SMB server keeps only
  64 KB of changes; a reader that stops to process loses changes and forces a catch-up.) In a
  test creating 30,000 files at once in a watched share, the index showed all of them 0.3 s
  after the last one was created, with no overflow. The previous version overflowed and
  showed 14,000 of them two minutes later.
* **Retries instead of holes.** Folders that fail with network errors during a scan are
  retried in rounds (after 5 s, 15 s, 30 s … up to 4 minutes), and while the share itself is
  unreachable the scan waits for it, up to 30 minutes. A first scan with folders still
  unreadable stays incomplete and continues with them 10 minutes later. With 40% of listings
  failing (simulated), every entry of the test tree was still indexed.
* **Resumable first scans.** Folders completely listed by the first scan of a share are marked
  in the saved index (every 10 minutes and at exit), so a first scan interrupted by a reboot
  continues where it was instead of starting over.
* **One watch per top-level folder.** Each top-level folder of a share has its own change
  watch (all served by one thread), plus one for the share's own files. When a burst
  overflows a watch, only that folder gets a quick check, not the whole share; the share has
  64 KB of change buffer per folder instead of 64 KB in all. Folders are added, renamed and
  dropped as they appear; shares with more than 1,024 top-level folders keep one watch. In a
  test that dropped 30% of all change batches (simulated), the index still matched the disk
  exactly, and only the affected folders were re-checked.
* **Big folders, big buffers.** Listing requests start at 64 KB and grow to 1 MB when a folder
  fills them, so a folder with a million files takes about 4x fewer round trips while the many
  small folders don't hold large buffers.

The best option for a really huge share is still not to scan it over the network at all: run
`any serve` on the file server (where it reads the drive's MFT in seconds and follows its
change journal) and search it from anywhere through its web page or `any remote`.

To try the latency handling without a slow network, set `ANY_SIM_NET=<ms per round
trip>[,<failures per thousand>]` before starting `any` or the app: every folder open, listing
request and attribute query then waits that long, and that share of listings fails.

## The service

Like the Everything Service, `Anything.exe --service` runs as a Windows service under
LocalSystem and does only the part that needs administrator rights: it reads NTFS metadata
(the MFT and the USN journal) and streams it to the app over a local named pipe. The app,
running as a normal user, builds and searches the index itself, as before.

* **Install / update / remove** in *Tools → Options*. The installer copies the program to
  `%ProgramFiles%\Anything` (writable only by administrators) and registers the service
  from there, so nobody without admin rights can replace the binary that runs as SYSTEM. It
  starts automatically with Windows and restarts itself if it ever fails. Its log is
  `service.log` in the program folder.
* **What it will do for a client is narrow**: only local fixed/removable NTFS volumes, only
  metadata (names, sizes, dates, attributes, parent links, change records), never file contents.
  The pipe rejects remote clients and admits only SYSTEM, administrators and interactively
  logged-on users, who can't create instances of the pipe themselves. The app checks that the
  pipe is served by the process Windows runs as the Anything service before trusting
  it, and both sides use timeouts, so neither can hang the other. One logon session can hold
  at most 12 connections (32 in all), at most two full MFT reads run at once, and the change
  journal is only created where none exists, never resized.
* As with the Everything Service, any user logged on to the PC can list the names of all files
  on its NTFS drives through it, including files in folders they can't open. Don't install it
  on a PC whose users must not see each other's file names.
* If the service is installed but stopped, the app falls back to walking folders (or
  elevation, if enabled) and switches back to the MFT when the service returns.
* When the app is updated, *Tools → Options* shows **Update service** until the installed copy
  matches the new build.

## How it works

* **Index (`src/db`)**: struct-of-arrays.
  * One UTF-8 name arena; a u32 name offset, u32 parent, u64 size+flags and u32 mtime per entry
    (plus u32 date created / accessed when those columns are on). Each distinct name is
    stored once: identical names are neighbours in name order, so compaction shares them.
  * A list of all ids presorted by case-insensitive name, so results come out sorted by name
    for free.
  * About 24 bytes per entry plus the (shared) names. NTFS volumes add an MFT-record → id
    table kept in pages (stretches of free records take no memory) and a hard-link table
    that stores the common single extra name inline and the rest in one shared list.
  * Changes are batched and merged into the sorted list. Compaction renumbers ids in name
    order, so scans are sequential in memory.
* **Search (`src/search`)**:
  * The query is compiled to a predicate tree. Cheap predicates (size, date, extension) are
    evaluated before substring and regex predicates.
  * The presorted list is scanned in parallel chunks with SIMD substring search (memchr).
  * A name stored once is tested once: an entry that shares the previous entry's name
    reuses its answer.
  * Path terms keep two bits per folder (does its path contain the term; does it end with
    the term's leading part) instead of building millions of full paths.
  * Other sort orders are a stable radix sort on integer keys.
* **NTFS (`src/index/ntfs.rs`, `usn.rs`, `access.rs`)**: parallel raw MFT read and parse,
  directly when elevated or through the service (`src/service.rs`), which sends the parsed
  table in chunks as it reads it; the index is built from the chunks as they arrive, so the
  table is never held whole. Journal changes are gathered for 100 ms and applied as one
  batch; a large batch is applied in parts while a search waits. Live changes are reconciled
  by re-reading each changed MFT record, which handles renames, moves, hard links and reused
  records uniformly. When a folder enters the indexed tree without being created (unhidden,
  renamed out of an excluded name, moved out of an excluded folder), its contents aren't in the
  journal, so the MFT is re-read (at most once a minute).
* **Folders and SMB (`src/index/walk.rs`, `watch.rs`)**: the work-stealing parallel scanner
  streams results into the index per directory buffer, and a mark/sweep diff handles rescans.
  Scans run in three modes (full, quick, resume); failed folders go to retry rounds; an
  auto-tuner gates how many workers are active.
* **Persistence (`src/db/persist.rs`)**: raw little-endian arrays, a 64-bit checksum and
  validation, written to a temp file and atomically renamed.

## Differences from Everything / not implemented

* ReFS and FAT/exFAT drives are indexed by folder walking (add them as folders). Everything
  reads the ReFS USN journal.
* There's no ETP/FTP server (to search another PC, use its HTTP server, `any remote`, or run
  `any serve` on a file server), no run history, and no Everything SDK/IPC for third-party
  launchers.
* **Date accessed** is as of the last time the entry was indexed or changed. Windows doesn't
  report pure access-time updates (no USN record or change notification), and on most large
  volumes it doesn't record them at all, so treat that column as approximate, as in
  Everything.
* `content:` reads files at search time (like Everything 1.4); there's no content index.
* The index file is somewhat larger on disk than Everything's (raw arrays: 79 MB with the date
  created column, vs 63 MB for 1.5 M entries). That's the trade-off for loading in ~80 ms.
* Folder and share indexing compares names case-insensitively, like Windows. On a
  case-sensitive share (some Samba setups), two files whose names differ only in case show up
  as one entry.

## License

Anything is released under the MIT license: see [LICENSE](LICENSE). The libraries built into
the programs keep their own licenses, listed in `THIRD-PARTY-NOTICES.txt`.
