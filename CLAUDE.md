# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What this is

Anything is a Windows-only file-name search engine in Rust, modelled on voidtools Everything.
One library crate (`anything`, `src/lib.rs`) and three executables:

- `Anything.exe` (`src/main.rs`): the Win32 GUI. The same file is the SYSTEM service
  (`--service`) and the uninstaller (`--uninstall`).
- `any.exe` (`src/bin/any.rs`): CLI. Searches a saved index, runs the indexer and HTTP server
  without a window (`any serve`), and holds diagnostics and developer benchmarks. `any` with
  no arguments prints the list (`USAGE`).
- `Anything-Setup.exe` (`src/bin/setup.rs`): installer. Builds only with `--features setup` and
  `ANY_PAYLOAD_DIR` pointing at built executables, which it embeds.

`README.md` is the user documentation and is installed with the program. It is kept short on
purpose: update it when something users see changes, but leave details to the program (the
full command list is `USAGE` in `any.rs`; settings have their own dialogs). A unit test
(`config::tests::readme_example`) parses its `ini` example, so a README edit needs the tests too.

## Commands

```powershell
powershell -ExecutionPolicy Bypass -File scripts\test.ps1     # all checks; run before every commit
powershell -ExecutionPolicy Bypass -File scripts\release.ps1  # tests, build, signing, Setup and zip into dist\
powershell -ExecutionPolicy Bypass -File scripts\notices.ps1  # after changing dependencies

cargo test --release --lib <name>                             # one test, or a prefix such as db::tests
cargo test --release --lib <name> -- --ignored --nocapture    # benchmarks and tools kept as ignored tests
cargo fmt                                                     # style is in rustfmt.toml (200 columns)
```

- `test.ps1` runs `cargo fmt --check`, a release build, the notices check, the unit tests and
  clippy with `-D warnings` (also for Setup). Use `--release` for your own test runs too, so
  they share that build.
- The scripts build into `%USERPROFILE%\.cache\anything_target`, because the repository may
  sit in a synced folder. Set `CARGO_TARGET_DIR` to it for direct cargo calls. If `cargo` is
  not on PATH, it is in `%USERPROFILE%\.cargo\bin`.
- The toolchain is pinned in `rust-toolchain.toml`. A newer clippy can add warnings, which
  fail the checks.
- Speed and memory are the point of the project. Measure changes to `db`, `search` and
  `index` before and after: `any index`, `any bench`, `any dbbench`, `any procmem`,
  `any stats --detail`, and `any ntfs-bench` (a synthetic NTFS volume, no elevation needed).

## Architecture

Everything meets in `Shared` (`src/index/mod.rs`): the index behind an `RwLock<Db>`, the
settings, status texts and change listeners. Indexer threads write; the GUI, the HTTP server
and the saver read. `App` (`src/app.rs`) owns `Shared`, the `Indexer`, the HTTP server and the
saver thread, and applies settings changes (the ini file is re-read when edited).

- **Index (`src/db`)**: `Db` is struct-of-arrays and an entry's id is its position.
  - Names live in one arena, each distinct name once. `by_name` lists all ids in
    case-insensitive name order. `meta` is `size << 16 | flags` (`f::DIR`, `f::DELETED`, ...).
    `NONE` means no id.
  - Changes are batched and merged by `commit()`. Deleted entries stay as tombstones until
    `compact()`, which renumbers every id in name order.
  - `generation` rises on every commit, `epoch` when ids are renumbered. Code that keeps ids
    across a lock release must compare `epoch` or hold `no_compact`.
  - Per volume: `RecTable` (MFT record to id), `Links` (hard links), `ChildTable` (folder
    volumes). A volume built on its own is merged in with `absorb()`.
  - `persist.rs` is the file format. Raise `VERSION` when the layout changes; loading
    validates everything it reads.
- **Search (`src/search`)**: `query.rs` parses the Everything-style syntax into a tree.
  `engine.rs` scans `by_name` in parallel chunks, cheap tests first, so results come out in
  name order; other orders are radix sorts. A `stop` closure cancels a search.
- **Indexing (`src/index`)**: one supervised thread per volume or share.
  - NTFS: `ntfs.rs` reads and parses the raw MFT in parallel and `MftBuilder` builds the index
    as chunks arrive. `usn.rs` follows the change journal; a changed record is read again, not
    interpreted from the journal entry. `access.rs` picks direct access (elevated) or the service.
  - Folders and SMB shares: `walk.rs` (parallel scanner; full, quick and resume modes),
    `watch.rs` (`ReadDirectoryChangesW`), `exclude.rs`.
  - `health.rs` collects what each volume's task reports (scans, offline errors, how changes
    are followed, unreadable folders) for *Index → Health* and `/agent/health`. A new kind of
    problem should be reported there, not only logged.
- **Service (`src/service.rs`)**: runs as LocalSystem and streams parsed NTFS metadata over the
  pipe `\\.\pipe\Anything.Service`. The app and the installed service can be different
  builds: raise `PROTO` when the wire format changes. The pipe's access rules, client checks
  and limits are security boundaries.
- **HTTP (`src/http`)**: a hand-written server with a JSON API compatible with Everything's.
  The built-in page `index.html` is compiled in with `include_str!`: one file, no build step,
  nothing loaded from outside. It shows the indexed roots (`root:`), a folder (`folder=`) or a
  search (below a folder with `subfolders=1`, one type with `filter=`). A home folder's
  `main.css` overrides its class names and CSS variables: keep them when restyling. `agent.rs` is the
  plain-text API for AI agents (`/agent/*`) and the MCP endpoint (`POST /mcp`, the server's
  only POST); `json.rs` reads MCP requests. Keep agent answers short: they cost context.
  `zip.rs` sends a folder as one .zip, made while it is sent (stored, ZIP64, CRC on the way)
  from what the index lists; its size comes from the index first, and a folder over
  `zip_max_gb` is refused before anything is sent.
- **GUI (`src/gui`)**: raw Win32 through `windows-sys`, no framework. The result list is a
  virtual list view; dialogs are built from in-memory templates. `build.rs` writes the icon
  and manifest resource by hand (no `rc.exe`).
- **`install.rs`, `update.rs`**: install and uninstall, and the signed-update check.

## Things to know before changing anything

- **Tests never touch a running copy.** Use temporary folders, `--data-dir` and private pipe
  names, never the default data folder (`%LOCALAPPDATA%\Anything`). GUI code is tested with
  hidden windows. Anything that installs the program or the service belongs in Windows
  Sandbox, not on the development machine.
- **The web page is checked in a headless browser**, never in a window on the desktop: Edge
  or Chrome with `--headless=new`, its own `--user-data-dir` and `--remote-debugging-port`
  (screenshots, clicks and keys over the DevTools protocol), against `any serve --data-dir
  <temp folder>` on another port with a made-up folder tree.
- **Real NTFS access needs elevation** or the installed service. Unit tests and
  `any ntfs-bench` use synthetic MFT records (`src/index/ntfs/synth.rs`).
- **Line endings** are set in `.gitattributes`: LF everywhere except `scripts\*.ps1`,
  `README.md`, `LICENSE` and `THIRD-PARTY-NOTICES.txt`, which are CRLF. The notices check
  compares bytes, so don't edit those with tools that convert line endings (`sed -i` in Git
  Bash does).
- **Dependencies are few on purpose.** Adding one means running `scripts\notices.ps1`. A new
  Win32 API needs its `windows-sys` feature in `Cargo.toml`.
- **Simulation hooks**: `ANY_SIM_NET=<ms>[,<failures per thousand>]` slows down and fails
  folder listings (`walk.rs`); `ANY_SIM_LIST=<bytes>,restart,all` has the server refuse
  listing requests over that size, ones that restart a listing, or all of them (`ListCompat`
  in `walk.rs`); `ANY_SIM_WATCH_BUF` and `ANY_SIM_WATCH_LOSS` force change-watch overflows and
  losses (`watch.rs`).
- **Non-Windows SMB servers** (NAS, Samba) can refuse requests that Windows servers accept,
  with error 87. Listings fall back per share (`ListCompat`), and a refused folder watch gives
  way to one watch for the share. Test such changes with `ANY_SIM_LIST` against
  `\\localhost\C$\...`.
- **The old name is deliberate where it remains.** The program was called "Better Everything"
  before 0.1: `OLD_NAME` in `config.rs` copies settings from the old data folder, and index
  files still start with the `BEVDB` magic.
