# ADR 0021: Offline backup and validated restore

- Status: Accepted
- Date: 2026-12-30
- Scope: SQLite backup, `keel restore`, offline operation

## Context

ADR 0001 makes `keel serve` the single live SQLite writer. Operators still need a usable backup and a recovery path when a migration, a bad change, or an accident damages live state. Restoring a file under a running daemon would race the writer and could leave WAL sidecars or a partially copied database. `keel doctor` already owned read-only health checks, and restore had to be the one explicit exception.

## Decision

- `keel doctor` and database open/startup call `backup_if_stale` (`src/doctor.rs`). When `keel.db.bak` beside the live DB is missing or older than one day, Keel uses the SQLite backup API into `keel.db.bak.tmp`, sets mode `0600`, fsyncs the file, removes stale `-wal`/`-shm` sidecars for the backup, and atomically renames the temp file into place. A failed copy removes the temp file and leaves the previous backup (including an old one) untouched. Backups never go under `agent-artifacts`.
- `keel restore [--from PATH] --yes` is the offline exception to the daemon-owns-SQLite rule. It requires `--yes`, refuses while the daemon lock is held (telling the operator to stop `keel.service`), and refuses a source that is the live database.
- Restore copies the source and any WAL/SHM sidecars into a private mode-`0700` scratch directory, validates `quick_check`, rejects a schema newer than this binary, requires the `items` table, and migrates an older compatible schema in the staged copy. It then moves the current `keel.db` plus `-wal`/`-shm` aside as `keel.db.pre-restore-<timestamp>*`, renames the staged DB into place, fsyncs the directory, and rolls the previous files back on failure. Rollback failures are reported with the path of the saved files.
- Generated HTML and hosted artifacts are not part of the SQLite restore. Run `keel doctor` after a restore; artifact checks report mismatches separately (ADR 0017).

## Consequences

- Normal operation never needs the daemon stopped for backups, and a failed backup cannot masquerade as a fresh one.
- Recovery is explicit and offline; the old live DB stays beside the new one for manual rollback.
- A restore can move an older schema forward through the normal migration path, while future-schema backups are refused rather than guessed at.
- Restoring SQLite does not restore generated docs or hosted artifacts; they remain as they were before the restore.

## References

- Commits/PRs: `3ca0ddb` (PR #66, backup restore with validation), `2f31464` (PR #69, WAL-safe staged restore and review fixes).
- Code: `src/doctor.rs` (`backup_if_stale`, `restore_from_backup`, `prepare_restore_stage`), `src/db.rs`, `src/cli.rs` (`restore_cmd`), `docs/usage.md`.
- Related: ADR 0001 (single writer), ADR 0017 (hosted artifacts).
