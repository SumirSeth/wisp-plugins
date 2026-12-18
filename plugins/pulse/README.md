# System Pulse

Two dock sections, CPU and Memory, fed by the real system counters. Each
section has a card with a small drawn graph, buttons, a badge when it is over
the warn line, and a hover card. The plugin also publishes two Now tiles, sends
a notification when CPU crosses the warn line upward, and exposes one shortcut.

## Try it

1. Build the package (see below) and copy `dist\pulse@lab` into the Wisp
   plugins folder.
2. Turn **System Pulse** on in Settings › Plugins.
3. The CPU and Memory sections appear in the dock. Drag them, or add
   `pulse@lab` to `dock_order`.
4. Hover a section for the full hover card: text, icon text, progress, line and
   timeline rows.
5. Open Now to see the CPU and Memory tiles. Click either tile to sample again.
6. Right-click the section, or press **Win+Alt+P**, for a snapshot
   notification.
7. Open the plugin's gear in Settings and change each setting. All eight kinds
   are declared: toggle, number, choice, text, slider, color, path and secret.
   Every one changes something visible: the CPU section, the warn line, the load
   format, the memory name, the sample rate, the art color, a hover line, and
   whether the token line says set or empty.
8. Lower **Warn at** below the current CPU load to see the badge and the
   notification.

Scrolling over the CPU section nudges the warn line by five points for this
session. Wisp has no route for a plugin to write a setting back, so the saved
value in Settings does not change.

## Environment

The art follows the light or dark theme. The hover card shows the effective DPI.
With reduced motion on, the timeline row is paused and threshold crossings do
not highlight the dock.

## Build

From the repository root on Windows, with Rust installed:

```powershell
.\plugins\pulse\build.ps1
```

The package lands in `dist\pulse@lab` with `plugin.toml`, `wisp-pulse.exe` and
`icon.png`.
