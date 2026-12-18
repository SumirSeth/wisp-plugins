# Focus Timer

Scroll over the clock to start a countdown or adjust it in five-minute steps,
up to three hours. Scroll down to zero to clear it. Click the clock to start
or pause.

When time is up, Wisp highlights the clock and shows a notification. Click
or scroll over the clock to dismiss the highlight.

Turn on **Dock icon** in the plugin's settings to show the timer as its own
dock button instead of on the clock. Hover over it for details or right-click and choose **Reset** to clear the timer.

Type `focus 12` in the launcher to start a 12-minute timer. Set **Start or pause** in plugin
settings to use a keyboard shortcut.

## Build from source

From the plugins repository root on Windows, with Rust installed:

```powershell
.\plugins\focus-timer\build.ps1
```

The build produces a package in **dist/focus-timer@wisp**. It requires Wisp
plugin API 0.1.
