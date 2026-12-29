param(
    [string]$OutDir = (Join-Path $PSScriptRoot 'dist'),
    [switch]$SkipBuild,
    [switch]$SkipDownloads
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

    $cachedYtdlp = Join-Path $cacheDir 'yt-dlp.exe'
    if (-not (Test-Path $cachedYtdlp) -or (Get-Item $cachedYtdlp).Length -lt 1000000) {
        Write-Host 'Downloading yt-dlp.exe...'
        Invoke-WebRequest -Uri 'https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe' `
            -OutFile $cachedYtdlp -UseBasicParsing
        try {
            $sumsTxt = (Invoke-WebRequest -Uri 'https://github.com/yt-dlp/yt-dlp/releases/latest/download/SHA2-256SUMS' -UseBasicParsing).Content
            if ($sumsTxt -match '(?im)^([0-9a-f]{64})\s+\*?yt-dlp\.exe\s*$') {
                $expected = $Matches[1].ToLowerInvariant()
                $actual = (Get-FileHash -LiteralPath $cachedYtdlp -Algorithm SHA256).Hash.ToLowerInvariant()
                if ($actual -ne $expected) {
                    Remove-Item -LiteralPath $cachedYtdlp -Force -ErrorAction SilentlyContinue
                    throw "yt-dlp.exe SHA-256 mismatch (expected $expected, got $actual)"
                }
                Write-Host 'Verified yt-dlp.exe SHA-256'
            }
        } catch {
            Write-Warning "yt-dlp checksum check failed: $_"
            if (-not (Test-Path -LiteralPath $cachedYtdlp)) { throw }
        }
    } else {
        Write-Host 'Using cached yt-dlp.exe'
    }
    $ytdlpDir = Join-Path $toolsDir 'yt-dlp'
    New-Item -ItemType Directory -Path $ytdlpDir -Force | Out-Null
    Copy-Item -Path $cachedYtdlp -Destination (Join-Path $ytdlpDir 'yt-dlp.exe') -Force

    $cachedFfmpeg = Join-Path $cacheDir 'ffmpeg.exe'
    $cachedFfprobe = Join-Path $cacheDir 'ffprobe.exe'
    if (-not (Test-Path $cachedFfmpeg) -or (Get-Item $cachedFfmpeg).Length -lt 10000000 -or
        -not (Test-Path $cachedFfprobe) -or (Get-Item $cachedFfprobe).Length -lt 10000000) {
        $zipPath = Join-Path $cacheDir 'ffmpeg-essentials.zip'
        Write-Host 'Downloading FFmpeg Essentials archive (ffmpeg + ffprobe)...'
        Invoke-WebRequest -Uri 'https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-essentials.zip' `
            -OutFile $zipPath -UseBasicParsing
        try {
            $ffSha = (Invoke-WebRequest -Uri 'https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-essentials.zip.sha256' -UseBasicParsing).Content.Trim()
            if ($ffSha -match '^([0-9a-fA-F]{64})') {
                $expected = $Matches[1].ToLowerInvariant()
                $actual = (Get-FileHash -LiteralPath $zipPath -Algorithm SHA256).Hash.ToLowerInvariant()
                if ($actual -ne $expected) {
                    Remove-Item -LiteralPath $zipPath -Force -ErrorAction SilentlyContinue
                    throw "FFmpeg archive SHA-256 mismatch (expected $expected, got $actual)"
                }
                Write-Host 'Verified FFmpeg archive SHA-256'
            }
        } catch {
            Write-Warning "FFmpeg checksum check failed: $_"
            if (-not (Test-Path -LiteralPath $zipPath)) { throw }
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
            [System.IO.Compression.ZipFileExtensions]::ExtractToFile($entryFf, $cachedFfmpeg, $true)

            $entryFp = $archive.Entries | Where-Object {
                $_.FullName.Replace('\', '/').ToLowerInvariant().EndsWith('/bin/ffprobe.exe') -or
                $_.FullName.ToLowerInvariant() -eq 'ffprobe.exe'
            } | Select-Object -First 1
            if (-not $entryFp) {
                throw 'ffprobe.exe not found inside FFmpeg archive'
            }
            [System.IO.Compression.ZipFileExtensions]::ExtractToFile($entryFp, $cachedFfprobe, $true)
        } finally {
            $archive.Dispose()
        }
        Remove-Item -Path $zipPath -Force -ErrorAction SilentlyContinue
    } else {
        Write-Host 'Using cached ffmpeg.exe + ffprobe.exe'
    }
    $ffmpegDir = Join-Path $toolsDir 'ffmpeg'
    New-Item -ItemType Directory -Path $ffmpegDir -Force | Out-Null
    Copy-Item -Path $cachedFfmpeg -Destination (Join-Path $ffmpegDir 'ffmpeg.exe') -Force
    Copy-Item -Path $cachedFfprobe -Destination (Join-Path $ffmpegDir 'ffprobe.exe') -Force

    $cachedPdfium = Join-Path $cacheDir 'pdfium.dll'
    if (-not (Test-Path $cachedPdfium) -or (Get-Item $cachedPdfium).Length -lt 1000000) {
        $tgzPath = Join-Path $cacheDir 'pdfium-win-x64.tgz'
        $extractDir = Join-Path $cacheDir 'pdfium-extract'
        Write-Host 'Downloading PDFium win-x64 binary...'
        Invoke-WebRequest -Uri 'https://github.com/bblanchon/pdfium-binaries/releases/latest/download/pdfium-win-x64.tgz' `
            -OutFile $tgzPath -UseBasicParsing
        try {
            $rel = Invoke-RestMethod -Uri 'https://api.github.com/repos/bblanchon/pdfium-binaries/releases/latest' -Headers @{ 'User-Agent' = 'Hustfy-Packager' }
            $asset = $rel.assets | Where-Object { $_.name -eq 'pdfium-win-x64.tgz' } | Select-Object -First 1
            if ($asset -and $asset.digest -match '^sha256:([0-9a-fA-F]{64})$') {
                $expected = $Matches[1].ToLowerInvariant()
                $actual = (Get-FileHash -LiteralPath $tgzPath -Algorithm SHA256).Hash.ToLowerInvariant()
                if ($actual -ne $expected) {
                    Remove-Item -LiteralPath $tgzPath -Force -ErrorAction SilentlyContinue
                    throw "PDFium archive SHA-256 mismatch (expected $expected, got $actual)"
                }
                Write-Host 'Verified PDFium archive SHA-256'
            }
        } catch {
            Write-Warning "PDFium checksum check skipped/failed: $_"
            if (-not (Test-Path -LiteralPath $tgzPath)) { throw }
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
    $pdfiumDir = Join-Path $toolsDir 'pdfium'
    New-Item -ItemType Directory -Path $pdfiumDir -Force | Out-Null
    Copy-Item -Path $cachedPdfium -Destination (Join-Path $pdfiumDir 'pdfium.dll') -Force
}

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
