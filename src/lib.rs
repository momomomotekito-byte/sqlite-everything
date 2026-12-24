//! sqlite-everything: one loadable SQLite extension with a broad, easy-to-use
//! set of scalar functions and aggregates.
//!
//! Load it once and use the functions directly, no prefix required:
//!
//! ```sql
//! .load ./sqlite_everything
//! select slugify('Hello, World!');          -- hello-world
//! select time_bucket(3600, 1700000123);      -- hour bucket
//! select dec_add('0.1', '0.2', 2);          -- 0.30
//! select median(x) from t;
//! ```
//!
//! Every function family lives under [`modules`] behind a Cargo feature; the
//! default feature set is `full`, so a plain build contains all of them.

mod modules;
mod util;
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
mod wasm_shim;

#[cfg(feature = "loadable")]
use rusqlite::ffi;
use rusqlite::{functions::FunctionFlags, Connection};
#[cfg(feature = "loadable")]
use std::os::raw::{c_char, c_int};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

const HELP: &str = concat!(
    "sqlite-everything ", env!("CARGO_PKG_VERSION"), "\n",
    "TEXT      slugify normalize_ws title_case camel_case snake_case word_count reverse truncate\n",
    "          strip_html split_part repeat pad_left pad_right levenshtein jaro similarity soundex\n",
    "REGEX     regex_match(text,pattern) regex_extract(text,pattern) regex_replace(text,pattern,repl)\n",
    "          (also enables the 'X REGEXP Y' operator)\n",
    "CRYPTO    sha256 sha512 blake3 hmac_sha256 hex_encode hex_decode base64_encode base64_decode\n",
    "          url_encode url_decode html_escape\n",
    "TIME      now_unix time_bucket time_bucket_ms date_trunc parse_time format_time day_of_week\n",
    "          is_weekend to_seconds to_millis duration_parse duration_format\n",
    "MATH      dec_add dec_sub dec_mul dec_div dec_round pct clamp gcd lcm is_prime factorial fib\n",
    "GEO       haversine bearing geohash\n",
    "IDS       uuid4 uuid7 ulid nanoid\n",
    "JSON      json_get json_has json_type_of json_pretty\n",
    "PATH      path_ext path_stem path_filename path_dir path_join\n",
    "VALIDATE  is_email is_url is_ip is_hex is_uuid luhn\n",
    "AGGREGATE median percentile stddev variance mode product\n",
    "MORE      color csv date_business diff encoding english finance hash ip markdown math_extra\n",
    "          money net parse random roman semver sql_format stats_scalar string_metrics template\n",
    "          text_extra timezone unicode validate_extra xml yaml_json array_extra cron\n",
    "          -- run select sx_help() for this list, and see docs/MODULAR_BUILDS.md\n",
);

/// Registers every enabled module on an already open connection.
///
/// Entry point for static-link hosts (for example a wasm binary that embeds
/// SQLite), which own the connection instead of loading this as an extension.
pub fn register_on(db: &Connection) -> rusqlite::Result<()> {
    // SAFETY: the caller owns `db`; `from_handle` does not close the handle
    // when the temporary connection is dropped.
    let borrowed = unsafe { Connection::from_handle(db.handle()) }?;
    init(borrowed)?;
    Ok(())
}

fn init(db: Connection) -> rusqlite::Result<bool> {
    // Keep the library loaded after the last connection closes: registered
    // VFSes would otherwise dangle into unmapped memory on the next load.
    crate::util::pin_self();
    let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
    db.create_scalar_function("sx_version", 0, flags, |_ctx| Ok(VERSION))?;
    db.create_scalar_function("sx_help", 0, flags, |_ctx| Ok(HELP))?;
    #[cfg(feature = "text")]
    modules::text::register(&db)?;
    #[cfg(feature = "text")]
    modules::string_algo::register(&db)?;
    #[cfg(feature = "text")]
    modules::jp_text::register(&db)?;
    #[cfg(feature = "crypto")]
    modules::crypto::register(&db)?;
    #[cfg(feature = "time")]
    modules::timef::register(&db)?;
    #[cfg(feature = "math")]
    modules::mathf::register(&db)?;
    #[cfg(feature = "geo")]
    modules::geo::register(&db)?;
    #[cfg(feature = "geo")]
    modules::geometry_advanced::register(&db)?;
    #[cfg(feature = "stats")]
    modules::stats::register(&db)?;
    #[cfg(feature = "stats")]
    modules::distance_metrics::register(&db)?;
    #[cfg(feature = "stats")]
    modules::distributions::register(&db)?;
    #[cfg(feature = "stats")]
    modules::sketch::register(&db)?;
    #[cfg(feature = "stats")]
    modules::time_series::register(&db)?;
    #[cfg(feature = "stats")]
    modules::stats_tests::register(&db)?;
    #[cfg(feature = "ids")]
    modules::ids::register(&db)?;
    #[cfg(feature = "json")]
    modules::jsonf::register(&db)?;
    #[cfg(feature = "path")]
    modules::pathf::register(&db)?;
    #[cfg(feature = "validate")]
    modules::validate::register(&db)?;
    #[cfg(feature = "hash_extra")]
    modules::hash_extra::register(&db)?;
    #[cfg(feature = "ipnet")]
    modules::ipnet::register(&db)?;
    #[cfg(feature = "roman")]
    modules::roman::register(&db)?;
    #[cfg(feature = "stats_scalar")]
    modules::stats_scalar::register(&db)?;
    #[cfg(feature = "stats")]
    modules::stats_hist::register(&db)?;
    #[cfg(feature = "unicode")]
    modules::unicode::register(&db)?;
    #[cfg(feature = "encoding_extra")]
    modules::encoding_extra::register(&db)?;
    #[cfg(feature = "finance")]
    modules::finance::register(&db)?;
    #[cfg(feature = "color")]
    modules::color::register(&db)?;
    #[cfg(feature = "csv_text")]
    modules::csv_text::register(&db)?;
    #[cfg(feature = "english")]
    modules::english::register(&db)?;
    #[cfg(feature = "markdown_text")]
    modules::markdown_text::register(&db)?;
    #[cfg(feature = "math_extra")]
    modules::math_extra::register(&db)?;
    #[cfg(feature = "math")]
    modules::matrix::register(&db)?;
    #[cfg(feature = "math")]
    modules::number_theory::register(&db)?;
    #[cfg(feature = "math")]
    modules::unit_convert::register(&db)?;
    #[cfg(feature = "random_extra")]
    modules::random_extra::register(&db)?;
    #[cfg(feature = "string_metrics")]
    modules::string_metrics::register(&db)?;
    #[cfg(feature = "timezone")]
    modules::timezone::register(&db)?;
    #[cfg(feature = "xml_text")]
    modules::xml_text::register(&db)?;
    #[cfg(feature = "validate_extra")]
    modules::validate_extra::register(&db)?;
    #[cfg(feature = "date_business")]
    modules::date_business::register(&db)?;
    #[cfg(feature = "money_fmt")]
    modules::money_fmt::register(&db)?;
    #[cfg(feature = "text_extra")]
    modules::text_extra::register(&db)?;
    #[cfg(feature = "array_extra")]
    modules::array_extra::register(&db)?;
    #[cfg(feature = "cron")]
    modules::cron::register(&db)?;
    #[cfg(feature = "semver")]
    modules::semver::register(&db)?;
    #[cfg(feature = "diff")]
    modules::diff::register(&db)?;
    #[cfg(feature = "template")]
    modules::template::register(&db)?;
    #[cfg(feature = "parse_extra")]
    modules::parse_extra::register(&db)?;
    #[cfg(feature = "yaml_json")]
    modules::yaml_json::register(&db)?;
    #[cfg(feature = "json_extra")]
    modules::json_extra::register(&db)?;
    #[cfg(feature = "sql_format")]
    modules::sql_format::register(&db)?;
    #[cfg(feature = "net_extra")]
    modules::net_extra::register(&db)?;
    #[cfg(feature = "collations")]
    modules::collations::register(&db)?;
    #[cfg(feature = "table_functions")]
    modules::table_functions::register(&db)?;
    #[cfg(feature = "csv_vtab")]
    modules::csv_vtab::register(&db)?;
    #[cfg(feature = "csv_file_vtab")]
    modules::csv_file_vtab::register(&db)?;
    #[cfg(feature = "compress")]
    modules::compress::register(&db)?;
    #[cfg(feature = "file_io")]
    modules::fileio::register(&db)?;
    #[cfg(feature = "file_io")]
    modules::fileio_deep::register(&db)?;
    #[cfg(feature = "vector")]
    modules::vector::register(&db)?;
    #[cfg(feature = "crypto_more")]
    modules::crypto_more::register(&db)?;
    #[cfg(feature = "vector_vtab")]
    modules::vector_vtab::register(&db)?;
    #[cfg(feature = "window_functions")]
    modules::window_functions::register(&db)?;
    #[cfg(feature = "zip_archive")]
    modules::zip_archive::register(&db)?;
    #[cfg(feature = "fts5_tokenizer")]
    modules::fts5_tokenizer::register(&db)?;
    #[cfg(feature = "fts5_tokenizer")]
    modules::fts5_nfkc::register(&db)?;
    #[cfg(feature = "fts5_tokenizer")]
    modules::fts5_trigram::register(&db)?;
    #[cfg(feature = "blob_array")]
    modules::blob_array::register(&db)?;
    #[cfg(feature = "uint64")]
    modules::uint64::register(&db)?;
    #[cfg(feature = "vector_deep")]
    modules::vector_deep::register(&db)?;
    #[cfg(feature = "ieee754")]
    modules::ieee754::register(&db)?;
    #[cfg(feature = "text_wide")]
    modules::text_wide::register(&db)?;
    #[cfg(feature = "id_extra")]
    modules::id_extra::register(&db)?;
    #[cfg(feature = "time_extra")]
    modules::time_extra::register(&db)?;
    #[cfg(feature = "csv_write")]
    modules::csv_write::register(&db)?;
    #[cfg(feature = "money_i18n")]
    modules::money_i18n::register(&db)?;
    #[cfg(feature = "holiday")]
    modules::holiday::register(&db)?;
    #[cfg(feature = "base_extra")]
    modules::base_extra::register(&db)?;
    #[cfg(feature = "html_dom")]
    modules::html_dom::register(&db)?;
    #[cfg(feature = "spellfix")]
    modules::spellfix::register(&db)?;
    #[cfg(feature = "decimal_type")]
    modules::decimal_type::register(&db)?;
    #[cfg(feature = "template_deep")]
    modules::template_deep::register(&db)?;
    #[cfg(feature = "zip_archive")]
    modules::zip_write::register(&db)?;
    #[cfg(feature = "regex_extra")]
    modules::regex_extra::register(&db)?;
    #[cfg(feature = "geo_deep")]
    modules::geo_deep::register(&db)?;
    #[cfg(feature = "sql_parse")]
    modules::sql_parse::register(&db)?;
    #[cfg(feature = "terminal")]
    modules::terminal::register(&db)?;
    #[cfg(feature = "math_big")]
    modules::math_big::register(&db)?;
    #[cfg(feature = "diff_patch")]
    modules::diff_patch::register(&db)?;
    #[cfg(feature = "toml_parse")]
    modules::toml_parse::register(&db)?;
    #[cfg(feature = "json5")]
    modules::json5::register(&db)?;
    #[cfg(feature = "encryption")]
    modules::enc_crypto::register(&db)?;
    #[cfg(feature = "encryption")]
    modules::enc_advanced::register(&db)?;
    #[cfg(feature = "encryption")]
    modules::enc_vfs::register(&db)?;
    #[cfg(feature = "encryption")]
    modules::comp_vfs::register(&db)?;
    #[cfg(feature = "sqlean_compat")]
    modules::sqlean_text::register(&db)?;
    modules::sqlean_time::register(&db)?;
    modules::sqlean_stats::register(&db)?;
    #[cfg(feature = "sqlean_compat")]
    modules::sqlean_misc::register(&db)?;
    #[cfg(feature = "sqlean_compat")]
    modules::sqlean_hash::register(&db)?;
    #[cfg(feature = "define_macros")]
    modules::define_macros::register(&db)?;
    #[cfg(feature = "ser_fmt")]
    modules::ser_fmt::register(&db)?;
    #[cfg(feature = "bson_codec")]
    modules::bson_codec::register(&db)?;
    #[cfg(feature = "bencode")]
    modules::bencode::register(&db)?;
    #[cfg(feature = "text_segment")]
    modules::text_segment::register(&db)?;
    modules::self_heal::register(&db)?;
    #[cfg(feature = "catalog")]
    modules::catalog::register(&db)?;
    #[cfg(feature = "json_schema")]
    modules::json_schema::register(&db)?;
    #[cfg(feature = "redact")]
    modules::redact::register(&db)?;
    #[cfg(feature = "original_extra")]
    modules::original_codec::register(&db)?;
    #[cfg(feature = "original_extra")]
    modules::original_text::register(&db)?;
    #[cfg(feature = "validate_more")]
    modules::validate_more::register(&db)?;
    #[cfg(feature = "validate")]
    modules::identifiers::register(&db)?;
    #[cfg(feature = "stat_rank")]
    modules::stat_rank::register(&db)?;
    #[cfg(feature = "graph")]
    modules::graph::register(&db)?;
    #[cfg(feature = "graph")]
    modules::graph_advanced::register(&db)?;
    #[cfg(feature = "ann_index")]
    modules::ann_index::register(&db)?;
    #[cfg(feature = "column_store")]
    modules::column_store::register(&db)?;
    #[cfg(feature = "xlsx")]
    modules::xlsx_read::register(&db)?;
    #[cfg(feature = "xlsx")]
    modules::xlsx_write::register(&db)?;
    #[cfg(feature = "html_pro")]
    modules::html_pro::register(&db)?;
    #[cfg(feature = "http_client")]
    modules::http_client::register(&db)?;
    #[cfg(feature = "hash_agg")]
    modules::hash_agg::register(&db)?;
    #[cfg(feature = "sha_ni")]
    modules::sha_ni::register(&db)?;
    #[cfg(feature = "batch_api")]
    modules::batch_api::register(&db)?;
    #[cfg(feature = "hnsw_index")]
    modules::hnsw_index::register(&db)?;
    #[cfg(feature = "ann_registry")]
    modules::ann_registry::register(&db)?;
    #[cfg(feature = "bitmap_index")]
    modules::bitmap_index::register(&db)?;
    #[cfg(feature = "quantile_sketch")]
    modules::quantile_sketch::register(&db)?;
    Ok(false)
}

/// Entry point called by SQLite when the extension is loaded.
///
/// # Safety
///
/// `db` must be a valid, open `sqlite3` connection, `pz_err_msg` a valid
/// pointer to an error-message slot (or null), and `p_api` the SQLite API
/// routine table passed by the loader. SQLite upholds these when it calls the
/// entry point; callers must not invoke it with other pointers.
#[cfg(feature = "loadable")]
#[no_mangle]
pub unsafe extern "C" fn sqlite3_extension_init(
    db: *mut ffi::sqlite3,
    pz_err_msg: *mut *mut c_char,
    p_api: *mut ffi::sqlite3_api_routines,
) -> c_int {
    Connection::extension_init2(db, pz_err_msg, p_api, init)
}
