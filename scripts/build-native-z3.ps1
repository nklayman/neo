$ErrorActionPreference = 'Stop'

# Build Z3 as a native static library (libz3.lib) on Windows MSVC for self-contained releases.
#
# Environment variables:
#   Z3_VERSION     Z3 release tag version to build (default: 5.4.1, matching z3-sys 0.14.2)
#   OUT_DIR        Output directory for libz3.lib (default: <repo>\target\native-z3)
#   KEEP_Z3_BUILD  Set to 1 to retain intermediate src/build directories after build

$Z3Version = if ($env:Z3_VERSION) { $env:Z3_VERSION } else { "5.4.1" }
$RepoRoot = Split-Path -Parent $PSScriptRoot
$OutDir = if ($env:OUT_DIR) { $env:OUT_DIR } else { Join-Path $RepoRoot "target\native-z3" }
$KeepBuild = $env:KEEP_Z3_BUILD -eq "1"

$LibDest = Join-Path $OutDir "libz3.lib"
$VersionFile = Join-Path $OutDir ".version"

if ((Test-Path $LibDest) -and (Test-Path $VersionFile)) {
    $InstalledVersion = (Get-Content $VersionFile -Raw).Trim()
    if ($InstalledVersion -eq $Z3Version) {
        Write-Host "Using cached native Z3 $Z3Version at $LibDest"
        exit 0
    }
}

if (-not (Get-Command cmake -ErrorAction SilentlyContinue)) {
    throw "cmake not found in PATH"
}

Write-Host "Building native static Z3 $Z3Version for Windows..."
Write-Host "  out_dir: $OutDir"

New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$SrcDir = Join-Path $OutDir "src"
$BuildDir = Join-Path $OutDir "build"
$Tarball = Join-Path $OutDir "z3-$Z3Version.tar.gz"
$TarballUrl = "https://github.com/Z3Prover/z3/archive/refs/tags/z3-$Z3Version.tar.gz"

Remove-Item -Recurse -Force -ErrorAction SilentlyContinue $SrcDir, $BuildDir, $Tarball
New-Item -ItemType Directory -Force -Path $SrcDir, $BuildDir | Out-Null

Write-Host "Downloading $TarballUrl..."
$MaxAttempts = 3
for ($Attempt = 1; $Attempt -le $MaxAttempts; $Attempt++) {
    try {
        if (Get-Command curl.exe -ErrorAction SilentlyContinue) {
            & curl.exe -fsSL --retry 3 --retry-delay 2 $TarballUrl -o $Tarball
            if ($LASTEXITCODE -ne 0) {
                throw "curl.exe failed with exit code $LASTEXITCODE"
            }
        } else {
            Invoke-WebRequest -Uri $TarballUrl -OutFile $Tarball -UseBasicParsing
        }
        break
    } catch {
        if ($Attempt -eq $MaxAttempts) {
            throw
        }
        Start-Sleep -Seconds 2
    }
}

Write-Host "Extracting Z3 $Z3Version source..."
& tar.exe -xzf $Tarball -C $SrcDir --strip-components=1
if ($LASTEXITCODE -ne 0) {
    throw "tar.exe extraction failed with exit code $LASTEXITCODE"
}
Remove-Item -Force -ErrorAction SilentlyContinue $Tarball

$CmakeArgs = @(
    "-S", $SrcDir,
    "-B", $BuildDir,
    "-DCMAKE_BUILD_TYPE=Release",
    "-DCMAKE_MSVC_RUNTIME_LIBRARY=MultiThreadedDLL",
    "-DZ3_BUILD_LIBZ3_SHARED=OFF",
    "-DZ3_BUILD_EXECUTABLE=OFF",
    "-DZ3_BUILD_TEST_EXECUTABLES=OFF",
    "-DZ3_BUILD_PYTHON_BINDINGS=OFF",
    "-DZ3_BUILD_DOTNET_BINDINGS=OFF",
    "-DZ3_BUILD_JAVA_BINDINGS=OFF",
    "-DZ3_INCLUDE_GIT_HASH=OFF",
    "-DZ3_INCLUDE_GIT_DESCRIBE=OFF"
)

if (Get-Command ninja -ErrorAction SilentlyContinue) {
    $CmakeArgs += @("-G", "Ninja")
}

Write-Host "Configuring Z3 with CMake..."
& cmake @CmakeArgs
if ($LASTEXITCODE -ne 0) {
    throw "cmake configure failed with exit code $LASTEXITCODE"
}

Write-Host "Compiling libz3..."
& cmake --build $BuildDir --config Release --target libz3 --parallel
if ($LASTEXITCODE -ne 0) {
    throw "cmake build failed with exit code $LASTEXITCODE"
}

$Candidates = @(
    (Join-Path $BuildDir "libz3.lib"),
    (Join-Path $BuildDir "Release\libz3.lib")
)
$BuiltLib = $Candidates | Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $BuiltLib) {
    throw "expected static library libz3.lib not found under $BuildDir"
}

$TmpLib = Join-Path $OutDir "libz3.lib.tmp"
Copy-Item -Force $BuiltLib $TmpLib
Move-Item -Force $TmpLib $LibDest
Set-Content -Path $VersionFile -Value $Z3Version -NoNewline

if (-not $KeepBuild) {
    Write-Host "Cleaning up intermediate build directories..."
    Remove-Item -Recurse -Force -ErrorAction SilentlyContinue $SrcDir, $BuildDir
}

$SizeMb = [Math]::Round((Get-Item $LibDest).Length / 1MB, 2)
Write-Host "Successfully built native Z3 $Z3Version at $LibDest ($SizeMb MiB)"
