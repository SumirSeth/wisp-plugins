# System Monitor

One dock chip shows the last 96 seconds of CPU use, scaled to the recent peak.
Hover it for the CPU percentage and a memory bar with the memory in use. Click the chip, or choose **Open Task Manager**, to open Task
Manager.

It reads Windows' own counters every two seconds. It updates Wisp only when a
shown value changes, so it stays out of the way.

## Build

From the plugins repository root on Windows, with Rust installed:

```powershell
.\plugins\system-monitor\build.ps1
```

The package lands in `dist\system-monitor@wisp` with `plugin.toml` and
`wisp-system-monitor.exe`.
