#Requires -Version 5.1
<#
.SYNOPSIS
  Install the wasm64-submilli-linux-musl C/C++ and Rust toolchain on Windows (amd64).
.EXAMPLE
  irm https://github.com/wasmos-pkgs/toolchain/releases/latest/download/install.ps1 | iex
#>
[CmdletBinding()]
param(
    [string]$Prefix = $(if ($env:WASMOS_TOOLCHAIN_DIR) { $env:WASMOS_TOOLCHAIN_DIR } else { Join-Path $env:USERPROFILE ".wasmos\toolchain" }),
    [string]$RustupName = $(if ($env:WASMOS_RUSTUP_NAME) { $env:WASMOS_RUSTUP_NAME } else { "wasmos" }),
    [string]$Repo = $(if ($env:WASMOS_TOOLCHAIN_REPO) { $env:WASMOS_TOOLCHAIN_REPO } else { "wasmos-pkgs/toolchain" }),
    [string]$Release = $(if ($env:WASMOS_RELEASE_TAG) { $env:WASMOS_RELEASE_TAG } else { "0.2.0" }),
    [switch]$NoRustup
)

$ErrorActionPreference = "Stop"

if ([Environment]::OSVersion.Platform -ne [PlatformID]::Win32NT) {
    throw "Use install.sh on macOS or Linux."
}

$Arch = [Environment]::GetEnvironmentVariable("PROCESSOR_ARCHITEW6432")
if (-not $Arch) { $Arch = $env:PROCESSOR_ARCHITECTURE }
if ($Arch -ne "AMD64") {
    throw "The Windows toolchain release supports x86_64 (AMD64) only."
}
if ([string]::IsNullOrWhiteSpace($Prefix)) {
    throw "Install prefix must not be empty."
}
$Prefix = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Prefix)

# Windows PowerShell 5.1 may otherwise negotiate an obsolete TLS version.
[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
$Headers = @{ "User-Agent" = "wasmos-toolchain-installer" }

$HostId = "windows-amd64"
$ReleaseTag = $Release
if ($ReleaseTag -eq "latest") {
    $RelInfo = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/latest" -Headers $Headers
    $ReleaseTag = $RelInfo.tag_name
}
if ($ReleaseTag -notmatch "^[a-zA-Z0-9_][a-zA-Z0-9._-]*$") {
    throw "Invalid release tag: $ReleaseTag"
}

$PostlinkTag = if ($env:WASMOS_POSTLINK_TAG) { $env:WASMOS_POSTLINK_TAG } else { "postlink-0.1.0-abi2-r0" }
$LlvmTag     = if ($env:WASMOS_LLVM_TAG)     { $env:WASMOS_LLVM_TAG }     else { "llvm-21.1.8-abi2-r0" }
$MuslTag     = if ($env:WASMOS_MUSL_TAG)     { $env:WASMOS_MUSL_TAG }     else { "musl-1.2.5-abi2-r0" }
$LibcxxTag   = if ($env:WASMOS_LIBCXX_TAG)   { $env:WASMOS_LIBCXX_TAG }   else { "libcxx-21.1.8-abi2-r0" }
$RustcTag    = if ($env:WASMOS_RUSTC_TAG)    { $env:WASMOS_RUSTC_TAG }    else { "rustc-1.99.1-abi2-r0" }
$ZigTag      = if ($env:WASMOS_ZIG_TAG)      { $env:WASMOS_ZIG_TAG }      else { "zig-0.16.0-abi2-r0" }

$ZstdCmd = Get-Command zstd -ErrorAction SilentlyContinue
$TarCmd  = Get-Command tar  -ErrorAction SilentlyContinue
if (-not $TarCmd) {
    throw "Required tool 'tar' not found on PATH."
}

$ParentDir = Split-Path -Parent $Prefix
if ($ParentDir) { New-Item -ItemType Directory -Force -Path $ParentDir | Out-Null }
$TmpWork = Join-Path ([System.IO.Path]::GetTempPath()) ("wasmos-tc-" + [System.Guid]::NewGuid().ToString("N"))
$Stage   = Join-Path $ParentDir (".wasmos-toolchain-stage-" + [System.Guid]::NewGuid().ToString("N"))
$Backup  = $null
New-Item -ItemType Directory -Force -Path $TmpWork, (Join-Path $Stage "rustc") | Out-Null

function Expand-TarZst([string]$ArchivePath, [string]$DestDir) {
    New-Item -ItemType Directory -Force -Path $DestDir | Out-Null
    if ($ZstdCmd) {
        $TmpTar = "$ArchivePath.tar"
        & zstd -d -f -q $ArchivePath -o $TmpTar
        if ($LASTEXITCODE -ne 0) { throw "zstd failed on $ArchivePath" }
        & tar -xf $TmpTar -C $DestDir
        if ($LASTEXITCODE -ne 0) { throw "tar failed on $TmpTar" }
        Remove-Item -LiteralPath $TmpTar -Force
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

    if (-not (Test-Path -LiteralPath $SumsPath)) {
        Write-Host "==> Downloading SHA256SUMS.txt ($ReleaseTag)"
        Invoke-WebRequest -Uri "$Base/SHA256SUMS.txt" -Headers $Headers -OutFile $SumsPath -UseBasicParsing
    }

    Write-Host "==> Downloading $Asset ($ReleaseTag)"
    Invoke-WebRequest -Uri "$Base/$Asset" -Headers $Headers -OutFile $ArchivePath -UseBasicParsing

    $MatchesForAsset = @(Get-Content -LiteralPath $SumsPath | Where-Object { $_ -match ('^[0-9a-fA-F]{64}\s+' + [regex]::Escape($Asset) + '$') })
    if ($MatchesForAsset.Count -ne 1) {
        throw "Missing or ambiguous checksum for $Asset in SHA256SUMS.txt ($ReleaseTag)"
    }
    $Expected = ($MatchesForAsset[0] -split "\s+")[0]
    if ((Get-FileHash -LiteralPath $ArchivePath -Algorithm SHA256).Hash -ne $Expected) {
        throw "SHA-256 mismatch for $Asset; existing installation was not changed."
    }

    Expand-TarZst $ArchivePath $OutDir
    Remove-Item -LiteralPath $ArchivePath -Force
}

try {
    Write-Host "Installing WasmOS toolchain $ReleaseTag for $HostId into $Prefix"
    Download-And-Verify "$PostlinkTag-$HostId.tar.zst" $Stage
    Download-And-Verify "$LlvmTag-$HostId.tar.zst"     $Stage
    Download-And-Verify "$MuslTag-wasm64.tar.zst"      $Stage
    Download-And-Verify "$LibcxxTag-wasm64.tar.zst"    $Stage
    Download-And-Verify "$RustcTag-$HostId.tar.zst"    (Join-Path $Stage "rustc")
    Download-And-Verify "$ZigTag-$HostId.tar.zst"      $Stage

    # Place wasmos-postlink.exe beside clang.exe
    Copy-Item -Force (Join-Path $Stage "bin\wasmos-postlink.exe") (Join-Path $Stage "llvm\bin\wasmos-postlink.exe")

    # Place compiler-rt builtins in Clang's resource directory
    $ClangExe = Join-Path $Stage "llvm\bin\clang.exe"
    $ResDir = (& $ClangExe --target=wasm64-submilli-linux-musl -print-resource-dir).Trim()
    if ($LASTEXITCODE -ne 0 -or [string]::IsNullOrWhiteSpace($ResDir)) {
        throw "Staged clang.exe failed to report its resource directory."
    }
    $Builtins = Join-Path $Stage "sysroot\lib\libclang_rt.builtins-wasm64.a"
    New-Item -ItemType Directory -Force -Path (Join-Path $ResDir "lib\linux"), (Join-Path $ResDir "lib\wasm64-unknown-linux-musl") | Out-Null
    Copy-Item -Force $Builtins (Join-Path $ResDir "lib\linux\libclang_rt.builtins-wasm64.a")
    Copy-Item -Force $Builtins (Join-Path $ResDir "lib\wasm64-unknown-linux-musl\libclang_rt.builtins.a")

    # Verify staged executables before replacing any existing installation
    & (Join-Path $Stage "bin\wasmos-postlink.exe") --help | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "Staged wasmos-postlink.exe failed self-check." }
    & $ClangExe --version | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "Staged clang.exe failed self-check." }
    & (Join-Path $Stage "rustc\bin\rustc.exe") --version | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "Staged rustc.exe failed self-check." }
    & (Join-Path $Stage "bin\zig.exe") version | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "Staged zig.exe failed self-check." }

    # Swap into $Prefix on the same filesystem so failure never leaves a broken installation
    if (Test-Path -LiteralPath $Prefix) {
        $Backup = Join-Path $ParentDir (".wasmos-toolchain-old-" + [System.Guid]::NewGuid().ToString("N"))
        Move-Item -LiteralPath $Prefix -Destination $Backup
    }
    Move-Item -LiteralPath $Stage -Destination $Prefix
    if ($Backup -and (Test-Path -LiteralPath $Backup)) {
        Remove-Item -LiteralPath $Backup -Recurse -Force
        $Backup = $null
    }

    $RustupCmd = Get-Command rustup -ErrorAction SilentlyContinue
    if (-not $NoRustup -and $RustupCmd) {
        Write-Host "==> Linking rustup toolchain '$RustupName' -> $(Join-Path $Prefix 'rustc')"
        & rustup toolchain link $RustupName (Join-Path $Prefix "rustc")
    }

    Write-Host ""
    Write-Host "WasmOS toolchain $ReleaseTag installed to: $Prefix"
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
    if ($Backup -and (Test-Path -LiteralPath $Backup) -and -not (Test-Path -LiteralPath $Prefix)) {
        Move-Item -LiteralPath $Backup -Destination $Prefix -ErrorAction SilentlyContinue
    }
    if (Test-Path -LiteralPath $Stage) { Remove-Item -LiteralPath $Stage -Recurse -Force }
    if (Test-Path -LiteralPath $TmpWork) { Remove-Item -LiteralPath $TmpWork -Recurse -Force }
}
