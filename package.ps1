param(
    [string]$OutDir = (Join-Path $PSScriptRoot 'dist'),
    [switch]$SkipBuild,
    [switch]$SkipDownloads,
    [switch]$RefreshTools
)

$ErrorActionPreference = 'Stop'
$cargoBinCandidates = @()
if ($env:CARGO_HOME) { $cargoBinCandidates += (Join-Path $env:CARGO_HOME 'bin') }
$cargoBinCandidates += 'D:\Tools\rust\.cargo\bin'
$cargoBinCandidates += (Join-Path $env:USERPROFILE '.cargo\bin')
$cargoBin = $cargoBinCandidates | Where-Object { Test-Path $_ } | Select-Object -First 1
if ($cargoBin) {
    $env:PATH = "$cargoBin;D:\Tools\MinGW\bin;$env:PATH"
} else {
    $env:PATH = "D:\Tools\MinGW\bin;$env:PATH"
}
$manifest = Join-Path $PSScriptRoot 'Cargo.toml'
$releaseExe = Join-Path $PSScriptRoot 'target\release\hustfy.exe'
$cacheDir = Join-Path $PSScriptRoot 'target\tool-cache'
$staging = Join-Path $OutDir 'staging\Hustfy'
$toolsDir = Join-Path $staging 'tools'
$dataDir = Join-Path $staging 'data'

if (-not $SkipBuild) {
    Write-Host 'Building Hustfy release binary...'
    cargo build --release --manifest-path $manifest
    if ($LASTEXITCODE -ne 0) {
        throw "cargo build --release failed with exit code $LASTEXITCODE"
    }
}

if (-not (Test-Path $releaseExe)) {
    throw "Release binary not found at $releaseExe"
}

$innoCandidates = @(
    'D:\Tools\Inno Setup 6\ISCC.exe',
    'C:\Program Files (x86)\Inno Setup 6\ISCC.exe',
    'C:\Program Files\Inno Setup 6\ISCC.exe',
    "$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe"
)
$iscc = $innoCandidates | Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $iscc) {
    $cmd = Get-Command iscc -ErrorAction SilentlyContinue
    if ($cmd) { $iscc = $cmd.Source }
}
if (-not $iscc) {
    throw 'Inno Setup 6 (ISCC.exe) not found. Install it with: winget install -e --id JRSoftware.InnoSetup --scope user'
}

if (Test-Path (Join-Path $OutDir 'staging')) {
    Remove-Item -Path (Join-Path $OutDir 'staging') -Recurse -Force
}
New-Item -ItemType Directory -Path $staging -Force | Out-Null
New-Item -ItemType Directory -Path $toolsDir -Force | Out-Null
New-Item -ItemType Directory -Path $dataDir -Force | Out-Null

Copy-Item -Path $releaseExe -Destination (Join-Path $staging 'hustfy.exe') -Force
Set-Content -Path (Join-Path $staging 'hustfy.portable') -Value 'portable' -Encoding ASCII
foreach ($doc in @('LICENSE', 'THIRD_PARTY_LICENSES.md')) {
    $docPath = Join-Path $PSScriptRoot $doc
    if (Test-Path -LiteralPath $docPath) {
        Copy-Item -LiteralPath $docPath -Destination (Join-Path $staging $doc) -Force
    }
}

if (-not $SkipDownloads) {
    New-Item -ItemType Directory -Path $cacheDir -Force | Out-Null

    function Get-Utf8ResponseText {
        param([Parameter(Mandatory = $true)]$Response)
        if ($Response.Content -is [byte[]]) {
            return [System.Text.Encoding]::UTF8.GetString($Response.Content)
        }
        return [string]$Response.Content
    }

    function Test-Sha256File {
        param(
            [Parameter(Mandatory = $true)][string]$FilePath,
            [Parameter(Mandatory = $true)][string]$ExpectedHex,
            [Parameter(Mandatory = $true)][string]$Label
        )
        $expected = $ExpectedHex.ToLowerInvariant()
        $actual = (Get-FileHash -LiteralPath $FilePath -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($actual -ne $expected) {
            Remove-Item -LiteralPath $FilePath -Force -ErrorAction SilentlyContinue
            throw "$Label SHA-256 mismatch (expected $expected, got $actual)"
        }
        Write-Host "Verified $Label SHA-256"
    }

    $cachedYtdlp = Join-Path $cacheDir 'yt-dlp.exe'
    if ($RefreshTools -or -not (Test-Path $cachedYtdlp) -or (Get-Item $cachedYtdlp).Length -lt 1000000) {
        Write-Host 'Downloading yt-dlp.exe...'
        $ytTmp = "$cachedYtdlp.tmp"
        try {
            $rel = Invoke-RestMethod -Uri 'https://api.github.com/repos/yt-dlp/yt-dlp/releases/latest' `
                -Headers @{ 'User-Agent' = 'Hustfy-Packager'; 'Accept' = 'application/vnd.github+json' }
            $asset = $rel.assets | Where-Object { $_.name -eq 'yt-dlp.exe' } | Select-Object -First 1
            if (-not $asset -or -not $asset.browser_download_url) {
                throw 'yt-dlp.exe asset missing from latest GitHub release'
            }
            $expected = $null
            if ($asset.digest -match '^sha256:([0-9a-fA-F]{64})$') {
                $expected = $Matches[1]
            } else {
                $sumsAsset = $rel.assets | Where-Object { $_.name -eq 'SHA2-256SUMS' } | Select-Object -First 1
                if (-not $sumsAsset -or -not $sumsAsset.browser_download_url) {
                    throw 'yt-dlp SHA2-256SUMS asset missing from latest GitHub release'
                }
                $sumsResp = Invoke-WebRequest -Uri $sumsAsset.browser_download_url -UseBasicParsing
                $sumsTxt = Get-Utf8ResponseText -Response $sumsResp
                if ($sumsTxt -match '(?im)^([0-9a-f]{64})\s+\*?yt-dlp\.exe\s*$') {
                    $expected = $Matches[1]
                } else {
                    throw 'yt-dlp.exe entry missing from SHA2-256SUMS'
                }
            }
            Invoke-WebRequest -Uri $asset.browser_download_url -OutFile $ytTmp -UseBasicParsing
            Test-Sha256File -FilePath $ytTmp -ExpectedHex $expected -Label 'yt-dlp.exe'
            Move-Item -LiteralPath $ytTmp -Destination $cachedYtdlp -Force
        } catch {
            Remove-Item -LiteralPath $ytTmp -Force -ErrorAction SilentlyContinue
            throw "Failed to fetch/verify yt-dlp.exe: $_"
        }
    } else {
        Write-Host 'Using cached yt-dlp.exe'
    }

    $cachedFfmpeg = Join-Path $cacheDir 'ffmpeg.exe'
    $cachedFfprobe = Join-Path $cacheDir 'ffprobe.exe'
    if ($RefreshTools -or -not (Test-Path $cachedFfmpeg) -or (Get-Item $cachedFfmpeg).Length -lt 10000000 -or
        -not (Test-Path $cachedFfprobe) -or (Get-Item $cachedFfprobe).Length -lt 10000000) {
        $zipPath = Join-Path $cacheDir 'ffmpeg-essentials.zip'
        Write-Host 'Downloading FFmpeg Essentials archive (ffmpeg + ffprobe)...'
        try {
            $ffShaResp = Invoke-WebRequest -Uri 'https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-essentials.zip.sha256' -UseBasicParsing
            $ffShaTxt = (Get-Utf8ResponseText -Response $ffShaResp).Trim()
            if ($ffShaTxt -match '^([0-9a-fA-F]{64})') {
                $expected = $Matches[1]
            } else {
                throw "Invalid FFmpeg checksum payload: '$ffShaTxt'"
            }
            Invoke-WebRequest -Uri 'https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-essentials.zip' `
                -OutFile $zipPath -UseBasicParsing
            Test-Sha256File -FilePath $zipPath -ExpectedHex $expected -Label 'FFmpeg archive'
        } catch {
            Remove-Item -LiteralPath $zipPath -Force -ErrorAction SilentlyContinue
            throw "Failed to fetch/verify FFmpeg archive: $_"
        }

        Add-Type -AssemblyName System.IO.Compression.FileSystem
        $archive = [System.IO.Compression.ZipFile]::OpenRead($zipPath)
        try {
            $entryFf = $archive.Entries | Where-Object {
                $_.FullName.Replace('\', '/').ToLowerInvariant().EndsWith('/bin/ffmpeg.exe') -or
                $_.FullName.ToLowerInvariant() -eq 'ffmpeg.exe'
            } | Select-Object -First 1
            if (-not $entryFf) {
                throw 'ffmpeg.exe not found inside FFmpeg archive'
            }
            [System.IO.Compression.ZipFileExtensions]::ExtractToFile($entryFf, "$cachedFfmpeg.tmp", $true)
            Move-Item -LiteralPath "$cachedFfmpeg.tmp" -Destination $cachedFfmpeg -Force

            $entryFp = $archive.Entries | Where-Object {
                $_.FullName.Replace('\', '/').ToLowerInvariant().EndsWith('/bin/ffprobe.exe') -or
                $_.FullName.ToLowerInvariant() -eq 'ffprobe.exe'
            } | Select-Object -First 1
            if (-not $entryFp) {
                throw 'ffprobe.exe not found inside FFmpeg archive'
            }
            [System.IO.Compression.ZipFileExtensions]::ExtractToFile($entryFp, "$cachedFfprobe.tmp", $true)
            Move-Item -LiteralPath "$cachedFfprobe.tmp" -Destination $cachedFfprobe -Force
        } finally {
            $archive.Dispose()
        }
        Remove-Item -Path $zipPath -Force -ErrorAction SilentlyContinue
    } else {
        Write-Host 'Using cached ffmpeg.exe + ffprobe.exe'
    }

    $cachedPdfium = Join-Path $cacheDir 'pdfium.dll'
    if ($RefreshTools -or -not (Test-Path $cachedPdfium) -or (Get-Item $cachedPdfium).Length -lt 1000000) {
        $tgzPath = Join-Path $cacheDir 'pdfium-win-x64.tgz'
        $extractDir = Join-Path $cacheDir 'pdfium-extract'
        Write-Host 'Downloading PDFium win-x64 binary...'
        try {
            $rel = Invoke-RestMethod -Uri 'https://api.github.com/repos/bblanchon/pdfium-binaries/releases/latest' `
                -Headers @{ 'User-Agent' = 'Hustfy-Packager'; 'Accept' = 'application/vnd.github+json' }
            $asset = $rel.assets | Where-Object { $_.name -eq 'pdfium-win-x64.tgz' } | Select-Object -First 1
            if (-not $asset -or -not $asset.browser_download_url) {
                throw 'pdfium-win-x64.tgz asset missing from latest GitHub release'
            }
            if ($asset.digest -match '^sha256:([0-9a-fA-F]{64})$') {
                $expected = $Matches[1]
            } else {
                throw 'PDFium release asset missing sha256 digest'
            }
            Invoke-WebRequest -Uri $asset.browser_download_url -OutFile $tgzPath -UseBasicParsing
            Test-Sha256File -FilePath $tgzPath -ExpectedHex $expected -Label 'PDFium archive'
        } catch {
            Remove-Item -LiteralPath $tgzPath -Force -ErrorAction SilentlyContinue
            throw "Failed to fetch/verify PDFium archive: $_"
        }
        if (Test-Path $extractDir) { Remove-Item -Path $extractDir -Recurse -Force }
        New-Item -ItemType Directory -Path $extractDir -Force | Out-Null
        tar -xzf $tgzPath -C $extractDir
        if ($LASTEXITCODE -ne 0) {
            throw "tar failed extracting pdfium-win-x64.tgz with exit code $LASTEXITCODE"
        }
        $dllEntry = Get-ChildItem -Path $extractDir -Recurse -Filter 'pdfium.dll' | Select-Object -First 1
        if (-not $dllEntry) {
            throw 'pdfium.dll not found inside pdfium-win-x64.tgz'
        }
        Copy-Item -Path $dllEntry.FullName -Destination $cachedPdfium -Force
        Remove-Item -Path $extractDir -Recurse -Force -ErrorAction SilentlyContinue
        Remove-Item -Path $tgzPath -Force -ErrorAction SilentlyContinue
    } else {
        Write-Host 'Using cached pdfium.dll'
    }
}

# Always stage bundled cached tools into staging (even with -SkipDownloads).
$stageTools = @(
    @{ Sub = 'yt-dlp'; File = 'yt-dlp.exe' },
    @{ Sub = 'ffmpeg'; File = 'ffmpeg.exe' },
    @{ Sub = 'ffmpeg'; File = 'ffprobe.exe' },
    @{ Sub = 'pdfium'; File = 'pdfium.dll' }
)
foreach ($t in $stageTools) {
    $src = Join-Path $cacheDir $t.File
    if (-not (Test-Path -LiteralPath $src)) {
        throw "Missing cached tool '$src'. Run package.ps1 without -SkipDownloads first."
    }
    $dstDir = Join-Path $toolsDir $t.Sub
    New-Item -ItemType Directory -Path $dstDir -Force | Out-Null
    Copy-Item -LiteralPath $src -Destination (Join-Path $dstDir $t.File) -Force
}

# Always bundle WebView2Loader.dll for the built-in Sign-in subprocess (even with -SkipDownloads).
$wv2Loader = Get-ChildItem -Path (Join-Path $PSScriptRoot 'target\release\build') -Filter 'WebView2Loader.dll' -Recurse -ErrorAction SilentlyContinue |
    Where-Object { $_.FullName -match 'webview2-com-sys[-\\][^\\]+\\out\\x64\\WebView2Loader\.dll$' } |
    Sort-Object LastWriteTime -Descending |
    Select-Object -First 1
if (-not $wv2Loader) {
    throw 'WebView2Loader.dll not found under target\release\build\webview2-com-sys\...\out\x64\'
}
$wv2Dir = Join-Path $toolsDir 'webview2'
New-Item -ItemType Directory -Path $wv2Dir -Force | Out-Null
Copy-Item -LiteralPath $wv2Loader.FullName -Destination (Join-Path $wv2Dir 'WebView2Loader.dll') -Force

$cargoToml = Get-Content -Path (Join-Path $PSScriptRoot 'Cargo.toml') -Raw
if ($cargoToml -match '(?m)^version\s*=\s*"([^"]+)"') {
    $appVersion = $Matches[1]
} else {
    $appVersion = '1.0.0'
}

if (Test-Path $OutDir) {
    Get-ChildItem -Path $OutDir -File | Where-Object {
        $_.Name -like 'Hustfy-*.exe' -or $_.Name -like 'Hustfy-*.zip'
    } | Remove-Item -Force -ErrorAction SilentlyContinue
}

Write-Host "Building portable archive v$appVersion ..."
Add-Type -AssemblyName System.IO.Compression
Add-Type -AssemblyName System.IO.Compression.FileSystem
$portableZip = Join-Path $OutDir "Hustfy-v$appVersion-Portable.zip"
if (Test-Path $portableZip) {
    Remove-Item -Path $portableZip -Force
}
[System.IO.Compression.ZipFile]::CreateFromDirectory(
    $staging,
    $portableZip,
    [System.IO.Compression.CompressionLevel]::Optimal,
    $true
)

# Installed copies must NOT ship the portable marker file.
$portableMarker = Join-Path $staging 'hustfy.portable'
if (Test-Path -LiteralPath $portableMarker) {
    Remove-Item -LiteralPath $portableMarker -Force
}

Write-Host "Building installer v$appVersion with $iscc ..."
$issPath = Join-Path $PSScriptRoot 'installer.iss'
& $iscc "/DSourceDir=$staging" "/DOutputDir=$OutDir" "/DAppVersion=$appVersion" $issPath
if ($LASTEXITCODE -ne 0) {
    throw "ISCC.exe failed with exit code $LASTEXITCODE"
}

Remove-Item -Path (Join-Path $OutDir 'staging') -Recurse -Force -ErrorAction SilentlyContinue

$setupExe = Join-Path $OutDir "Hustfy-v$appVersion-Setup.exe"
if (-not (Test-Path $setupExe)) {
    throw "Expected installer not found at $setupExe"
}
$setupHash = (Get-FileHash -LiteralPath $setupExe -Algorithm SHA256).Hash.ToLowerInvariant()
$portableHash = (Get-FileHash -LiteralPath $portableZip -Algorithm SHA256).Hash.ToLowerInvariant()
$sumsPath = Join-Path $OutDir 'SHA256SUMS.txt'
$sumsContent = "$setupHash  Hustfy-v$appVersion-Setup.exe`n$portableHash  Hustfy-v$appVersion-Portable.zip`n"
[System.IO.File]::WriteAllText($sumsPath, $sumsContent, [System.Text.Encoding]::ASCII)

$setupMb = [math]::Round(((Get-Item $setupExe).Length / 1MB), 2)
$portableMb = [math]::Round(((Get-Item $portableZip).Length / 1MB), 2)
Write-Host "Built installer: $setupExe ($setupMb MB)"
Write-Host "Built portable:  $portableZip ($portableMb MB)"
Write-Host "Built checksums: $sumsPath"
