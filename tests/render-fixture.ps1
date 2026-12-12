# Renders the Library and Viewer off screen against the mixed-size fixture, at a narrow and a wide window width.
# No window appears and no input is sent. Output PNGs go to -Out.
#   powershell -ExecutionPolicy Bypass -File tests\render-fixture.ps1 -Exe target\release\kelvra-capture.exe -Fixture target\fixture -Out target\renders
param([Parameter(Mandatory = $true)][string]$Exe, [Parameter(Mandatory = $true)][string]$Fixture, [Parameter(Mandatory = $true)][string]$Out)
New-Item -ItemType Directory -Force -Path $Out | Out-Null
$runs = @(
    @('grid-wide', 1600, 1000, 'grid', 0),
    # The window's minimum width is 760 DIP (1140 px at 150% scaling); narrower renders would be clipped.
    @('grid-narrow', 1150, 900, 'grid', 0),
    @('grid-wide-scrolled', 1600, 1000, 'grid', 700),
    @('list', 1200, 800, 'list', 0),
    @('viewer', 1400, 900, 'viewer', 0),
    @('viewer-long', 1400, 900, 'viewer-long', 0),
    @('viewer-narrow', 1150, 840, 'viewer-long', 0),
    @('grid-xwide', 2400, 1300, 'grid', 0),
    @('settings-1', 1400, 1500, 'settings-setup', 0),
    @('settings-2', 1400, 1500, 'settings-setup', 1350),
    @('settings-3', 1400, 1500, 'settings-setup', 2700)
)
foreach ($r in $runs) {
    $png = Join-Path $Out "$($r[0]).png"
    $p = Start-Process -FilePath $Exe -ArgumentList @('--render-library', "`"$((Resolve-Path $Fixture).Path)`"", "`"$png`"", $r[1], $r[2], $r[3], $r[4]) -PassThru -Wait -WindowStyle Hidden
    "$($r[0]): exit $($p.ExitCode) $(if (Test-Path $png) { (Get-Item $png).Length } else { 'missing' })"
}
