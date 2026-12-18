# Chrono

A world clock that replaces the dock clock face and answers launcher queries.

## Try it

1. Build the package and copy `dist\chrono@lab` into the Wisp plugins folder.
2. Turn **Chrono** on in Settings › Plugins. The clock shows the zone time,
   the zone name, and a day-progress line.
3. Click the clock to toggle the attention highlight. Scroll over the clock to
   move through zones.
4. Type `time`, `tokyo`, `new york` or any zone name in the launcher. Pick a
   result to set that zone.
5. Press **Win+Alt+Z** for the next zone.
6. Change **Hour format** or **Day progress** in the plugin settings and watch
   the clock face change.

## Clock ownership

Only one plugin can own the clock. Wisp gives it to the enabled plugin with the
lowest plugin ID that declares `[clock]`. `chrono@lab` sorts before
`focus-timer@wisp`, so Chrono owns it when both are on. Turn Chrono off and
Focus Timer takes over. A plugin whose clock declaration is still loading
blocks ownership until its manifest is read.

## Build

From the repository root on Windows:

```powershell
.\plugins\chrono\build.ps1
```

The package lands in `dist\chrono@lab`. This plugin has no `icon.png`, so
Settings shows the generated first-letter icon.
