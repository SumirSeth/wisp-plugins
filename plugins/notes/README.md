# Quick Notes

A tiny note stack in the dock, with a Now tile.

## Try it

1. Build the package and copy `dist\notes@lab` into the Wisp plugins folder.
2. Turn **Quick Notes** on in Settings › Plugins.
3. Use `<` and `>` to move through the notes, or `+` to add one.
4. Right-click for New, Clear and Next.
5. Press **Win+Alt+N** for the next note, or **Win+Alt+Shift+N** for a new one.
6. Open Now and click the **Note** tile.
7. In the plugin settings, set a prefix, hide the count, or change the ink
   color. The card, hover card and tile update live.

## Build

From the repository root on Windows:

```powershell
.\plugins\notes\build.ps1
```

The package lands in `dist\notes@lab`.
