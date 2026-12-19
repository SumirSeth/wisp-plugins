mod pipe;

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::Win32::{
    Foundation::HANDLE,
    Storage::FileSystem::{MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW},
    System::{
        DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData},
        Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock},
    },
};
use windows::core::PWSTR;
use wisp_plugin_api::{
    self as api, Action, Button, Buttons, DockView, HoverCard, HoverRow, Icon, IconFormat,
    IconImage, LauncherItem, LauncherItems, Menu, MenuItem, Message, Route, Section, Text, Tile,
    TileIndex, TileState,
    lifecycle::{Plugin, PluginEvent},
};

const ID: &str = "notes@wisp";
/// The one icon this companion registers for the dock, hover rows and tile.
const ICON: u16 = 1;
const MAX_NOTES: usize = 500;
const MAX_NOTE: usize = 256;
const DATA_FILE: &str = "notes.txt";
/// How long "Confirm clear all" stays armed.
const CONFIRM: Duration = Duration::from_secs(5);
/// Clipboard format 13, CF_UNICODETEXT.
const CF_UNICODETEXT: u32 = 13;

const COPY_LATEST: u16 = 1;
const DELETE_LATEST: u16 = 2;
const CLEAR_ALL: u16 = 3;
const TILE_COPY: u16 = 4;

type Failure = Box<dyn std::error::Error>;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let usage = "Wisp starts this companion with --pipe <name> [--data <path>]";
    let (Some(flag), Some(name)) = (args.next(), args.next()) else {
        return Err(usage.into());
    };
    let data = match (args.next(), args.next(), args.next()) {
        (None, None, None) => None,
        (Some(key), Some(path), None) if key == "--data" => Some(PathBuf::from(path)),
        _ => return Err(usage.into()),
    };
    if flag != "--pipe" || !name.to_string_lossy().starts_with(r"\\.\pipe\wisp-plugin-") {
        return Err("Expected a local Wisp plugin pipe".into());
    }
    run(pipe::Pipe::open(&name)?, data)
}

fn read_message(mut input: impl io::Read) -> io::Result<Message> {
    let mut frame = [0; api::HEADER + api::MAX_FRAME];
    let (header, payload) = frame.split_first_chunk_mut::<{ api::HEADER }>().unwrap();
    input.read_exact(header)?;
    let len = api::payload_len(*header).map_err(io::Error::other)?;
    input.read_exact(&mut payload[..len])?;
    api::decode(&frame[..api::HEADER + len]).map_err(io::Error::other)
}

fn write_message(message: &Message, mut output: impl io::Write) -> io::Result<()> {
    let mut frame = [0; api::HEADER + api::MAX_FRAME];
    let len = api::encode(message, &mut frame).map_err(io::Error::other)?;
    output.write_all(&frame[..len])
}

fn run(mut pipe: pipe::Pipe, data: Option<PathBuf>) -> Result<(), Box<dyn std::error::Error>> {
    let started = Instant::now();
    let tick = || started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
    let mut connection = Plugin::connected(5_000);
    let init = read_message(&mut pipe)?;
    let PluginEvent::Initialize(id) = connection.received(tick(), 5_000, ID, init)? else {
        return Err("Unexpected Wisp plugin handshake".into());
    };
    write_message(&connection.reply(tick(), id, true)?, &mut pipe)?;
    write_message(&connection.register_icon(ICON, note_icon()?)?, &mut pipe)?;

    // Notes load once. The host keeps this folder across disable and update.
    let store = Store::load(data);
    let (send, requests) = mpsc::channel();
    let reader = pipe.reader()?;
    let input = std::thread::Builder::new()
        .name("Wisp notes input".into())
        .spawn(move || {
            if let Ok(mut reader) = reader.open() {
                while let Ok(message) = read_message(&mut reader) {
                    if send.send(message).is_err() {
                        break;
                    }
                }
            }
        })?;

    let result = serve(&mut pipe, &mut connection, &requests, store, tick);
    connection.close(tick());
    drop(requests);
    pipe.stop();
    let _ = input.join();
    result
}

fn serve(
    mut pipe: impl io::Write,
    connection: &mut Plugin,
    requests: &mpsc::Receiver<Message>,
    mut store: Store,
    tick: impl Fn() -> u64,
) -> Result<(), Failure> {
    let mut confirm = Confirm::default();
    let mut results: Vec<LauncherAction> = Vec::new();
    // The host only marks a plugin ready after its first view, so publish the
    // dock and tile before waiting for input.
    publish(&store, &confirm, Instant::now(), connection, &mut pipe)?;
    save(&mut store);
    loop {
        let now = Instant::now();
        if confirm.expire(now) {
            publish(&store, &confirm, now, connection, &mut pipe)?;
        }
        let message = match confirm.deadline() {
            Some(until) => {
                match requests.recv_timeout(until.saturating_duration_since(Instant::now())) {
                    Ok(message) => message,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
            None => match requests.recv() {
                Ok(message) => message,
                Err(_) => break,
            },
        };
        let received = tick();
        let event = connection.received(received, received.saturating_add(2_000), ID, message)?;
        match event {
            PluginEvent::Activate {
                id,
                action,
                current,
                ..
            } => {
                let before = confirm.deadline();
                let mut changed = false;
                let accepted = current
                    && match action {
                        COPY_LATEST => copy_latest(&store),
                        DELETE_LATEST => {
                            changed = store.delete_latest();
                            changed
                        }
                        CLEAR_ALL => match confirm.click(Instant::now()) {
                            Clear::Armed => true,
                            Clear::Taken => {
                                changed = store.clear();
                                changed
                            }
                        },
                        _ => false,
                    };
                write_message(&connection.reply(tick(), id, accepted)?, &mut pipe)?;
                if changed {
                    save(&mut store);
                }
                if changed || before != confirm.deadline() {
                    publish(&store, &confirm, Instant::now(), connection, &mut pipe)?;
                }
            }
            PluginEvent::TileActivate {
                id,
                action,
                current,
                ..
            } => {
                let accepted = current && action == TILE_COPY && copy_latest(&store);
                write_message(&connection.reply(tick(), id, accepted)?, &mut pipe)?;
            }
            PluginEvent::Scroll { id, .. } => {
                write_message(&connection.reply(tick(), id, false)?, &mut pipe)?;
            }
            PluginEvent::Shortcut { id, .. } => {
                write_message(&connection.shortcut_reply(tick(), id)?, &mut pipe)?;
            }
            PluginEvent::ClockActivate { id, .. }
            | PluginEvent::NotificationActivate { id, .. } => {
                write_message(&connection.reply(tick(), id, false)?, &mut pipe)?;
            }
            PluginEvent::Query { id, text } => {
                results.clear();
                let items = launcher_items(&store, text.as_str(), &mut results)?;
                write_message(
                    &Message::V01(Route::Results {
                        id,
                        done: true,
                        items,
                    }),
                    &mut pipe,
                )?;
            }
            PluginEvent::OpenResult { id, action } => {
                let outcome = action
                    .checked_sub(1)
                    .and_then(|index| results.get(usize::from(index)));
                let (accepted, changed) = match outcome {
                    Some(LauncherAction::Add(text)) => {
                        let added = store.add(text);
                        (added, added)
                    }
                    Some(LauncherAction::Copy(text)) => (copy_to_clipboard(text), false),
                    Some(LauncherAction::Delete(text)) => {
                        let deleted = store.delete(text);
                        (deleted, deleted)
                    }
                    None => (false, false),
                };
                write_message(&connection.reply(tick(), id, accepted)?, &mut pipe)?;
                if changed {
                    save(&mut store);
                    publish(&store, &confirm, Instant::now(), connection, &mut pipe)?;
                }
            }
            PluginEvent::Settings(_) | PluginEvent::Environment(_) => {}
            PluginEvent::Initialize(_) => return Err("Unexpected Wisp plugin handshake".into()),
        }
    }
    Ok(())
}

fn save(store: &mut Store) {
    if let Err(error) = store.save() {
        // A full or locked disk should not take the dock down. The next change
        // keeps the data dirty and tries again.
        eprintln!("quick notes: could not save: {error}");
    }
}

fn publish(
    store: &Store,
    confirm: &Confirm,
    now: Instant,
    connection: &mut Plugin,
    pipe: &mut impl io::Write,
) -> Result<(), Failure> {
    let view = dock_view(store, confirm, now)?;
    write_message(
        &connection.section_view(Section::FIRST, Some(view))?,
        &mut *pipe,
    )?;
    write_message(
        &connection.tile_view(TileIndex::FIRST, Some(tile(store)?))?,
        &mut *pipe,
    )?;
    Ok(())
}

fn dock_view(store: &Store, confirm: &Confirm, now: Instant) -> Result<DockView, api::Error> {
    let has_notes = !store.notes.is_empty();
    let mut buttons = Buttons::default();
    buttons.push(Button {
        icon: Icon::Custom(ICON),
        action: Some(Action::Plugin(COPY_LATEST)),
        scroll: None,
        badge: None,
    })?;
    let mut menu = Menu::default();
    menu.push(menu_item("Copy latest", COPY_LATEST, has_notes)?)?;
    menu.push(menu_item("Delete latest", DELETE_LATEST, has_notes)?)?;
    let clear = if confirm.active(now) {
        "Confirm clear all"
    } else {
        "Clear all"
    };
    menu.push(menu_item(clear, CLEAR_ALL, has_notes)?)?;
    let mut view = DockView::new(Text::new("Quick Notes")?, buttons, menu)?;
    let mut hover = HoverCard::new(Text::new("Quick Notes")?);
    for note in store.notes.iter().take(5) {
        hover.push(HoverRow::Line {
            text: Text::new(&clip(note, api::MAX_LABEL))?,
        })?;
    }
    if store.path.is_none() {
        hover.push(HoverRow::Line {
            text: Text::new("Kept in memory only")?,
        })?;
    } else {
        hover.push(HoverRow::Text {
            label: Text::new("Notes")?,
            value: Text::new(&store.notes.len().to_string())?,
        })?;
    }
    view.hover = Some(hover);
    Ok(view)
}

fn menu_item(label: &str, action: u16, enabled: bool) -> Result<MenuItem, api::Error> {
    let mut item = MenuItem::new(Text::new(label)?, Action::Plugin(action));
    if let MenuItem::Item { disabled, .. } = &mut item {
        *disabled = !enabled;
    }
    Ok(item)
}

fn tile(store: &Store) -> Result<Tile, api::Error> {
    let latest = store.latest();
    let mut tile = Tile::new(Text::new("Note")?);
    tile.icon = Some(Icon::Custom(ICON));
    tile.state = match latest {
        Some(note) => TileState::Value(Text::new(&clip(note, api::MAX_TILE_TEXT))?),
        None => TileState::Off,
    };
    tile.action = latest.map(|_| TILE_COPY);
    tile.enabled = latest.is_some();
    Ok(tile)
}

fn copy_latest(store: &Store) -> bool {
    store.latest().is_some_and(copy_to_clipboard)
}

fn copy_to_clipboard(text: &str) -> bool {
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes = wide.len() * std::mem::size_of::<u16>();
    unsafe {
        if OpenClipboard(None).is_err() {
            return false;
        }
        let copied = copy_locked(&wide, bytes);
        let _ = CloseClipboard();
        copied
    }
}

/// Caller opens and closes the clipboard.
unsafe fn copy_locked(wide: &[u16], bytes: usize) -> bool {
    unsafe {
        if EmptyClipboard().is_err() {
            return false;
        }
        let Ok(handle) = GlobalAlloc(GMEM_MOVEABLE, bytes) else {
            return false;
        };
        let memory = GlobalLock(handle);
        if memory.is_null() {
            let _ = windows::Win32::Foundation::GlobalFree(Some(handle));
            return false;
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr().cast::<u8>(), memory.cast::<u8>(), bytes);
        let _ = GlobalUnlock(handle);
        match SetClipboardData(CF_UNICODETEXT, Some(HANDLE(handle.0))) {
            Ok(_) => true,
            Err(_) => {
                let _ = windows::Win32::Foundation::GlobalFree(Some(handle));
                false
            }
        }
    }
}

// --- Launcher ---------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
enum LauncherAction {
    Add(String),
    Copy(String),
    Delete(String),
}

fn launcher_items(
    store: &Store,
    text: &str,
    results: &mut Vec<LauncherAction>,
) -> Result<LauncherItems, api::Error> {
    results.clear();
    let mut items = LauncherItems::default();
    let text = text.trim();
    // A leading "-" with something after it removes the newest matching note.
    // Requiring the text makes an accidental Enter impossible: the row names
    // exactly what goes away.
    let (delete, needle) = match text.strip_prefix('-') {
        Some(rest) if !rest.trim().is_empty() => (true, rest.trim()),
        _ => (false, text),
    };
    if !delete && !text.is_empty() {
        let mut item = LauncherItem::new(Text::new("Add note")?, 1);
        item.subtitle = Text::optional(&clip(text, api::MAX_LAUNCHER_SUBTITLE));
        item.icon = Some(Icon::Note);
        items.push(item)?;
        results.push(LauncherAction::Add(text.to_owned()));
    }
    for note in store.notes.iter().filter(|note| matches(note, needle)) {
        if items.len() >= api::MAX_LAUNCHER_ITEMS {
            break;
        }
        let note = note.as_str();
        let action = items.len() as u16 + 1;
        let mut item = LauncherItem::new(Text::new(&clip(note, api::MAX_LAUNCHER_TITLE))?, action);
        item.subtitle = Some(Text::new(if delete {
            "Delete note"
        } else {
            "Copy to clipboard"
        })?);
        item.icon = Some(Icon::Custom(ICON));
        items.push(item)?;
        results.push(if delete {
            LauncherAction::Delete(note.to_owned())
        } else {
            LauncherAction::Copy(note.to_owned())
        });
    }
    Ok(items)
}

/// Substring search that ignores ASCII case without allocating.
fn matches(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack.char_indices().any(|(at, _)| {
        let mut rest = haystack[at..].chars();
        needle.chars().all(|want| {
            rest.next()
                .is_some_and(|got| got.eq_ignore_ascii_case(&want))
        })
    })
}

fn clip(value: &str, max: usize) -> String {
    let clean: String = value.chars().filter(|ch| !ch.is_control()).collect();
    if clean.len() <= max {
        return clean;
    }
    let mut end = max;
    while !clean.is_char_boundary(end) {
        end -= 1;
    }
    clean[..end].trim_end().to_owned()
}

// --- Clear all confirmation -------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
enum Clear {
    /// A click while unarmed turns the menu into "Confirm clear all".
    Armed,
    /// A second click inside the window clears the notes.
    Taken,
}

#[derive(Default)]
struct Confirm {
    until: Option<Instant>,
}

impl Confirm {
    fn active(&self, now: Instant) -> bool {
        self.until.is_some_and(|until| now < until)
    }

    fn deadline(&self) -> Option<Instant> {
        self.until
    }

    fn click(&mut self, now: Instant) -> Clear {
        if self.active(now) {
            self.until = None;
            Clear::Taken
        } else {
            self.until = Some(now + CONFIRM);
            Clear::Armed
        }
    }

    /// Drops an expired confirmation, reporting whether the menu changed.
    fn expire(&mut self, now: Instant) -> bool {
        if self.until.is_some_and(|until| now >= until) {
            self.until = None;
            true
        } else {
            false
        }
    }
}

// --- Storage ----------------------------------------------------------------

/// The notes, newest first, and where they live. Without a data folder the
/// notes stay in memory for this run.
struct Store {
    notes: Vec<String>,
    path: Option<PathBuf>,
    dirty: bool,
}

impl Store {
    fn load(data: Option<PathBuf>) -> Self {
        let mut store = Self {
            notes: Vec::new(),
            path: None,
            dirty: false,
        };
        let Some(directory) = data else {
            return store;
        };
        if fs::create_dir_all(&directory).is_err() {
            return store;
        }
        let path = directory.join(DATA_FILE);
        let mut broken = false;
        let mut over_limit = false;
        match fs::read(&path) {
            Ok(bytes) => {
                let valid = std::str::from_utf8(&bytes).is_ok();
                let text = String::from_utf8_lossy(&bytes);
                for line in text.split('\n') {
                    let line = line.strip_suffix('\r').unwrap_or(line);
                    if line.is_empty() {
                        continue;
                    }
                    match decode_line(line) {
                        Some(note) if store.notes.len() < MAX_NOTES => store.notes.push(note),
                        Some(_) => over_limit = true,
                        None => broken = true,
                    }
                }
                broken |= !valid;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => broken = true,
        }
        if broken {
            // Keep the original bytes, never overwrite them silently, and
            // write the notes that did parse back on the next save.
            if set_aside(&path).is_some() {
                store.path = Some(path);
                store.dirty = !store.notes.is_empty();
            }
        } else {
            store.path = Some(path);
            store.dirty = over_limit;
        }
        store
    }

    fn latest(&self) -> Option<&str> {
        self.notes.first().map(String::as_str)
    }

    fn add(&mut self, text: &str) -> bool {
        let note = clean_note(text);
        if note.is_empty() {
            return false;
        }
        // Saving the same thought again moves it to the front instead of
        // filling the list with duplicates.
        self.notes.retain(|existing| existing != &note);
        self.notes.insert(0, note);
        self.notes.truncate(MAX_NOTES);
        self.dirty = true;
        true
    }

    fn delete_latest(&mut self) -> bool {
        if self.notes.is_empty() {
            return false;
        }
        self.notes.remove(0);
        self.dirty = true;
        true
    }

    fn delete(&mut self, text: &str) -> bool {
        let Some(index) = self.notes.iter().position(|note| note == text) else {
            return false;
        };
        self.notes.remove(index);
        self.dirty = true;
        true
    }

    fn clear(&mut self) -> bool {
        if self.notes.is_empty() {
            return false;
        }
        self.notes.clear();
        self.dirty = true;
        true
    }

    /// Writes only changed notes: a temp file beside the real one, then an
    /// atomic replace that also flushes to disk.
    fn save(&mut self) -> io::Result<()> {
        if !self.dirty {
            return Ok(());
        }
        let Some(path) = self.path.clone() else {
            self.dirty = false;
            return Ok(());
        };
        let temp = path.with_extension("tmp");
        {
            let mut file = File::create(&temp)?;
            let mut contents = String::new();
            for note in &self.notes {
                contents.push_str(&encode_line(note));
                contents.push('\n');
            }
            file.write_all(contents.as_bytes())?;
            file.sync_all()?;
        }
        if let Err(error) = move_replace(&temp, &path) {
            let _ = fs::remove_file(&temp);
            return Err(error);
        }
        self.dirty = false;
        Ok(())
    }
}

fn clean_note(text: &str) -> String {
    let clean: String = text.trim().chars().filter(|ch| !ch.is_control()).collect();
    if clean.len() <= MAX_NOTE {
        return clean;
    }
    let mut end = MAX_NOTE;
    while !clean.is_char_boundary(end) {
        end -= 1;
    }
    clean[..end].trim_end().to_owned()
}

fn encode_line(note: &str) -> String {
    let mut line = String::with_capacity(note.len());
    for ch in note.chars() {
        match ch {
            '\\' => line.push_str("\\\\"),
            '\n' => line.push_str("\\n"),
            '\r' => line.push_str("\\r"),
            _ => line.push(ch),
        }
    }
    line
}

fn decode_line(line: &str) -> Option<String> {
    let mut note = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            note.push(ch);
            continue;
        }
        match chars.next()? {
            '\\' => note.push('\\'),
            'n' => note.push('\n'),
            'r' => note.push('\r'),
            _ => return None,
        }
    }
    (!note.trim().is_empty() && note.len() <= MAX_NOTE && !note.chars().any(char::is_control))
        .then_some(note)
}

/// Moves a bad file aside so nothing is lost, returning where it went.
fn set_aside(path: &Path) -> Option<PathBuf> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    (0..100).find_map(|attempt| {
        let name = if attempt == 0 {
            format!("notes.bad-{stamp}")
        } else {
            format!("notes.bad-{stamp}-{attempt}")
        };
        let bad = path.with_file_name(name);
        (!bad.exists() && fs::rename(path, &bad).is_ok()).then_some(bad)
    })
}

fn move_replace(from: &Path, to: &Path) -> io::Result<()> {
    let mut from = wide(from);
    let mut to = wide(to);
    unsafe {
        MoveFileExW(
            PWSTR(from.as_mut_ptr()),
            PWSTR(to.as_mut_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    }
    .map_err(io::Error::other)
}

fn wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

// --- Icon -------------------------------------------------------------------

fn note_icon() -> Result<IconImage, api::Error> {
    const SIDE: usize = 16;
    let mut mask = [0u8; SIDE * SIDE];
    for y in 0..SIDE {
        for x in 0..SIDE {
            let body = (3..=12).contains(&x) && (2..=12).contains(&y);
            // A folded bottom-right corner.
            let fold = x + y > 22;
            // Two quiet ruled lines cut out of the page.
            let rule = (y == 6 || y == 9) && (5..=10).contains(&x);
            if body && !fold && !rule {
                mask[y * SIDE + x] = 255;
            }
        }
    }
    IconImage::new(SIDE, IconFormat::Mask, &mask)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "wisp-notes-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> PathBuf {
            self.0.clone()
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn storage_round_trips_notes_and_escapes() {
        let temp = TempDir::new();
        let mut store = Store::load(Some(temp.path()));
        assert!(store.add("buy milk"));
        assert!(store.add("path C:\\temp"));
        assert!(store.add("  spaced  "));
        store.save().unwrap();

        let loaded = Store::load(Some(temp.path()));
        assert_eq!(loaded.notes, ["spaced", "path C:\\temp", "buy milk"]);
    }

    #[test]
    fn save_replaces_atomically_and_only_when_dirty() {
        let temp = TempDir::new();
        let file = temp.path().join(DATA_FILE);
        let mut store = Store::load(Some(temp.path()));
        store.add("first");
        store.save().unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "first\n");
        assert!(!temp.path().join("notes.tmp").exists());

        store.add("second");
        store.save().unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "second\nfirst\n");

        // A clean store does not touch the disk: deleting the file behind its
        // back leaves nothing recreated.
        fs::remove_file(&file).unwrap();
        store.save().unwrap();
        assert!(!file.exists());
    }

    #[test]
    fn corrupt_lines_are_dropped_but_the_file_is_kept_aside() {
        let temp = TempDir::new();
        let file = temp.path().join(DATA_FILE);
        let original = "alpha\nbeta\\q\ngamma\n";
        fs::write(&file, original).unwrap();

        let mut store = Store::load(Some(temp.path()));
        assert_eq!(store.notes, ["alpha", "gamma"]);
        assert!(!file.exists());
        let bad: Vec<_> = fs::read_dir(temp.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with("notes.bad-"))
            })
            .collect();
        assert_eq!(bad.len(), 1);
        assert_eq!(fs::read_to_string(&bad[0]).unwrap(), original);

        // The good notes are written back on the next save.
        store.save().unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "alpha\ngamma\n");
    }

    #[test]
    fn a_missing_data_folder_keeps_notes_in_memory() {
        let mut store = Store::load(None);
        assert!(store.add("only here"));
        store.save().unwrap();
        assert!(store.path.is_none());
        assert_eq!(store.notes, ["only here"]);
    }

    #[test]
    fn count_and_byte_limits_hold() {
        let mut store = Store::load(None);
        for index in 0..=MAX_NOTES {
            assert!(store.add(&format!("note {index}")));
        }
        assert_eq!(store.notes.len(), MAX_NOTES);
        assert_eq!(store.notes[0], format!("note {MAX_NOTES}"));
        assert_eq!(store.notes[MAX_NOTES - 1], "note 1");

        // 200 two-byte characters are 400 bytes; the cut lands on a boundary.
        let wide = "\u{e9}".repeat(200);
        assert!(store.add(&wide));
        let note = store.latest().unwrap();
        assert_eq!(note.len(), MAX_NOTE);
        assert_eq!(note.chars().count(), MAX_NOTE / 2);

        // One byte over drops the last character instead of splitting it.
        let edge = format!("{}\u{e9}", "a".repeat(MAX_NOTE - 1));
        assert!(store.add(&edge));
        let note = store.latest().unwrap();
        assert_eq!(note.len(), MAX_NOTE - 1);
        assert!(note.bytes().all(|byte| byte == b'a'));
    }

    #[test]
    fn repeated_notes_move_to_the_front() {
        let mut store = Store::load(None);
        store.add("one");
        store.add("two");
        store.add("one");
        assert_eq!(store.notes, ["one", "two"]);
    }

    #[test]
    fn query_rows_cover_empty_add_and_matches() {
        let mut store = Store::load(None);
        store.add("buy milk");
        store.add("call dentist");
        store.add("milk tea");
        let mut results = Vec::new();

        let items = launcher_items(&store, "milk", &mut results).unwrap();
        let rows: Vec<_> = items.iter().collect();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].title.as_str(), "Add note");
        assert_eq!(rows[0].subtitle.as_ref().unwrap().as_str(), "milk");
        assert_eq!(rows[1].title.as_str(), "milk tea");
        assert_eq!(
            rows[1].subtitle.as_ref().unwrap().as_str(),
            "Copy to clipboard"
        );
        assert_eq!(rows[2].title.as_str(), "buy milk");
        assert_eq!(
            results,
            [
                LauncherAction::Add("milk".into()),
                LauncherAction::Copy("milk tea".into()),
                LauncherAction::Copy("buy milk".into()),
            ]
        );

        let items = launcher_items(&store, "", &mut results).unwrap();
        assert_eq!(items.iter().count(), 3);
        assert!(
            results
                .iter()
                .all(|result| matches!(result, LauncherAction::Copy(_)))
        );

        let items = launcher_items(&store, "MILK", &mut results).unwrap();
        assert_eq!(items.iter().count(), 3);
        let items = launcher_items(&store, "zzz", &mut results).unwrap();
        assert_eq!(items.iter().count(), 1);
    }

    #[test]
    fn delete_rows_remove_the_named_note() {
        let mut store = Store::load(None);
        store.add("buy milk");
        store.add("milk tea");
        let mut results = Vec::new();

        let items = launcher_items(&store, "-milk", &mut results).unwrap();
        let rows: Vec<_> = items.iter().collect();
        assert_eq!(rows.len(), 2);
        assert!(
            rows.iter()
                .all(|row| row.subtitle.as_ref().unwrap().as_str() == "Delete note")
        );
        let LauncherAction::Delete(text) = &results[0] else {
            panic!("expected a delete row");
        };
        assert_eq!(text, "milk tea");
        assert!(store.delete(text));
        assert_eq!(store.notes, ["buy milk"]);

        // A lone dash is ordinary text, so it can still be added.
        let items = launcher_items(&store, "-", &mut results).unwrap();
        assert_eq!(items.iter().next().unwrap().title.as_str(), "Add note");
    }

    #[test]
    fn clear_all_needs_a_second_click_inside_the_window() {
        let start = Instant::now();
        let mut confirm = Confirm::default();
        assert!(!confirm.active(start));
        assert_eq!(confirm.click(start), Clear::Armed);
        assert!(confirm.active(start + Duration::from_secs(4)));
        assert_eq!(confirm.click(start + Duration::from_secs(4)), Clear::Taken);
        assert!(!confirm.active(start + Duration::from_secs(4)));

        // After the window closes the next click only arms it again.
        assert_eq!(confirm.click(start), Clear::Armed);
        assert!(!confirm.expire(start + CONFIRM - Duration::from_millis(1)));
        assert!(confirm.expire(start + CONFIRM));
        assert_eq!(confirm.click(start + CONFIRM), Clear::Armed);
    }

    #[test]
    fn dock_menu_and_tile_follow_the_notes() {
        let temp = TempDir::new();
        let mut store = Store::load(Some(temp.path()));
        let empty = dock_view(&store, &Confirm::default(), Instant::now()).unwrap();
        assert!(empty.menu.iter().all(|item| match item {
            MenuItem::Item { disabled, .. } => *disabled,
            MenuItem::Separator => true,
        }));
        assert!(matches!(tile(&store).unwrap().state, TileState::Off));
        assert!(tile(&store).unwrap().action.is_none());

        store.add("remember this");
        let view = dock_view(&store, &Confirm::default(), Instant::now()).unwrap();
        let rows: Vec<_> = view.hover.as_ref().unwrap().rows().collect();
        assert!(matches!(rows[0], HoverRow::Line { text } if text.as_str() == "remember this"));
        assert!(matches!(
            rows[1],
            HoverRow::Text { label, value } if label.as_str() == "Notes" && value.as_str() == "1"
        ));
        let menu: Vec<_> = view.menu.iter().collect();
        assert!(matches!(
            menu[2],
            MenuItem::Item { label, disabled: false, .. } if label.as_str() == "Clear all"
        ));

        let mut confirm = Confirm::default();
        confirm.click(Instant::now());
        let view = dock_view(&store, &confirm, Instant::now()).unwrap();
        let menu: Vec<_> = view.menu.iter().collect();
        assert!(matches!(
            menu[2],
            MenuItem::Item { label, .. } if label.as_str() == "Confirm clear all"
        ));

        let tile = tile(&store).unwrap();
        assert!(matches!(tile.state, TileState::Value(text) if text.as_str() == "remember this"));
        assert_eq!(tile.action, Some(TILE_COPY));
    }

    #[test]
    fn memory_only_storage_says_so() {
        let store = Store::load(None);
        let view = dock_view(&store, &Confirm::default(), Instant::now()).unwrap();
        let rows: Vec<_> = view.hover.as_ref().unwrap().rows().collect();
        assert!(
            matches!(rows[0], HoverRow::Line { text } if text.as_str() == "Kept in memory only")
        );
    }

    #[test]
    fn icon_is_a_square_mask() {
        let icon = note_icon().unwrap();
        assert_eq!(icon.side(), 16);
        assert_eq!(icon.format(), IconFormat::Mask);
    }

    #[test]
    fn companion_saves_a_launcher_note_to_the_data_folder() {
        let temp = TempDir::new();
        let mut plugin = Plugin::connected(5_000);
        let init = Message::V01(Route::Initialize {
            id: api::Number::MIN,
            plugin: api::PluginId::parse(ID).unwrap(),
        });
        let PluginEvent::Initialize(id) = plugin.received(0, 5_000, ID, init).unwrap() else {
            panic!("expected initialize");
        };
        plugin.reply(0, id, true).unwrap();

        let (send, requests) = mpsc::channel();
        let query = api::Number::new(2).unwrap();
        send.send(Message::V01(Route::Query {
            id: query,
            text: Text::new("first note").unwrap(),
        }))
        .unwrap();
        send.send(Message::V01(Route::OpenResult {
            id: query,
            action: 1,
        }))
        .unwrap();
        drop(send);

        let mut frames = Vec::new();
        serve(
            &mut frames,
            &mut plugin,
            &requests,
            Store::load(Some(temp.path())),
            || 0,
        )
        .unwrap();

        let mut input = frames.as_slice();
        let mut results = Vec::new();
        let mut replies = Vec::new();
        let mut tiles = Vec::new();
        while !input.is_empty() {
            let Message::V01(route) = read_message(&mut input).unwrap();
            match route {
                Route::Results { id, items, .. } => {
                    results.push((id, items.iter().next().unwrap().title.as_str().to_owned()))
                }
                Route::Activated { id, accepted, .. } => replies.push((id, accepted)),
                Route::TileView { view, .. } => {
                    tiles.push(view.and_then(|tile| match tile.state {
                        TileState::Value(text) => Some(text.as_str().to_owned()),
                        _ => None,
                    }))
                }
                _ => {}
            }
        }
        assert_eq!(results, [(query, "Add note".to_owned())]);
        assert_eq!(replies, [(query, true)]);
        assert_eq!(tiles.last().unwrap().as_deref(), Some("first note"));
        assert_eq!(Store::load(Some(temp.path())).notes, ["first note"]);
    }
}
