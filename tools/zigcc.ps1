# Use Zig's bundled wasi-libc as the C compiler for wasm32-wasip1 builds.
#
# The Rust toolchain has no C headers for wasm32-wasip1, but Zig ships
# wasi-libc. Zig names the platform "wasi" while rustc says "wasip1", so this
# wrapper rewrites only the --target argument (paths are left untouched) and
# disables Zig's default UBSan instrumentation (its handlers are not linked in).
#
# Run it through zigcc.bat: cc-rs needs CC to be a single executable path, so a
# multi-word value like "powershell ... -File zigcc.ps1" is silently ignored
# (the host compiler is used instead, producing COFF objects that rust-lld
# cannot link into a wasm module).
#
#   $env:CC_wasm32_wasip1 = "<repo>\tools\zigcc.bat"
#   $env:AR_wasm32_wasip1 = "<LLVM>\bin\llvm-ar.exe"
#   cargo build --target wasm32-wasip1 --example wasm_host `
#       --no-default-features --features "text,json,stats,rusqlite/bundled"
#   wasmtime run target/wasm32-wasip1/debug/examples/wasm_host.wasm
$fixed = @('-fno-sanitize=undefined') + @($args | ForEach-Object { if ($_ -like '--target=wasm32-wasip1*') { '--target=wasm32-wasi' } else { $_ } })
& zig cc @fixed
exit $LASTEXITCODE
