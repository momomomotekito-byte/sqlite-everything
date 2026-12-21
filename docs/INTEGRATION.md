# Integration guide

`sqlite_everything` is a standard SQLite loadable extension. Any client that can
call `sqlite3_load_extension()` can use it.

## Quick matrix

| Host | Load API | Status |
|---|---|---|
| sqlite3 CLI | `.load ./sqlite_everything` | verified |
| Python `sqlite3` | `con.enable_load_extension(True); con.load_extension(path)` | verified |
| Node `better-sqlite3` | `db.loadExtension(path)` | supported API |
| Rust `rusqlite` | `Connection::load_extension(path, None)` (feature `load_extension`) | supported API |
| .NET `Microsoft.Data.Sqlite` | `connection.LoadExtension(path)` | supported API |
| Go `mattn/go-sqlite3` | `sql.Open` + `conn.LoadExtension` via cgo, or `sqlite3_auto_extension` | cgo only |
| Java `org.xerial` | `config.setEnableLoadExtension(true)` + `jdbc:sqlite:...?enable_load_extension=true` | driver dependent |
| C/C++ | `sqlite3_load_extension(db, path, entry, &err)` | reference API |

## Python

```python
# From PyPI (bundles the compiled extension):
#   pip install sqlite-everything
import sqlite_everything as sx
con = sx.connect()

# Or load a library you built yourself:
import sqlite3

con = sqlite3.connect(":memory:")
con.enable_load_extension(True)
con.load_extension("./sqlite_everything")
con.enable_load_extension(False)

con.execute("select slugify('Hello, World!')").fetchone()[0]  # 'hello-world'
```

## Node (better-sqlite3)

```powershell
npm install sqlite-everything better-sqlite3
```

```js
const { connect } = require("sqlite-everything");
const db = connect();   // :memory: with the extension loaded
```

Or load it into an existing database:

```js
const Database = require("better-sqlite3");
const db = new Database(":memory:");
db.loadExtension("./sqlite_everything");
console.log(db.prepare("select time_bucket(3600, 1700000123)").get());
```

## Rust (rusqlite)

```powershell
cargo add sqlite_everything
```

```rust
let conn = rusqlite::Connection::open_in_memory()?;
conn.load_extension("./sqlite_everything", None)?;
```

## .NET (Microsoft.Data.Sqlite)

```csharp
using var connection = new SqliteConnection("Data Source=:memory:");
connection.Open();
connection.LoadExtension("./sqlite_everything");
```

## C

```c
sqlite3 *db;
char *err = 0;
sqlite3_open(":memory:", &db);
sqlite3_load_extension(db, "./sqlite_everything", "sqlite3_extension_init", &err);
```

## Table-valued functions

The `table_functions` feature adds virtual tables that can be used in `FROM`:

```sql
select value from split('a,b,c', ',');        -- a, b, c
select value from lines('one
two');                                        -- one, two
select value from chars('abc');                -- a, b, c
select match from regex_matches('\d+', 'a12b345'); -- 12, 345
```

## Entry point

The extension exports `sqlite3_extension_init`, so callers can pass a NULL entry
point and SQLite will find it.

## Notes

- The extension is deterministic and does not open network connections or files
  on its own.
- `regex` functions compile the pattern on each call; for heavy use, prefilter in
  SQL (`where col like '%x%'`) before applying the regex.
- IDs (`uuid4`, `uuid7`, `ulid`, `nanoid`) do not use OS randomness. They combine
  the clock, an atomic counter and address entropy through BLAKE3. They are
  unique enough for data keys but not cryptographic secrets.

## Known issues

Measured on Windows (2026-12-21) while verifying every loading method:

| Host | Result |
|---|---|
| SQLite CLI, Python `sqlite3`, Node `better-sqlite3`, Go `mattn/go-sqlite3`, Rust `rusqlite`, C `sqlite3_load_extension` | loads and runs |
| .NET `Microsoft.Data.Sqlite` | aborts during load (Rust panic: an SQLite API-table entry is not initialised) |
| Java `org.xerial:sqlite-jdbc` | JVM access violation during load |

The two failing hosts embed their own SQLite build; the failure happens while
the extension registers its functions. Do not rely on them until this is
resolved.
