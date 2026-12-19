# Quick Notes

Capture a thought without leaving what you are doing.

## Launcher

Type `note buy milk` to save a note. `note` alone lists the most recent notes.
Opening an existing note copies it to the clipboard, and `note -milk` removes
the newest note that matches.

## Dock

The dock shows one Quick Notes button. A count badge appears when you have
notes.

- Click the button to open the launcher in note mode, ready to type.
- Hover to list the newest notes with their ages, and how many more there are.
- Right-click for Copy latest, Delete latest, and Clear all. Clear all asks for
  a second click ("Confirm clear all") within five seconds.
- The Now tile shows the latest note; clicking it copies that note.

Without notes the hover card reads "No notes yet" and "Click to add one".

Notes are limited to 500 entries of 256 bytes each and live in `notes.txt` in
the plugin's data folder (`plugin-data/notes@wisp` next to Wisp's `config.toml`).
Each line is `created<TAB>note`, where `created` is a Unix time in seconds.
Lines from older versions have no time: they still load and simply show no age.
Without a data folder the notes stay in memory for the run.

## Build

From the repository root on Windows, with Rust installed:

```powershell
.\plugins\quick-notes\build.ps1
```

The package lands in `dist\notes@wisp`.
