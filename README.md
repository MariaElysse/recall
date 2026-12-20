# recall

`recall` is a local-first, agent-friendly memory store. It keeps structured records and directed labeled relations in a single SQLite database, uses SQLite FTS5 for full-text search, and exports portable JSON or Markdown. No server is required.

## Build and install

```sh
cargo install --path .
# or: cargo build --release
```

The database defaults to `./recall.db`. Set `RECALL_DB=/path/to/memory.db` or pass `--db /path/to/memory.db` to any command. IDs are printed on creation; most machine-oriented results are JSON on stdout, and errors go to stderr with a non-zero exit status.

## Examples

```sh
recall add --kind project --title 'Indexer design' --body 'Use SQLite FTS5.' --tags rust,search
recall add --kind note --title 'Standup' --body 'Blocked on the proxy.' --date 2026-12-19T09:30:00Z
recall add --kind task --title 'Fix indexer' --key task-42 --body 'Rebuild the FTS index nightly.'
recall search 'SQLite FTS5'
recall search 'rust AND'          # not valid FTS5; retried as a literal phrase
recall query 'kind=project'
recall query 'kind=task' --sort updated_at:desc --limit 20
recall query 'kind=task' --offset 200 --limit 20
recall query 'kind=task' --count-only
recall query 'event_at>=2026-01-01' --sort event_at:asc
recall get 1
recall update 1 --title 'Search index design' --body 'SQLite FTS5, maintained locally.' --date 2026-12-18T12:00:00Z
recall history 1
recall link 1 2 --label motivates
recall related 1
cat records.jsonl | recall import
recall import --file records.jsonl
recall reindex
recall export --format markdown --output memory.md
recall export --format json
```

## Records

Every record has `id`, `kind`, `title`, `body`, `tags`, `created_at`/`updated_at` (when the record was written), and optionally:

- `event_at`: when the recorded event actually happened, set with `add --date` / `update --date` (ISO 8601 recommended). Recording time and event time are stored separately, so notes about past or out-of-order events stay accurate.
- `key`: an optional idempotency key with a partial unique index. Adding a record whose `key` already exists returns the **existing id** instead of inserting a duplicate, so `add` and `import` are safe to retry.

`--body` and `--file` accept text; JSON text can be stored as-is when the record's content is naturally structured. The body remains readily editable through `update`.

## Commands

- `add`: create a record with required `--kind`, `--title`, and either `--body` or `--file`; optional comma-separated `--tags`, `--date` (event time), and `--key` (idempotency).
- `get` / `update` / `delete`: retrieve, edit, or remove records by integer ID. `update` also accepts `--date`. Updates and deletes are audited (below).
- `search`: FTS5 full-text search over title, kind, body, and tags. FTS5 query syntax is supported; a query that does not parse as FTS5 is automatically retried as a quoted literal phrase, so stray operators or quotes still find matches.
- `query`: narrow filters using `kind=value`, `key=value`, `tag=value`, `title~phrase`, or `body~phrase`. Date ranges use the comparison operators on `event_at`: `event_at>=2026-01-01`, `event_at<=2026-06-30`, `event_at>…`, `event_at<…` (a bounded range is two expressions, or one side open-ended; records with no `event_at` never match). Because `event_at` is stored as text, ISO 8601 dates (zero-padded) compare correctly with these operators; other formats sort lexicographically and may not. Comparison is plain string comparison, so a date-only *lower* bound (`>=2026-03-15`) includes that day, but a date-only *upper* bound (`<=2026-03-15`) excludes that day's timestamps — to include a whole day, use `<` with the next day or a full timestamp. Options: `--limit` (default 100), `--offset N`, `--sort field[:asc|:desc]` (fields: `id`, `created_at`, `updated_at`, `title`, `kind`, `event_at`; default `id` ascending), and `--count-only` to print just the number of matching records (limit/offset ignored).
- `link` / `related`: create and inspect directed, labeled links. Deleting a record removes its links.
- `history <id>`: the append-only audit log for a record. Every `update` and `delete` writes a row (`memory_id`, `action`, `old_snapshot` JSON, `ts`) in the same transaction as the change, so the log can never diverge from the data. Snapshots of deleted records remain readable by id; the history table has no foreign key for this reason.
- `import`: read JSONL — one `{kind,title,body,tags,date,key}` object per line — from stdin or `--file`. `kind` and `title` are required; `body` defaults to empty; `tags` accepts an array or a comma-separated string; `date` maps to `event_at`; `key` maps to the idempotency key. Rows whose `key` already exists (in the database or earlier in the same file) are skipped and counted; the run prints `{"inserted":n,"skipped_duplicate_key":m}`. The import is one transaction: a malformed line aborts the whole import with the line number and commits nothing, so a corrected re-run cannot duplicate unkeyed rows.
- `export`: output JSON (default) or Markdown (`markdown`/`md`), to stdout or `--output`. JSON contains `memories` (all fields, including `event_at` and `key`) and `links` arrays. Markdown renders `event_at` as **Event date:** when present.
- `reindex`: rebuild the FTS index from the `memories` table (`INSERT INTO memory_fts(memory_fts) VALUES('rebuild')`). Use it for corruption recovery or after the index and table drift apart.

## Concurrency

The database runs in WAL journal mode with a 5-second busy timeout:

- Any number of readers can query while a write is in progress; readers never block writers.
- One writer at a time. A second writer waits up to 5 s for the lock, then fails with a busy error.
- Keyed `add` is atomic: concurrent adds with the same key serialize in an `IMMEDIATE` transaction, and both callers receive the same id — no duplicate rows, no lost updates.
- `update`/`delete` write their history row and their mutation in one transaction.
- `import` commits as a single transaction.

These guarantees hold for multiple processes on one host sharing the database file (SQLite file locking). Do not place the database on a network filesystem.

## Notes

SQLite uses foreign keys and cascading deletion. Databases created by older versions are migrated in place on open: the `event_at` and `key` columns, the partial unique key index, and the history table are added without touching existing rows. If FTS5 reports corruption, `recall reindex` rebuilds the index from the records. The DB is a self-contained file that can be backed up with ordinary file-copy tools when the database is not being written. Build dependencies are fetched from crates.io; runtime storage has no external service dependency.