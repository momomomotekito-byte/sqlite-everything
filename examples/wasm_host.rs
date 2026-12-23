//! Minimal static-link host: embeds SQLite through the normal rusqlite
//! dependency, registers every module of this crate on the connection and
//! runs a couple of functions.
//!
//! It builds and runs natively (`cargo run --example wasm_host`). The same
//! code runs under wasmtime after
//! `cargo build --target wasm32-wasip1 --example wasm_host --no-default-features
//! --features "text,json,stats,rusqlite/bundled"` with `tools/zigcc.bat` as the
//! C compiler (`CC_wasm32_wasip1`) - verified on 2026-12-20:
//! `wasmtime run target/wasm32-wasip1/debug/examples/wasm_host.wasm`.

use rusqlite::Connection;

fn main() -> rusqlite::Result<()> {
    let db = Connection::open_in_memory()?;
    sqlite_everything::register_on(&db)?;

    let median: f64 = db.query_row(
        "SELECT median(x) FROM (SELECT 1 x UNION ALL SELECT 3 UNION ALL SELECT 2)",
        [],
        |row| row.get(0),
    )?;
    println!("median(1,3,2) = {median}");

    let pretty: String =
        db.query_row(r#"SELECT json_pretty('{"b":[1,2],"a":true}')"#, [], |row| {
            row.get(0)
        })?;
    println!("json_pretty = {pretty}");

    let version: String = db.query_row("SELECT sx_version()", [], |row| row.get(0))?;
    println!("sx_version = {version}");
    Ok(())
}
