//! Aggregate hash functions (`sha256_agg`, `md5_agg`, ...): hash the
//! concatenation of every argument in the group, like sqlean's `*_agg`.
//!
//! SHA-2 and BLAKE3 aggregate incrementally with their streaming states.
//! MD5 and SHA-1 are one-shot implementations, so their input is buffered,
//! capped at [`MAX_BUFFERED`] bytes (an error beyond that, never a silent
//! truncation).
//!
//! Every argument must be TEXT or BLOB (NULL raises an error, like the scalar
//! hash functions). The result is lowercase hex TEXT.

use crate::util::{err, flags};
use rusqlite::functions::{Aggregate, Context};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, Result};
use sha2::{Digest, Sha256, Sha384, Sha512};

/// Upper bound for the buffered MD5/SHA-1 aggregates.
const MAX_BUFFERED: usize = 64 << 20;

/// TEXT or BLOB argument bytes.
fn bytes<'a>(ctx: &'a Context<'_>, i: usize) -> Result<&'a [u8]> {
    match ctx.get_raw(i) {
        ValueRef::Text(t) => Ok(t),
        ValueRef::Blob(b) => Ok(b),
        other => Err(err(&format!(
            "expected a text or blob argument, got {:?}",
            other.data_type()
        ))),
    }
}

/// Aggregate over one streaming digest.
macro_rules! streaming_agg {
    ($state:ty, $agg:ident, $hasher:expr) => {
        struct $agg;

        impl Aggregate<$state, Option<String>> for $agg {
            fn init(&self, _ctx: &mut Context<'_>) -> Result<$state> {
                Ok($hasher())
            }

            fn step(&self, ctx: &mut Context<'_>, acc: &mut $state) -> Result<()> {
                Digest::update(acc, bytes(ctx, 0)?);
                Ok(())
            }

            fn finalize(
                &self,
                _ctx: &mut Context<'_>,
                acc: Option<$state>,
            ) -> Result<Option<String>> {
                Ok(acc.map(|state| hex::encode(state.finalize())))
            }
        }
    };
}

streaming_agg!(Sha256, Sha256Agg, Sha256::new);
streaming_agg!(Sha384, Sha384Agg, Sha384::new);
streaming_agg!(Sha512, Sha512Agg, Sha512::new);

struct Blake3Agg;

impl Aggregate<blake3::Hasher, Option<String>> for Blake3Agg {
    fn init(&self, _ctx: &mut Context<'_>) -> Result<blake3::Hasher> {
        Ok(blake3::Hasher::new())
    }

    fn step(&self, ctx: &mut Context<'_>, acc: &mut blake3::Hasher) -> Result<()> {
        acc.update(bytes(ctx, 0)?);
        Ok(())
    }

    fn finalize(
        &self,
        _ctx: &mut Context<'_>,
        acc: Option<blake3::Hasher>,
    ) -> Result<Option<String>> {
        Ok(acc.map(|hasher| hasher.finalize().to_hex().to_string()))
    }
}

/// Aggregate that buffers its input and hashes it once at the end.
struct BufferedAgg(fn(&[u8]) -> Vec<u8>);

impl Aggregate<Vec<u8>, Option<String>> for BufferedAgg {
    fn init(&self, _ctx: &mut Context<'_>) -> Result<Vec<u8>> {
        Ok(Vec::new())
    }

    fn step(&self, ctx: &mut Context<'_>, acc: &mut Vec<u8>) -> Result<()> {
        let input = bytes(ctx, 0)?;
        if acc.len().saturating_add(input.len()) > MAX_BUFFERED {
            return Err(err("hash aggregate input exceeds 64 MiB"));
        }
        acc.extend_from_slice(input);
        Ok(())
    }

    fn finalize(&self, _ctx: &mut Context<'_>, acc: Option<Vec<u8>>) -> Result<Option<String>> {
        Ok(acc.map(|input| hex::encode((self.0)(&input))))
    }
}

pub fn register(db: &Connection) -> Result<()> {
    use crate::modules::crypto_more::{md5, sha1};

    db.create_aggregate_function("sha256_agg", 1, flags(), Sha256Agg)?;
    db.create_aggregate_function("sha384_agg", 1, flags(), Sha384Agg)?;
    db.create_aggregate_function("sha512_agg", 1, flags(), Sha512Agg)?;
    db.create_aggregate_function("blake3_agg", 1, flags(), Blake3Agg)?;
    db.create_aggregate_function(
        "md5_agg",
        1,
        flags(),
        BufferedAgg(|data| md5(data).to_vec()),
    )?;
    db.create_aggregate_function(
        "sha1_agg",
        1,
        flags(),
        BufferedAgg(|data| sha1(data).to_vec()),
    )?;

    // sqlean registers the same aggregates under a `crypto_` prefix too.
    db.create_aggregate_function("crypto_sha256_agg", 1, flags(), Sha256Agg)?;
    db.create_aggregate_function("crypto_sha384_agg", 1, flags(), Sha384Agg)?;
    db.create_aggregate_function("crypto_sha512_agg", 1, flags(), Sha512Agg)?;
    db.create_aggregate_function("crypto_blake3_agg", 1, flags(), Blake3Agg)?;
    db.create_aggregate_function(
        "crypto_md5_agg",
        1,
        flags(),
        BufferedAgg(|data| md5(data).to_vec()),
    )?;
    db.create_aggregate_function(
        "crypto_sha1_agg",
        1,
        flags(),
        BufferedAgg(|data| sha1(data).to_vec()),
    )?;
    Ok(())
}
