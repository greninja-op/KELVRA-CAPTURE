# Live check of KELVRA Capture on this PC. Run while kelvra-capture.exe is running.
#   powershell -ExecutionPolicy Bypass -File tests\live-snip.ps1 [-Win] [-X 400 -Y 300 -W 500 -H 300]
# Presses PrtScn (or Win+PrtScn), confirms the overlay window is up BEFORE moving the mouse, drags a rectangle in
# physical pixels, then checks the newest PNG in the captures folder has exactly that size.
param([switch]$Win, [int]$X = 400, [int]$Y = 300, [int]$W = 500, [int]$H = 300, [string]$Shot = "")

Add-Type -Namespace KCapTest -Name U -MemberDefinition @'
[System.Runtime.InteropServices.DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(System.IntPtr v);
[System.Runtime.InteropServices.DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
[System.Runtime.InteropServices.DllImport("user32.dll")] public static extern void mouse_event(uint f, uint dx, uint dy, uint d, System.IntPtr e);
[System.Runtime.InteropServices.DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint f, System.IntPtr e);
[System.Runtime.InteropServices.DllImport("user32.dll", CharSet = System.Runtime.InteropServices.CharSet.Unicode)] public static extern System.IntPtr FindWindowW(string c, string n);
[System.Runtime.InteropServices.DllImport("user32.dll")] public static extern int GetSystemMetrics(int i);
[System.Runtime.InteropServices.DllImport("user32.dll")] public static extern bool IsWindowVisible(System.IntPtr h);
'@
# Per-monitor aware v2 (-4): every coordinate below is a physical pixel.
[KCapTest.U]::SetProcessDpiAwarenessContext([IntPtr](-4)) | Out-Null
$sw = [KCapTest.U]::GetSystemMetrics(78); $sh = [KCapTest.U]::GetSystemMetrics(79)
"physical virtual screen: ${sw}x${sh}"

$folder = Join-Path ([Environment]::GetFolderPath('MyPictures')) 'KELVRA Capture'
$before = @(Get-ChildItem $folder -Filter *.png -ErrorAction SilentlyContinue | Select-Object -ExpandProperty FullName)

# Park the pointer away from any app, then press the key.
[KCapTest.U]::SetCursorPos($X, $Y) | Out-Null
if ($Win) { [KCapTest.U]::keybd_event(0x5B, 0, 0, [IntPtr]::Zero) }
[KCapTest.U]::keybd_event(0x2C, 0, 0, [IntPtr]::Zero); Start-Sleep -Milliseconds 60
[KCapTest.U]::keybd_event(0x2C, 0, 2, [IntPtr]::Zero)
if ($Win) { [KCapTest.U]::keybd_event(0x5B, 0, 2, [IntPtr]::Zero) }

$overlay = [IntPtr]::Zero
for ($i = 0; $i -lt 30; $i++) { $overlay = [KCapTest.U]::FindWindowW('KelvraCaptureOverlay', 'KELVRA Capture'); if ($overlay -ne [IntPtr]::Zero -and [KCapTest.U]::IsWindowVisible($overlay)) { break }; Start-Sleep -Milliseconds 100 }
if ($overlay -eq [IntPtr]::Zero) { "FAIL overlay did not open; no mouse input was sent"; exit 1 }
"overlay open after ~$($i * 100) ms"
$snipping = Get-Process -Name ScreenClippingHost, SnippingTool -ErrorAction SilentlyContinue | Where-Object { $_.StartTime -gt (Get-Date).AddSeconds(-5) }
"Windows Snipping Tool started by the key: " + [bool]$snipping

if ($Shot) {
  Add-Type -AssemblyName System.Drawing
  $bmp = New-Object System.Drawing.Bitmap $sw, $sh; $g = [System.Drawing.Graphics]::FromImage($bmp)
  [KCapTest.U]::SetCursorPos($X, $Y) | Out-Null
  [KCapTest.U]::mouse_event(0x2, 0, 0, 0, [IntPtr]::Zero)
  for ($s = 1; $s -le 12; $s++) { [KCapTest.U]::SetCursorPos([int]($X + $W * $s / 24), [int]($Y + $H * $s / 24)) | Out-Null; Start-Sleep -Milliseconds 20 }
  Start-Sleep -Milliseconds 300
  $g.CopyFromScreen(0, 0, 0, 0, $bmp.Size); $bmp.Save($Shot, [System.Drawing.Imaging.ImageFormat]::Png); $g.Dispose(); $bmp.Dispose()
  "mid-drag screenshot: $Shot"
  for ($s = 13; $s -le 24; $s++) { [KCapTest.U]::SetCursorPos([int]($X + $W * $s / 24), [int]($Y + $H * $s / 24)) | Out-Null; Start-Sleep -Milliseconds 20 }
} else {
  [KCapTest.U]::mouse_event(0x2, 0, 0, 0, [IntPtr]::Zero)
  for ($s = 1; $s -le 24; $s++) { [KCapTest.U]::SetCursorPos([int]($X + $W * $s / 24), [int]($Y + $H * $s / 24)) | Out-Null; Start-Sleep -Milliseconds 20 }
}
[KCapTest.U]::mouse_event(0x4, 0, 0, 0, [IntPtr]::Zero)

$new = $null
for ($i = 0; $i -lt 30; $i++) { $new = Get-ChildItem $folder -Filter *.png -ErrorAction SilentlyContinue | Where-Object { $before -notcontains $_.FullName } | Sort-Object LastWriteTime | Select-Object -Last 1; if ($new) { break }; Start-Sleep -Milliseconds 100 }
if (-not $new) { "FAIL no new capture file"; exit 1 }
Add-Type -AssemblyName System.Drawing
$img = [System.Drawing.Image]::FromFile($new.FullName); $dims = "$($img.Width)x$($img.Height)"; $img.Dispose()
"saved: $($new.Name)  $dims  ($($new.Length) bytes)"
"overlay closed: " + ([KCapTest.U]::FindWindowW('KelvraCaptureOverlay', 'KELVRA Capture') -eq [IntPtr]::Zero)
if ($dims -eq "${W}x${H}") { "PASS size matches the dragged rectangle" } else { "FAIL expected ${W}x${H}" }
