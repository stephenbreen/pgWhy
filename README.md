# pgWhy

A desktop Postgres client for people who miss SSMS. You get a dense object explorer, a SQL
editor with query plans, a results grid you can edit, an activity and locks monitor, and
create/rename/drop/backup/restore for databases. Workflows refresh a database from a remote
one or from a backup file, then clean, mask and check the data before it is swapped in.

![pgWhy: the object tree, a query, scrolling a million rows, and dropping a database](docs/media/pgwhy-promo.gif)

There's a longer [30-second video](docs/media/pgwhy-promo.mp4) too.

Built with Tauri (Rust backend, React frontend). Runs on macOS, Windows and Linux.

## Features

**Connections.** Password auth, every libpq `sslmode`, and SSH tunnels with key or password
auth. `verify-full` still checks the real hostname when you connect through a tunnel.
Passwords live in your OS keychain. Each connection gets an environment tag (Local, Dev,
Staging or Production), and the tag colours its tree node, tabs and status bar. A connection
with no tag is treated as Production.

**Explorer.** Server, databases, schemas, then tables with their columns and types inline. The
details panel shows keys, indexes, sizes and stats. You can filter the tree (⇧⌘P / Ctrl+Shift+P)
or jump to any object (⌘P / Ctrl+P). Right-click a table to script it as SELECT, INSERT,
UPDATE, DELETE or CREATE. Drag the edge of the explorer or details pane to resize it, and
zoom the whole window with ⌘= / ⌘- / ⌘0 (Ctrl on Windows and Linux).

**Editor.** PostgreSQL highlighting and completion from the catalog. F5 or Ctrl+Enter runs the
selection, or everything if nothing is selected. Esc cancels. Errors are underlined where the
server reported them. Tabs autocommit. If you run `BEGIN`, the tab shows that a transaction is
open, and closing the tab or quitting asks whether to commit or roll back. Closing a tab with
unsaved text asks whether to save it. If a file changed on disk since you opened it, saving
asks before replacing it.

**Query plans and history.** Explain shows the plan for the selected statement as a tree, with
the slow nodes highlighted. Analyze runs the statement to get real timings, inside a
transaction that is rolled back, so an UPDATE or DELETE leaves the data as it was. Sequences,
notifications and anything a function does outside the database are not undone. If the tab
already has a transaction open, Analyze asks first, because the statement would then run inside
it. The History panel lists what you ran, per database if you like, and loads any entry back
into the editor. History is kept on your machine; passwords in `ALTER ROLE` and similar
statements are masked.

**Results.** Large results stream into the backend and scroll in a virtualized grid; a million
rows is fine. Drag a column's edge to resize it, or double-click the edge to fit the column to
its values. Click a header to select the column. You can copy as TSV or export to CSV or JSON.

**Editing rows.** Double-click a table to see its top rows, with server-side sorting (the
arrow in each header) and filtering. Tables with a primary key (or a unique, non-null key) can be edited. Changes stay
pending until you commit. You can preview the SQL first. The commit runs in one transaction and
fails if any statement doesn't touch exactly one row.

**Scripts.** A library of plain `.sql` files in a folder you choose, so you can keep it in git.
Create, rename, delete and edit scripts from the Scripts view. Recent scripts remember which
connection they last ran against. Creating a script never replaces an existing one without
asking, since workflows can link to scripts.

**Activity and locks.** Open the monitor from a connection to see its sessions, what each is
running and for how long, which sessions are blocked and by whom, and the locks held. You can
cancel a query or terminate a session; both ask first and check that the session is still the
one you were looking at.

**Backup and restore.** Back up a database, schema or table with `pg_dump`, in custom or
directory format, with schema, data or both. Restore into a new database, replace an existing
one, or restore on top of one. Every backup and restore shows up in History, and any backup
there can be restored with one click. Backups go to pgWhy's backup folder, which keeps the newest
few, unless you use **Save as…** to pick your own file, which pgWhy never removes. Custom format
is plain `pg_dump --format=custom`, the same thing pgAdmin's "Custom" option writes, so pgWhy can
restore a pgAdmin backup whatever the file is called.

## Destructive operations

Drop, rename and restore only work on connections tagged Local or Dev, and you have to type
the database name to confirm. The backend enforces both, not just the UI. Workflows can target
Staging and Production too, but every run against one, and every recovery action afterwards,
needs the database name typed, and "don't ask again" is never offered there. Each server has
one lock, so two of these operations can't run against it at the same time.

- **Drop and rename** disconnect other sessions first. If an application keeps reconnecting,
  pgWhy tells you which one. It won't roll back prepared transactions for you.
- **Drop** can take a backup first. That backup is kept for as long as the drop is in history.
- **Replace** never restores over the live database. It restores into
  `<name>_staging_<timestamp>`, checks the result, then swaps it in with two renames. If
  anything fails before the swap, your database is untouched. If the swap itself fails, pgWhy
  either renames everything back or leaves both copies and tells you which is which. History
  then offers "Complete swap" and "Roll back".
- **Restore on top** is for managed servers where your role can't create databases. It applies
  the archive over what's already there, and the dialog warns you before you start.

## Workflows

A workflow gets a copy of some data into a target database, changes it, checks it, and only
then puts it in place. Running one asks for confirmation once, showing the target, the source
and the steps that will run.

**Where the data comes from**

- a remote database, backed up with `pg_dump` (through the SSH tunnel if the connection has one)
- a backup file: a fixed path, a file you pick at run time, or the latest backup in History.
  Custom and directory archives restore with `pg_restore`, plain `.sql` dumps with `psql`.
- nothing: the steps run on the target database as it is

**Steps**, run in order against the copy:

- **Delete rows**, by filter or all of them
- **Mask columns**: a synthetic email, a salted hash, a fixed value or NULL
- **Insert rows**, with a choice of what to do on a conflict
- **SQL**, typed inline or linked from the script library
- **Verify**: a row count, "no rows match", or your own query. A failed check stops the run
  before anything is swapped.

Steps can use parameters, written `{{name}}`, which you fill in when the run starts. Text,
number, file path and secret parameters are supported; secrets are never saved with the
workflow and are masked in previews and history. A step that would delete or update every row
has to say so explicitly.

**Putting it in place.** By default the copy is restored into `<target>_staging_<timestamp>`,
the steps and checks run there, and it is swapped in with two renames: the target becomes
`<target>_old`, staging becomes the target, then `<target>_old` is dropped. If anything fails
before the swap, your database is untouched. You can have a run pause before the swap to
inspect the staging copy, and a workflow that works in place can be tried as a dry run that is
rolled back.

If a step fails, you can retry. The backup is reused when it's still valid, and the copy is
restored again whenever reusing it would run steps twice.

There's also a drop-first strategy for machines without room for two copies. It drops the
target before restoring, so if the restore fails you're left with no target database until a
retry succeeds. It is refused when the target server is older than the one the backup came
from.

Starter templates cover the common cases (restore a backup and seed test users; refresh from
a remote and anonymize personal data). Workflows can be exported and imported as TOML.

## Installing

There are no prebuilt releases yet; see [Building](#building). Builds are unsigned:

- **macOS:** the first time, right-click the app and choose Open.
- **Windows:** SmartScreen will say "Windows protected your PC". Click More info, then Run
  anyway.

### Updates

pgWhy looks for a new GitHub release when it starts, and the status bar says when there is one.
Installing it asks about open transactions first, and it waits for any running backup, restore or
workflow. The check only asks GitHub for the latest version; you can turn it off in Settings.

### pg_dump and pg_restore

Backup, restore and "Script as CREATE" use the Postgres client tools installed on your machine.
pgWhy searches these places, in this order:

1. folders you add under Settings → Postgres client tools
2. `pg_config --bindir`
3. the usual install locations (Homebrew, Postgres.app, `C:\Program Files\PostgreSQL\N\bin`,
   `/usr/lib/postgresql/N/bin`, and so on)
4. your `PATH`

`pg_dump` has to be at least as new as the server it's backing up. pgWhy picks a version that
works, and if none does it tells you what to install (for example `brew install postgresql@17`).

### Credentials

Passwords and SSH passphrases go in the macOS Keychain, Windows Credential Manager, or Secret
Service on Linux (you need `gnome-keyring`, KeePassXC or similar running). If no keychain is
available, they're kept in memory for the session only. They're never written to pgWhy's
config files. `pg_dump` and `pg_restore` get the password through a temporary pgpass file
that only you can read, not on the command line.

## Troubleshooting

- **"pg_dump N cannot back up a PostgreSQL M server":** install client tools version M or
  newer, then restart pgWhy or add their folder under Settings → Postgres client tools.
- **"host key changed":** compare the fingerprint pgWhy shows with the output of
  `ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub` on the server. Only trust the new key if
  you know the server was rebuilt.
- **A restore fails with a locale or collation error:** the target server doesn't have the
  source database's locale. Install the locale, or restore to a server that has it.
- **"sessions still connected":** something keeps reconnecting to the database. The error
  names the process. Stop it and retry.
- **"`<db>_old` could not be dropped":** the replace worked, but another session was holding
  the old copy. You can drop it from History later.
- **A `.sql` file is refused in the Restore dialog:** the dialog restores archives with
  `pg_restore`. Use a workflow with a backup file as its source for a plain SQL dump, or back
  up in custom format (the default) instead.
- **A workflow refuses a `.sql` dump:** the dump contains psql commands or statements that act
  on other databases, as `pg_dump --create` or `--clean` writes. Take the dump again without
  those options, or use custom format.
- **A saved workflow shows a problem it didn't before:** a delete or update with no filter now
  has to be marked as applying to every row, and a `{{parameter}}` can't sit inside quotes or
  a `$$` body. Edit the step and save.
- **"pg_restore 16 cannot restore a backup made by pg_dump 18":** the backup came from newer
  tools than you have installed. pgAdmin bundles its own, so this is common with its backups.
  Install that version's client tools and choose the file again.

## Building

You'll need Rust 1.94+, Node 24+, and Docker for the integration tests.

```bash
npm install                  # Tauri CLI
npm --prefix ui install
npm run dev                  # run the app with hot reload
npm run build                # build installers for your OS
```

### Tests

```bash
cargo test --workspace       # unit and integration tests; container tests skip without Docker
npm --prefix ui test         # UI tests
```

Set `PGWHY_SKIP_DOCKER=1` to skip the container tests, or `PGWHY_LOG=debug` for more logging.

End-to-end tests drive the real app with WebdriverIO against a Postgres container. They need
Docker and the Postgres 16 client tools:

```bash
npm --prefix e2e install
npm --prefix e2e run build:app      # debug build with the e2e feature
npm --prefix e2e test
E2E_PERF=1 npm --prefix e2e test    # also run the performance checks
```

The e2e app uses a temporary config folder and in-memory credentials, so it won't touch your
real settings or keychain.

### Layout

| Path | |
|---|---|
| `crates/pgwhy-core` | connections, TLS, SSH tunnels, catalog queries, query execution, results, scripts |
| `crates/pgwhy-pgtools` | finding and running `pg_dump` / `pg_restore` / `psql` |
| `crates/pgwhy-workflow` | drop/rename/restore, and workflows: the step compiler and the run engine |
| `crates/pgwhy-errors` | shared error types |
| `src-tauri/` | Tauri commands, a thin layer over the crates |
| `ui/` | React frontend |
| `e2e/` | end-to-end tests |

## License

MIT. See [LICENSE](LICENSE).
