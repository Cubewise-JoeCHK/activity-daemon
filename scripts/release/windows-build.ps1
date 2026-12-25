# windows-build.ps1 - build the activity-daemon Windows client exe on the
# Windows build box (cibuild).
#
# Invoked over SSH by scripts/release/windows-build-hop.sh (issue #155); also
# hand-runnable:
#   powershell -NoProfile -ExecutionPolicy Bypass -File windows-build.ps1 -Tag v0.3.5
#
# Delivery: the tagged commit arrives as a git bundle scp'd next to this
# script (the cibuild account has no GitHub credential); everything happens
# from the local bundle file - no network fetch, no credentials (#155, the
# allo #283 pattern).
#
# What it does (idempotent, fail-closed: any failed step exits nonzero):
#   1. locate git on PATH (machine-wide install; fail with an actionable
#      message when absent - no PortableGit download here, unlike allo,
#      because this box ships git)
#   2. clone the local bundle into $BuildDir\repo (or reuse the existing
#      clone and fetch the bundle's tags into it), then check out --force
#      --detach the exact $Tag commit and verify HEAD equals the tag commit
#   3. wipe stale dist/ so an old exe can never pass verification
#   4. ensure rustup with the stable-x86_64-pc-windows-gnu toolchain
#      (installs rustup to the user profile via win.rustup.rs when missing;
#      the GNU toolchain ships the MinGW linker, zero VS dependency - the
#      user's toolchain call, issue #155). MSVC is the documented fallback
#      only if a dependency fails to build under GNU.
#   4b. ensure a full mingw (pinned w64devkit SFX download when missing) on
#       PATH: rustup ships its GNU toolchain's dlltool.exe without the
#       as.exe companion the windows-rs crates' raw-dylib imports need, and
#       cc-rs (ring, libsqlite3-sys) needs gcc.exe for its C sources. With
#       a gcc.exe on PATH rustc switches to external-mingw mode, so the
#       linker is pinned to w64devkit's gcc; the w64devkit-trimmed
#       libgcc_eh.a (which rustc's std links) is staged from rustup's
#       self-contained lib set next to w64devkit's libgcc.a
#   5. cargo build --release -p activity-cli --target x86_64-pc-windows-gnu
#   6. verify the exe exists and is non-empty, stage it as
#      dist\activity-daemon-windows-x86_64.exe (the byte-identical asset
#      name the updater contract reads, crates/cli/src/update.rs) and smoke
#      it: --version must report the tag's version
#
# PowerShell 5.1 compatible (Windows built-in; the OpenSSH DefaultShell):
# no ternary, no ?? operator, no && / || chain operators, ASCII only.
# Run with -NoProfile.

param(
    [Parameter(Mandatory = $true)]
    [string]$Tag,
    [string]$BundlePath = "C:\cibuild\activity-daemon-build\activity-daemon.bundle",
    [string]$BuildDir = "C:\cibuild\activity-daemon-build"
)

$ErrorActionPreference = "Stop"

function Write-BuildLog([string]$Message) {
    Write-Output "[win-build] $Message"
}

# Fail-Build names the failing step and exits nonzero - the ssh caller logs it.
function Fail-Build([string]$Step, [string]$Message) {
    Write-Output "[win-build] FAILED step=$Step : $Message"
    exit 1
}

Write-BuildLog "building $Tag (bundle=$BundlePath build-dir=$BuildDir)"

# --- 1. locate git on PATH ---
$gitOnPath = Get-Command git.exe -ErrorAction SilentlyContinue
if (-not $gitOnPath) {
    Fail-Build "locate-git" "git.exe not on PATH - install Git for Windows machine-wide (C:\Program Files\Git) on this box and retry"
}
$git = $gitOnPath.Source
Write-BuildLog "git: $git"

# --- 2. clone or update from the local bundle, then check out the tag ---
# The bundle is uploaded fresh every run and is self-contained for $Tag, so a
# missing repo is cloned straight from the bundle file and an existing repo
# just fetches the bundle's tags - no remote, no credential (#155).
$repoDir = Join-Path $BuildDir "repo"
if (-not (Test-Path (Join-Path $repoDir ".git"))) {
    if (Test-Path $repoDir) {
        Remove-Item -Recurse -Force $repoDir
    }
    Write-BuildLog "cloning $BundlePath into $repoDir"
    & $git clone --no-checkout $BundlePath $repoDir
    if ($LASTEXITCODE -ne 0) {
        Fail-Build "clone" "git clone from bundle failed (exit $LASTEXITCODE) - check that $BundlePath exists and is a complete git bundle"
    }
}
else {
    Write-BuildLog "reusing existing clone at $repoDir (fetching tags from the bundle)"
}
& $git -C $repoDir fetch $BundlePath "+refs/tags/*:refs/tags/*" --force
if ($LASTEXITCODE -ne 0) {
    Fail-Build "fetch" "git fetch from bundle failed (exit $LASTEXITCODE) - is $BundlePath a complete bundle containing tag $Tag?"
}
& $git -C $repoDir checkout --force --detach $Tag
if ($LASTEXITCODE -ne 0) {
    Fail-Build "checkout" "git checkout $Tag failed (exit $LASTEXITCODE) - tag missing from the bundle?"
}
$headCommit = ([string](& $git -C $repoDir rev-parse HEAD)).Trim()
$tagCommit = ([string](& $git -C $repoDir rev-list -n 1 $Tag)).Trim()
if ($headCommit -ne $tagCommit) {
    Fail-Build "checkout" "HEAD $headCommit is not $Tag (commit $tagCommit) - refusing to build the wrong tree"
}
Write-BuildLog "repo at $Tag ($headCommit)"

Set-Location $repoDir

# --- 3. clean previous outputs (a stale exe must never pass verification) ---
$distDir = Join-Path $repoDir "dist"
if (Test-Path $distDir) {
    Remove-Item -Recurse -Force $distDir
}

# --- 4. ensure rustup with the stable-x86_64-pc-windows-gnu toolchain ---
$cargoBin = Join-Path $env:USERPROFILE ".cargo\bin"
$rustup = $null
$rustupOnPath = Get-Command rustup.exe -ErrorAction SilentlyContinue
if ($rustupOnPath) {
    $rustup = $rustupOnPath.Source
}
elseif (Test-Path (Join-Path $cargoBin "rustup.exe")) {
    $rustup = Join-Path $cargoBin "rustup.exe"
}
else {
    Write-BuildLog "rustup not found - installing to the user profile (win.rustup.rs)"
    $rustupInit = Join-Path $env:TEMP "rustup-init.exe"
    try {
        [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
        Invoke-WebRequest -Uri "https://win.rustup.rs/x86_64" -OutFile $rustupInit -UseBasicParsing
    }
    catch {
        Fail-Build "bootstrap-rustup" "rustup-init download failed: $($_.Exception.Message) - check outbound access to https://win.rustup.rs"
    }
    # GNU toolchain as the default from the start: it ships the MinGW linker
    # (rust-mingw), so proc macros and build scripts never need VS.
    & $rustupInit -y --default-toolchain stable-x86_64-pc-windows-gnu --profile minimal
    if ($LASTEXITCODE -ne 0) {
        Fail-Build "bootstrap-rustup" "rustup-init failed (exit $LASTEXITCODE) - check outbound access to static.rust-lang.org"
    }
    $rustup = Join-Path $cargoBin "rustup.exe"
    if (-not (Test-Path $rustup)) {
        Fail-Build "bootstrap-rustup" "rustup.exe not at $rustup after install"
    }
    $env:PATH = "$cargoBin;$env:PATH"
}
Write-BuildLog "rustup: $rustup"

& $rustup toolchain install stable-x86_64-pc-windows-gnu --profile minimal
if ($LASTEXITCODE -ne 0) {
    Fail-Build "rustup-toolchain" "rustup toolchain install stable-x86_64-pc-windows-gnu failed (exit $LASTEXITCODE) - check outbound access to static.rust-lang.org"
}
& $rustup default stable-x86_64-pc-windows-gnu
if ($LASTEXITCODE -ne 0) {
    Fail-Build "rustup-default" "rustup default stable-x86_64-pc-windows-gnu failed (exit $LASTEXITCODE)"
}
# Hard post-install guard (allo's python-pin pattern): the active toolchain
# must be the GNU one - a future rustup default change must never silently
# push the build onto the MSVC toolchain (which needs VS link.exe).
$active = ([string](& $rustup show active-toolchain)).Trim()
if ($LASTEXITCODE -ne 0) {
    Fail-Build "rustup-default" "rustup show active-toolchain failed (exit $LASTEXITCODE)"
}
Write-BuildLog "active toolchain: $active"
if ($active -notmatch 'stable-x86_64-pc-windows-gnu') {
    Fail-Build "rustup-default" "active toolchain is '$active', expected stable-x86_64-pc-windows-gnu - the GNU build must not fall back to MSVC (issue #155)"
}

# dlltool + as for raw-dylib imports (the windows-rs crates need them): the
# rustup GNU toolchain ships dlltool.exe WITHOUT its as.exe companion, so the
# import-library step dies with "dlltool ... CreateProcess". Bootstrap a full
# portable mingw binutils (pinned w64devkit SFX, the allo PortableGit
# bootstrap pattern) and put its bin first on PATH so both dlltool and as
# resolve from one matching set.
$w64DevKitDir = "C:\cibuild\w64devkit"
$w64DevKitUrl = "https://github.com/skeeto/w64devkit/releases/download/v2.12.1/w64devkit-x64-2.12.1.7z.exe"
$w64Bin = $null
foreach ($candidate in @((Join-Path $w64DevKitDir "bin"), (Join-Path $w64DevKitDir "w64devkit\bin"))) {
    if (Test-Path (Join-Path $candidate "as.exe")) { $w64Bin = $candidate; break }
}
if (-not $w64Bin) {
    Write-BuildLog "mingw binutils (as.exe) not found - bootstrapping w64devkit into $w64DevKitDir"
    $w64Sfx = Join-Path $env:TEMP "w64devkit-x64-2.12.1.7z.exe"
    try {
        [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
        Invoke-WebRequest -Uri $w64DevKitUrl -OutFile $w64Sfx -UseBasicParsing
    }
    catch {
        Fail-Build "bootstrap-mingw" "w64devkit download failed: $($_.Exception.Message) - check outbound access to https://github.com"
    }
    if (Test-Path $w64DevKitDir) {
        Remove-Item -Recurse -Force $w64DevKitDir
    }
    Write-BuildLog "extracting $w64Sfx (quiet, takes a minute)"
    $w64Extract = Start-Process -FilePath $w64Sfx -ArgumentList "-o$w64DevKitDir", "-y" -Wait -PassThru
    foreach ($candidate in @((Join-Path $w64DevKitDir "bin"), (Join-Path $w64DevKitDir "w64devkit\bin"))) {
        if (Test-Path (Join-Path $candidate "as.exe")) { $w64Bin = $candidate; break }
    }
    if (-not $w64Bin) {
        Fail-Build "bootstrap-mingw" "w64devkit extraction (SFX exit $($w64Extract.ExitCode)) produced no bin\as.exe under $w64DevKitDir - unexpected archive layout?"
    }
}
# The w64devkit set rides FIRST on PATH: cc-rs (ring, libsqlite3-sys)
# compiles C sources with gcc.exe, and the raw-dylib dlltool spawns its
# as.exe via PATH. A gcc.exe on PATH also flips rustc into external-mingw
# mode, so the linker is pinned to this gcc via
# CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER.
$env:PATH = "$w64Bin;$env:PATH"
Write-BuildLog "mingw on PATH: $w64Bin"

$w64Dlltool = Join-Path $w64Bin "dlltool.exe"
if (-not (Test-Path $w64Dlltool)) {
    Fail-Build "dlltool-locate" "dlltool.exe not at $w64Dlltool - unexpected w64devkit layout"
}
$env:RUSTFLAGS = "-C dlltool=$w64Dlltool"
$env:CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER = "gcc"
Write-BuildLog "dlltool: $w64Dlltool"

# w64devkit's gcc trims libgcc_eh.a, which rustc's windows-gnu std links
# (-lgcc_eh). Stage rustup's copy next to w64devkit's libgcc.a - ld's search
# paths accumulate left-to-right, so a trailing -L never applies to the
# earlier -lgcc_eh; the gcc-internal lib dir is searched unconditionally.
$rustupSelfContainedLib = Join-Path $env:USERPROFILE ".rustup\toolchains\stable-x86_64-pc-windows-gnu\lib\rustlib\x86_64-pc-windows-gnu\lib\self-contained"
if (-not (Test-Path (Join-Path $rustupSelfContainedLib "libgcc_eh.a"))) {
    Fail-Build "rustup-libs" "libgcc_eh.a not at $rustupSelfContainedLib - the rustup GNU toolchain install is incomplete"
}
$w64Root = Split-Path $w64Bin
$gccLibDir = $null
foreach ($candidate in (Get-ChildItem (Join-Path $w64Root "lib\gcc\x86_64-w64-mingw32") -Directory -ErrorAction SilentlyContinue)) {
    if (Test-Path (Join-Path $candidate.FullName "libgcc.a")) { $gccLibDir = $candidate.FullName; break }
}
if (-not $gccLibDir) {
    Fail-Build "mingw-libgcc" "no libgcc.a under $w64Root\lib\gcc\x86_64-w64-mingw32 - unexpected w64devkit layout"
}
Copy-Item (Join-Path $rustupSelfContainedLib "libgcc_eh.a") $gccLibDir -Force
Write-BuildLog "libgcc_eh staged into $gccLibDir"

# --- 5. build the client exe for the GNU target ---
& cargo build --release -p activity-cli --target x86_64-pc-windows-gnu
if ($LASTEXITCODE -ne 0) {
    Fail-Build "cargo-build" "cargo build --release -p activity-cli --target x86_64-pc-windows-gnu failed (exit $LASTEXITCODE) - if a dependency fails under GNU, switch to the MSVC fallback: install the MSVC host toolchain (rustup toolchain install stable-x86_64-pc-windows-msvc), rustup default it, and drop --target (VS 2022 BuildTools is machine-wide)"
}

# --- 6. verify, stage as the contract asset name, smoke the version ---
# The updater contract (crates/cli/src/update.rs) reads exactly
# activity-daemon-windows-x86_64.exe[.sha256] from the release.
$builtExe = Join-Path $repoDir "target\x86_64-pc-windows-gnu\release\activity-daemon.exe"
if (-not (Test-Path $builtExe)) {
    Fail-Build "verify" "missing build output: $builtExe"
}
if ((Get-Item $builtExe).Length -le 0) {
    Fail-Build "verify" "zero-byte build output: $builtExe"
}
New-Item -ItemType Directory -Force -Path $distDir | Out-Null
$assetExe = Join-Path $distDir "activity-daemon-windows-x86_64.exe"
Copy-Item $builtExe $assetExe -Force
Write-BuildLog "built asset=$((Get-Item $assetExe).Length) bytes at $assetExe"

$versionOutput = ([string](& $assetExe --version)).Trim()
if ($LASTEXITCODE -ne 0) {
    Fail-Build "smoke" "activity-daemon.exe --version failed (exit $LASTEXITCODE) - binary does not run (AV/EDR? see the 2026-11-06 incident)"
}
Write-BuildLog "smoke: $versionOutput"
$versionMatch = $versionOutput | Select-String -Pattern '\d+\.\d+\.\d+' -AllMatches
if (-not $versionMatch -or $versionMatch.Matches.Count -eq 0) {
    Fail-Build "smoke" "activity-daemon.exe --version output unparseable: '$versionOutput'"
}
$exeVersion = $versionMatch.Matches[0].Value
$expectedVersion = $Tag.TrimStart("v")
if ($exeVersion -ne $expectedVersion) {
    Fail-Build "smoke" "exe version $exeVersion does not match tag version $expectedVersion - refusing to ship the wrong build"
}

Write-BuildLog "OK: $assetExe built and smoke-verified at $Tag (version $exeVersion)"
exit 0
