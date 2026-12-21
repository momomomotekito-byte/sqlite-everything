param([switch]$Release)

$ErrorActionPreference = 'Stop'
$mingw = 'C:\Users\Administrator\AppData\Local\Microsoft\WinGet\Packages\BrechtSanders.WinLibs.POSIX.UCRT_Microsoft.Winget.Source_8wekyb3d8bbwe\mingw64\bin'
$env:Path = "$env:USERPROFILE\.cargo\bin;$mingw;$env:Path"
$env:CARGO_TARGET_DIR = 'C:\Users\Administrator\AppData\Local\Temp\opencode\sqlite-everything-target'

if ($Release) {
    cargo build --release
    $dll = Join-Path $env:CARGO_TARGET_DIR 'release\sqlite_everything.dll'
} else {
    cargo build
    $dll = Join-Path $env:CARGO_TARGET_DIR 'debug\sqlite_everything.dll'
}

Write-Host "built: $dll"
python test\test_all.py $dll
