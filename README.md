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
recall add --kind decision --title 'Storage' --file decision.txt --tags architecture
recall search 'SQLite FTS5'
recall query 'kind=project'
recall query 'title~index'
recall get 1
recall update 1 --title 'Search index design' --body 'SQLite FTS5, maintained locally.'
recall link 1 2 --label motivates
recall related 1
recall export --format markdown --output memory.md
recall export --format json
```

`--body` and `--file` accept text; JSON text can be stored as-is when the record's content is naturally structured. The body remains readily editable through `update`, and the Markdown export renders records and links in human-readable form. JSON export contains `memories` and `links` arrays with IDs and timestamps.

## Commands

- `add`: create a record with required `--kind`, `--title`, and either `--body` or `--file`; optional comma-separated `--tags`.
- `get` / `update` / `delete`: retrieve, edit, or remove records by integer ID.
- `search`: FTS5 full-text search over title, kind, body, and tags. FTS5 query syntax is supported.
- `query`: narrow filters using `kind=value`, `tag=value`, `title~phrase`, or `body~phrase`.
- `link` / `related`: create and inspect directed, labeled links. Deleting a record removes its links.
- `export`: output JSON (default) or Markdown (`markdown`/`md`), to stdout or `--output`.

## Notes

SQLite uses foreign keys and cascading deletion. The DB is a self-contained file that can be backed up with ordinary file-copy tools when the database is not being written. Build dependencies are fetched from crates.io; runtime storage has no external service dependency.
