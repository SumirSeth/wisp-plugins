# Quick Notes

Capture a thought without leaving what you are doing.

## Launcher

Type `note buy milk` to save a note. `note` alone lists the most recent notes.
Opening an existing note copies it to the clipboard, and `note -milk` removes
the newest note that matches.

## Dock

The dock card shows the note you are looking at, with its age and position
("2 min ago · 3 of 12"). A note glyph stands in for the image.

- Click the card to copy the shown note. The subtitle says "Copied" for a
  moment, then returns to the age.
- Turn the mouse wheel over the card to flip through notes, newest to oldest
  and back. Both ends stop.
- Hover for a card titled "Quick Notes": the notes around the shown one, each
  with its age, a chevron on the shown note, and a final count line.
- Right-click for Copy, Delete this note, and Clear all. Clear all asks for a
  second click ("Confirm clear all") within five seconds.
- The Now tile shows the latest note; clicking it copies that note.

Without notes the card reads "No notes" with a hint to use the launcher.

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
