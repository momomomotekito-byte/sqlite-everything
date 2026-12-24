# Runs every deterministic test suite against one built extension.
#
#   .\test\run_all.ps1 -Dll C:\path\to\sqlite_everything.dll
#
# Fuzzers are excluded (they take rounds/seeds); run them separately:
#   python test\fuzz_modules.py $Dll 20000
#   python test\deferred_safety_check.py  (needs the DLL too)
param(
    [Parameter(Mandatory = $true)]
    [string] $Dll
)

$Failed = 0
$Suites = @(
    "test_all.py", "test_modules.py", "test_core.py", "test_crypto.py",
    "test_geo.py", "test_ids.py", "test_json.py", "test_math.py", "test_net.py",
    "test_stats.py", "test_text.py", "test_time.py", "hnsw_storage.py",
    "col_store_vtab.py", "vector_vtab.py", "vector_scan.py", "ser_fmt_vectors.py",
    "sqlean_text.py", "sqlean_time.py", "sqlean_stats.py", "sqlean_hash.py", "sqlean_misc.py", "bson_codec.py", "bencode.py", "text_segment.py", "catalog.py", "json_schema.py", "redact.py", "original_codec.py", "original_text.py", "advanced_modules.py", "advanced_modules2.py", "comp_vfs.py", "enc_crypto.py", "enc_advanced.py", "enc_vfs.py",
    "api_stability.py", "cross_validation.py", "determinism.py", "crash_recovery.py", "soak.py",
    "self_heal.py", "verify_doc_examples.py"
)
foreach ($Script in $Suites) {
    $Path = Join-Path $PSScriptRoot $Script
    if (-not (Test-Path $Path)) {
        Write-Host "[skip] $Script (missing)"
        continue
    }
    Write-Host "=== $Script ==="
    python $Path $Dll
    if ($LASTEXITCODE -ne 0) {
        Write-Host "[FAIL] $Script"
        $Failed = 1
    }
}
exit $Failed
