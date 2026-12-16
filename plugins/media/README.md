# Wisp Media

This optional dock section follows the current Windows media session. It shows the
app icon when Wisp has it available, with a play or pause button. Hover for the
track and artist. Click the app icon to open Now, or right-click for the available
previous and next actions. The section hides when the current session is neither
playing nor paused.

## Build and install

From the plugins repository root, use Windows PowerShell with Rust installed.

```powershell
.\plugins\media\build.ps1
```

This produces `dist\media@wisp` with `plugin.toml` and `wisp-media.exe`. Copy the
folder to `%APPDATA%\wisp\plugins\media@wisp` or, for Nightly, use the
`wisp-nightly` data directory. The Wisp source checkout also has
`scripts\install-plugin.ps1` for installing a package into a specified data
directory.

Add this entry to the Wisp data directory's `config.toml`, then reload the
config or restart Wisp. Set it to `false` to disable the plugin.

```toml
[plugins]
"media@wisp" = true
```

The companion uses version 0.1 of Wisp's plugin protocol and listens for Windows
media session, playback and property events. Wisp starts the companion only
when the plugin is enabled and the dock is on.
