# Focus Timer

Scroll over the dock timer to add or remove five minutes, up to three hours.
Click the timer or its Now tile to start or pause. Right-click the dock timer
and choose **Reset** to clear it. Hover to see the time left.

When time is up, Wisp highlights the dock timer and shows a notification.
Click or scroll over the timer to dismiss the highlight.

Type `focus` in the launcher for a 25-minute timer or a 5-minute break. Type
`focus 12` to start a 12-minute timer. Set **Start or pause** in plugin
settings to use a keyboard shortcut.

## Build from source

From the plugins repository root on Windows, with Rust installed:

```powershell
.\plugins\focus-timer\build.ps1
```

The build produces a package in **dist/focus-timer@wisp**. It requires Wisp
plugin API 0.1.
