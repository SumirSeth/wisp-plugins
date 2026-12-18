# Wisp Media

This optional dock section follows the current Windows media session. It shows the
album art, title and artist, then previous, play or pause, and next. Buttons the
app does not allow are dimmed. A track without art shows the app icon. Click the
card to open Now. Hover to see the title, artist, album and playback progress
when the session reports it. The section hides when the current session is neither playing
nor paused.

Install it from Settings › Plugins in Wisp.

## Build from source

From the plugins repository root, in Windows PowerShell with Rust installed:

```powershell
.\plugins\media\build.ps1
```

This produces `dist\media@wisp` with `plugin.toml` and `wisp-media.exe`.

The companion uses version 0.1 of Wisp's plugin protocol and listens for Windows
media session, playback, timeline and property events. Wisp starts the companion only
when the plugin is enabled and the dock is on.
