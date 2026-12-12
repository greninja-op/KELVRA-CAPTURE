<#
.SYNOPSIS
Removes KELVRA Capture for the current user.

.DESCRIPTION
Stops the app, removes the Start Menu shortcut, the Settings > Apps entry, the sign-in entry (only when it points
at this install) and the install folder. Captures in Pictures\KELVRA Capture and settings in %APPDATA%\KELVRA Capture
are kept.
#>
param([switch]$Quiet)

$ErrorActionPreference = 'Stop'
if (-not $env:LOCALAPPDATA) { throw 'LOCALAPPDATA is not set; nothing was removed.' }
$name = 'KELVRA Capture'
$dir = Join-Path $env:LOCALAPPDATA "Programs\$name"

$running = Get-Process -Name 'kelvra-capture' -ErrorAction SilentlyContinue
if ($running) {
    $running | Stop-Process -Force
    $running | Wait-Process -Timeout 5 -ErrorAction SilentlyContinue
}

# Start with Windows: only remove the entry if it starts this installed copy.
$run = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$command = (Get-ItemProperty -Path $run -Name $name -ErrorAction SilentlyContinue).$name
if ($command -and $command.ToLowerInvariant().Contains($dir.ToLowerInvariant())) {
    Remove-ItemProperty -Path $run -Name $name
}

$lnk = Join-Path ([Environment]::GetFolderPath('Programs')) "$name.lnk"
Remove-Item -LiteralPath $lnk -Force -ErrorAction SilentlyContinue
Remove-Item -LiteralPath "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\$name" -Recurse -Force -ErrorAction SilentlyContinue

# This script lives in the install folder, so the folder is removed just after it exits.
if (Test-Path -LiteralPath $dir) {
    Start-Process -FilePath 'cmd.exe' -ArgumentList "/c timeout /t 2 /nobreak >nul & rmdir /s /q `"$dir`"" -WorkingDirectory $env:LOCALAPPDATA -WindowStyle Hidden
}

if (-not $Quiet) {
    "$name was removed. Your captures in Pictures\KELVRA Capture and your settings were kept."
}
