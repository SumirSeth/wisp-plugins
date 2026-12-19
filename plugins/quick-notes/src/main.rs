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
    self as api, Action, Card, DockView, HoverCard, HoverRow, Icon, IconFormat, IconImage,
    LauncherItem, LauncherItems, Menu, MenuItem, Message, Route, Section, Text, Tile, TileIndex,
    TileState,
    lifecycle::{Plugin, PluginEvent},
};

const ID: &str = "notes@wisp";
/// The note glyph used by the dock card, launcher rows and the Now tile.
const NOTE_ICON: u16 = 1;
/// The small chevron that marks the note shown on the dock in the hover list.
const MARK_ICON: u16 = 2;
const MAX_NOTES: usize = 500;
const MAX_NOTE: usize = 256;
const DATA_FILE: &str = "notes.txt";
/// How long "Confirm clear all" stays armed.
const CONFIRM: Duration = Duration::from_secs(5);
/// How long the card says "Copied" after a copy.
const COPY_FEEDBACK: Duration = Duration::from_millis(1_500);
/// Notes the hover card lists, leaving one row for the count.
const HOVER_NOTES: usize = api::MAX_HOVER_ROWS - 1;
/// Clipboard format 13, CF_UNICODETEXT.
const CF_UNICODETEXT: u32 = 13;

const COPY_SHOWN: u16 = 1;
const DELETE_SHOWN: u16 = 2;
const CLEAR_ALL: u16 = 3;
const TILE_COPY: u16 = 4;
/// Wheel input over the dock card. Kept stable across view revisions.
const SCROLL_NOTES: u16 = 5;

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
    write_message(
        &connection.register_icon(NOTE_ICON, note_icon()?)?,
        &mut pipe,
    )?;
    write_message(
        &connection.register_icon(MARK_ICON, mark_icon()?)?,
        &mut pipe,
    )?;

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

    let result = serve(&mut pipe, &mut connection, &requests, store, tick, unix_now);
    connection.close(tick());
    drop(requests);
    pipe.stop();
    let _ = input.join();
    result
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

fn serve(
    mut pipe: impl io::Write,
    connection: &mut Plugin,
    requests: &mpsc::Receiver<Message>,
    mut store: Store,
    tick: impl Fn() -> u64,
    unix: impl Fn() -> u64,
) -> Result<(), Failure> {
    let mut confirm = Confirm::default();
    let mut state = DockState::default();
    let mut published = Published::default();
    let mut results: Vec<LauncherAction> = Vec::new();
    // The host only marks a plugin ready after its first view, so publish the
    // dock and tile before waiting for input.
    publish(
        &mut pipe,
        connection,
        &mut published,
        &Ui {
            store: &store,
            confirm: &confirm,
            state: &state,
            now: Instant::now(),
            unix: unix(),
        },
    )?;
    save(&mut store);
    loop {
        let now = Instant::now();
        let now_unix = unix();
        if confirm.expire(now) | state.expire(now) {
            publish(
                &mut pipe,
                connection,
                &mut published,
                &Ui {
                    store: &store,
                    confirm: &confirm,
                    state: &state,
                    now,
                    unix: now_unix,
                },
            )?;
        }
        let deadline = [
            confirm.deadline(),
            state.deadline(),
            age_deadline(now, now_unix, &store),
        ]
        .into_iter()
        .flatten()
        .min();
        let message = match deadline {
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
                let now = Instant::now();
                let mut saved = false;
                let accepted = current
                    && match action {
                        COPY_SHOWN => match store.notes.get(state.shown) {
                            Some(note) => {
                                let copied = copy_to_clipboard(&note.text);
                                if copied {
                                    state.mark_copied(now);
                                }
                                copied
                            }
                            None => false,
                        },
                        DELETE_SHOWN => {
                            let deleted = delete_shown(&mut store, &mut state);
                            saved = deleted;
                            deleted
                        }
                        CLEAR_ALL => match confirm.click(now) {
                            Clear::Armed => true,
                            Clear::Taken => {
                                let cleared = store.clear();
                                if cleared {
                                    state.reset(store.notes.len());
                                }
                                saved = cleared;
                                cleared
                            }
                        },
                        _ => false,
                    };
                write_message(&connection.reply(tick(), id, accepted)?, &mut pipe)?;
                if saved {
                    save(&mut store);
                }
                publish(
                    &mut pipe,
                    connection,
                    &mut published,
                    &Ui {
                        store: &store,
                        confirm: &confirm,
                        state: &state,
                        now,
                        unix: unix(),
                    },
                )?;
            }
            PluginEvent::TileActivate {
                id,
                action,
                current,
                ..
            } => {
                let accepted = current
                    && action == TILE_COPY
                    && store
                        .latest()
                        .is_some_and(|note| copy_to_clipboard(&note.text));
                write_message(&connection.reply(tick(), id, accepted)?, &mut pipe)?;
            }
            PluginEvent::Scroll {
                id,
                action,
                notches,
                current,
                ..
            } => {
                let changed = current
                    && action == SCROLL_NOTES
                    && state.wheel(notches.get(), store.notes.len());
                write_message(&connection.reply(tick(), id, changed)?, &mut pipe)?;
                if changed {
                    publish(
                        &mut pipe,
                        connection,
                        &mut published,
                        &Ui {
                            store: &store,
                            confirm: &confirm,
                            state: &state,
                            now: Instant::now(),
                            unix: unix(),
                        },
                    )?;
                }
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
                        let added = store.add(text, unix());
                        if added {
                            state.newest();
                        }
                        (added, added)
                    }
                    Some(LauncherAction::Copy(text)) => (copy_to_clipboard(text), false),
                    Some(LauncherAction::Delete(text)) => {
                        let deleted = store.delete(text);
                        if deleted {
                            state.reset(store.notes.len());
                        }
                        (deleted, deleted)
                    }
                    None => (false, false),
                };
                write_message(&connection.reply(tick(), id, accepted)?, &mut pipe)?;
                if changed {
                    save(&mut store);
                    publish(
                        &mut pipe,
                        connection,
                        &mut published,
                        &Ui {
                            store: &store,
                            confirm: &confirm,
                            state: &state,
                            now: Instant::now(),
                            unix: unix(),
                        },
                    )?;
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

/// The last views written to the host, so a timer that changes nothing stays
/// quiet.
#[derive(Default)]
struct Published {
    view: Option<DockView>,
    tile: Option<Tile>,
}

/// Everything the dock and hover card read at one moment.
struct Ui<'a> {
    store: &'a Store,
    confirm: &'a Confirm,
    state: &'a DockState,
    now: Instant,
    unix: u64,
}

fn publish(
    pipe: &mut impl io::Write,
    connection: &mut Plugin,
    published: &mut Published,
    ui: &Ui<'_>,
) -> Result<(), Failure> {
    let view = dock_view(ui)?;
    if published.view.as_ref() != Some(&view) {
        write_message(
            &connection.section_view(Section::FIRST, Some(view.clone()))?,
            &mut *pipe,
        )?;
        published.view = Some(view);
    }
    let tile = tile(ui.store)?;
    if published.tile.as_ref() != Some(&tile) {
        write_message(
            &connection.tile_view(TileIndex::FIRST, Some(tile.clone()))?,
            &mut *pipe,
        )?;
        published.tile = Some(tile);
    }
    Ok(())
}

fn dock_view(ui: &Ui<'_>) -> Result<DockView, api::Error> {
    let has_notes = !ui.store.notes.is_empty();
    let mut menu = Menu::default();
    menu.push(menu_item("Copy", COPY_SHOWN, has_notes)?)?;
    menu.push(menu_item("Delete this note", DELETE_SHOWN, has_notes)?)?;
    menu.push(MenuItem::Separator)?;
    let clear = if ui.confirm.active(ui.now) {
        "Confirm clear all"
    } else {
        "Clear all"
    };
    menu.push(menu_item(clear, CLEAR_ALL, has_notes)?)?;
    let tooltip = match ui.store.notes.get(ui.state.shown) {
        Some(note) => Text::new(&clip(&note.text, api::MAX_TOOLTIP))?,
        None => Text::new("Quick Notes")?,
    };
    let mut view = DockView::card_only(tooltip, card(ui)?, menu);
    view.hover = Some(hover(ui)?);
    Ok(view)
}

fn card(ui: &Ui<'_>) -> Result<Card, api::Error> {
    let (title, subtitle, action, scroll) = match ui.store.notes.get(ui.state.shown) {
        Some(note) => (
            Text::new(&clip(&note.text, api::MAX_TITLE))?,
            Text::optional(&subtitle(ui, note)),
            Some(Action::Plugin(COPY_SHOWN)),
            Some(SCROLL_NOTES),
        ),
        None => (
            Text::new("No notes")?,
            Text::optional("Type note \u{2026} in the launcher"),
            None,
            None,
        ),
    };
    Ok(Card {
        title,
        subtitle,
        app: None,
        art: None,
        icon: Some(Icon::Custom(NOTE_ICON)),
        action,
        scroll,
    })
}

fn subtitle(ui: &Ui<'_>, note: &Note) -> String {
    if ui.state.copied(ui.now) {
        return "Copied".to_owned();
    }
    let position = format!("{} of {}", ui.state.shown + 1, ui.store.notes.len());
    match note.age(ui.unix) {
        Some(age) => format!("{age} \u{00b7} {position}"),
        None => position,
    }
}

fn hover(ui: &Ui<'_>) -> Result<HoverCard, api::Error> {
    let mut hover = HoverCard::new(Text::new("Quick Notes")?);
    let notes = &ui.store.notes;
    if notes.is_empty() {
        hover.push(HoverRow::Line {
            text: Text::new("No notes yet")?,
        })?;
        hover.push(HoverRow::Line {
            text: Text::new("Type note \u{2026} in the launcher")?,
        })?;
        return Ok(hover);
    }
    // A window that ends at the shown note keeps it visible after wheeling,
    // while a fresh card still starts at the newest note.
    let start = if notes.len() <= HOVER_NOTES {
        0
    } else {
        ui.state
            .shown
            .saturating_sub(HOVER_NOTES - 1)
            .min(notes.len() - HOVER_NOTES)
    };
    let end = (start + HOVER_NOTES).min(notes.len());
    for (index, note) in notes.iter().enumerate().take(end).skip(start) {
        let text = row_text(&note.text, note.age(ui.unix).as_deref(), api::MAX_LABEL);
        if index == ui.state.shown {
            hover.push(HoverRow::IconText {
                icon: Icon::CustomAccent(MARK_ICON),
                text: Text::new(&text)?,
            })?;
        } else {
            hover.push(HoverRow::Line {
                text: Text::new(&text)?,
            })?;
        }
    }
    let mut summary = format!(
        "{} note{}",
        notes.len(),
        if notes.len() == 1 { "" } else { "s" }
    );
    if ui.store.path.is_none() {
        summary.push_str(" \u{00b7} memory only");
    }
    hover.push(HoverRow::Line {
        text: Text::new(&summary)?,
    })?;
    Ok(hover)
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
    tile.icon = Some(Icon::Custom(NOTE_ICON));
    tile.state = match latest {
        Some(note) => TileState::Value(Text::new(&clip(&note.text, api::MAX_TILE_TEXT))?),
        None => TileState::Off,
    };
    tile.action = latest.map(|_| TILE_COPY);
    tile.enabled = latest.is_some();
    Ok(tile)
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

// --- Dock selection ---------------------------------------------------------

/// Which note the dock shows and whether its "Copied" note is still fresh.
#[derive(Default)]
struct DockState {
    shown: usize,
    copied_until: Option<Instant>,
}

impl DockState {
    /// Keeps the selection inside a list that just changed.
    fn reset(&mut self, len: usize) {
        self.shown = self.shown.min(len.saturating_sub(1));
        self.copied_until = None;
    }

    fn newest(&mut self) {
        self.shown = 0;
        self.copied_until = None;
    }

    /// Moves through the notes, newest at zero. A wheel notch down goes to an
    /// older note, a notch up to a newer one. Reports whether the shown note
    /// changed.
    fn wheel(&mut self, notches: i16, len: usize) -> bool {
        if len == 0 {
            return false;
        }
        let step = i32::from(notches);
        let next = if step < 0 {
            self.shown.saturating_add(step.unsigned_abs() as usize)
        } else {
            self.shown.saturating_sub(step as usize)
        }
        .min(len - 1);
        if next == self.shown {
            return false;
        }
        self.shown = next;
        self.copied_until = None;
        true
    }

    fn copied(&self, now: Instant) -> bool {
        self.copied_until.is_some_and(|until| now < until)
    }

    fn mark_copied(&mut self, now: Instant) {
        self.copied_until = Some(now + COPY_FEEDBACK);
    }

    fn deadline(&self) -> Option<Instant> {
        self.copied_until
    }

    /// Drops an expired "Copied", reporting whether the card changed.
    fn expire(&mut self, now: Instant) -> bool {
        if self.copied_until.is_some_and(|until| now >= until) {
            self.copied_until = None;
            true
        } else {
            false
        }
    }
}

fn delete_shown(store: &mut Store, state: &mut DockState) -> bool {
    let deleted = store.delete_at(state.shown);
    if deleted {
        state.reset(store.notes.len());
    }
    deleted
}

// --- Ages -------------------------------------------------------------------

/// "just now", "2 min ago", "3 h ago", "yesterday", then a date.
fn age_text(now: u64, created: u64) -> String {
    let age = now.saturating_sub(created);
    match age {
        0..=59 => "just now".to_owned(),
        60..=3_599 => format!("{} min ago", age / 60),
        3_600..=86_399 => format!("{} h ago", age / 3_600),
        86_400..=172_799 => "yesterday".to_owned(),
        _ => date_text(created, now),
    }
}

fn date_text(created: u64, now: u64) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let (year, month, day) = civil_date(created);
    let (this_year, _, _) = civil_date(now);
    let month = MONTHS[(month - 1) as usize];
    if year == this_year {
        format!("{month} {day}")
    } else {
        format!("{month} {day}, {year}")
    }
}

/// The UTC calendar date of a Unix time, as (year, month, day).
fn civil_date(seconds: u64) -> (i64, u32, u32) {
    let days = (seconds / 86_400) as i64;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (
        if month <= 2 { year + 1 } else { year },
        month as u32,
        day as u32,
    )
}

/// Seconds until any displayed age text would change, so the dock wakes once
/// at a boundary instead of polling.
fn next_age_change(now: u64, created: u64) -> Option<u64> {
    let age = now.saturating_sub(created);
    let next = match age {
        0..=59 => 60,
        60..=3_599 => (age / 60 + 1) * 60,
        3_600..=86_399 => (age / 3_600 + 1) * 3_600,
        86_400..=172_799 => 172_800,
        _ => return None,
    };
    Some((next - age).max(1))
}

fn age_deadline(now: Instant, unix: u64, store: &Store) -> Option<Instant> {
    store
        .notes
        .iter()
        .filter_map(|note| note.created)
        .filter_map(|created| next_age_change(unix, created))
        .min()
        .map(|seconds| now + Duration::from_secs(seconds))
}

/// The age goes first: the host clips long rows at the end, and the note
/// still reads when it loses its tail.
fn row_text(note: &str, age: Option<&str>, max: usize) -> String {
    let prefix = age.map_or_else(String::new, |age| format!("{age} \u{00b7} "));
    format!("{prefix}{}", clip(note, max.saturating_sub(prefix.len())))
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
    for note in store
        .notes
        .iter()
        .filter(|note| matches(&note.text, needle))
    {
        if items.len() >= api::MAX_LAUNCHER_ITEMS {
            break;
        }
        let note = note.text.as_str();
        let action = items.len() as u16 + 1;
        let mut item = LauncherItem::new(Text::new(&clip(note, api::MAX_LAUNCHER_TITLE))?, action);
        item.subtitle = Some(Text::new(if delete {
            "Delete note"
        } else {
            "Copy to clipboard"
        })?);
        item.icon = Some(Icon::Custom(NOTE_ICON));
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

/// One note and when it was saved. Notes from an older `notes.txt` have no time.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Note {
    text: String,
    created: Option<u64>,
}

impl Note {
    fn age(&self, now: u64) -> Option<String> {
        self.created.map(|created| age_text(now, created))
    }
}

/// The notes, newest first, and where they live. Without a data folder the
/// notes stay in memory for this run.
struct Store {
    notes: Vec<Note>,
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

    fn latest(&self) -> Option<&Note> {
        self.notes.first()
    }

    fn add(&mut self, text: &str, now: u64) -> bool {
        let text = clean_note(text);
        if text.is_empty() {
            return false;
        }
        // Saving the same thought again moves it to the front instead of
        // filling the list with duplicates.
        self.notes.retain(|existing| existing.text != text);
        self.notes.insert(
            0,
            Note {
                text,
                created: Some(now),
            },
        );
        self.notes.truncate(MAX_NOTES);
        self.dirty = true;
        true
    }

    fn delete_at(&mut self, index: usize) -> bool {
        if index >= self.notes.len() {
            return false;
        }
        self.notes.remove(index);
        self.dirty = true;
        true
    }

    fn delete(&mut self, text: &str) -> bool {
        let Some(index) = self.notes.iter().position(|note| note.text == text) else {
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

/// `created<TAB>note`, where the tab is impossible inside a note. A line
/// without a leading time is an older note and keeps its text.
fn encode_line(note: &Note) -> String {
    let mut line = String::with_capacity(note.text.len() + 12);
    if let Some(created) = note.created {
        line.push_str(&created.to_string());
        line.push('\t');
    }
    for ch in note.text.chars() {
        match ch {
            '\\' => line.push_str("\\\\"),
            '\n' => line.push_str("\\n"),
            '\r' => line.push_str("\\r"),
            _ => line.push(ch),
        }
    }
    line
}

fn decode_line(line: &str) -> Option<Note> {
    let (created, body) = match line.split_once('\t') {
        Some((stamp, body)) => match stamp.parse::<u64>() {
            Ok(created) => (Some(created), body),
            Err(_) => (None, line),
        },
        None => (None, line),
    };
    let text = decode_text(body)?;
    Some(Note { text, created })
}

fn decode_text(line: &str) -> Option<String> {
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

// --- Icons ------------------------------------------------------------------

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

/// A small right chevron that marks the note shown on the dock.
fn mark_icon() -> Result<IconImage, api::Error> {
    const SIDE: usize = 16;
    let mut mask = [0u8; SIDE * SIDE];
    for y in 0..SIDE {
        let distance = (y as i32 - 8).abs();
        if distance > 5 {
            continue;
        }
        let x = 7 + (5 - distance);
        for x in x..=(x + 1) {
            mask[y * SIDE + x as usize] = 255;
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

    fn texts(store: &Store) -> Vec<&str> {
        store.notes.iter().map(|note| note.text.as_str()).collect()
    }

    fn ui<'a>(store: &'a Store, confirm: &'a Confirm, state: &'a DockState) -> Ui<'a> {
        Ui {
            store,
            confirm,
            state,
            now: Instant::now(),
            unix: 1_000,
        }
    }

    #[test]
    fn storage_round_trips_notes_times_and_escapes() {
        let temp = TempDir::new();
        let mut store = Store::load(Some(temp.path()));
        assert!(store.add("buy milk", 100));
        assert!(store.add("path C:\\temp", 200));
        assert!(store.add("  spaced  ", 300));
        store.save().unwrap();

        let loaded = Store::load(Some(temp.path()));
        assert_eq!(texts(&loaded), ["spaced", "path C:\\temp", "buy milk"]);
        assert_eq!(
            loaded
                .notes
                .iter()
                .map(|note| note.created)
                .collect::<Vec<_>>(),
            [Some(300), Some(200), Some(100)]
        );
    }

    #[test]
    fn old_lines_without_a_time_still_load() {
        let temp = TempDir::new();
        let file = temp.path().join(DATA_FILE);
        fs::write(&file, "alpha\nbeta\ngamma\n").unwrap();

        let mut store = Store::load(Some(temp.path()));
        assert_eq!(texts(&store), ["alpha", "beta", "gamma"]);
        assert!(store.notes.iter().all(|note| note.created.is_none()));

        // Nothing changed, so nothing is rewritten.
        store.save().unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "alpha\nbeta\ngamma\n");

        // A new note joins the old ones, which keep their plain lines.
        store.add("fresh", 42);
        store.save().unwrap();
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "42\tfresh\nalpha\nbeta\ngamma\n"
        );
    }

    #[test]
    fn save_replaces_atomically_and_only_when_dirty() {
        let temp = TempDir::new();
        let file = temp.path().join(DATA_FILE);
        let mut store = Store::load(Some(temp.path()));
        store.add("first", 7);
        store.save().unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "7\tfirst\n");
        assert!(!temp.path().join("notes.tmp").exists());

        store.add("second", 8);
        store.save().unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "8\tsecond\n7\tfirst\n");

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
        assert_eq!(texts(&store), ["alpha", "gamma"]);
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
        assert!(store.add("only here", 5));
        store.save().unwrap();
        assert!(store.path.is_none());
        assert_eq!(texts(&store), ["only here"]);
    }

    #[test]
    fn count_and_byte_limits_hold() {
        let mut store = Store::load(None);
        for index in 0..=MAX_NOTES {
            assert!(store.add(&format!("note {index}"), index as u64));
        }
        assert_eq!(store.notes.len(), MAX_NOTES);
        assert_eq!(store.notes[0].text, format!("note {MAX_NOTES}"));
        assert_eq!(store.notes[MAX_NOTES - 1].text, "note 1");

        // 200 two-byte characters are 400 bytes; the cut lands on a boundary.
        let wide = "\u{e9}".repeat(200);
        assert!(store.add(&wide, 1));
        let note = store.latest().unwrap();
        assert_eq!(note.text.len(), MAX_NOTE);
        assert_eq!(note.text.chars().count(), MAX_NOTE / 2);

        // One byte over drops the last character instead of splitting it.
        let edge = format!("{}\u{e9}", "a".repeat(MAX_NOTE - 1));
        assert!(store.add(&edge, 2));
        let note = store.latest().unwrap();
        assert_eq!(note.text.len(), MAX_NOTE - 1);
        assert!(note.text.bytes().all(|byte| byte == b'a'));
    }

    #[test]
    fn repeated_notes_move_to_the_front_with_a_new_time() {
        let mut store = Store::load(None);
        store.add("one", 1);
        store.add("two", 2);
        store.add("one", 3);
        assert_eq!(texts(&store), ["one", "two"]);
        assert_eq!(store.notes[0].created, Some(3));
        assert_eq!(store.notes[1].created, Some(2));
    }

    #[test]
    fn wheel_moves_through_the_notes_and_stops_at_both_ends() {
        let mut state = DockState::default();
        assert!(!state.wheel(-1, 0));
        assert_eq!(state.shown, 0);

        assert!(state.wheel(-1, 5));
        assert_eq!(state.shown, 1);
        assert!(state.wheel(-3, 5));
        assert_eq!(state.shown, 4);
        assert!(!state.wheel(-1, 5));
        assert_eq!(state.shown, 4);
        assert!(state.wheel(2, 5));
        assert_eq!(state.shown, 2);
        assert!(state.wheel(10, 5));
        assert_eq!(state.shown, 0);
        assert!(!state.wheel(1, 5));
        assert_eq!(state.shown, 0);

        // A shorter list pulls the selection back in.
        state.wheel(-1, 5);
        state.reset(1);
        assert_eq!(state.shown, 0);
    }

    #[test]
    fn copy_feedback_lasts_one_and_a_half_seconds() {
        let start = Instant::now();
        let mut state = DockState::default();
        assert!(!state.copied(start));
        state.mark_copied(start);
        assert!(state.copied(start));
        assert!(state.copied(start + Duration::from_millis(1_499)));
        assert!(!state.copied(start + COPY_FEEDBACK));
        assert_eq!(state.deadline(), Some(start + COPY_FEEDBACK));
        assert!(!state.expire(start + Duration::from_millis(1_499)));
        assert!(state.expire(start + COPY_FEEDBACK));
        assert!(state.deadline().is_none());

        // Moving to another note drops the stale feedback immediately.
        state.mark_copied(start);
        assert!(state.wheel(-1, 3));
        assert!(!state.copied(start));
    }

    #[test]
    fn ages_read_naturally_and_refresh_at_their_boundaries() {
        let now = 1_700_000_000;
        assert_eq!(age_text(now, now), "just now");
        assert_eq!(age_text(now + 59, now), "just now");
        assert_eq!(age_text(now + 120, now), "2 min ago");
        assert_eq!(age_text(now + 3 * 3_600, now), "3 h ago");
        assert_eq!(age_text(now + 25 * 3_600, now), "yesterday");
        assert_eq!(next_age_change(now, now), Some(60));
        assert_eq!(next_age_change(now + 120, now), Some(60));
        assert_eq!(next_age_change(now + 3_600, now), Some(3_600));
        assert_eq!(next_age_change(now + 86_400, now), Some(86_400));
        assert_eq!(next_age_change(now + 3 * 86_400, now), None);
    }

    #[test]
    fn dates_use_the_month_name_and_a_year_only_when_it_differs() {
        // 1970-01-01, then 1970-03-01 (day 59), then a date in 1971.
        assert_eq!(date_text(0, 3 * 86_400), "Jan 1");
        assert_eq!(date_text(59 * 86_400, 60 * 86_400), "Mar 1");
        assert_eq!(date_text(0, 400 * 86_400), "Jan 1, 1970");
        assert_eq!(age_text(3 * 86_400, 0), "Jan 1");
    }

    #[test]
    fn query_rows_cover_empty_add_and_matches() {
        let mut store = Store::load(None);
        store.add("buy milk", 1);
        store.add("call dentist", 2);
        store.add("milk tea", 3);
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
        store.add("buy milk", 1);
        store.add("milk tea", 2);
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
        assert_eq!(texts(&store), ["buy milk"]);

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
    fn dock_card_hover_menu_and_tile_follow_the_shown_note() {
        let temp = TempDir::new();
        let mut store = Store::load(Some(temp.path()));
        let confirm = Confirm::default();
        let mut state = DockState::default();

        let empty = dock_view(&ui(&store, &confirm, &state)).unwrap();
        let card = empty.card.as_ref().unwrap();
        assert_eq!(card.title.as_str(), "No notes");
        assert_eq!(
            card.subtitle.as_ref().unwrap().as_str(),
            "Type note \u{2026} in the launcher"
        );
        assert!(card.action.is_none());
        assert!(card.scroll.is_none());
        assert!(empty.menu.iter().all(|item| match item {
            MenuItem::Item { disabled, .. } => *disabled,
            MenuItem::Separator => true,
        }));
        let rows: Vec<_> = empty.hover.as_ref().unwrap().rows().collect();
        assert!(matches!(rows[0], HoverRow::Line { text } if text.as_str() == "No notes yet"));
        assert!(matches!(tile(&store).unwrap().state, TileState::Off));
        assert!(tile(&store).unwrap().action.is_none());

        store.add("remember this", 950);
        store.add("and this", 990);
        state.wheel(-1, store.notes.len());
        let view = dock_view(&ui(&store, &confirm, &state)).unwrap();
        let card = view.card.as_ref().unwrap();
        assert_eq!(card.title.as_str(), "remember this");
        assert_eq!(
            card.subtitle.as_ref().unwrap().as_str(),
            "just now \u{00b7} 2 of 2"
        );
        assert_eq!(card.action, Some(Action::Plugin(COPY_SHOWN)));
        assert_eq!(card.scroll, Some(SCROLL_NOTES));
        let rows: Vec<_> = view.hover.as_ref().unwrap().rows().collect();
        assert!(
            matches!(rows[0], HoverRow::Line { text } if text.as_str() == "just now \u{00b7} and this")
        );
        assert!(matches!(
            rows[1],
            HoverRow::IconText { icon: Icon::CustomAccent(MARK_ICON), text }
                if text.as_str() == "just now \u{00b7} remember this"
        ));
        assert!(matches!(rows[2], HoverRow::Line { text } if text.as_str() == "2 notes"));
        let menu: Vec<_> = view.menu.iter().collect();
        assert!(matches!(
            menu[0],
            MenuItem::Item { label, disabled: false, .. } if label.as_str() == "Copy"
        ));
        assert!(matches!(
            menu[1],
            MenuItem::Item { label, disabled: false, .. } if label.as_str() == "Delete this note"
        ));
        assert!(matches!(menu[2], MenuItem::Separator));
        assert!(matches!(
            menu[3],
            MenuItem::Item { label, disabled: false, .. } if label.as_str() == "Clear all"
        ));

        let mut confirm = Confirm::default();
        confirm.click(Instant::now());
        let view = dock_view(&ui(&store, &confirm, &state)).unwrap();
        let menu: Vec<_> = view.menu.iter().collect();
        assert!(matches!(
            menu[3],
            MenuItem::Item { label, .. } if label.as_str() == "Confirm clear all"
        ));

        let tile = tile(&store).unwrap();
        assert!(matches!(tile.state, TileState::Value(text) if text.as_str() == "and this"));
        assert_eq!(tile.action, Some(TILE_COPY));
    }

    #[test]
    fn the_shown_note_is_the_one_the_menu_deletes() {
        let mut store = Store::load(None);
        store.add("first", 1);
        store.add("second", 2);
        store.add("third", 3);
        let mut state = DockState::default();
        assert!(state.wheel(-1, store.notes.len()));
        assert_eq!(store.notes[state.shown].text, "second");

        assert!(delete_shown(&mut store, &mut state));
        assert_eq!(texts(&store), ["third", "first"]);
        assert_eq!(state.shown, 1);
        assert_eq!(store.notes[state.shown].text, "first");

        assert!(delete_shown(&mut store, &mut state));
        assert_eq!(texts(&store), ["third"]);
        assert_eq!(state.shown, 0);

        assert!(delete_shown(&mut store, &mut state));
        assert!(store.notes.is_empty());
        assert!(!delete_shown(&mut store, &mut state));
    }

    #[test]
    fn memory_only_storage_says_so() {
        let mut store = Store::load(None);
        store.add("only here", 1);
        let view = dock_view(&ui(&store, &Confirm::default(), &DockState::default())).unwrap();
        let rows: Vec<_> = view.hover.as_ref().unwrap().rows().collect();
        assert!(matches!(
            rows.last(),
            Some(HoverRow::Line { text }) if text.as_str() == "1 note \u{00b7} memory only"
        ));
    }

    #[test]
    fn icons_are_square_masks() {
        for icon in [note_icon().unwrap(), mark_icon().unwrap()] {
            assert_eq!(icon.side(), 16);
            assert_eq!(icon.format(), IconFormat::Mask);
        }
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
            || 1_000,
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
        let loaded = Store::load(Some(temp.path()));
        assert_eq!(texts(&loaded), ["first note"]);
        assert_eq!(loaded.notes[0].created, Some(1_000));
    }
}
