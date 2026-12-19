mod pipe;

use std::io;
use std::sync::mpsc;
use std::time::Instant;

use wisp_plugin_api::{
    self as api, Action, Art, Badge, Button, Buttons, DockView, HoverCard, HoverRow, Icon, Menu,
    MenuItem, Message, Section, SettingValue, Settings, Text, Tile, TileIndex, TileState,
    lifecycle::{Plugin, PluginEvent},
};

const ID: &str = "notes@lab";
const PREVIOUS: u16 = 1;
const NEXT: u16 = 2;
const ADD: u16 = 3;
const CLEAR: u16 = 4;
const ART_SIDE: usize = 10;
const SEED: [&str; 5] = [
    "Buy oat milk",
    "Call the dentist",
    "Read the plugin docs",
    "Water the fern",
    "Ship it",
];

type Failure = Box<dyn std::error::Error>;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let usage = "Wisp starts this companion with --pipe <name> [--data <path>]";
    let (Some(flag), Some(name)) = (args.next(), args.next()) else {
        return Err(usage.into());
    };
    match (args.next(), args.next(), args.next()) {
        (None, None, None) => {}
        (Some(data), Some(_), None) if data == "--data" => {}
        _ => return Err(usage.into()),
    }
    if flag != "--pipe" || !name.to_string_lossy().starts_with(r"\\.\pipe\wisp-plugin-") {
        return Err("Expected a local Wisp plugin pipe".into());
    }
    run(pipe::Pipe::open(&name)?)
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

fn run(mut pipe: pipe::Pipe) -> Result<(), Failure> {
    let started = Instant::now();
    let tick = || started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
    let mut connection = Plugin::connected(5_000);
    let init = read_message(&mut pipe)?;
    let PluginEvent::Initialize(id) = connection.received(tick(), 5_000, ID, init)? else {
        return Err("Unexpected Wisp plugin handshake".into());
    };
    write_message(&connection.reply(tick(), id, true)?, &mut pipe)?;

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

    let result = serve(&mut pipe, &mut connection, &requests, tick);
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
    tick: impl Fn() -> u64,
) -> Result<(), Failure> {
    let mut pad = Pad::default();
    publish(&pad, connection, &mut pipe)?;
    while let Ok(message) = requests.recv() {
        let now = tick();
        let event = connection.received(now, now.saturating_add(2_000), ID, message)?;
        let mut changed = false;
        match event {
            PluginEvent::Activate {
                id,
                action,
                current,
                ..
            } => {
                let accepted = current && pad.act(action);
                write_message(&connection.reply(tick(), id, accepted)?, &mut pipe)?;
                changed = accepted;
            }
            PluginEvent::Scroll {
                id,
                action,
                notches,
                current,
                ..
            } => {
                let accepted = current && action == NEXT;
                if accepted {
                    pad.step(i32::from(notches.get()));
                }
                write_message(&connection.reply(tick(), id, accepted)?, &mut pipe)?;
                changed = accepted;
            }
            PluginEvent::TileActivate {
                id,
                action,
                current,
                ..
            } => {
                let accepted = current && action == NEXT;
                if accepted {
                    pad.step(1);
                }
                write_message(&connection.reply(tick(), id, accepted)?, &mut pipe)?;
                changed = accepted;
            }
            PluginEvent::Shortcut { id, shortcut } => {
                match shortcut {
                    0 => pad.step(1),
                    1 => pad.add(),
                    _ => {}
                }
                write_message(&connection.shortcut_reply(tick(), id)?, &mut pipe)?;
                changed = true;
            }
            PluginEvent::Settings(settings) => {
                pad.settings(&settings);
                changed = true;
            }
            PluginEvent::Environment(environment) => {
                pad.apply(&environment);
                changed = true;
            }
            PluginEvent::ClockActivate { id, .. }
            | PluginEvent::NotificationActivate { id, .. } => {
                write_message(&connection.reply(tick(), id, false)?, &mut pipe)?;
            }
            PluginEvent::Query { id, .. } => {
                write_message(
                    &Message::V01(wisp_plugin_api::Route::Results {
                        id,
                        done: true,
                        items: wisp_plugin_api::LauncherItems::default(),
                    }),
                    &mut pipe,
                )?;
            }
            PluginEvent::OpenResult { id, .. } => {
                write_message(&connection.reply(tick(), id, false)?, &mut pipe)?;
            }
            PluginEvent::Initialize(_) => return Err("Unexpected Wisp plugin handshake".into()),
        }
        if changed {
            publish(&pad, connection, &mut pipe)?;
        }
    }
    Ok(())
}

fn publish(pad: &Pad, connection: &mut Plugin, mut pipe: impl io::Write) -> Result<(), Failure> {
    write_message(
        &connection.section_view(Section::FIRST, Some(pad.view()?))?,
        &mut pipe,
    )?;
    write_message(
        &connection.tile_view(TileIndex::FIRST, Some(pad.tile()?))?,
        &mut pipe,
    )?;
    Ok(())
}

struct Pad {
    notes: Vec<String>,
    index: usize,
    prefix: String,
    show_count: bool,
    ink: [u8; 3],
    dark: bool,
}

impl Default for Pad {
    fn default() -> Self {
        Self {
            notes: SEED.iter().map(|note| (*note).to_owned()).collect(),
            index: 0,
            prefix: String::new(),
            show_count: true,
            ink: [242, 193, 78],
            dark: true,
        }
    }
}

impl Pad {
    fn current(&self) -> &str {
        &self.notes[self.index.min(self.notes.len() - 1)]
    }

    fn step(&mut self, by: i32) {
        let count = self.notes.len() as i32;
        self.index = (self.index as i32 + by).rem_euclid(count) as usize;
    }

    fn add(&mut self) {
        let note = format!("{}Idea {}", self.prefix, self.notes.len() + 1);
        self.notes.push(note);
        self.index = self.notes.len() - 1;
    }

    fn clear(&mut self) {
        if self.notes.len() > 1 {
            self.notes.remove(self.index);
            self.index = self.index.min(self.notes.len() - 1);
        } else {
            self.notes[0].clear();
        }
    }

    fn act(&mut self, action: u16) -> bool {
        match action {
            PREVIOUS => self.step(-1),
            NEXT => self.step(1),
            ADD => self.add(),
            CLEAR => self.clear(),
            _ => return false,
        }
        true
    }

    fn settings(&mut self, settings: &Settings) {
        for (key, value) in settings.iter() {
            match (key, value) {
                ("prefix", SettingValue::Text(text)) => self.prefix = text.as_str().to_owned(),
                ("show-count", SettingValue::Toggle(show)) => self.show_count = *show,
                ("ink", SettingValue::Color(text)) => {
                    if let Some(color) = parse_color(text.as_str()) {
                        self.ink = color;
                    }
                }
                _ => {}
            }
        }
    }

    fn apply(&mut self, environment: &api::Environment) {
        self.dark = environment.dark;
        if environment.accent != [0; 3] && self.ink == [242, 193, 78] {
            self.ink = environment.accent;
        }
    }

    fn view(&self) -> Result<DockView, api::Error> {
        let mut shown = format!("{}{}", self.prefix, self.current());
        if shown.trim().is_empty() {
            shown = "(empty note)".into();
        }
        let position = format!("{} of {}", self.index + 1, self.notes.len());
        let mut buttons = Buttons::default();
        for (icon, action) in [("<", PREVIOUS), (">", NEXT), ("+", ADD)] {
            buttons.push(Button {
                icon: Icon::Label(Text::new(icon)?),
                action: Some(Action::Plugin(action)),
                scroll: (action == NEXT).then_some(NEXT),
                badge: None,
            })?;
        }
        let mut menu = Menu::default();
        menu.push(MenuItem::new(Text::new("New note")?, Action::Plugin(ADD)))?;
        menu.push(MenuItem::new(
            Text::new("Clear note")?,
            Action::Plugin(CLEAR),
        ))?;
        menu.push(MenuItem::Separator)?;
        menu.push(MenuItem::new(Text::new("Next note")?, Action::Plugin(NEXT)))?;
        let mut view = DockView::new(
            Text::new(&clip(&format!("Quick Notes: {shown}"), api::MAX_TOOLTIP))?,
            buttons,
            menu,
        )?;
        view.card = Some(api::Card {
            title: Text::new(&clip(&shown, api::MAX_TITLE))?,
            subtitle: Text::optional(if self.show_count { &position } else { "" }),
            app: None,
            art: note_art(self),
            icon: None,
            action: Some(Action::Plugin(NEXT)),
            scroll: None,
        });
        let mut hover = HoverCard::new(Text::new("Quick Notes")?);
        hover.push(HoverRow::Text {
            label: Text::new("Note")?,
            value: Text::new(&position)?,
        })?;
        hover.push(HoverRow::Line {
            text: Text::new(&clip(&shown, api::MAX_LABEL))?,
        })?;
        hover.push(HoverRow::Progress {
            label: Text::new("Through the stack")?,
            fraction: (((self.index + 1) * usize::from(api::PROGRESS_STEPS))
                / self.notes.len().max(1)) as u16,
        })?;
        view.hover = Some(hover);
        view.badge = self
            .show_count
            .then(|| Badge::Count(self.notes.len().min(99) as u16));
        Ok(view)
    }

    fn tile(&self) -> Result<Tile, api::Error> {
        let mut tile = Tile::new(Text::new("Note")?);
        tile.icon = Some(Icon::Note);
        tile.state = if self.show_count {
            TileState::Value(Text::new(&clip(
                &format!("{}/{}", self.index + 1, self.notes.len()),
                api::MAX_TILE_TEXT,
            ))?)
        } else {
            TileState::On
        };
        tile.action = Some(NEXT);
        Ok(tile)
    }
}

fn note_art(pad: &Pad) -> Option<Art> {
    let mut rgb = vec![0; ART_SIDE * ART_SIDE * 3];
    let background = if pad.dark {
        [24, 26, 32]
    } else {
        [246, 247, 250]
    };
    for y in 0..ART_SIDE {
        for x in 0..ART_SIDE {
            let paper = (2..ART_SIDE - 2).contains(&x) && (1..ART_SIDE - 1).contains(&y);
            let rule = paper && y % 3 == 0;
            let color = if rule {
                background
            } else if paper {
                pad.ink
            } else {
                background
            };
            let at = (y * ART_SIDE + x) * 3;
            rgb[at..at + 3].copy_from_slice(&color);
        }
    }
    Art::new(ART_SIDE, &rgb).ok()
}

fn parse_color(text: &str) -> Option<[u8; 3]> {
    let hex = text.strip_prefix('#')?;
    (hex.len() == 6).then_some(())?;
    let value = u32::from_str_radix(hex, 16).ok()?;
    Some([(value >> 16) as u8, (value >> 8) as u8, value as u8])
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stepping_wraps_and_adding_selects_the_new_note() {
        let mut pad = Pad::default();
        pad.step(-1);
        assert_eq!(pad.index, SEED.len() - 1);
        pad.step(1);
        assert_eq!(pad.index, 0);
        pad.add();
        assert_eq!(pad.index, SEED.len());
        assert_eq!(pad.current(), "Idea 6");
    }

    #[test]
    fn clearing_keeps_at_least_one_slot() {
        let mut pad = Pad {
            notes: vec!["only".into()],
            ..Pad::default()
        };
        pad.clear();
        assert_eq!(pad.notes, [""]);
        assert_eq!(pad.current(), "");
    }

    #[test]
    fn settings_change_the_prefix_count_and_ink() {
        let mut pad = Pad::default();
        let mut settings = Settings::default();
        settings
            .push("prefix", SettingValue::text("! ").unwrap())
            .unwrap();
        settings
            .push("show-count", SettingValue::Toggle(false))
            .unwrap();
        settings
            .push("ink", SettingValue::color("#102030").unwrap())
            .unwrap();
        pad.settings(&settings);
        assert_eq!(pad.prefix, "! ");
        assert!(!pad.show_count);
        assert_eq!(pad.ink, [16, 32, 48]);
        assert!(matches!(pad.tile().unwrap().state, TileState::On));
        assert_eq!(
            pad.view().unwrap().card.unwrap().title.as_str(),
            "! Buy oat milk"
        );
    }

    #[test]
    fn colors_need_a_full_hex_value() {
        assert_eq!(parse_color("#f2c14e"), Some([242, 193, 78]));
        for text in ["f2c14e", "#12345", "#gggggg", "#1234567"] {
            assert_eq!(parse_color(text), None, "{text}");
        }
    }

    #[test]
    fn every_button_action_is_handled() {
        let mut pad = Pad::default();
        for action in [PREVIOUS, NEXT, ADD, CLEAR] {
            assert!(pad.act(action));
        }
        assert!(!pad.act(999));
        assert_eq!(pad.view().unwrap().parts(), 4);
    }
}
