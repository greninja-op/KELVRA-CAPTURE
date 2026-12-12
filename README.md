# KELVRA Capture

A standalone Windows screenshot app in Rust (Win32 and GDI, no runtime). It runs in the notification area and works
with KELVRA Bench closed.

## Install

```powershell
cargo build --release
powershell -ExecutionPolicy Bypass -File installer\install.ps1
```

The installer is per user (no administrator rights). It puts `kelvra-capture.exe` in
`%LOCALAPPDATA%\Programs\KELVRA Capture`, adds a Start Menu shortcut and an entry in Settings > Apps, then starts the
app. Running it again upgrades in place; captures and `%APPDATA%\KELVRA Capture\settings.json` are kept. Uninstall
from Settings > Apps or with `installer\uninstall.ps1`.

## Shortcuts

| Keys | Action | How |
| --- | --- | --- |
| PrtScn | Region selector | Handled directly by a low-level keyboard hook |
| Win+PrtScn | Full screen to the stack and Library | Handled directly by the same hook |
| (unassigned) | Active window, repeat last region, region in 3 s, capture menu, recent captures, Library | Set in Settings > Keyboard shortcuts |

Every shortcut can be changed, tested, cleared or reset in Settings. A change is refused, and the previous binding
kept, when the keys are a Windows system shortcut (Win+V, Win+L, Win+Shift+S and others), are already used by another
KELVRA action, or are registered by another app. A held key starts one capture. Changes apply without a restart.

When Windows saves a screenshot itself, "Import Windows screenshots into Capture" (off by default) shows the new file on
the stack and in the Library, in place, without copying it.

## Storage and clipboard

- New screenshots go to the Windows Screenshots folder (FOLDERID_Screenshots, including redirected locations) unless a
  folder is chosen in Settings > Storage. The chosen folder is checked for writing first. If it later fails, the
  capture is kept in memory and the Library offers Retry or "Use the Windows Screenshots folder"; nothing is saved
  elsewhere silently. Older save folders stay in the Library.
- Auto-copy (on by default) puts each new screenshot on the clipboard as a 24-bit bitmap plus PNG. Windows keeps
  clipboard history items under 4 MB; larger captures are still copied for Ctrl+V, and the Viewer offers Copy smaller
  image. The saved file is never resized.

## Tests

```powershell
cargo test --release
# Library and Viewer layout against a mixed-size fixture, rendered off screen (no window, no input):
powershell -ExecutionPolicy Bypass -File tests\make-fixture.ps1 -Out target\fixture
powershell -ExecutionPolicy Bypass -File tests\render-fixture.ps1 -Exe target\release\kelvra-capture.exe -Fixture target\fixture -Out target\renders
```

`tests\live-snip.ps1` presses real keys and moves the real mouse. Run it only on a machine nobody is using.
