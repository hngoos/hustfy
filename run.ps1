$ErrorActionPreference = 'Stop'
$env:PATH = "$env:USERPROFILE\.cargo\bin;D:\Tools\MinGW\bin;$env:PATH"
$manifest = Join-Path $PSScriptRoot 'Cargo.toml'

function Stop-LocalHustfy {
    Get-Process -Name hustfy -ErrorAction SilentlyContinue |
        Where-Object { $_.Path -and $_.Path.StartsWith($PSScriptRoot, [System.StringComparison]::OrdinalIgnoreCase) } |
        Stop-Process -Force -ErrorAction SilentlyContinue
    Start-Sleep -Milliseconds 500
}

if ($args -contains '--debug') {
    $exe = Join-Path $PSScriptRoot 'target\debug\hustfy.exe'
    if ($args -contains '--build' -or -not (Test-Path $exe)) {
        Stop-LocalHustfy
        cargo build --manifest-path $manifest
    }
    if (Test-Path $exe) {
        Start-Process -FilePath $exe
    } else {
        cargo run --manifest-path $manifest
    }
} else {
    $exe = Join-Path $PSScriptRoot 'target\release\hustfy.exe'
    if ($args -contains '--build' -or -not (Test-Path $exe)) {
        Stop-LocalHustfy
        cargo build --release --manifest-path $manifest
    }
    Start-Process -FilePath $exe
}
