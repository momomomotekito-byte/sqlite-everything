# Security

This document describes the security model of `sqlite-everything`, the limits
the implementation enforces, and how to report a problem.

## Threat model

`sqlite-everything` is a loadable SQLite extension. It assumes that:

- the host process and the people operating it are trusted;
- the SQL statements executed against the connection are trusted.

The extension is **not a sandbox**. Anyone who can run arbitrary SQL against a
connection that has the extension loaded can call every function that was
compiled in (the default `full` feature set enables nearly all of them). Treat
loading the extension like granting the SQL author the capabilities described
below. If SQL comes from untrusted users, restrict which features are built in
and do not enable `file_io`.

## File system access (`file_io`)

The `file_io` feature is **disabled by default**; it is not part of the `full`
feature set and must be enabled explicitly at build time
(`--features file_io`). When enabled, it registers `read_file`, `write_file`,
`append_file`, `file_exists`, `file_size`, `file_mtime`, `list_dir` and
`delete_file`, which give every SQL statement read and write access to the file
system of the SQLite process.

**Never enable `file_io` for untrusted SQL.** There is no path allowlist or
sandbox: paths are used as given, subject only to the operating system's own
permissions. A single read or write is capped at 64 MiB (appends are also
capped at 64 MiB of total file size), and I/O failures return NULL instead of
aborting the statement, but the access itself is unrestricted.

## Network access

The extension performs **no network access**. It opens no sockets and depends
on no networking crates; every function operates only on its SQL arguments
(and, with `file_io`, on the local file system).

## Determinism

Every SQL function is registered with `SQLITE_DETERMINISTIC`. The "random"
helpers (`random_extra`) never use OS randomness: values are drawn from a
BLAKE3 stream over the caller-supplied seed and an incrementing counter
(`blake3(seed || counter)`), so the same seed and arguments always produce the
same result. The identifier generators (`uuid4`, `uuid7`, `ulid`, `nanoid`)
likewise avoid OS randomness; they hash the current time, a process-wide
counter and related state with BLAKE3.

Determinism is a design property, not a security guarantee: do not use these
helpers as a source of cryptographic entropy or for secrets. For secret
material, use the OS facilities of the host application.

## FFI boundary

The extension is entered through `sqlite3_extension_init`, an `extern "C"`
function, and the FTS5 tokenizer (`cjk_bigram`) registers `extern "C"`
callbacks (`xCreate`, `xTokenize`, `xDelete`). A Rust panic that unwinds across
such an FFI boundary aborts the whole process instead of being caught.

The design policy across the modules is therefore to avoid `unwrap`/`expect`
on values derived from SQL input and to use `Option`/`Result` instead:
malformed input yields NULL (or an SQL error for an invalid argument type),
never a panic. Examples: the compression functions return NULL for invalid
streams, the YAML reader returns NULL for documents outside its supported
subset, and the FTS5 tokenizer returns `SQLITE_ERROR` for invalid UTF-8.

## Resource limits

The implementation bounds expansion so that small malicious inputs cannot
exhaust memory:

| Module | Limit |
|---|---|
| `compress` | 64 MiB of decompressed output per call (zlib, gzip, raw DEFLATE); larger streams return NULL |
| `file_io` | 64 MiB per read or write; appends are capped at 64 MiB of total file size |
| `zip_archive` | 64 MiB decompressed per entry; archives with more than 10,000 entries are rejected |
| `template` | 16 MiB of section-expansion output; section nesting depth 64 |
| `yaml_json` | YAML nesting depth 128 |

Decompression caps are enforced while reading (`take(cap + 1)`), so the
allocation itself stays bounded even for a "zip bomb" that lies about its
declared size.

## Known limitations

- **Regular expressions.** Regex functions use the Rust `regex` crate, which
  runs in time linear in the input size and does not backtrack. This removes
  catastrophic backtracking (ReDoS) as a class of attack, but a huge input can
  still keep a linear scan busy for a long time. The compiled-pattern cache is
  capped at 64 entries.
- **Not every function caps input length.** The limits above bound
  expansion/output where listed; inputs such as large TEXT or BLOB values are
  otherwise processed as given. Applications that accept untrusted data should
  bound its size before passing it to SQL.
- **Caps are per value.** A 64 MiB limit applies to a single read or entry; a
  query that processes many rows can still consume much more memory overall.
- **`file_io` is unsandboxed** (see above).
- **YAML support is a deliberately small subset.** Unsupported constructs
  (flow collections, anchors, aliases, tags, block scalars, tab indentation,
  multiple documents) return NULL rather than a guessed value.

## Reporting a vulnerability

Please report suspected vulnerabilities privately to the maintainers at
`security@example.invalid` (placeholder address: replace it with the real
contact before publishing this document). Include the version, the platform,
a minimal SQL reproduction, and the expected/actual behavior.

- Do **not** open a public issue for an unfixed vulnerability.
- **Never put secrets in an issue or report**: no API keys, credentials,
  tokens, personal data, or contents of real databases. Use synthetic data.
- If you are unsure whether something is a vulnerability, report it privately
  anyway; we would rather triage a false positive than miss a real one.

## Disclaimer

This software is provided "as is", without warranty of any kind, express or
implied, including but not limited to the warranties of merchantability,
fitness for a particular purpose and noninfringement. In no event shall the
authors or copyright holders be liable for any claim, damages or other
liability arising from, out of or in connection with the software or its use.

The project is licensed under the MIT License (see `LICENSE`);
`Cargo.toml` declares `MIT OR Apache-2.0`.
