$ErrorActionPreference = "Stop"
try {
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
} catch {}

$Repo = "zennbuilds/kanso-try"
$Target = "x86_64-pc-windows-msvc"
$BinDir = Join-Path $env:LOCALAPPDATA "kanso-try\bin"
$BinPath = Join-Path $BinDir "kanso-try.exe"

New-Item -ItemType Directory -Force -Path $BinDir | Out-Null

function Install-FromRelease {
    $Version = if ($env:KANSO_TRY_VERSION) { $env:KANSO_TRY_VERSION } else { "latest" }
    $BaseUrl = if ($Version -eq "latest") {
        "https://github.com/$Repo/releases/latest/download"
    } else {
        "https://github.com/$Repo/releases/download/$Version"
    }
    $Asset = "kanso-try-$Target.zip"
    $Url = "$BaseUrl/$Asset"
    $SumsUrl = "$BaseUrl/SHA256SUMS"
    $TmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("kanso-try-" + [System.Guid]::NewGuid().ToString("N"))
    New-Item -ItemType Directory -Force -Path $TmpDir | Out-Null
    $PrevProgress = $ProgressPreference
    $ProgressPreference = "SilentlyContinue"
    try {
        $Zip = Join-Path $TmpDir "kanso-try.zip"
        Invoke-WebRequest -Uri $Url -OutFile $Zip -UseBasicParsing
        try {
            $SumsFile = Join-Path $TmpDir "SHA256SUMS"
            Invoke-WebRequest -Uri $SumsUrl -OutFile $SumsFile -UseBasicParsing
            $ExpectedLine = Get-Content $SumsFile | Where-Object { $_ -match ("\s+\*?" + [regex]::Escape($Asset) + "$") } | Select-Object -First 1
            if ($ExpectedLine) {
                $Expected = ($ExpectedLine.Trim() -split '\s+')[0].ToLowerInvariant()
                $Actual = (Get-FileHash -Algorithm SHA256 -Path $Zip).Hash.ToLowerInvariant()
                if ($Actual -ne $Expected) {
                    throw "SHA-256 checksum mismatch for $Asset (expected $Expected, got $Actual)"
                }
            }
        } catch {
            if ($_.Exception.Message -like "SHA-256 checksum mismatch*") {
                throw
            }
        }
        Expand-Archive -Path $Zip -DestinationPath $TmpDir -Force
        Copy-Item -Path (Join-Path $TmpDir "kanso-try.exe") -Destination $BinPath -Force
        return $true
    } catch {
        if ($_.Exception.Message -like "SHA-256 checksum mismatch*") {
            throw
        }
        return $false
    } finally {
        $ProgressPreference = $PrevProgress
        Remove-Item -Recurse -Force $TmpDir -ErrorAction SilentlyContinue
    }
}

function Install-FromSource {
    if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
        return $false
    }
    if ($PSScriptRoot) {
        $Manifest = Join-Path $PSScriptRoot "Cargo.toml"
        if (Test-Path $Manifest) {
            Write-Host "Building kanso-try from local checkout..."
            cargo build --release --manifest-path $Manifest
            Copy-Item -Path (Join-Path $PSScriptRoot "target\release\kanso-try.exe") -Destination $BinPath -Force
            return $true
        }
    }
    Write-Host "Installing kanso-try from GitHub source via cargo..."
    cargo install --git "https://github.com/$Repo.git" --locked
    $CargoBin = Join-Path $env:USERPROFILE ".cargo\bin\kanso-try.exe"
    if (Test-Path $CargoBin) {
        Copy-Item -Path $CargoBin -Destination $BinPath -Force
        return $true
    }
    return $false
}

$Installed = $false
if ($env:KANSO_TRY_FROM_SOURCE -ne "1") {
    $Installed = Install-FromRelease
}
if (-not $Installed) {
    $Installed = Install-FromSource
}
if (-not $Installed) {
    throw "Could not download prebuilt kanso-try binary and cargo is not installed. Install Rust from https://rustup.rs/ or grab a release from https://github.com/$Repo/releases."
}

function Add-ToPathSafe([string]$Existing, [string]$Dir) {
    $Normalized = $Dir.TrimEnd('\')
    $Entries = @()
    if ($Existing) {
        $Entries = $Existing.Split(';', [System.StringSplitOptions]::RemoveEmptyEntries) | ForEach-Object { $_.TrimEnd('\') }
    }
    if ($Entries -notcontains $Normalized) {
        $Updated = (@($Entries) + $Normalized) -join ';'
        return @{ Changed = $true; Value = $Updated }
    }
    return @{ Changed = $false; Value = $Existing }
}

$UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
$PathUpdate = Add-ToPathSafe $UserPath $BinDir
if ($PathUpdate.Changed) {
    [Environment]::SetEnvironmentVariable("Path", $PathUpdate.Value, "User")
    Write-Host "Added $BinDir to your user PATH (new terminals will pick it up automatically)."
}
$SessionUpdate = Add-ToPathSafe $env:Path $BinDir
if ($SessionUpdate.Changed) {
    $env:Path = $SessionUpdate.Value
}

Write-Host ""
Write-Host "Opening Try Kanso OS..."
Write-Host "Tip: run kanso-try anytime to try again, or kanso-try uninstall to clean up."
Write-Host ""
& $BinPath @args
