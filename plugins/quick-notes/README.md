# Quick Notes

Jot something down from the launcher.

## Launcher

Type `note buy milk` to save a note. `note` alone lists the most recent notes.
Opening a note copies it to the clipboard. Press Tab on a note to edit or
delete it. Edit puts the note in the box; change it and pick Save changes.

## Dock

The dock shows one Quick Notes button. A count badge appears when you have
notes.

- Click the button to open the launcher in note mode, ready to type.
- In Latest note mode, drag the note card sideways to browse older and newer
  notes. A chevron shows the side the next note comes from; the card's title and
  age follow. Clicking the card still opens the launcher.
- Hover to list the newest notes with their ages, and how many more there are.
- Right-click for Copy latest, Delete latest, and Clear all. Clear all asks for
  a second click ("Confirm clear all") within five seconds.
- The Now tile shows the latest note; clicking it copies that note.

Without notes the hover card reads "No notes yet" and "Click to add one".

## Settings

- **Dock**: Icon shows the note button. Latest note shows the newest note as a card with its age; with no notes it reads "No notes" and "Click to add one".
- **Count badge**: shows the number of notes on the button. It applies to Icon only.
- **Ages in hover**: lists each note with its age. Turn it off to see the note text alone.

Notes are limited to 500 entries of 256 bytes each and live in `notes.txt` in
the plugin's data folder (`plugin-data/notes@wisp` next to Wisp's `config.toml`).
Each line is `created<TAB>note`, where `created` is a Unix time in seconds.
A line without a timestamp still loads and shows no age.
Without a data folder the notes stay in memory for the run.

## Build

From the repository root on Windows, with Rust installed:

```powershell
.\plugins\quick-notes\build.ps1
```

The package lands in `dist\notes@wisp` with `plugin.toml`, `icon.png`, and `wisp-notes.exe`.
