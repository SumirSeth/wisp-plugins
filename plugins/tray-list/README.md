# Tray List

Shows the hidden tray icons as a list. Each row has the icon and a label from the app's name or the icon's tooltip. Clicks and menus work the same as in the grid.

The package is only a manifest. Copy this folder to `%APPDATA%\wisp\plugins\tray-list@wisp` (`wisp-nightly` for Nightly), then add this to `config.toml`:

```toml
[plugins]
"tray-list@wisp" = true
```

Set it to `false` to go back to the grid.
