//! Compression helpers: zlib, gzip and raw DEFLATE.
//!
//! Conventions used by every function in this module:
//! - `*_compress` accept TEXT **or** BLOB input and return a BLOB.
//! - `*_decompress` accept TEXT or BLOB input and return TEXT when the
//!   decompressed bytes are valid UTF-8, BLOB otherwise, and NULL when the
//!   input is not a valid compressed stream.
//! - Decompressed output is capped at 64 MiB, so a tiny "zip bomb" cannot
//!   exhaust memory; a stream that would expand beyond the cap yields NULL.
//! - A NULL or an unsupported argument type raises an SQL error; no input can
//!   make these functions panic.
//!
//! Compression levels:
//! - `*_compress` use `DEFAULT_LEVEL`, which favours speed over size.
//! - `*_compress_fast` pin the fastest level explicitly.
//! - `*_compress_best` trade speed for the smallest output.
//!
//! The exact compressed bytes are not part of the API: they differ between
//! levels and between flate2 releases. Only the round trip is guaranteed.

use std::io::{Read, Write};

use flate2::{
    read::{DeflateDecoder, GzDecoder, ZlibDecoder},
    write::{DeflateEncoder, GzEncoder, ZlibEncoder},
    Compression,
};
use rusqlite::{functions::Context, types::Value, Connection, Result};

use crate::util::{err, flags};

/// Upper bound for decompressed output (64 MiB). Streams that would expand
/// beyond this are treated as invalid and return NULL.
const MAX_DECOMPRESSED_BYTES: usize = 64 * 1024 * 1024;

/// Level used by the plain `*_compress` functions: speed first.
const DEFAULT_LEVEL: Compression = Compression::fast();

/// Level used by the `*_compress_fast` functions. Pinned instead of reusing
/// [`DEFAULT_LEVEL`] so the two can diverge without changing existing output.
const FAST_LEVEL: Compression = Compression::fast();

/// Level used by the `*_compress_best` functions: smallest output.
const BEST_LEVEL: Compression = Compression::best();

pub fn register(db: &Connection) -> Result<()> {
    // ---- zlib (RFC 1950) ----
    db.create_scalar_function("zlib_compress", 1, flags(), |ctx| {
        let data = bytes_arg(ctx, 0)?;
        Ok(zlib_encode(&data))
    })?;
    db.create_scalar_function("zlib_compress_fast", 1, flags(), |ctx| {
        let data = bytes_arg(ctx, 0)?;
        Ok(zlib_encode_level(&data, FAST_LEVEL))
    })?;
    db.create_scalar_function("zlib_compress_best", 1, flags(), |ctx| {
        let data = bytes_arg(ctx, 0)?;
        Ok(zlib_encode_level(&data, BEST_LEVEL))
    })?;
    db.create_scalar_function("zlib_decompress", 1, flags(), |ctx| {
        let data = bytes_arg(ctx, 0)?;
        Ok(zlib_decode(&data).map(bytes_to_value))
    })?;

    // ---- gzip (RFC 1952) ----
    db.create_scalar_function("gzip_compress", 1, flags(), |ctx| {
        let data = bytes_arg(ctx, 0)?;
        Ok(gzip_encode(&data))
    })?;
    db.create_scalar_function("gzip_compress_fast", 1, flags(), |ctx| {
        let data = bytes_arg(ctx, 0)?;
        Ok(gzip_encode_level(&data, FAST_LEVEL))
    })?;
    db.create_scalar_function("gzip_compress_best", 1, flags(), |ctx| {
        let data = bytes_arg(ctx, 0)?;
        Ok(gzip_encode_level(&data, BEST_LEVEL))
    })?;
    db.create_scalar_function("gzip_decompress", 1, flags(), |ctx| {
        let data = bytes_arg(ctx, 0)?;
        Ok(gzip_decode(&data).map(bytes_to_value))
    })?;

    // ---- raw DEFLATE (RFC 1951) ----
    db.create_scalar_function("deflate_compress", 1, flags(), |ctx| {
        let data = bytes_arg(ctx, 0)?;
        Ok(deflate_encode(&data))
    })?;
    db.create_scalar_function("deflate_compress_fast", 1, flags(), |ctx| {
        let data = bytes_arg(ctx, 0)?;
        Ok(deflate_encode_level(&data, FAST_LEVEL))
    })?;
    db.create_scalar_function("deflate_compress_best", 1, flags(), |ctx| {
        let data = bytes_arg(ctx, 0)?;
        Ok(deflate_encode_level(&data, BEST_LEVEL))
    })?;
    db.create_scalar_function("deflate_decompress", 1, flags(), |ctx| {
        let data = bytes_arg(ctx, 0)?;
        Ok(deflate_decode(&data).map(bytes_to_value))
    })?;

    // ---- size statistics ----
    db.create_scalar_function("compression_ratio", 1, flags(), |ctx| {
        let data = bytes_arg(ctx, 0)?;
        Ok(compression_ratio(&data))
    })?;
    Ok(())
}

// ---------------------------------------------------------------------------
// argument helpers
// ---------------------------------------------------------------------------

fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Integer(_) => "integer",
        Value::Real(_) => "real",
        Value::Text(_) => "text",
        Value::Blob(_) => "blob",
    }
}

/// TEXT or BLOB argument as raw bytes. Binary data should be passed as BLOB.
fn bytes_arg(ctx: &Context<'_>, i: usize) -> Result<Vec<u8>> {
    match ctx.get::<Value>(i)? {
        Value::Text(t) => Ok(t.into_bytes()),
        Value::Blob(b) => Ok(b),
        other => Err(err(&format!(
            "expected a text or blob argument, got {}",
            type_name(&other)
        ))),
    }
}

/// Converts decompressed bytes to SQLite: TEXT when valid UTF-8, BLOB
/// otherwise. (No clone: `FromUtf8Error::into_bytes` gives the buffer back.)
fn bytes_to_value(bytes: Vec<u8>) -> Value {
    match String::from_utf8(bytes) {
        Ok(t) => Value::Text(t),
        Err(e) => Value::Blob(e.into_bytes()),
    }
}

// ---------------------------------------------------------------------------
// output size bounds
// ---------------------------------------------------------------------------

/// Worst-case size of a zlib stream for `len` input bytes: zlib's
/// `compressBound`. Incompressible data is stored in blocks of at most
/// 16 KiB, each costing 5 header bytes, plus the wrapper and slack.
fn zlib_bound(len: usize) -> usize {
    len.saturating_add(len >> 12)
        .saturating_add(len >> 14)
        .saturating_add(len >> 25)
        .saturating_add(13)
}

/// Worst-case gzip size: the zlib bound plus the 12 extra wrapper bytes
/// (gzip uses an 18-byte wrapper, zlib a 6-byte one).
fn gzip_bound(len: usize) -> usize {
    zlib_bound(len).saturating_add(12)
}

/// Worst-case raw DEFLATE size: the zlib bound minus its 6-byte wrapper.
fn deflate_bound(len: usize) -> usize {
    zlib_bound(len).saturating_sub(6)
}

// ---------------------------------------------------------------------------
// compression / decompression
// ---------------------------------------------------------------------------

/// Reads at most `MAX_DECOMPRESSED_BYTES` from a decoder.
///
/// Returns None on a decoder error (corrupt or truncated input) or when the
/// stream would expand past the cap. `take` limits how much is ever read, so
/// the allocation itself stays bounded even for a malicious stream.
fn read_limited<R: Read>(reader: R) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut limited = reader.take(MAX_DECOMPRESSED_BYTES as u64 + 1);
    match limited.read_to_end(&mut out) {
        Ok(_) if out.len() <= MAX_DECOMPRESSED_BYTES => Some(out),
        _ => None,
    }
}

/// Encodes `data` as zlib at `level`, reserving the worst case up front so
/// the output vector never has to reallocate while writing.
fn zlib_encode_level(data: &[u8], level: Compression) -> Option<Vec<u8>> {
    let mut enc = ZlibEncoder::new(Vec::with_capacity(zlib_bound(data.len())), level);
    enc.write_all(data).ok()?;
    enc.finish().ok()
}

/// zlib at [`DEFAULT_LEVEL`].
fn zlib_encode(data: &[u8]) -> Option<Vec<u8>> {
    zlib_encode_level(data, DEFAULT_LEVEL)
}

fn zlib_decode(data: &[u8]) -> Option<Vec<u8>> {
    read_limited(ZlibDecoder::new(data))
}

fn gzip_encode_level(data: &[u8], level: Compression) -> Option<Vec<u8>> {
    let mut enc = GzEncoder::new(Vec::with_capacity(gzip_bound(data.len())), level);
    enc.write_all(data).ok()?;
    enc.finish().ok()
}

fn gzip_encode(data: &[u8]) -> Option<Vec<u8>> {
    gzip_encode_level(data, DEFAULT_LEVEL)
}

fn gzip_decode(data: &[u8]) -> Option<Vec<u8>> {
    read_limited(GzDecoder::new(data))
}

fn deflate_encode_level(data: &[u8], level: Compression) -> Option<Vec<u8>> {
    let mut enc = DeflateEncoder::new(Vec::with_capacity(deflate_bound(data.len())), level);
    enc.write_all(data).ok()?;
    enc.finish().ok()
}

fn deflate_encode(data: &[u8]) -> Option<Vec<u8>> {
    deflate_encode_level(data, DEFAULT_LEVEL)
}

fn deflate_decode(data: &[u8]) -> Option<Vec<u8>> {
    read_limited(DeflateDecoder::new(data))
}

// ---------------------------------------------------------------------------
// ratio
// ---------------------------------------------------------------------------

/// `Write` sink that keeps only the byte count. A ratio needs the compressed
/// *size*, not the compressed data, so nothing is retained.
#[derive(Default)]
struct CountSink {
    len: usize,
}

impl Write for CountSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.len = self.len.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Length of the zlib stream for `data` at `level`, without storing it.
fn zlib_encoded_len(data: &[u8], level: Compression) -> Option<usize> {
    let mut enc = ZlibEncoder::new(CountSink::default(), level);
    enc.write_all(data).ok()?;
    enc.finish().ok().map(|sink| sink.len)
}

/// Compressed size divided by original size (zlib is used for the estimate).
/// An empty input is defined as 1.0.
///
/// The input is compressed exactly once and only the stream length is kept.
fn compression_ratio(data: &[u8]) -> f64 {
    if data.is_empty() {
        return 1.0;
    }
    match zlib_encoded_len(data, DEFAULT_LEVEL) {
        Some(compressed_len) => compressed_len as f64 / data.len() as f64,
        None => 1.0,
    }
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::*;

    fn db() -> Result<Connection> {
        let conn = Connection::open_in_memory()?;
        register(&conn)?;
        Ok(conn)
    }

    #[test]
    fn zlib_round_trip_text_and_blob() -> Result<()> {
        let db = db()?;
        let text: String = db.query_row(
            "select zlib_decompress(zlib_compress('hello hello hello 日本語'))",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(text, "hello hello hello 日本語");

        // Invalid UTF-8 comes back as a BLOB with the exact same bytes.
        let (hex, ty): (String, String) = db.query_row(
            "select hex(zlib_decompress(zlib_compress(x'00fffe'))), \
             typeof(zlib_decompress(zlib_compress(x'00fffe')))",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!(hex, "00FFFE");
        assert_eq!(ty, "blob");
        Ok(())
    }

    #[test]
    fn gzip_round_trip() -> Result<()> {
        let db = db()?;
        let out: String = db.query_row(
            "select gzip_decompress(gzip_compress('gzip round trip'))",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(out, "gzip round trip");
        // The gzip magic bytes are 1f 8b.
        let magic: String =
            db.query_row("select hex(substr(gzip_compress('x'), 1, 2))", [], |r| {
                r.get(0)
            })?;
        assert_eq!(magic, "1F8B");
        Ok(())
    }

    #[test]
    fn deflate_round_trip() -> Result<()> {
        let db = db()?;
        let out: String = db.query_row(
            "select deflate_decompress(deflate_compress('raw deflate'))",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(out, "raw deflate");
        Ok(())
    }

    #[test]
    fn invalid_or_truncated_streams_return_null() -> Result<()> {
        let db = db()?;
        let garbage: i64 =
            db.query_row("select zlib_decompress(x'deadbeef') is null", [], |r| {
                r.get(0)
            })?;
        assert_eq!(garbage, 1);
        // gzip data is not valid zlib data.
        let mixed: i64 = db.query_row(
            "select zlib_decompress(gzip_compress('x')) is null",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(mixed, 1);
        // Truncating a valid stream makes it invalid.
        let truncated: i64 = db.query_row(
            "select zlib_decompress(substr(zlib_compress('hello'), 1, 5)) is null",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(truncated, 1);
        Ok(())
    }

    #[test]
    fn ratio_shrinks_repetitive_text_and_empty_is_one() -> Result<()> {
        let db = db()?;
        let ratio: f64 = db.query_row(
            "select compression_ratio('aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa')",
            [],
            |r| r.get(0),
        )?;
        assert!(ratio < 0.1, "ratio was {ratio}");
        let empty: f64 = db.query_row("select compression_ratio('')", [], |r| r.get(0))?;
        assert_eq!(empty, 1.0);
        Ok(())
    }

    #[test]
    fn level_variants_round_trip_and_best_is_smallest() -> Result<()> {
        let db = db()?;
        let payload = "0123456789abcdef".repeat(4096);
        for (compress, decompress) in [
            ("zlib_compress_fast", "zlib_decompress"),
            ("zlib_compress_best", "zlib_decompress"),
            ("gzip_compress_best", "gzip_decompress"),
            ("deflate_compress_best", "deflate_decompress"),
        ] {
            let sql = format!("select {decompress}({compress}(?1))");
            let out: String = db.query_row(&sql, [payload.as_str()], |r| r.get(0))?;
            assert_eq!(out, payload, "{compress}");
        }
        let (fast, best): (i64, i64) = db.query_row(
            "select length(zlib_compress_fast(?1)), length(zlib_compress_best(?1))",
            [payload.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert!(best <= fast, "best {best} > fast {fast}");
        Ok(())
    }

    #[test]
    fn compression_ratio_is_one_zlib_pass() -> Result<()> {
        let db = db()?;
        let payload = "compression ratio ".repeat(200);
        let (ratio, packed): (f64, i64) = db.query_row(
            "select compression_ratio(?1), length(zlib_compress(?1))",
            [payload.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let expected = packed as f64 / payload.len() as f64;
        assert!(
            (ratio - expected).abs() < 1e-12,
            "ratio {ratio} != {expected}"
        );
        Ok(())
    }

    #[test]
    fn non_text_blob_arguments_error() -> Result<()> {
        let db = db()?;
        let res = db.query_row("select zlib_compress(42)", [], |r| {
            r.get::<_, Option<Vec<u8>>>(0)
        });
        assert!(res.is_err());
        Ok(())
    }
}
