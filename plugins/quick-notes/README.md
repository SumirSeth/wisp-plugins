# Quick Notes

Capture a thought without leaving what you are doing.

Type `note buy milk` in the launcher to save a note. `note` alone lists the
most recent notes. Opening an existing note copies it to the clipboard, and
`note -milk` removes the newest note that matches. The dock section shows the
latest notes on hover: right-click for Copy latest, Delete latest and Clear
all, and click the icon to copy the latest note. The Now tile does the same.

Notes are limited to 500 entries of 256 bytes each and live in
`notes.txt` in the plugin's data folder (`plugin-data/notes@wisp` next to
Wisp's `config.toml`). Without a data folder they stay in memory for the run.

## Build

From the repository root on Windows, with Rust installed:

```powershell
.\plugins\quick-notes\build.ps1
```

The package lands in `dist\notes@wisp`.
