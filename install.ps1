#Requires -Version 5.1
<#
.SYNOPSIS
  Install the wasm64-submilli-linux-musl C/C++ and Rust toolchain on Windows (amd64).
.EXAMPLE
  irm https://github.com/wasmos-pkgs/toolchain/releases/latest/download/install.ps1 | iex
#>
param(
    [string]$Prefix = $(if ($env:WASMOS_TOOLCHAIN_DIR) { $env:WASMOS_TOOLCHAIN_DIR } else { Join-Path $env:USERPROFILE ".wasmos\toolchain" }),
    [string]$RustupName = $(if ($env:WASMOS_RUSTUP_NAME) { $env:WASMOS_RUSTUP_NAME } else { "wasmos" }),
    [string]$Repo = $(if ($env:WASMOS_TOOLCHAIN_REPO) { $env:WASMOS_TOOLCHAIN_REPO } else { "wasmos-pkgs/toolchain" }),
    [string]$Release = $(if ($env:WASMOS_RELEASE_TAG) { $env:WASMOS_RELEASE_TAG } else { "0.2.0" }),
    [switch]$NoRustup
)

$ErrorActionPreference = "Stop"

$HostId = "windows-amd64"
$ReleaseTag  = $Release
$PostlinkTag = if ($env:WASMOS_POSTLINK_TAG) { $env:WASMOS_POSTLINK_TAG } else { "postlink-0.1.0-abi2-r0" }
$LlvmTag     = if ($env:WASMOS_LLVM_TAG)     { $env:WASMOS_LLVM_TAG }     else { "llvm-21.1.8-abi2-r0" }
$MuslTag     = if ($env:WASMOS_MUSL_TAG)     { $env:WASMOS_MUSL_TAG }     else { "musl-1.2.5-abi2-r0" }
$LibcxxTag   = if ($env:WASMOS_LIBCXX_TAG)   { $env:WASMOS_LIBCXX_TAG }   else { "libcxx-21.1.8-abi2-r0" }
$RustcTag    = if ($env:WASMOS_RUSTC_TAG)    { $env:WASMOS_RUSTC_TAG }    else { "rustc-1.94.1-abi2-r0" }

$ZstdCmd = Get-Command zstd -ErrorAction SilentlyContinue
$TarCmd  = Get-Command tar  -ErrorAction SilentlyContinue
if (-not $TarCmd) {
    throw "Required tool 'tar' not found on PATH."
}

$TmpWork = Join-Path ([System.IO.Path]::GetTempPath()) ("wasmos-tc-" + [System.Guid]::NewGuid().ToString("N"))
$Stage   = Join-Path $TmpWork "stage"
New-Item -ItemType Directory -Force -Path (Join-Path $Stage "rustc") | Out-Null

function Expand-TarZst([string]$ArchivePath, [string]$DestDir) {
    New-Item -ItemType Directory -Force -Path $DestDir | Out-Null
    if ($ZstdCmd) {
        $TmpTar = "$ArchivePath.tar"
        & zstd -d -f -q $ArchivePath -o $TmpTar
        if ($LASTEXITCODE -ne 0) { throw "zstd failed on $ArchivePath" }
        & tar -xf $TmpTar -C $DestDir
        if ($LASTEXITCODE -ne 0) { throw "tar failed on $TmpTar" }
        Remove-Item -Force $TmpTar
    } else {
        # Modern Windows 11 bsdtar supports --zstd natively
        & tar --zstd -xf $ArchivePath -C $DestDir
        if ($LASTEXITCODE -ne 0) {
            throw "tar --zstd failed. Install zstd (e.g. 'winget install facebook.zstd' or 'choco install zstandard')."
        }
    }
}

function Download-And-Verify([string]$Asset, [string]$OutDir) {
    $Base = "https://github.com/$Repo/releases/download/$ReleaseTag"
    $SumsPath = Join-Path $TmpWork "SHA256SUMS.txt"
    $ArchivePath = Join-Path $TmpWork $Asset

    if (-not (Test-Path $SumsPath)) {
        Write-Host "==> Downloading SHA256SUMS.txt ($ReleaseTag)"
        Invoke-WebRequest -Uri "$Base/SHA256SUMS.txt" -OutFile $SumsPath -UseBasicParsing
    }

    Write-Host "==> Downloading $Asset ($ReleaseTag)"
    Invoke-WebRequest -Uri "$Base/$Asset" -OutFile $ArchivePath -UseBasicParsing

    $Expected = $null
    foreach ($Line in Get-Content $SumsPath) {
        $Parts = $Line.Trim() -split "\s+"
        if ($Parts.Count -ge 2 -and $Parts[1] -eq $Asset) {
            $Expected = $Parts[0].ToLowerInvariant()
            break
        }
    }
    if (-not $Expected) {
        throw "$Asset not listed in SHA256SUMS.txt ($ReleaseTag)"
    }
    $Actual = (Get-FileHash -Path $ArchivePath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($Actual -ne $Expected) {
        throw "SHA-256 mismatch for $Asset (expected $Expected, got $Actual)"
    }

    Expand-TarZst $ArchivePath $OutDir
    Remove-Item -Force $ArchivePath
}

try {
    Write-Host "Installing WasmOS toolchain $ReleaseTag for $HostId into $Prefix"
    Download-And-Verify "$PostlinkTag-$HostId.tar.zst" $Stage
    Download-And-Verify "$LlvmTag-$HostId.tar.zst"     $Stage
    Download-And-Verify "$MuslTag-wasm64.tar.zst"      $Stage
    Download-And-Verify "$LibcxxTag-wasm64.tar.zst"    $Stage
    Download-And-Verify "$RustcTag-$HostId.tar.zst"    (Join-Path $Stage "rustc")

    # Place wasmos-postlink.exe beside clang.exe
    Copy-Item -Force (Join-Path $Stage "bin\wasmos-postlink.exe") (Join-Path $Stage "llvm\bin\wasmos-postlink.exe")

    # Place compiler-rt builtins in Clang's resource directory
    $ClangExe = Join-Path $Stage "llvm\bin\clang.exe"
    $ResDir = (& $ClangExe --target=wasm64-submilli-linux-musl -print-resource-dir).Trim()
    $Builtins = Join-Path $Stage "sysroot\lib\libclang_rt.builtins-wasm64.a"
    New-Item -ItemType Directory -Force -Path (Join-Path $ResDir "lib\linux"), (Join-Path $ResDir "lib\wasm64-unknown-linux-musl") | Out-Null
    Copy-Item -Force $Builtins (Join-Path $ResDir "lib\linux\libclang_rt.builtins-wasm64.a")
    Copy-Item -Force $Builtins (Join-Path $ResDir "lib\wasm64-unknown-linux-musl\libclang_rt.builtins.a")

    $ParentDir = Split-Path -Parent $Prefix
    if ($ParentDir) { New-Item -ItemType Directory -Force -Path $ParentDir | Out-Null }
    if (Test-Path $Prefix) { Remove-Item -Recurse -Force $Prefix }
    Move-Item -Path $Stage -Destination $Prefix

    $RustupCmd = Get-Command rustup -ErrorAction SilentlyContinue
    if (-not $NoRustup -and $RustupCmd) {
        Write-Host "==> Linking rustup toolchain '$RustupName' -> $(Join-Path $Prefix 'rustc')"
        & rustup toolchain link $RustupName (Join-Path $Prefix "rustc")
    }

    Write-Host ""
    Write-Host "WasmOS toolchain installed to: $Prefix"
    Write-Host ""
    Write-Host "1. Add the cross-compiler & linker wrappers to your PATH:"
    Write-Host "     `$env:PATH = `"$Prefix\bin;`$env:PATH`""
    Write-Host ""
    Write-Host "2. Compile C/C++ for WasmOS:"
    Write-Host "     wasm64-submilli-linux-musl-clang -O2 hello.c -o hello"
    Write-Host ""
    Write-Host "3. Compile Rust for WasmOS:"
    Write-Host "     cargo +$RustupName build --release --target wasm64-submilli-linux-musl"
} finally {
    if (Test-Path $TmpWork) { Remove-Item -Recurse -Force $TmpWork }
}
