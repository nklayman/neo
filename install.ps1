$ErrorActionPreference = 'Stop'

# Installer for the Neo HDL compiler and LSP CLI (neo.exe) on Windows.
# Environment variables:
#   NEO_VERSION           Release version or tag to install (default: latest)
#   NEO_INSTALL_DIR       Install directory (default: $env:USERPROFILE\.neo\bin)
#   NEO_STATE_DIR         State directory (default: $env:USERPROFILE\.neo)
#   NEO_NO_MODIFY_PATH    Set to 1 to skip updating User PATH
#   NEO_NO_AUTO_UPDATE    Set to 1 to disable automatic updates
#   NEO_REPO              GitHub repository (default: nklayman/neo)
#   NEO_RELEASE_BASE_URL  Override base URL for release assets and checksums.txt

function Test-Truthy {
    param([string]$Value)
    if ([string]::IsNullOrWhiteSpace($Value)) { return $false }
    switch ($Value.Trim().ToLowerInvariant()) {
        '1' { return $true }
        'true' { return $true }
        'yes' { return $true }
        'on' { return $true }
        default { return $false }
    }
}

function Get-NormalizedTag {
    param([string]$Version)
    $trimmed = $Version.Trim()
    if ($trimmed.StartsWith('v')) { return $trimmed }
    if ($trimmed.StartsWith('V')) { return 'v' + $trimmed.Substring(1) }
    return 'v' + $trimmed
}

function Copy-OrDownloadFile {
    param(
        [string]$Uri,
        [string]$OutFile
    )
    if ($Uri.StartsWith('file://')) {
        $localPath = ([System.Uri]$Uri).LocalPath
        Copy-Item -Force -LiteralPath $localPath -Destination $OutFile
        return
    }
    $ProgressPreference = 'SilentlyContinue'
    [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12 -bor [Net.SecurityProtocolType]::Tls13
    Invoke-WebRequest -Uri $Uri -OutFile $OutFile -UseBasicParsing
}

function Get-WindowsTarget {
    $Arch = $null
    try {
        $Arch = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString()
    } catch {
        $Arch = $null
    }
    if ([string]::IsNullOrWhiteSpace($Arch)) {
        $Arch = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }
    }
    switch ($Arch.Trim().ToUpperInvariant()) {
        'ARM64' { return 'aarch64-pc-windows-msvc' }
        'X64'   { return 'x86_64-pc-windows-msvc' }
        'AMD64' { return 'x86_64-pc-windows-msvc' }
        default { throw "Unsupported Windows architecture: $Arch" }
    }
}

$Version = if ($env:NEO_VERSION) { $env:NEO_VERSION.Trim() } else { 'latest' }
$InstallDir = if ($env:NEO_INSTALL_DIR) { $env:NEO_INSTALL_DIR.Trim() } else { Join-Path $env:USERPROFILE '.neo\bin' }
$StateDir = if ($env:NEO_STATE_DIR) { $env:NEO_STATE_DIR.Trim() } else { Join-Path $env:USERPROFILE '.neo' }
$NoModifyPath = Test-Truthy $env:NEO_NO_MODIFY_PATH
$NoAutoUpdate = Test-Truthy $env:NEO_NO_AUTO_UPDATE
$Repo = if ($env:NEO_REPO) { $env:NEO_REPO.Trim() } else { 'nklayman/neo' }
$BaseUrl = if ($env:NEO_RELEASE_BASE_URL) { $env:NEO_RELEASE_BASE_URL.Trim().TrimEnd('/') } else { '' }

$Target = Get-WindowsTarget
$BinName = 'neo.exe'

$TempDir = Join-Path ([System.IO.Path]::GetTempPath()) ("neo-install-" + [System.Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Force -Path $TempDir | Out-Null

try {
    if ($BaseUrl) {
        $ChecksumsUrl = "$BaseUrl/checksums.txt"
    } elseif ($Version -eq 'latest') {
        $ChecksumsUrl = "https://github.com/$Repo/releases/latest/download/checksums.txt"
    } else {
        $Tag = Get-NormalizedTag $Version
        $ChecksumsUrl = "https://github.com/$Repo/releases/download/$Tag/checksums.txt"
    }

    $ChecksumsFile = Join-Path $TempDir 'checksums.txt'
    Write-Host "Downloading Neo release metadata for $Target..."
    Copy-OrDownloadFile -Uri $ChecksumsUrl -OutFile $ChecksumsFile

    $Pattern = "^([0-9a-fA-F]{64})\s+\*?(.+-" + [regex]::Escape($Target) + "\.zip)$"
    $MatchLine = Get-Content -LiteralPath $ChecksumsFile | ForEach-Object {
        if ($_ -match $Pattern) {
            [PSCustomObject]@{
                Sha256 = $Matches[1].ToLowerInvariant()
                Name   = [System.IO.Path]::GetFileName($Matches[2].Trim())
            }
        }
    } | Select-Object -First 1

    if (-not $MatchLine) {
        throw "No release artifact found for target $Target in checksums.txt"
    }

    $ExpectedSha = $MatchLine.Sha256
    $AssetName = $MatchLine.Name

    if ($BaseUrl) {
        $AssetUrl = "$BaseUrl/$AssetName"
    } elseif ($Version -eq 'latest') {
        $AssetUrl = "https://github.com/$Repo/releases/latest/download/$AssetName"
    } else {
        $Tag = Get-NormalizedTag $Version
        $AssetUrl = "https://github.com/$Repo/releases/download/$Tag/$AssetName"
    }

    $ArchivePath = Join-Path $TempDir $AssetName
    Write-Host "Downloading $AssetName..."
    Copy-OrDownloadFile -Uri $AssetUrl -OutFile $ArchivePath

    $ActualSha = (Get-FileHash -LiteralPath $ArchivePath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($ActualSha -ne $ExpectedSha) {
        throw "SHA-256 checksum mismatch for $AssetName (expected $ExpectedSha, got $ActualSha)"
    }

    $ExtractDir = Join-Path $TempDir 'extract'
    New-Item -ItemType Directory -Force -Path $ExtractDir | Out-Null
    Expand-Archive -LiteralPath $ArchivePath -DestinationPath $ExtractDir -Force

    $StagedBin = Join-Path $ExtractDir $BinName
    if (-not (Test-Path -LiteralPath $StagedBin)) {
        $StagedBin = Get-ChildItem -LiteralPath $ExtractDir -Filter $BinName -Recurse -File | Select-Object -First 1 -ExpandProperty FullName
    }
    if (-not $StagedBin -or -not (Test-Path -LiteralPath $StagedBin)) {
        throw "Archive $AssetName did not contain $BinName"
    }

    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    $DestBin = Join-Path $InstallDir $BinName
    $TmpInstall = Join-Path $InstallDir (".neo.tmp." + $PID + ".exe")
    Copy-Item -Force -LiteralPath $StagedBin -Destination $TmpInstall

    if (Test-Path -LiteralPath $DestBin) {
        $Backup = "$DestBin.old"
        Remove-Item -Force -ErrorAction SilentlyContinue -LiteralPath $Backup
        try {
            Move-Item -Force -LiteralPath $DestBin -Destination $Backup
        } catch {
            Remove-Item -Force -ErrorAction SilentlyContinue -LiteralPath $TmpInstall
            throw
        }
        try {
            Move-Item -Force -LiteralPath $TmpInstall -Destination $DestBin
        } catch {
            Move-Item -Force -ErrorAction SilentlyContinue -LiteralPath $Backup -Destination $DestBin
            Remove-Item -Force -ErrorAction SilentlyContinue -LiteralPath $TmpInstall
            throw
        }
        Remove-Item -Force -ErrorAction SilentlyContinue -LiteralPath $Backup
    } else {
        Move-Item -Force -LiteralPath $TmpInstall -Destination $DestBin
    }

    New-Item -ItemType Directory -Force -Path $StateDir | Out-Null
    $NowEpoch = [DateTimeOffset]::UtcNow.ToUnixTimeSeconds()
    $StateObj = [ordered]@{
        auto_update      = (-not $NoAutoUpdate)
        last_check_epoch = $NowEpoch
    }
    $StateJson = ($StateObj | ConvertTo-Json) + "`n"
    $StatePath = Join-Path $StateDir 'update-state.json'
    Set-Content -LiteralPath $StatePath -Value $StateJson -Encoding UTF8 -NoNewline

    $PathAdded = $false
    if (-not $NoModifyPath) {
        $UserPath = [Environment]::GetEnvironmentVariable('Path', 'User')
        $Entries = @()
        if ($UserPath) {
            $Entries = $UserPath -split ';' | Where-Object { $_ -ne '' }
        }
        $NormInstall = $InstallDir.TrimEnd('\')
        $AlreadyPresent = $Entries | Where-Object { $_.TrimEnd('\') -ieq $NormInstall }
        if (-not $AlreadyPresent) {
            $NewUserPath = (@($InstallDir) + $Entries) -join ';'
            [Environment]::SetEnvironmentVariable('Path', $NewUserPath, 'User')
            $PathAdded = $true
        }
    }

    $CurrentEntries = ($env:Path -split ';') | Where-Object { $_ -ne '' }
    if (-not ($CurrentEntries | Where-Object { $_.TrimEnd('\') -ieq $InstallDir.TrimEnd('\') })) {
        $env:Path = "$InstallDir;$env:Path"
    }

    $InstalledVer = (& $DestBin --version 2>$null | Out-String).Trim()
    Write-Host ""
    if ($InstalledVer) {
        Write-Host "Installed $InstalledVer to $DestBin"
    } else {
        Write-Host "Installed neo to $DestBin"
    }

    if ($NoAutoUpdate) {
        Write-Host "Automatic updates: disabled (enable later with 'neo update --auto on')"
    } else {
        Write-Host "Automatic updates: enabled (manage with 'neo update --auto on|off' or 'neo update')"
    }

    if ($PathAdded) {
        Write-Host "Added $InstallDir to your User PATH. Open a new terminal window if another shell cannot find 'neo'."
    }
} finally {
    Remove-Item -Recurse -Force -ErrorAction SilentlyContinue -LiteralPath $TempDir
}
