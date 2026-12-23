# System Monitor

One dock chip graphs the last 48 samples of CPU use, scaled to the recent peak,
or of memory use on its true 0..100 scale. Hover it for the CPU percentage and a
memory bar with the memory in use. Click the chip, or choose **Open Task
Manager**, to open Task Manager.

## Settings

- **Dock**: Graph shows the chip. Graph and number adds a button with the value. Number shows only the value.
- **Show**: what the chip graphs and the number shows: CPU or Memory.
- **Update every**: how often the counters are read. The history keeps 48 samples, so the window is 48 seconds at 1 second and 4 minutes at 5 seconds.
- **Alert when CPU stays above**: notifies once when CPU stays over the line for 30 seconds, and not again until it drops back below.

It reads Windows' own counters and updates Wisp only when a shown value
changes, so it stays out of the way.

## Build

From the plugins repository root on Windows, with Rust installed:

```powershell
.\plugins\system-monitor\build.ps1
```

The package lands in `dist\system-monitor@wisp` with `plugin.toml`, `icon.png`,
and `wisp-system-monitor.exe`.
