<#
.SYNOPSIS
Publishes a GitHub release of KELVRA Capture with a zip containing the exe, the installer scripts and the icon.

.DESCRIPTION
Uses the GitHub credential Git already has for github.com (Git Credential Manager), so no token is stored or
printed. The tag is v<version from Cargo.toml> on the current main of greninja-op/KELVRA-CAPTURE. Fails when the
release already exists.

.EXAMPLE
powershell -ExecutionPolicy Bypass -File installer\release.ps1 -Notes installer\release-notes.md
#>
param(
    [string]$Repo = 'greninja-op/KELVRA-CAPTURE',
    [Parameter(Mandatory = $true)][string]$Notes
)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$version = (Select-String -LiteralPath (Join-Path $root 'Cargo.toml') -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1).Matches[0].Groups[1].Value
$tag = "v$version"
$exe = Join-Path $root 'target\release\kelvra-capture.exe'
if (-not (Test-Path -LiteralPath $exe)) { throw "Build first: cargo build --release" }

# Package: KELVRA-Capture-<version>.zip with a folder layout install.ps1 understands.
$stage = Join-Path $root "target\release-stage\KELVRA Capture $version"
Remove-Item -LiteralPath (Split-Path $stage) -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force -Path (Join-Path $stage 'installer'), (Join-Path $stage 'assets'), (Join-Path $stage 'target\release') | Out-Null
Copy-Item -LiteralPath $exe -Destination (Join-Path $stage 'target\release\kelvra-capture.exe')
Copy-Item -LiteralPath (Join-Path $root 'installer\install.ps1'), (Join-Path $root 'installer\uninstall.ps1') -Destination (Join-Path $stage 'installer')
Copy-Item -LiteralPath (Join-Path $root 'assets\kelvra.ico') -Destination (Join-Path $stage 'assets')
Copy-Item -LiteralPath (Join-Path $root 'Cargo.toml'), (Join-Path $root 'README.md') -Destination $stage
$installCmd = "@echo off`r`npowershell -NoProfile -ExecutionPolicy Bypass -File `"%~dp0installer\install.ps1`"`r`npause`r`n"
Set-Content -LiteralPath (Join-Path $stage 'Install KELVRA Capture.cmd') -Value $installCmd -Encoding ascii
$zip = Join-Path $root "target\KELVRA-Capture-$version.zip"
Remove-Item -LiteralPath $zip -Force -ErrorAction SilentlyContinue
Compress-Archive -Path $stage -DestinationPath $zip
$hash = (Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash

# Credential from Git, kept in memory only.
$out = "protocol=https`nhost=github.com`n`n" | git credential fill 2>$null
$token = ($out | Where-Object { $_ -like 'password=*' } | Select-Object -First 1) -replace '^password=', ''
if (-not $token) { throw 'Git has no GitHub credential. Push once with Git, then run this again.' }
$headers = @{ Authorization = "Bearer $token"; Accept = 'application/vnd.github+json'; 'X-GitHub-Api-Version' = '2022-11-28' }

$body = @{
    tag_name = $tag
    target_commitish = 'main'
    name = "KELVRA Capture $version"
    body = (Get-Content -LiteralPath $Notes -Raw) + "`n`nSHA-256 of the zip: ``$hash``"
    draft = $false
    prerelease = $false
} | ConvertTo-Json
$rel = Invoke-RestMethod -Method Post -Uri "https://api.github.com/repos/$Repo/releases" -Headers $headers -Body $body -ContentType 'application/json'
$name = [uri]::EscapeDataString((Split-Path $zip -Leaf))
$upload = "https://uploads.github.com/repos/$Repo/releases/$($rel.id)/assets?name=$name"
$asset = Invoke-RestMethod -Method Post -Uri $upload -Headers $headers -InFile $zip -ContentType 'application/zip'
"Released $tag"
"Page: $($rel.html_url)"
"Asset: $($asset.browser_download_url) ($([Math]::Round((Get-Item $zip).Length / 1MB, 1)) MB, SHA-256 $hash)"
