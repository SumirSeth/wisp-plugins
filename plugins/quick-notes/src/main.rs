use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::Win32::{
    Foundation::{GlobalFree, HANDLE},
    Storage::FileSystem::{MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW},
    System::{
        DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData},
        Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock},
    },
    UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, HWND_MESSAGE},
};
use windows::core::{PCWSTR, w};
use wisp_plugin_api::{
    self as api, Action, ActionIcon, Badge, Button, Card, DockView, HoverCard, HoverRow, Icon,
    IconFormat, IconImage, ItemAction, LauncherItem, LauncherItems, Menu, MenuItem, Message, Route,
    Section, SettingValue, Swipe, SwipeKind, Text, Then, Tile, TileIndex, TileState,
    lifecycle::{Plugin, PluginEvent},
};

const ID: &str = "notes@wisp";
/// The note glyph used by the dock button, launcher rows and the Now tile.
const NOTE_ICON: u16 = 1;
const MAX_NOTES: usize = 500;
const MAX_NOTE: usize = 256;
// Every note byte can be escaped, followed by room for a timestamp and CRLF.
const MAX_DATA: usize = MAX_NOTES * (2 * MAX_NOTE + 24);
const DATA_FILE: &str = "notes.txt";
/// How long "Confirm clear all" stays armed.
const CONFIRM: Duration = Duration::from_secs(5);
/// The longest wait between age checks, in seconds.
const AGE_RECHECK: u64 = 60;
/// Notes the hover card lists, leaving one row for the footer.
const HOVER_NOTES: usize = api::MAX_HOVER_ROWS - 1;
/// Clipboard format 13, CF_UNICODETEXT.
const CF_UNICODETEXT: u32 = 13;

const COPY_LATEST: u16 = 1;
const DELETE_LATEST: u16 = 2;
const CLEAR_ALL: u16 = 3;
const TILE_COPY: u16 = 4;
/// Swipe toward newer notes, then older ones.
const NEWER: u16 = 5;
const OLDER: u16 = 6;

type Failure = Box<dyn std::error::Error>;

/// The dock's shape, from the `dock` setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DockMode {
    Icon,
    Note,
}

/// User settings, applied as snapshots from Wisp.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Options {
    dock: DockMode,
    badge: bool,
    ages: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            dock: DockMode::Icon,
            badge: true,
            ages: true,
        }
    }
}

impl Options {
    /// Applies a full snapshot, reporting whether anything changed.
    fn apply(&mut self, settings: &api::Settings) -> bool {
        let before = *self;
        for (key, value) in settings.iter() {
            match (key, value) {
                ("dock", SettingValue::Text(choice)) => {
                    self.dock = if choice.as_str() == "note" {
                        DockMode::Note
                    } else {
                        DockMode::Icon
                    };
                }
                ("badge", SettingValue::Toggle(on)) => self.badge = *on,
                ("ages", SettingValue::Toggle(on)) => self.ages = *on,
                _ => {}
            }
        }
        *self != before
    }
}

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
    run(wisp_plugin_pipe::Pipe::open(&name)?, data)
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

fn run(
    mut pipe: wisp_plugin_pipe::Pipe,
    data: Option<PathBuf>,
) -> Result<(), Box<dyn std::error::Error>> {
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

    // Notes load once. The host keeps this folder across disable and update.
    let store = Store::load(data);
    let (send, requests) = mpsc::sync_channel(1);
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
    let mut options = Options::default();
    let mut browse = Browse::default();
    let mut published = Published::default();
    let mut results: Vec<LauncherAction> = Vec::new();
    // The note being edited in the launcher, by its text before the edit.
    let mut editing: Option<String> = None;
    // The host only marks a plugin ready after its first view, so publish the
    // dock and tile before waiting for input.
    publish(
        &mut pipe,
        connection,
        &mut published,
        &Ui {
            store: &store,
            confirm: &confirm,
            options,
            browse,
            now: Instant::now(),
            unix: unix(),
        },
    )?;
    save(&mut store);
    // A deadline that passed: the views may have changed with the clock.
    let mut woke = false;
    loop {
        let now = Instant::now();
        let now_unix = unix();
        let age_due = std::mem::take(&mut woke);
        if confirm.expire(now) || age_due {
            publish(
                &mut pipe,
                connection,
                &mut published,
                &Ui {
                    store: &store,
                    confirm: &confirm,
                    options,
                    browse,
                    now,
                    unix: now_unix,
                },
            )?;
        }
        let deadline = [
            confirm.deadline(),
            age_deadline(now, now_unix, &store, options, browse),
        ]
        .into_iter()
        .flatten()
        .min();
        let message = match deadline {
            Some(until) => {
                match requests.recv_timeout(until.saturating_duration_since(Instant::now())) {
                    Ok(message) => message,
                    Err(RecvTimeoutError::Timeout) => {
                        woke = true;
                        continue;
                    }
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
                        COPY_LATEST => store
                            .latest()
                            .is_some_and(|note| copy_to_clipboard(&note.text)),
                        NEWER => browse.newer(),
                        OLDER => browse.older(store.notes.len()),
                        other => {
                            let (accepted, changed) =
                                menu_click(other, &mut store, &mut confirm, now);
                            saved = changed;
                            if changed {
                                browse.clamp(store.notes.len());
                            }
                            accepted
                        }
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
                        options,
                        browse,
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
            PluginEvent::Shortcut { id, .. } => {
                write_message(&connection.shortcut_reply(tick(), id)?, &mut pipe)?;
            }
            // No dock part scrolls, so a wheel event has nothing to do.
            PluginEvent::ClockActivate { id, .. }
            | PluginEvent::NotificationActivate { id, .. }
            | PluginEvent::Scroll { id, .. } => {
                write_message(&connection.reply(tick(), id, false)?, &mut pipe)?;
            }
            PluginEvent::Query { id, text } => {
                // Clearing the text, or opening note mode afresh, ends an edit.
                if text.as_str().trim().is_empty() {
                    editing = None;
                }
                let items =
                    launcher_items(&store, text.as_str(), editing.as_deref(), &mut results)?;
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
                            browse = Browse::default();
                        }
                        (added, added)
                    }
                    Some(LauncherAction::Copy(text)) => (copy_to_clipboard(text), false),
                    Some(LauncherAction::Delete(text)) => {
                        let deleted = store.delete(text);
                        if deleted {
                            browse.clamp(store.notes.len());
                        }
                        if editing.as_deref() == Some(text.as_str()) {
                            editing = None;
                        }
                        (deleted, deleted)
                    }
                    Some(LauncherAction::Edit(text)) => {
                        editing = Some(text.clone());
                        (true, false)
                    }
                    Some(LauncherAction::Save { old, new }) => {
                        editing = None;
                        let saved = store.replace(old, new);
                        if saved {
                            browse.clamp(store.notes.len());
                        }
                        (saved, saved)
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
                            options,
                            browse,
                            now: Instant::now(),
                            unix: unix(),
                        },
                    )?;
                }
            }
            PluginEvent::Settings(settings) => {
                if options.apply(&settings) {
                    publish(
                        &mut pipe,
                        connection,
                        &mut published,
                        &Ui {
                            store: &store,
                            confirm: &confirm,
                            options,
                            browse,
                            now: Instant::now(),
                            unix: unix(),
                        },
                    )?;
                }
            }
            PluginEvent::Environment(_) => {}
            PluginEvent::Initialize(_) => return Err("Unexpected Wisp plugin handshake".into()),
        }
    }
    save(&mut store);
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

/// Where the dock card is browsing: 0 is the latest note.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Browse(usize);

impl Browse {
    /// Keeps the position on a note after the list shrinks or empties.
    fn clamp(&mut self, notes: usize) {
        self.0 = self.0.min(notes.saturating_sub(1));
    }

    /// The note at the position, if the list reaches it.
    fn note(self, store: &Store) -> Option<&Note> {
        store.notes.get(self.0)
    }

    /// Steps toward newer notes, reporting whether it moved.
    fn newer(&mut self) -> bool {
        let moved = self.0 > 0;
        self.0 = self.0.saturating_sub(1);
        moved
    }

    /// Steps toward older notes, reporting whether it moved.
    fn older(&mut self, notes: usize) -> bool {
        let moved = self.0 + 1 < notes;
        if moved {
            self.0 += 1;
        }
        moved
    }

    /// The swipe the card offers, only for the directions that have a note.
    fn swipe(self, notes: usize) -> Option<Swipe> {
        let previous = (self.0 > 0).then_some(NEWER);
        let next = (self.0 + 1 < notes).then_some(OLDER);
        (previous.is_some() || next.is_some()).then_some(Swipe {
            previous,
            next,
            kind: SwipeKind::Items,
        })
    }
}

/// Everything the dock and hover card read at one moment.
struct Ui<'a> {
    store: &'a Store,
    confirm: &'a Confirm,
    options: Options,
    browse: Browse,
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
    let count = ui.store.notes.len();
    let has_notes = count > 0;
    let mut menu = Menu::default();
    menu.push(menu_item("Copy latest", COPY_LATEST, has_notes)?)?;
    menu.push(menu_item("Delete latest", DELETE_LATEST, has_notes)?)?;
    menu.push(MenuItem::Separator)?;
    let clear = if ui.confirm.active(ui.now) {
        "Confirm clear all"
    } else {
        "Clear all"
    };
    menu.push(menu_item(clear, CLEAR_ALL, has_notes)?)?;
    let hover = Some(hover(ui)?);
    if ui.options.dock == DockMode::Note {
        let mut view = DockView::card_only(Text::new("Quick Notes")?, note_card(ui)?, menu);
        view.hover = hover;
        return Ok(view);
    }
    let mut buttons = api::Buttons::default();
    buttons.push(Button {
        icon: Icon::Custom(NOTE_ICON),
        action: Some(Action::OpenLauncher),
        scroll: None,
        badge: (ui.options.badge && has_notes)
            .then(|| Badge::Count(u16::try_from(count).unwrap_or(u16::MAX))),
        graph: None,
    })?;
    let mut view = DockView::new(Text::new("Quick Notes")?, buttons, menu)?;
    view.hover = hover;
    Ok(view)
}

/// The browsed note as a text-only card, or an invitation when there is none.
fn note_card(ui: &Ui<'_>) -> Result<Card, api::Error> {
    let (title, subtitle) = match ui.browse.note(ui.store) {
        Some(note) => (
            clip(&note.text, api::MAX_TITLE),
            note.age(ui.unix).unwrap_or_default(),
        ),
        None => ("No notes".to_owned(), "Click to add one".to_owned()),
    };
    Ok(Card {
        title: Text::new(&title)?,
        subtitle: Text::optional(&subtitle),
        app: None,
        art: None,
        icon: None,
        action: Some(Action::OpenLauncher),
        scroll: None,
        swipe: ui.browse.swipe(ui.store.notes.len()),
        graph: None,
        layout: api::CardLayout::Full,
        indicator: false,
    })
}

fn hover(ui: &Ui<'_>) -> Result<HoverCard, api::Error> {
    let mut hover = HoverCard::new(Text::new("Quick Notes")?);
    let notes = &ui.store.notes;
    if notes.is_empty() {
        hover.push(HoverRow::Line {
            text: Text::new("No notes yet")?,
        })?;
        hover.push(HoverRow::Line {
            text: Text::new("Click to add one")?,
        })?;
        return Ok(hover);
    }
    // Newest first, as the store keeps them.
    let end = HOVER_NOTES.min(notes.len());
    for note in &notes[..end] {
        let label = Text::new(&clip(&note.text, api::MAX_LABEL))?;
        if ui.options.ages {
            let age = note.age(ui.unix).unwrap_or_default();
            hover.push(HoverRow::Text {
                label,
                value: Text::new(if age.is_empty() { "\u{2014}" } else { &age })?,
            })?;
        } else {
            hover.push(HoverRow::Line { text: label })?;
        }
    }
    let more = notes.len() - end;
    let mut footer = Vec::new();
    if more > 0 {
        footer.push(format!("{more} more"));
    }
    if ui.store.path.is_none() {
        footer.push("memory only".to_owned());
    }
    if !footer.is_empty() {
        hover.push(HoverRow::Line {
            text: Text::new(&footer.join(" \u{00b7} "))?,
        })?;
    }
    Ok(hover)
}

/// Applies a dock menu click, returning whether the host should accept it and
/// whether the notes changed.
fn menu_click(action: u16, store: &mut Store, confirm: &mut Confirm, now: Instant) -> (bool, bool) {
    match action {
        DELETE_LATEST => {
            let deleted = store.delete_at(0);
            (deleted, deleted)
        }
        CLEAR_ALL => match confirm.click(now) {
            Clear::Armed => (true, false),
            Clear::Taken => {
                let cleared = store.clear();
                (cleared, cleared)
            }
        },
        _ => (false, false),
    }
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
        // EmptyClipboard needs a window owner before SetClipboardData can
        // transfer ownership of the buffer. This window never becomes visible.
        let Ok(window) = CreateWindowExW(
            Default::default(),
            w!("STATIC"),
            PCWSTR::null(),
            Default::default(),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            None,
            None,
        ) else {
            return false;
        };
        let copied = if OpenClipboard(Some(window)).is_ok() {
            let copied = copy_locked(&wide, bytes);
            let _ = CloseClipboard();
            copied
        } else {
            false
        };
        let _ = DestroyWindow(window);
        copied
    }
}

/// Caller opens and closes the clipboard.
unsafe fn copy_locked(wide: &[u16], bytes: usize) -> bool {
    unsafe {
        let Ok(handle) = GlobalAlloc(GMEM_MOVEABLE, bytes) else {
            return false;
        };
        let memory = GlobalLock(handle);
        if memory.is_null() {
            let _ = GlobalFree(Some(handle));
            return false;
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr().cast::<u8>(), memory.cast::<u8>(), bytes);
        let _ = GlobalUnlock(handle);
        if EmptyClipboard().is_ok()
            && SetClipboardData(CF_UNICODETEXT, Some(HANDLE(handle.0))).is_ok()
        {
            true
        } else {
            let _ = GlobalFree(Some(handle));
            false
        }
    }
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

fn age_deadline(
    now: Instant,
    unix: u64,
    store: &Store,
    options: Options,
    browse: Browse,
) -> Option<Instant> {
    let card = (options.dock == DockMode::Note)
        .then(|| browse.note(store))
        .flatten();
    store
        .notes
        .iter()
        .take(if options.ages { HOVER_NOTES } else { 0 })
        .chain(card)
        .filter_map(|note| note.created)
        .filter_map(|created| next_age_change(unix, created))
        .min()
        // Recheck the wall clock after sleep or an adjustment.
        .map(|seconds| now + Duration::from_secs(seconds.min(AGE_RECHECK)))
}

// --- Launcher ---------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
enum LauncherAction {
    Add(String),
    Copy(String),
    Delete(String),
    /// Puts the note in the launcher to edit; Save replaces it.
    Edit(String),
    Save {
        old: String,
        new: String,
    },
}

/// Records an action and returns the ID the launcher sends back for it.
fn action_id(results: &mut Vec<LauncherAction>, action: LauncherAction) -> u16 {
    results.push(action);
    results.len() as u16
}

/// The launcher rows for `text`. While a note is being edited, its changed
/// text is saved over it or added as a new note; otherwise text adds a note
/// and matching notes follow. Tab on a note offers Edit and Delete.
fn launcher_items(
    store: &Store,
    text: &str,
    editing: Option<&str>,
    results: &mut Vec<LauncherAction>,
) -> Result<LauncherItems, api::Error> {
    results.clear();
    let mut items = LauncherItems::default();
    let text = text.trim();
    let editing = editing.filter(|old| store.notes.iter().any(|note| note.text == *old));
    if let (Some(old), false) = (editing, text.is_empty()) {
        let save = action_id(
            results,
            LauncherAction::Save {
                old: old.to_owned(),
                new: text.to_owned(),
            },
        );
        let mut item = LauncherItem::new(Text::new("Save changes")?, save);
        item.subtitle = Text::optional(&clip(text, api::MAX_LAUNCHER_SUBTITLE));
        item.icon = Some(Icon::Note);
        items.push(item)?;
        let add = action_id(results, LauncherAction::Add(text.to_owned()));
        let mut item = LauncherItem::new(Text::new("Add as new note")?, add);
        item.icon = Some(Icon::Note);
        items.push(item)?;
        return Ok(items);
    }
    if !text.is_empty() {
        let add = action_id(results, LauncherAction::Add(text.to_owned()));
        let mut item = LauncherItem::new(Text::new("Add note")?, add);
        item.subtitle = Text::optional(&clip(text, api::MAX_LAUNCHER_SUBTITLE));
        item.icon = Some(Icon::Note);
        items.push(item)?;
    }
    for note in store.notes.iter().filter(|note| matches(&note.text, text)) {
        if items.len() >= api::MAX_LAUNCHER_ITEMS {
            break;
        }
        let note = note.text.as_str();
        let copy = action_id(results, LauncherAction::Copy(note.to_owned()));
        let mut item = LauncherItem::new(Text::new(&clip(note, api::MAX_LAUNCHER_TITLE))?, copy);
        item.subtitle = Some(Text::new("Copy to clipboard")?);
        item.icon = Some(Icon::Custom(NOTE_ICON));
        let edit = action_id(results, LauncherAction::Edit(note.to_owned()));
        item.more.push(ItemAction {
            label: Text::new("Edit")?,
            action: edit,
            then: Then::Fill,
            icon: ActionIcon::Edit,
        })?;
        let delete = action_id(results, LauncherAction::Delete(note.to_owned()));
        item.more.push(ItemAction {
            label: Text::new("Delete")?,
            action: delete,
            then: Then::Stay,
            icon: ActionIcon::Delete,
        })?;
        item.fill = Some(api::QueryText::new(note)?);
        items.push(item)?;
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
        if let Err(error) = fs::create_dir_all(&directory) {
            eprintln!("quick notes: could not open data folder: {error}");
            return store;
        }
        let path = directory.join(DATA_FILE);
        let mut broken = false;
        let mut over_limit = false;
        let mut bytes = Vec::new();
        match File::open(&path)
            .and_then(|file| file.take((MAX_DATA + 1) as u64).read_to_end(&mut bytes))
        {
            Ok(_) => {
                let mut complete = bytes.as_slice();
                if bytes.len() > MAX_DATA {
                    broken = true;
                    let end = bytes[..MAX_DATA].iter().rposition(|&byte| byte == b'\n');
                    complete = &bytes[..end.map_or(0, |end| end + 1)];
                }
                for line in complete.split(|&byte| byte == b'\n') {
                    let Ok(line) = std::str::from_utf8(line) else {
                        broken = true;
                        continue;
                    };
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
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                eprintln!("quick notes: could not read notes: {error}");
                return store;
            }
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

    /// Replaces a note's text in place, keeping its time and position. A
    /// copy of the new text elsewhere is dropped, as `add` does.
    fn replace(&mut self, old: &str, new: &str) -> bool {
        let new = clean_note(new);
        let Some(index) = self.notes.iter().position(|note| note.text == old) else {
            return false;
        };
        if new.is_empty() || new == old {
            return false;
        }
        self.notes[index].text = new.clone();
        let mut at = 0;
        self.notes.retain(|note| {
            let keep = at == index || note.text != new;
            at += 1;
            keep
        });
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
    let clean: String = text
        .trim()
        .chars()
        .filter(|ch| !ch.is_control())
        .map(|ch| {
            if matches!(ch, '\u{2028}' | '\u{2029}') {
                ' '
            } else {
                ch
            }
        })
        .collect();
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
        .then(|| note.replace(['\u{2028}', '\u{2029}'], " "))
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
    let from = wide(from);
    let to = wide(to);
    unsafe {
        MoveFileExW(
            PCWSTR(from.as_ptr()),
            PCWSTR(to.as_ptr()),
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
    // Drawn on a 16-unit grid at the largest size the host takes, with 4x4
    // samples a pixel, so it stays sharp when the host scales it down.
    const SIDE: usize = api::MAX_ICON_SIDE;
    const SAMPLES: usize = 4;
    let inside = |x: f32, y: f32| {
        // A page with softly rounded corners.
        let (left, top, right, bottom, radius) = (3.0, 2.0, 13.0, 14.0, 1.25);
        let cx = x.clamp(left + radius, right - radius);
        let cy = y.clamp(top + radius, bottom - radius);
        let page = (left..right).contains(&x)
            && (top..bottom).contains(&y)
            && (x - cx).powi(2) + (y - cy).powi(2) <= radius * radius;
        // A folded bottom-right corner.
        let fold = x + y > 22.5;
        // Two quiet ruled lines cut out of the page.
        let rule =
            (5.0..11.0).contains(&x) && ((6.0..7.0).contains(&y) || (9.0..10.0).contains(&y));
        page && !fold && !rule
    };
    let mut mask = [0u8; SIDE * SIDE];
    let unit = 16.0 / SIDE as f32;
    for y in 0..SIDE {
        for x in 0..SIDE {
            let mut hits = 0;
            for sy in 0..SAMPLES {
                for sx in 0..SAMPLES {
                    let px = (x as f32 + (sx as f32 + 0.5) / SAMPLES as f32) * unit;
                    let py = (y as f32 + (sy as f32 + 0.5) / SAMPLES as f32) * unit;
                    hits += usize::from(inside(px, py));
                }
            }
            mask[y * SIDE + x] = (hits * 255 / (SAMPLES * SAMPLES)) as u8;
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

    fn ui<'a>(store: &'a Store, confirm: &'a Confirm) -> Ui<'a> {
        ui_with(store, confirm, Options::default())
    }

    fn ui_with<'a>(store: &'a Store, confirm: &'a Confirm, options: Options) -> Ui<'a> {
        Ui {
            store,
            confirm,
            options,
            browse: Browse::default(),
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
    fn damaged_or_oversized_data_recovers_only_complete_valid_lines() {
        let temp = TempDir::new();
        let file = temp.path().join(DATA_FILE);
        let mut original = b"first\n\xff\nsecond\n".to_vec();
        original.resize(MAX_DATA + 1, b'x');
        fs::write(&file, &original).unwrap();
        let mut store = Store::load(Some(temp.path()));
        assert_eq!(texts(&store), ["first", "second"]);
        store.save().unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"first\nsecond\n");
        let backup = fs::read_dir(temp.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path != &file)
            .unwrap();
        assert_eq!(fs::read(backup).unwrap(), original);
    }

    #[test]
    fn unicode_line_breaks_do_not_reach_the_protocol() {
        assert_eq!(clean_note("one\u{2028}two"), "one two");
        let note = decode_line("old\u{2029}note").unwrap();
        assert_eq!(note.text, "old note");
        assert!(Text::<{ api::MAX_LABEL }>::new(&note.text).is_ok());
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

        let items = launcher_items(&store, "milk", None, &mut results).unwrap();
        let rows: Vec<_> = items.iter().collect();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].title.as_str(), "Add note");
        assert_eq!(rows[0].subtitle.as_ref().unwrap().as_str(), "milk");
        assert!(rows[0].more.is_empty());
        assert_eq!(rows[1].title.as_str(), "milk tea");
        assert_eq!(
            rows[1].subtitle.as_ref().unwrap().as_str(),
            "Copy to clipboard"
        );
        assert_eq!(rows[2].title.as_str(), "buy milk");
        let at = |id: u16| &results[usize::from(id) - 1];
        assert_eq!(*at(rows[0].action), LauncherAction::Add("milk".into()));
        assert_eq!(*at(rows[1].action), LauncherAction::Copy("milk tea".into()));
        assert_eq!(*at(rows[2].action), LauncherAction::Copy("buy milk".into()));

        let items = launcher_items(&store, "", None, &mut results).unwrap();
        assert_eq!(items.iter().count(), 3);
        let items = launcher_items(&store, "MILK", None, &mut results).unwrap();
        assert_eq!(items.iter().count(), 3);
        let items = launcher_items(&store, "zzz", None, &mut results).unwrap();
        assert_eq!(items.iter().count(), 1);
    }

    #[test]
    fn tab_on_a_note_offers_edit_and_delete() {
        let mut store = Store::load(None);
        store.add("buy milk", 1);
        let mut results = Vec::new();
        let items = launcher_items(&store, "", None, &mut results).unwrap();
        let row = items.iter().next().unwrap();
        assert_eq!(row.fill.as_ref().unwrap().as_str(), "buy milk");
        let more: Vec<_> = row
            .more
            .iter()
            .map(|more| (more.label.as_str(), more.then))
            .collect();
        assert_eq!(more, [("Edit", Then::Fill), ("Delete", Then::Stay)]);
        assert_eq!(row.more[0].icon, ActionIcon::Edit);
        assert_eq!(row.more[1].icon, ActionIcon::Delete);
        let at = |id: u16| &results[usize::from(id) - 1];
        assert_eq!(
            *at(row.more[0].action),
            LauncherAction::Edit("buy milk".into())
        );
        assert_eq!(
            *at(row.more[1].action),
            LauncherAction::Delete("buy milk".into())
        );
        assert!(row.valid());
    }

    #[test]
    fn an_edit_saves_over_the_note_or_adds_a_new_one() {
        let mut store = Store::load(None);
        store.add("buy milk", 1);
        store.add("call dentist", 2);
        let mut results = Vec::new();
        let items = launcher_items(&store, "buy oat milk", Some("buy milk"), &mut results).unwrap();
        let rows: Vec<_> = items.iter().collect();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].title.as_str(), "Save changes");
        assert_eq!(rows[1].title.as_str(), "Add as new note");
        assert_eq!(
            results[usize::from(rows[0].action) - 1],
            LauncherAction::Save {
                old: "buy milk".into(),
                new: "buy oat milk".into()
            }
        );

        // Saving keeps the note's place and time.
        assert!(store.replace("buy milk", "buy oat milk"));
        assert_eq!(texts(&store), ["call dentist", "buy oat milk"]);
        assert_eq!(store.notes[1].created, Some(1));
        // An unchanged or emptied edit saves nothing.
        assert!(!store.replace("buy oat milk", "buy oat milk"));
        assert!(!store.replace("buy oat milk", "   "));
        // Saving as another note's text merges the two into the edited one.
        assert!(store.replace("buy oat milk", "call dentist"));
        assert_eq!(texts(&store), ["call dentist"]);
        assert_eq!(store.notes[0].created, Some(1));

        // An edit of a note that is gone falls back to adding.
        let items = launcher_items(&store, "x", Some("missing"), &mut results).unwrap();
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
    fn the_dock_is_one_button_that_opens_the_launcher() {
        let mut store = Store::load(None);
        store.add("one", 1);
        store.add("two", 2);
        let view = dock_view(&ui(&store, &Confirm::default())).unwrap();
        assert_eq!(view.tooltip.as_str(), "Quick Notes");
        assert!(view.card.is_none());
        assert_eq!(view.parts(), 1);
        let buttons = view.buttons();
        assert_eq!(buttons.len(), 1);
        assert_eq!(buttons[0].icon, Icon::Custom(NOTE_ICON));
        assert_eq!(buttons[0].action, Some(Action::OpenLauncher));
        assert!(buttons[0].scroll.is_none());
        assert_eq!(buttons[0].badge, Some(Badge::Count(2)));
    }

    #[test]
    fn dock_setting_switches_to_the_latest_note_card() {
        let mut store = Store::load(None);
        store.add("buy milk", 900);
        let options = Options::default();
        let view = dock_view(&ui_with(&store, &Confirm::default(), options)).unwrap();
        assert!(view.card.is_none());
        assert_eq!(view.buttons().len(), 1);

        let mut options = options;
        let mut settings = api::Settings::default();
        settings
            .push("dock", SettingValue::text("note").unwrap())
            .unwrap();
        assert!(options.apply(&settings));
        let view = dock_view(&ui_with(&store, &Confirm::default(), options)).unwrap();
        assert!(view.buttons().is_empty());
        assert_eq!(view.parts(), 1);
        let card = view.card.as_ref().unwrap();
        assert_eq!(card.title.as_str(), "buy milk");
        assert_eq!(card.subtitle.as_ref().unwrap().as_str(), "1 min ago");
        assert_eq!(card.action, Some(Action::OpenLauncher));
        assert_eq!(view.menu.len(), 4);
        assert!(view.hover.is_some());
    }

    #[test]
    fn browsing_steps_between_notes_and_stops_at_the_ends() {
        let mut store = Store::load(None);
        store.add("one", 1);
        store.add("two", 2);
        store.add("three", 3);
        let mut browse = Browse::default();
        assert_eq!(browse.note(&store).unwrap().text, "three");
        assert!(browse.older(store.notes.len()));
        assert_eq!(browse.note(&store).unwrap().text, "two");
        assert!(browse.older(store.notes.len()));
        assert_eq!(browse.note(&store).unwrap().text, "one");
        assert!(!browse.older(store.notes.len()));
        assert!(browse.newer());
        assert_eq!(browse.note(&store).unwrap().text, "two");
        browse.newer();
        assert!(!browse.newer());
        assert_eq!(browse.0, 0);
    }

    #[test]
    fn browsing_clamps_after_deletes_and_an_empty_list() {
        let mut browse = Browse(4);
        browse.clamp(3);
        assert_eq!(browse.0, 2);
        browse.clamp(0);
        assert_eq!(browse.0, 0);
    }

    #[test]
    fn the_card_offers_only_the_swipes_that_have_a_note() {
        let swipe = |previous, next| {
            Some(Swipe {
                previous,
                next,
                kind: SwipeKind::Items,
            })
        };
        assert_eq!(Browse(0).swipe(0), None);
        assert_eq!(Browse(0).swipe(1), None);
        assert_eq!(Browse(0).swipe(2), swipe(None, Some(OLDER)));
        assert_eq!(Browse(1).swipe(2), swipe(Some(NEWER), None));
        assert_eq!(Browse(1).swipe(3), swipe(Some(NEWER), Some(OLDER)));
    }

    #[test]
    fn the_note_card_shows_the_browsed_note() {
        let mut store = Store::load(None);
        store.add("first", 940);
        store.add("second", 950);
        let options = Options {
            dock: DockMode::Note,
            ..Options::default()
        };
        let confirm = Confirm::default();
        let mut ui = ui_with(&store, &confirm, options);
        ui.browse = Browse(1);
        let view = dock_view(&ui).unwrap();
        let card = view.card.as_ref().unwrap();
        assert_eq!(card.title.as_str(), "first");
        assert_eq!(card.subtitle.as_ref().unwrap().as_str(), "1 min ago");
        assert_eq!(card.swipe.unwrap().previous, Some(NEWER));
    }

    #[test]
    fn latest_note_mode_without_notes_invites_one() {
        let store = Store::load(None);
        let options = Options {
            dock: DockMode::Note,
            ..Options::default()
        };
        let view = dock_view(&ui_with(&store, &Confirm::default(), options)).unwrap();
        let card = view.card.as_ref().unwrap();
        assert_eq!(card.title.as_str(), "No notes");
        assert_eq!(card.subtitle.as_ref().unwrap().as_str(), "Click to add one");
    }

    #[test]
    fn the_badge_setting_only_hides_the_icon_button_count() {
        let mut store = Store::load(None);
        store.add("one", 1);
        let options = Options {
            badge: false,
            ..Options::default()
        };
        let view = dock_view(&ui_with(&store, &Confirm::default(), options)).unwrap();
        assert_eq!(view.buttons()[0].badge, None);
    }

    #[test]
    fn the_ages_setting_turns_hover_rows_into_plain_lines() {
        let mut store = Store::load(None);
        store.add("first", 940);
        store.add("second", 950);
        let options = Options {
            ages: false,
            ..Options::default()
        };
        let view = dock_view(&ui_with(&store, &Confirm::default(), options)).unwrap();
        let rows: Vec<_> = view.hover.as_ref().unwrap().rows().collect();
        assert!(matches!(rows[0], HoverRow::Line { text } if text.as_str() == "second"));
        assert!(matches!(rows[1], HoverRow::Line { text } if text.as_str() == "first"));

        // The default keeps the ages as values.
        let view = dock_view(&ui(&store, &Confirm::default())).unwrap();
        assert!(matches!(
            view.hover.as_ref().unwrap().rows().next().unwrap(),
            HoverRow::Text { .. }
        ));
    }

    #[test]
    fn settings_apply_live_and_only_report_real_changes() {
        let mut options = Options::default();
        let mut settings = api::Settings::default();
        settings
            .push("dock", SettingValue::text("note").unwrap())
            .unwrap();
        settings.push("badge", SettingValue::Toggle(false)).unwrap();
        settings.push("ages", SettingValue::Toggle(false)).unwrap();
        assert!(options.apply(&settings));
        assert_eq!(
            options,
            Options {
                dock: DockMode::Note,
                badge: false,
                ages: false
            }
        );
        assert!(!options.apply(&settings));

        let mut icon = api::Settings::default();
        icon.push("dock", SettingValue::text("icon").unwrap())
            .unwrap();
        assert!(options.apply(&icon));
        assert_eq!(options.dock, DockMode::Icon);
    }

    #[test]
    fn an_empty_dock_has_no_badge_and_an_empty_hover() {
        let store = Store::load(None);
        let view = dock_view(&ui(&store, &Confirm::default())).unwrap();
        assert_eq!(view.buttons().len(), 1);
        assert_eq!(view.buttons()[0].badge, None);
        assert!(view.menu.iter().all(|item| match item {
            MenuItem::Item { disabled, .. } => *disabled,
            MenuItem::Separator => true,
        }));
        let rows: Vec<_> = view.hover.as_ref().unwrap().rows().collect();
        assert_eq!(rows.len(), 2);
        assert!(matches!(rows[0], HoverRow::Line { text } if text.as_str() == "No notes yet"));
        assert!(matches!(rows[1], HoverRow::Line { text } if text.as_str() == "Click to add one"));
    }

    #[test]
    fn hover_lists_the_newest_notes_first_with_their_ages() {
        let temp = TempDir::new();
        let mut store = Store::load(Some(temp.path()));
        // One more note than the list shows, a minute apart, oldest first.
        for index in 0..=HOVER_NOTES {
            let age = (HOVER_NOTES - index) as u64 * 60;
            store.add(&format!("note {index}"), 1_000 - age);
        }
        let view = dock_view(&ui(&store, &Confirm::default())).unwrap();
        let rows: Vec<_> = view.hover.as_ref().unwrap().rows().collect();
        assert_eq!(rows.len(), HOVER_NOTES + 1);
        let newest = format!("note {HOVER_NOTES}");
        assert!(matches!(
            rows[0],
            HoverRow::Text { label, value }
                if label.as_str() == newest.as_str() && value.as_str() == "just now"
        ));
        assert!(matches!(
            rows[1],
            HoverRow::Text { label, value }
                if label.as_str() == "note 6" && value.as_str() == "1 min ago"
        ));
        // The list stops at the row limit and counts the rest.
        assert!(matches!(
            rows[HOVER_NOTES - 1],
            HoverRow::Text { label, value }
                if label.as_str() == "note 1" && value.as_str() == "6 min ago"
        ));
        assert!(matches!(
            rows[HOVER_NOTES],
            HoverRow::Line { text } if text.as_str() == "1 more"
        ));
    }

    #[test]
    fn hover_marks_notes_without_a_time_with_an_em_dash() {
        let temp = TempDir::new();
        fs::write(temp.path().join(DATA_FILE), "older note\n").unwrap();
        let store = Store::load(Some(temp.path()));
        let view = dock_view(&ui(&store, &Confirm::default())).unwrap();
        let rows: Vec<_> = view.hover.as_ref().unwrap().rows().collect();
        assert!(matches!(
            rows[0],
            HoverRow::Text { label, value }
                if label.as_str() == "older note" && value.as_str() == "\u{2014}"
        ));
    }

    #[test]
    fn menu_actions_act_on_the_latest_note() {
        let mut store = Store::load(None);
        store.add("first", 1);
        store.add("second", 2);
        let mut confirm = Confirm::default();
        let now = Instant::now();
        let view = dock_view(&ui(&store, &confirm)).unwrap();
        let actions: Vec<_> = view.menu.iter().filter_map(MenuItem::action).collect();
        assert_eq!(
            actions,
            [
                Action::Plugin(COPY_LATEST),
                Action::Plugin(DELETE_LATEST),
                Action::Plugin(CLEAR_ALL),
            ]
        );

        // Delete latest removes the newest note, never an older one.
        assert_eq!(
            menu_click(DELETE_LATEST, &mut store, &mut confirm, now),
            (true, true)
        );
        assert_eq!(texts(&store), ["first"]);

        // Clear all still takes a second click inside the window.
        assert_eq!(
            menu_click(CLEAR_ALL, &mut store, &mut confirm, now),
            (true, false)
        );
        assert_eq!(
            menu_click(CLEAR_ALL, &mut store, &mut confirm, now),
            (true, true)
        );
        assert!(store.notes.is_empty());
        assert_eq!(
            menu_click(CLEAR_ALL, &mut store, &mut confirm, now),
            (true, false)
        );
    }

    #[test]
    fn the_tile_shows_the_latest_note() {
        let mut store = Store::load(None);
        assert!(matches!(tile(&store).unwrap().state, TileState::Off));
        assert!(tile(&store).unwrap().action.is_none());

        store.add("older", 1);
        store.add("newest", 2);
        let tile = tile(&store).unwrap();
        assert!(matches!(tile.state, TileState::Value(text) if text.as_str() == "newest"));
        assert_eq!(tile.action, Some(TILE_COPY));
    }

    #[test]
    fn memory_only_storage_says_so() {
        let mut store = Store::load(None);
        store.add("only here", 1);
        let view = dock_view(&ui(&store, &Confirm::default())).unwrap();
        let rows: Vec<_> = view.hover.as_ref().unwrap().rows().collect();
        assert!(matches!(
            rows.last(),
            Some(HoverRow::Line { text }) if text.as_str() == "memory only"
        ));
    }

    #[test]
    fn icons_are_square_masks() {
        let icon = note_icon().unwrap();
        // The largest size, with soft edges, so the host only ever scales down.
        assert_eq!(icon.side(), api::MAX_ICON_SIDE);
        assert!(icon.pixels().iter().any(|&alpha| alpha > 0 && alpha < 255));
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
