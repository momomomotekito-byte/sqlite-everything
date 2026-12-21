<#
.SYNOPSIS
    Profile-guided optimization (PGO) build of sqlite-everything.

.DESCRIPTION
    Two-stage build:
      1. instrumented build   (-C profile-generate)
      2. representative Python workloads run against the instrumented DLL
      3. llvm-profdata merge of the collected .profraw files
      4. optimized rebuild    (-C profile-use)
      5. benchmark via tools\bench_compare.py (falls back to tools\bench.py)

    All target directories are kept on an ASCII-only path: GNU ld on Windows
    cannot handle non-ASCII paths (same reason as in .cargo/config.toml).
    RUSTFLAGS / CARGO_ENCODED_RUSTFLAGS / CARGO_TARGET_DIR / LLVM_PROFILE_FILE
    are set only for the duration of this script and restored afterwards.

    Requires: a rustup-managed toolchain with llvm-tools-preview, Python on
    PATH and, for the x86_64-pc-windows-gnu target, MinGW-w64 on PATH.

.PARAMETER Workload
    Python scripts, relative to the repository root, executed with the
    instrumented DLL as their only argument. Default: test\test_modules.py.

.PARAMETER PgoRoot
    Workspace for profiles and target directories. Default:
    %LOCALAPPDATA%\Temp\opencode\sqlite-everything-pgo

.PARAMETER Clean
    Delete PgoRoot before starting (fresh build, no stale profiles).

.PARAMETER SkipTests
    Do not run test\test_modules.py against the final PGO DLL.

.PARAMETER SkipBench
    Do not run the benchmark at the end.

.PARAMETER BenchRepeat
    How many times to repeat the benchmark (default: 1).

.PARAMETER Force
    Keep going when a workload script exits non-zero.

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File tools\pgo.ps1

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File tools\pgo.ps1 -Clean -Workload test\test_modules.py,tools\bench.py -BenchRepeat 3
#>
[CmdletBinding()]
param(
    [string[]]$Workload = @('test\test_modules.py'),
    [string]$PgoRoot,
    [switch]$Clean,
    [switch]$SkipTests,
    [switch]$SkipBench,
    [int]$BenchRepeat = 1,
    [switch]$Force
)

$ErrorActionPreference = 'Stop'

# ---------------------------------------------------------------- helpers ----

function Write-Step {
    param([string]$Text)
    Write-Host ''
    Write-Host "==> $Text" -ForegroundColor Cyan
}

function Assert-ExitCode {
    param([string]$What)
    if ($LASTEXITCODE -ne 0) {
        throw "$What exited with code $LASTEXITCODE."
    }
}

function Test-AsciiPath {
    param([string]$Path)
    return ($Path -match '^[\x20-\x7E]+$')
}

function Invoke-Python {
    # Runs a Python script from the repository root and returns its exit code.
    # Out-Host keeps the native output out of the function's return value.
    param(
        [string]$Script,
        [string[]]$Arguments = @()
    )
    Push-Location $repo
    try {
        & python $Script @Arguments | Out-Host
        return $LASTEXITCODE
    } finally {
        Pop-Location
    }
}

function Invoke-BenchPy {
    param([string]$Dll)
    $benchPy = Join-Path $repo 'tools\bench.py'
    if (-not (Test-Path -LiteralPath $benchPy)) {
        Write-Warning 'tools\bench.py not found; skipping the fallback benchmark.'
        return
    }
    Write-Host "  running: python tools\bench.py $Dll"
    $code = Invoke-Python -Script $benchPy -Arguments @($Dll)
    if ($code -ne 0) {
        Write-Warning "tools\bench.py exited with code $code."
    }
}

function Invoke-BenchCompare {
    param([string]$Dll)
    $benchScript = Join-Path $repo 'tools\bench_compare.py'
    if (-not (Test-Path -LiteralPath $benchScript)) {
        Write-Warning 'tools\bench_compare.py not found; falling back to tools\bench.py.'
        Invoke-BenchPy -Dll $Dll
        return
    }

    # bench_compare.py hard-codes the DLL it loads in the OURS constant. Run a
    # patched temporary copy so the PGO build is measured without touching the
    # tracked file.
    $source = Get-Content -Raw -LiteralPath $benchScript
    $replacement = 'OURS = r"{0}"' -f $Dll.Replace('$', '$$')
    $patched = $source -replace '(?m)^OURS\s*=\s*r?"[^"]*"', $replacement

    if ($patched -ne $source) {
        $copy = Join-Path $PgoRoot 'bench_compare_pgo.py'
        Set-Content -LiteralPath $copy -Value $patched -Encoding utf8
        Write-Host "  running: python $copy"
        $code = Invoke-Python -Script $copy
    } else {
        Write-Warning 'Could not rewrite the OURS constant in bench_compare.py; running it unchanged (it may load a different DLL).'
        $code = Invoke-Python -Script $benchScript
    }

    if ($code -ne 0) {
        Write-Warning "bench_compare.py exited with code $code (it also needs the sqlean DLL at its configured path); falling back to tools\bench.py."
        Invoke-BenchPy -Dll $Dll
    }
}

# -------------------------------------------------------------- locations ----

$repo = Split-Path -Parent $PSScriptRoot
if (-not (Test-Path -LiteralPath (Join-Path $repo 'Cargo.toml'))) {
    throw "Cargo.toml not found next to $PSScriptRoot. Run this script from the repository's tools directory."
}

# Same PATH setup as build.ps1.
$cargoBin = Join-Path $env:USERPROFILE '.cargo\bin'
$mingw = 'C:\Users\Administrator\AppData\Local\Microsoft\WinGet\Packages\BrechtSanders.WinLibs.POSIX.UCRT_Microsoft.Winget.Source_8wekyb3d8bbwe\mingw64\bin'
foreach ($dir in @($cargoBin, $mingw)) {
    if ((Test-Path -LiteralPath $dir) -and ($env:Path -notlike "*$dir*")) {
        $env:Path = "$dir;$env:Path"
    }
}
if (-not (Test-Path -LiteralPath $mingw)) {
    Write-Warning "MinGW-w64 bin directory not found at $mingw; relying on the linker that is already on PATH."
}

$tempBase = if ($env:LOCALAPPDATA) { Join-Path $env:LOCALAPPDATA 'Temp\opencode' } else { [System.IO.Path]::GetTempPath() }
if (-not $PgoRoot) {
    $PgoRoot = Join-Path $tempBase 'sqlite-everything-pgo'
}
$PgoRoot = [System.IO.Path]::GetFullPath($PgoRoot)

if (-not (Test-AsciiPath $PgoRoot)) {
    throw "PgoRoot must be an ASCII-only path without spaces (GNU ld on Windows cannot handle non-ASCII paths): $PgoRoot. Pass an ASCII path via -PgoRoot."
}

$profileDir = Join-Path $PgoRoot 'profiles'
$targetGen = Join-Path $PgoRoot 'target-gen'
$targetUse = Join-Path $PgoRoot 'target-use'
$mergedProfile = Join-Path $PgoRoot 'merged.profdata'

if ($Clean -and (Test-Path -LiteralPath $PgoRoot)) {
    Write-Host "Removing $PgoRoot ..."
    Remove-Item -LiteralPath $PgoRoot -Recurse -Force
}
New-Item -ItemType Directory -Force -Path $profileDir | Out-Null
Get-ChildItem -LiteralPath $profileDir -Filter '*.profraw' -ErrorAction SilentlyContinue | Remove-Item -Force

# Save the environment so the caller's shell is left untouched.
$savedEnv = @{}
foreach ($name in @('RUSTFLAGS', 'CARGO_ENCODED_RUSTFLAGS', 'CARGO_TARGET_DIR', 'LLVM_PROFILE_FILE')) {
    $savedEnv[$name] = [Environment]::GetEnvironmentVariable($name)
}
if ($env:RUSTFLAGS) {
    Write-Warning "Overriding existing RUSTFLAGS for the PGO builds: $env:RUSTFLAGS"
}

# ------------------------------------------------------------------- main ----

$exitCode = 0
try {
    Write-Step 'Checking toolchain'
    foreach ($tool in @('cargo', 'rustc', 'python')) {
        if (-not (Get-Command $tool -ErrorAction SilentlyContinue)) {
            throw "'$tool' was not found on PATH."
        }
    }
    & rustc --version
    Assert-ExitCode 'rustc --version'

    $sysroot = (& rustc --print sysroot).Trim()
    Assert-ExitCode 'rustc --print sysroot'
    $hostTriple = ((& rustc -vV) | Where-Object { $_ -like 'host:*' } | Select-Object -First 1) -replace '^host:\s*', ''
    Assert-ExitCode 'rustc -vV'
    Write-Host "  sysroot: $sysroot"
    Write-Host "  host:    $hostTriple"

    if (Get-Command rustup -ErrorAction SilentlyContinue) {
        $installedComponents = @(& rustup component list --installed)
        Assert-ExitCode 'rustup component list --installed'
        if (($installedComponents -join "`n") -notmatch 'llvm-tools') {
            Write-Host '  llvm-tools-preview is not installed; running: rustup component add llvm-tools-preview'
            & rustup component add llvm-tools-preview
            if ($LASTEXITCODE -ne 0) {
                throw 'Could not install llvm-tools-preview. PGO needs llvm-profdata from the Rust toolchain; install it manually with: rustup component add llvm-tools-preview'
            }
        }
    } else {
        Write-Warning 'rustup was not found; assuming llvm-profdata ships with the toolchain.'
    }

    $profdataCandidates = @(Join-Path $sysroot "lib\rustlib\$hostTriple\bin\llvm-profdata.exe")
    $profdataCandidates += @(Get-ChildItem -Path (Join-Path $sysroot 'lib\rustlib') -Filter 'llvm-profdata.exe' -Recurse -ErrorAction SilentlyContinue | ForEach-Object { $_.FullName })
    $llvmProfdata = $profdataCandidates | Where-Object { $_ -and (Test-Path -LiteralPath $_) } | Select-Object -First 1
    if (-not $llvmProfdata) {
        throw "llvm-profdata.exe was not found in the Rust toolchain ($sysroot). PGO is not available in this environment; install it with: rustup component add llvm-tools-preview"
    }
    Write-Host "  llvm-profdata: $llvmProfdata"

    Write-Step 'Building the instrumented DLL (-C profile-generate)'
    $env:CARGO_TARGET_DIR = $targetGen
    Remove-Item Env:\CARGO_ENCODED_RUSTFLAGS -ErrorAction SilentlyContinue
    $env:LLVM_PROFILE_FILE = Join-Path $profileDir 'sx-%p-%m.profraw'
    $env:RUSTFLAGS = "-C profile-generate=$profileDir"
    Write-Host "  RUSTFLAGS=$env:RUSTFLAGS"
    Write-Host "  LLVM_PROFILE_FILE=$env:LLVM_PROFILE_FILE"
    Write-Host "  CARGO_TARGET_DIR=$targetGen"

    Push-Location $repo
    try {
        cargo build --release
    } finally {
        Pop-Location
    }
    if ($LASTEXITCODE -ne 0) {
        throw "The instrumented build failed. If the error mentions 'profile-generate' being unsupported, this toolchain does not support PGO; otherwise fix the build error and rerun."
    }
    $genDll = Join-Path $targetGen 'release\sqlite_everything.dll'
    if (-not (Test-Path -LiteralPath $genDll)) {
        throw "Instrumented DLL not found: $genDll"
    }

    Write-Step 'Collecting profile data with representative workloads'
    foreach ($script in $Workload) {
        $scriptPath = Join-Path $repo $script
        if (-not (Test-Path -LiteralPath $scriptPath)) {
            throw "Workload script not found: $scriptPath"
        }
        Write-Host "  running: python $script $genDll"
        $code = Invoke-Python -Script $scriptPath -Arguments @($genDll)
        if ($code -ne 0) {
            if ($Force) {
                Write-Warning "Workload '$script' exited with code $code; continuing because -Force was given."
            } else {
                throw "Workload '$script' exited with code $code. Fix it first, or pass -Force to collect profiles anyway."
            }
        }
    }

    $profrawFiles = @(Get-ChildItem -LiteralPath $profileDir -Filter '*.profraw' -ErrorAction SilentlyContinue)
    if ($profrawFiles.Count -eq 0) {
        throw "No .profraw files were produced in $profileDir. The instrumented DLL may not have been loaded (check the DLL argument of the workload), or LLVM_PROFILE_FILE was overridden."
    }
    Write-Host "  collected $($profrawFiles.Count) .profraw file(s)"

    Write-Step 'Merging profiles (llvm-profdata merge)'
    $profrawPaths = @($profrawFiles | ForEach-Object { $_.FullName })
    & $llvmProfdata merge -o $mergedProfile @profrawPaths
    Assert-ExitCode 'llvm-profdata merge'
    if (-not (Test-Path -LiteralPath $mergedProfile)) {
        throw "llvm-profdata did not produce $mergedProfile"
    }
    Write-Host "  merged profile: $mergedProfile"

    Write-Step 'Rebuilding with profile data (-C profile-use)'
    $env:CARGO_TARGET_DIR = $targetUse
    Remove-Item Env:\LLVM_PROFILE_FILE -ErrorAction SilentlyContinue
    $env:RUSTFLAGS = "-C profile-use=$mergedProfile -C llvm-args=-pgo-warn-missing-function -C llvm-args=-pgo-warn-mismatch"
    Write-Host "  RUSTFLAGS=$env:RUSTFLAGS"

    Push-Location $repo
    try {
        cargo build --release
    } finally {
        Pop-Location
    }
    if ($LASTEXITCODE -ne 0) {
        throw "The profile-use build failed. A 'function control flow change detected' error means the source changed between the instrumented and the optimized build; make the code stable and rerun with -Clean."
    }
    $pgoDll = Join-Path $targetUse 'release\sqlite_everything.dll'
    if (-not (Test-Path -LiteralPath $pgoDll)) {
        throw "PGO DLL not found: $pgoDll"
    }

    Write-Host ("  instrumented DLL: {0:N0} bytes" -f (Get-Item -LiteralPath $genDll).Length)
    Write-Host ("  PGO DLL:          {0:N0} bytes" -f (Get-Item -LiteralPath $pgoDll).Length)

    if (-not $SkipTests) {
        Write-Step 'Sanity-checking the PGO DLL'
        $testScript = Join-Path $repo 'test\test_modules.py'
        Write-Host "  running: python test\test_modules.py $pgoDll"
        $code = Invoke-Python -Script $testScript -Arguments @($pgoDll)
        if ($code -ne 0) {
            throw "test_modules.py failed against the PGO DLL (exit $code). The profile data may be stale or unrepresentative; try -Clean and rerun."
        }
    }

    if (-not $SkipBench) {
        Write-Step "Benchmarking the PGO DLL ($BenchRepeat run(s))"
        for ($run = 1; $run -le $BenchRepeat; $run++) {
            if ($BenchRepeat -gt 1) {
                Write-Host "  --- run $run / $BenchRepeat ---"
            }
            Invoke-BenchCompare -Dll $pgoDll
        }
        Write-Host '  Note: compare against a baseline run (same benchmark, non-PGO DLL) before trusting a difference; <1.3x is inside the noise band (docs/PERFORMANCE.md).'
    }

    Write-Step 'Done'
    Write-Host "  PGO DLL:        $pgoDll"
    Write-Host "  Merged profile: $mergedProfile"
    Write-Host "  Workspace:      $PgoRoot"
} catch {
    Write-Host ''
    Write-Host "PGO build failed: $($_.Exception.Message)" -ForegroundColor Red
    $exitCode = 1
} finally {
    foreach ($name in $savedEnv.Keys) {
        [Environment]::SetEnvironmentVariable($name, $savedEnv[$name])
    }
}

exit $exitCode
