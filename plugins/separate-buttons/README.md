# Separate Buttons

Gives each open window its own dock button with the window title. Windows of one app stay together. A pin with no windows keeps its button. Win+number still counts apps.

The package is only a manifest. Copy this folder to `%APPDATA%\wisp\plugins\separate-buttons@wisp` (`wisp-nightly` for Nightly), then add this to `config.toml`:

```toml
[plugins]
"separate-buttons@wisp" = true
```

Set it to `false` to go back to one button for each app. `max-width` in `plugin.toml` sets the widest button, from 50 to 176 (default 160). Buttons shrink before the row scrolls.
