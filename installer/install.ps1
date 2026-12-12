<#
.SYNOPSIS
Installs KELVRA Capture for the current user. No administrator rights are needed.

.DESCRIPTION
- Copies kelvra-capture.exe to %LOCALAPPDATA%\Programs\KELVRA Capture (replacing an older copy).
- Adds a Start Menu shortcut, so KELVRA Capture can be found from Start and search.
- Registers it under Settings > Apps > Installed apps, with an uninstaller.
- Starts it, which opens the main window.

Captures (Pictures\KELVRA Capture) and settings (%APPDATA%\KELVRA Capture) are never touched.

.EXAMPLE
powershell -ExecutionPolicy Bypass -File installer\install.ps1
#>
param(
    # The exe to install. Defaults to the release build next to this folder.
    [string]$Exe,
    # Install without starting the app.
    [switch]$NoLaunch
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
if (-not $Exe) { $Exe = Join-Path $root 'target\release\kelvra-capture.exe' }
if (-not (Test-Path -LiteralPath $Exe)) {
    throw "kelvra-capture.exe was not found at $Exe. Build it first with: cargo build --release"
}
if (-not $env:LOCALAPPDATA) { throw 'LOCALAPPDATA is not set, so there is no per-user install folder.' }

$name = 'KELVRA Capture'
$dir = Join-Path $env:LOCALAPPDATA "Programs\$name"
$target = Join-Path $dir 'kelvra-capture.exe'
$icon = Join-Path $dir 'kelvra.ico'
$versionLine = Select-String -LiteralPath (Join-Path $root 'Cargo.toml') -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1
$version = if ($versionLine) { $versionLine.Matches[0].Groups[1].Value } else { '0.0.0' }

# A running copy holds the exe open; stop it so the file can be replaced.
$running = Get-Process -Name 'kelvra-capture' -ErrorAction SilentlyContinue
if ($running) {
    $running | Stop-Process -Force
    $running | Wait-Process -Timeout 5 -ErrorAction SilentlyContinue
}

New-Item -ItemType Directory -Force -Path $dir | Out-Null
Copy-Item -LiteralPath $Exe -Destination $target -Force
Copy-Item -LiteralPath (Join-Path $root 'assets\kelvra.ico') -Destination $icon -Force
Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'uninstall.ps1') -Destination (Join-Path $dir 'uninstall.ps1') -Force

# Start Menu shortcut.
$programs = [Environment]::GetFolderPath('Programs')
$lnk = Join-Path $programs "$name.lnk"
$shell = New-Object -ComObject WScript.Shell
$shortcut = $shell.CreateShortcut($lnk)
$shortcut.TargetPath = $target
$shortcut.WorkingDirectory = $dir
$shortcut.IconLocation = "$icon,0"
$shortcut.Description = 'Capture an area of the screen and browse your captures'
$shortcut.Save()
[void][Runtime.InteropServices.Marshal]::ReleaseComObject($shell)

# Settings > Apps entry.
$key = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\$name"
New-Item -Path $key -Force | Out-Null
$uninstall = "powershell.exe -NoProfile -ExecutionPolicy Bypass -File `"$dir\uninstall.ps1`""
$values = [ordered]@{
    DisplayName          = $name
    DisplayVersion       = $version
    Publisher            = 'Kelvra'
    DisplayIcon          = $icon
    InstallLocation      = $dir
    InstallDate          = (Get-Date -Format 'yyyyMMdd')
    UninstallString      = $uninstall
    QuietUninstallString = "$uninstall -Quiet"
}
foreach ($entry in $values.GetEnumerator()) {
    New-ItemProperty -Path $key -Name $entry.Key -Value $entry.Value -PropertyType String -Force | Out-Null
}
$sizeKb = [int][Math]::Ceiling(((Get-ChildItem -LiteralPath $dir -File | Measure-Object -Property Length -Sum).Sum) / 1KB)
foreach ($dword in @{ NoModify = 1; NoRepair = 1; EstimatedSize = $sizeKb }.GetEnumerator()) {
    New-ItemProperty -Path $key -Name $dword.Key -Value $dword.Value -PropertyType DWord -Force | Out-Null
}

"Installed $name $version to $dir"
"Start Menu: $lnk"
if (-not $NoLaunch) {
    Start-Process -FilePath $target -WorkingDirectory $dir
    "Started $name."
}
