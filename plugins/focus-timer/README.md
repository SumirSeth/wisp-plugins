# Focus Timer

Scroll up or down over the timer to add or remove its step, up to three hours.
**Step** in Settings chooses 1, 5, 10, or 15 minutes. A **Start or stop**
shortcut can be set in Settings; it has no default. Hover to see when the timer
ends. Right-click and choose **Stop** to cancel.

When the countdown ends, Wisp reveals the dock and highlights the timer.
Click or scroll over the timer to dismiss the highlight.

## Build from source

From the plugins repository root on Windows, with Rust installed:

```powershell
.\plugins\focus-timer\build.ps1
```

The build produces a package in **dist/focus-timer@wisp**. It requires Wisp
plugin API 0.1.
