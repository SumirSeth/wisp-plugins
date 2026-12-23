# Wisp Media

This optional dock section follows the current Windows media session. It shows the
album art, title and artist, then previous, play or pause, and next. Buttons the
app does not allow are dimmed. A track without art shows the app icon. Click the
card to open Now.
Hover to see the title, artist, album and playback progress when the session
reports it. The section hides when the current session is neither playing nor
paused.

The Layout setting in Wisp's Settings, Plugins page controls the dock layout.
Full shows the card and buttons. Compact shows one app-icon-sized slot with the
album art, or the app or fallback icon. Click it to play or pause. A dot
under the slot shows when it is playing. Drag the cover sideways to skip:
right for the previous track on a bottom dock, left for the next. On a side
dock, drag up for the previous track and down for the next. The glyph behind
the cover shows which way you are going. A short drag returns the cover without
skipping. Press and hold, then drag, to move the section instead. Its menu has
Previous, Next and Open Now. The wheel does not skip tracks.

Install it from Settings › Plugins in Wisp.

## Build from source

From the plugins repository root, in Windows PowerShell with Rust installed:

```powershell
.\plugins\media\build.ps1
```

This produces `dist\media@wisp` with `plugin.toml`, `icon.png`, and `wisp-media.exe`.

The companion uses version 0.1 of Wisp's plugin protocol and listens for Windows
media session, playback, timeline and property events. Wisp starts the companion only
when the plugin is enabled and the dock is on.
