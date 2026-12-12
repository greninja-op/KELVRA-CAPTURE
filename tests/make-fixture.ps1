# Builds the mixed-size Library fixture: a long web page, a portrait phone screenshot, small landscape captures, a
# wide desktop screenshot and (when -Video points at an MP4) a video. Files get KELVRA names so the Library lists them.
#   powershell -ExecutionPolicy Bypass -File tests\make-fixture.ps1 -Out target\fixture [-Video path\to\clip.mp4]
param([Parameter(Mandatory = $true)][string]$Out, [string]$Video = "")
Add-Type -AssemblyName System.Drawing
New-Item -ItemType Directory -Force -Path $Out | Out-Null
$items = @(
    @{ Name = 'long web page'; W = 1280; H = 9000 },
    @{ Name = 'phone'; W = 1170; H = 2532 },
    @{ Name = 'small a'; W = 640; H = 360 },
    @{ Name = 'small b'; W = 800; H = 450 },
    @{ Name = 'small c'; W = 500; H = 300 },
    @{ Name = 'wide desktop'; W = 5120; H = 1440 },
    @{ Name = 'small d'; W = 720; H = 405 }
)
$i = 0
foreach ($it in $items) {
    $bmp = New-Object System.Drawing.Bitmap $it.W, $it.H
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.Clear([System.Drawing.Color]::FromArgb(255, 46, 45, 42))
    $font = New-Object System.Drawing.Font('Segoe UI', [float][Math]::Max(18, $it.W / 24))
    $brush = New-Object System.Drawing.SolidBrush([System.Drawing.Color]::FromArgb(255, 245, 241, 234))
    $line = New-Object System.Drawing.Pen([System.Drawing.Color]::FromArgb(255, 217, 119, 87), 6)
    # Bands every 600 px so stretching or cropping is visible, and the size written at the top and bottom.
    for ($y = 0; $y -lt $it.H; $y += 600) { $g.DrawLine($line, 0, $y, $it.W, $y) }
    $g.DrawRectangle($line, 3, 3, $it.W - 6, $it.H - 6)
    $label = "$($it.Name)  $($it.W) x $($it.H)"
    $g.DrawString($label, $font, $brush, 24, 24)
    $g.DrawString("bottom of $($it.Name)", $font, $brush, 24, $it.H - $font.Height - 24)
    $name = "KELVRA Capture 2026-01-0$($i % 9 + 1) 1200$('{0:D2}' -f $i).png"
    $bmp.Save((Join-Path $Out $name), [System.Drawing.Imaging.ImageFormat]::Png)
    $g.Dispose(); $bmp.Dispose()
    # Distinct times, newest last in this list.
    (Get-Item (Join-Path $Out $name)).LastWriteTime = (Get-Date).AddMinutes(-60 + $i)
    $i++
}
if ($Video -and (Test-Path -LiteralPath $Video)) {
    $dest = Join-Path $Out 'KELVRA Recording 2026-01-01 120000.mp4'
    Copy-Item -LiteralPath $Video -Destination $dest -Force
    (Get-Item $dest).LastWriteTime = (Get-Date).AddMinutes(-30)
}
"fixture: $((Get-ChildItem $Out).Count) files in $Out"
