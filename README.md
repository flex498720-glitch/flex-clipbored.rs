# FLEX Clipboard

A local-only Windows clipboard manager written in Rust with `eframe`/`egui`.
No server, cloud, account, or network synchronization.

## Features

- Background tray host with automatic text clipboard capture (pause/resume from tray or UI)
- Search, type badges, pinned clips, copy back to clipboard, open links
- Delete individual clips by stable UUID (deleting one of two identical clips keeps the other)
- Configurable `max_entries` and `retention_days`; pinned clips are kept automatically
- "Clear all" keeps pinned clips; "Export to .txt" is an explicit user action

## Storage

All history is stored internally in a single SQLite database:

```
%USERPROFILE%\.flex-clipboard\history.db
```

- WAL journaling, `synchronous=FULL`, `BEGIN IMMEDIATE` transactions, `busy_timeout`
- Stable UUID v4 entry IDs, monotonic `seq` ordering, version counters for cross-process sync
- **One-time migration** from legacy `history.jsonl` / `pins.json` / `settings.json` / `ignore.txt`:
  - Every original byte is preserved verbatim in the `legacy_backup` table
  - Malformed lines are counted and preserved, never silently discarded
  - Counts and SQLite integrity are verified before commit; readable JSON files are removed only after a verified commit
  - Idempotent: repeated launches do not re-import or duplicate records
- `diag.log` contains CPU/tick diagnostics only — never clipboard text

> Close any running older version before the first launch so migration sees a stable set of legacy files.

## Build (Windows)

The project is configured for the GNU Rust toolchain (`x86_64-pc-windows-gnu`) in `.cargo/config.toml`:

```powershell
cargo +stable-x86_64-pc-windows-gnu test
cargo +stable-x86_64-pc-windows-gnu build --release
```

Output: `target\x86_64-pc-windows-gnu\release\flex-clipboard-ui.exe`.

Icon assets are stored under `assets/` as gzip-compressed base64 text (`*.gz.b64`) so the repository stays self-contained and text-only; `build.rs` restores them into `OUT_DIR` and generates the embedded icon constants automatically.

## Known limitations

- Windows 10/11 only (tray icon and clipboard monitoring use Win32 APIs)
- The database is not encrypted at rest; the Settings UI still offers "Open data folder" and "Export to .txt"
- No automatic backup/restore for `history.db` yet (legacy data is preserved in `legacy_backup` after migration)
- Release binaries are unsigned, so Windows SmartScreen may show a warning on first run

## License

MIT — see [LICENSE](LICENSE). Bundled SQLite is in the public domain.
