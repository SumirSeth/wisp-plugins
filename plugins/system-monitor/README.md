# System Monitor

One dock section for CPU and memory load. Each number is its own button, CPU
first, then memory. Hover for CPU load, memory in use and uptime, with progress
rows for both. Two Now tiles show the same values.

It reads Windows' own counters every two seconds and only updates Wisp when a
shown value changes, so it stays out of the way.

## Settings

- **Show**: CPU and memory, CPU, or Memory. Picks what the dock section shows.
  Now keeps both tiles.
- **Alert when CPU stays above**: Off, 80%, 90% or 95%. When the CPU stays at
  or above the line for 30 seconds, Wisp shows one notification and highlights
  the section. It stays quiet until the CPU drops below the line and rises
  again.

## Build

From the plugins repository root on Windows, with Rust installed:

```powershell
.\plugins\system-monitor\build.ps1
```

The package lands in `dist\system-monitor@wisp` with `plugin.toml` and
`wisp-system-monitor.exe`.
