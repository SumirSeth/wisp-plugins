mod pipe;

use std::io;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use windows::Win32::System::SystemInformation::GetLocalTime;
use wisp_plugin_api::{
    self as api, Action, Art, ClockFace, ClockInput, DockView, HoverCard, HoverRow, Icon,
    LauncherItem, LauncherItems, Menu, MenuItem, Message, Route, Section, SettingValue, Settings,
    Text,
    lifecycle::{Plugin, PluginEvent},
};

const ID: &str = "chrono@lab";
const CYCLE: u16 = 1;
const HIGHLIGHT: u16 = 2;
const ART_SIDE: usize = 16;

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
        .name("Wisp chrono input".into())
        .spawn(move || {
            if let Ok(mut reader) = reader.open() {
                while let Ok(message) = read_message(&mut reader) {
                    if send.send(message).is_err() {
                        break;
                    }
                }
            }
        })?;

    let result = serve(&mut pipe, &mut connection, &requests, local_clock, tick);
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
    clock: impl Fn() -> Clock,
    tick: impl Fn() -> u64,
) -> Result<(), Failure> {
    let mut app = App::default();
    let mut shown_face = None;
    let mut shown_view = None;
    publish(
        &mut app,
        clock(),
        connection,
        &mut pipe,
        &mut shown_face,
        &mut shown_view,
    )?;
    loop {
        match requests.recv_timeout(Duration::from_secs(1)) {
            Ok(message) => {
                let now = tick();
                let event = connection.received(now, now.saturating_add(2_000), ID, message)?;
                let (view, face) = app.handle(event, clock(), connection, &tick, &mut pipe)?;
                if view {
                    shown_view = None;
                }
                if face {
                    shown_face = None;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
        }
        publish(
            &mut app,
            clock(),
            connection,
            &mut pipe,
            &mut shown_face,
            &mut shown_view,
        )?;
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Clock {
    hour: u32,
    minute: u32,
    second: u32,
}

fn local_clock() -> Clock {
    let time = unsafe { GetLocalTime() };
    Clock {
        hour: u32::from(time.wHour),
        minute: u32::from(time.wMinute),
        second: u32::from(time.wSecond),
    }
}

struct Zone {
    name: &'static str,
    offset: i32,
}

const ZONES: [Zone; 6] = [
    Zone {
        name: "Local",
        offset: 0,
    },
    Zone {
        name: "Tokyo",
        offset: 9,
    },
    Zone {
        name: "London",
        offset: 0,
    },
    Zone {
        name: "New York",
        offset: -5,
    },
    Zone {
        name: "Sydney",
        offset: 10,
    },
    Zone {
        name: "Los Angeles",
        offset: -8,
    },
];

#[derive(Clone, Copy)]
struct Look {
    dark: bool,
    accent: [u8; 3],
    reduced_motion: bool,
    dpi: u16,
}

impl Default for Look {
    fn default() -> Self {
        Self {
            dark: true,
            accent: [79, 156, 249],
            reduced_motion: false,
            dpi: 96,
        }
    }
}

impl Look {
    fn apply(&mut self, environment: &api::Environment) {
        self.dark = environment.dark;
        if environment.accent != [0; 3] {
            self.accent = environment.accent;
        }
        self.reduced_motion = environment.reduced_motion;
        self.dpi = environment.dpi.get();
    }
}

struct App {
    zone: usize,
    attention: bool,
    hour12: bool,
    show_progress: bool,
    look: Look,
}

impl Default for App {
    fn default() -> Self {
        Self {
            zone: 0,
            attention: false,
            hour12: false,
            show_progress: true,
            look: Look::default(),
        }
    }
}

impl App {
    fn offset(&self) -> i32 {
        ZONES[self.zone].offset
    }

    fn zone_time(&self, clock: Clock) -> (u32, u32, u32) {
        zoned(clock, self.offset())
    }

    fn time_text(&self, clock: Clock) -> String {
        let (hour, minute, _) = self.zone_time(clock);
        time_text(hour, minute, self.hour12)
    }

    fn face(&self, clock: Clock) -> Result<ClockFace, api::Error> {
        let (hour, minute, second) = self.zone_time(clock);
        let progress = ((hour * 3600 + minute * 60 + second) * 1000 / 86_400) as u16;
        Ok(ClockFace {
            text: Some(Text::new(&time_text(hour, minute, self.hour12))?),
            caption: Some(Text::new(ZONES[self.zone].name)?),
            progress: self.show_progress.then_some(progress),
            attention: self.attention,
        })
    }

    fn view(&self, clock: Clock) -> Result<DockView, api::Error> {
        let time = self.time_text(clock);
        let zone = ZONES[self.zone].name;
        let mut menu = Menu::default();
        menu.push(MenuItem::new(
            Text::new("Next time zone")?,
            Action::Plugin(CYCLE),
        ))?;
        menu.push(MenuItem::Item {
            label: Text::new(if self.hour12 {
                "Use 24-hour time"
            } else {
                "Use 12-hour time"
            })?,
            icon: None,
            action: Action::Plugin(HIGHLIGHT),
            checked: self.hour12,
            disabled: false,
        })?;
        let card = api::Card {
            title: Text::new(zone)?,
            subtitle: Text::optional(&time),
            app: None,
            art: clock_art(self.look),
            icon: None,
            action: Some(Action::Plugin(CYCLE)),
            scroll: Some(CYCLE),
            swipe: None,
            graph: None,
            layout: api::CardLayout::Full,
            indicator: false,
        };
        let mut view = DockView::card_only(
            Text::new(&clip(&format!("Chrono: {zone} {time}"), api::MAX_TOOLTIP))?,
            card,
            menu,
        );
        view.badge = self.attention.then_some(api::Badge::Dot);
        let mut hover = HoverCard::new(Text::new(zone)?);
        hover.push(HoverRow::Text {
            label: Text::new("Time")?,
            value: Text::new(&time)?,
        })?;
        let (hour, minute, second) = self.zone_time(clock);
        hover.push(HoverRow::Progress {
            label: Text::new("Day")?,
            fraction: ((hour * 3600 + minute * 60 + second) * u32::from(api::PROGRESS_STEPS)
                / 86_400) as u16,
        })?;
        hover.push(HoverRow::Line {
            text: Text::new(&clip(
                &format!("UTC offset {:+#} · {} dpi", self.offset(), self.look.dpi),
                api::MAX_LABEL,
            ))?,
        })?;
        view.hover = Some(hover);
        Ok(view)
    }

    fn results(&self, clock: Clock, query: &str) -> Result<LauncherItems, api::Error> {
        let mut items = LauncherItems::default();
        for index in matches(query) {
            let zone = &ZONES[index];
            let (hour, minute, _) = zoned(clock, zone.offset);
            let title = format!("{} {}", zone.name, time_text(hour, minute, self.hour12));
            let mut item = LauncherItem::new(
                Text::new(&clip(&title, api::MAX_LAUNCHER_TITLE))?,
                u16::try_from(index + 1).unwrap_or(u16::MAX),
            );
            item.subtitle = Text::optional("Set the clock to this zone");
            item.icon = Some(Icon::Timer);
            items.push(item)?;
        }
        Ok(items)
    }

    fn handle(
        &mut self,
        event: PluginEvent,
        clock: Clock,
        connection: &mut Plugin,
        tick: &impl Fn() -> u64,
        mut pipe: impl io::Write,
    ) -> Result<(bool, bool), Failure> {
        let mut view = false;
        let mut face = false;
        match event {
            PluginEvent::ClockActivate { id, input } => {
                match input {
                    ClockInput::Click => {
                        self.attention = !self.attention && !self.look.reduced_motion;
                    }
                    ClockInput::Scroll(notches) => {
                        self.attention = false;
                        self.cycle(i32::from(notches.get()));
                    }
                }
                write_message(&connection.reply(tick(), id, true)?, &mut pipe)?;
                view = true;
                face = true;
            }
            PluginEvent::Activate {
                id,
                action,
                current,
                ..
            } => {
                let accepted = current
                    && match action {
                        CYCLE => {
                            self.cycle(1);
                            true
                        }
                        HIGHLIGHT => {
                            self.hour12 = !self.hour12;
                            true
                        }
                        _ => false,
                    };
                write_message(&connection.reply(tick(), id, accepted)?, &mut pipe)?;
                view = accepted;
                face = accepted;
            }
            PluginEvent::Scroll {
                id,
                action,
                notches,
                current,
                ..
            } => {
                let accepted = current && action == CYCLE;
                if accepted {
                    self.cycle(i32::from(notches.get()));
                }
                write_message(&connection.reply(tick(), id, accepted)?, &mut pipe)?;
                view = accepted;
                face = accepted;
            }
            PluginEvent::Shortcut { id, shortcut } => {
                if shortcut == 0 {
                    self.cycle(1);
                    view = true;
                    face = true;
                }
                write_message(&connection.shortcut_reply(tick(), id)?, &mut pipe)?;
            }
            PluginEvent::Query { id, text } => {
                let items = self.results(clock, text.as_str())?;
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
                let index = usize::from(action.saturating_sub(1));
                let accepted = index < ZONES.len();
                if accepted {
                    self.zone = index;
                    view = true;
                    face = true;
                }
                write_message(&connection.reply(tick(), id, accepted)?, &mut pipe)?;
            }
            PluginEvent::Settings(settings) => {
                self.settings(&settings);
                view = true;
                face = true;
            }
            PluginEvent::Environment(environment) => {
                self.look.apply(&environment);
                view = true;
                face = true;
            }
            PluginEvent::TileActivate { id, .. } | PluginEvent::NotificationActivate { id, .. } => {
                write_message(&connection.reply(tick(), id, false)?, &mut pipe)?;
            }
            PluginEvent::Initialize(_) => return Err("Unexpected Wisp plugin handshake".into()),
        }
        Ok((view, face))
    }

    fn settings(&mut self, settings: &Settings) {
        for (key, value) in settings.iter() {
            match (key, value) {
                ("hour-format", SettingValue::Text(text)) => self.hour12 = text.as_str() == "12",
                ("show-progress", SettingValue::Toggle(show)) => self.show_progress = *show,
                _ => {}
            }
        }
    }

    fn cycle(&mut self, notches: i32) {
        let count = ZONES.len() as i32;
        self.zone = (self.zone as i32 + notches).rem_euclid(count) as usize;
    }
}

fn publish(
    app: &mut App,
    clock: Clock,
    connection: &mut Plugin,
    pipe: &mut impl io::Write,
    shown_face: &mut Option<Option<ClockFace>>,
    shown_view: &mut Option<Option<DockView>>,
) -> Result<(), Failure> {
    let face = Some(app.face(clock)?);
    if shown_face.as_ref() != Some(&face) {
        *shown_face = Some(face.clone());
        write_message(&connection.clock_view(face)?, &mut *pipe)?;
    }
    let view = Some(app.view(clock)?);
    if shown_view.as_ref() != Some(&view) {
        *shown_view = Some(view.clone());
        write_message(&connection.section_view(Section::FIRST, view)?, &mut *pipe)?;
    }
    Ok(())
}

fn zoned(clock: Clock, offset: i32) -> (u32, u32, u32) {
    let seconds = (i64::from(clock.hour) * 3600
        + i64::from(clock.minute) * 60
        + i64::from(clock.second)
        + i64::from(offset) * 3600)
        .rem_euclid(86_400);
    (
        (seconds / 3600) as u32,
        (seconds / 60 % 60) as u32,
        (seconds % 60) as u32,
    )
}

fn time_text(hour: u32, minute: u32, hour12: bool) -> String {
    if hour12 {
        let suffix = if hour < 12 { "AM" } else { "PM" };
        let hour = match hour % 12 {
            0 => 12,
            hour => hour,
        };
        format!("{hour}:{minute:02} {suffix}")
    } else {
        format!("{hour:02}:{minute:02}")
    }
}

fn matches(query: &str) -> Vec<usize> {
    let query = query.trim().to_ascii_lowercase();
    if query.is_empty() {
        return Vec::new();
    }
    let everything = ["time", "clock", "tz", "zone", "world"]
        .iter()
        .any(|word| query == *word || query.starts_with(&format!("{word} ")));
    let mut found: Vec<usize> = ZONES
        .iter()
        .enumerate()
        .filter(|(_, zone)| {
            let name = zone.name.to_ascii_lowercase();
            everything || name.contains(&query) || query.contains(&name)
        })
        .map(|(index, _)| index)
        .collect();
    found.truncate(api::MAX_LAUNCHER_ITEMS);
    found
}

fn clock_art(look: Look) -> Option<Art> {
    let mut rgb = vec![0; ART_SIDE * ART_SIDE * 3];
    let background = if look.dark {
        [24, 26, 32]
    } else {
        [246, 247, 250]
    };
    let center = (ART_SIDE as f32 - 1.0) / 2.0;
    for y in 0..ART_SIDE {
        for x in 0..ART_SIDE {
            let dx = x as f32 - center;
            let dy = y as f32 - center;
            let distance = (dx * dx + dy * dy).sqrt();
            let color = if (center - 2.0..=center).contains(&distance) {
                look.accent
            } else {
                background
            };
            let at = (y * ART_SIDE + x) * 3;
            rgb[at..at + 3].copy_from_slice(&color);
        }
    }
    // A hand pointing up and one pointing right.
    for step in 1..=5 {
        let at = ((center as usize - step) * ART_SIDE + center as usize) * 3;
        rgb[at..at + 3].copy_from_slice(&look.accent);
        let at = (center as usize * ART_SIDE + center as usize + step) * 3;
        rgb[at..at + 3].copy_from_slice(&look.accent);
    }
    Art::new(ART_SIDE, &rgb).ok()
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

    fn clock(hour: u32, minute: u32, second: u32) -> Clock {
        Clock {
            hour,
            minute,
            second,
        }
    }

    fn connect() -> Plugin {
        let mut plugin = Plugin::connected(5_000);
        let init = Message::V01(Route::Initialize {
            id: api::Number::MIN,
            plugin: api::PluginId::parse(ID).unwrap(),
        });
        let PluginEvent::Initialize(id) = plugin.received(0, 5_000, ID, init).unwrap() else {
            panic!("expected initialize");
        };
        plugin.reply(0, id, true).unwrap();
        plugin
    }

    #[test]
    fn zones_wrap_and_keep_local_time() {
        assert_eq!(zoned(clock(23, 30, 0), 9), (8, 30, 0));
        assert_eq!(zoned(clock(2, 15, 0), -5), (21, 15, 0));
        assert_eq!(zoned(clock(12, 0, 0), 0), (12, 0, 0));
    }

    #[test]
    fn both_hour_formats_fit_the_clock_text_limit() {
        assert_eq!(time_text(0, 5, false), "00:05");
        assert_eq!(time_text(0, 5, true), "12:05 AM");
        assert_eq!(time_text(12, 59, true), "12:59 PM");
        assert!(time_text(23, 59, true).len() <= api::MAX_CLOCK_TEXT);
    }

    #[test]
    fn launcher_answers_only_relevant_queries() {
        assert_eq!(matches("tok"), [1]);
        assert_eq!(matches("time"), [0, 1, 2, 3, 4, 5]);
        assert_eq!(matches("new york"), [3]);
        assert!(matches("hello").is_empty());
        assert!(matches("").is_empty());
    }

    #[test]
    fn face_carries_text_caption_progress_and_attention() {
        let mut app = App::default();
        let face = app.face(clock(6, 0, 0)).unwrap();
        assert_eq!(face.text.as_ref().unwrap().as_str(), "06:00");
        assert_eq!(face.caption.as_ref().unwrap().as_str(), "Local");
        assert_eq!(face.progress, Some(250));
        assert!(!face.attention);
        app.attention = true;
        assert!(app.face(clock(6, 0, 0)).unwrap().attention);
        app.show_progress = false;
        assert_eq!(app.face(clock(6, 0, 0)).unwrap().progress, None);
    }

    #[test]
    fn serve_handles_clock_input_launcher_shortcut_and_settings() {
        let mut plugin = connect();
        let (send, requests) = mpsc::channel();
        let queue = |route| send.send(Message::V01(route)).unwrap();
        queue(Route::ClockActivate {
            id: api::Number::new(2).unwrap(),
            input: ClockInput::Click,
        });
        queue(Route::ClockActivate {
            id: api::Number::new(3).unwrap(),
            input: ClockInput::Scroll(std::num::NonZeroI16::new(1).unwrap()),
        });
        queue(Route::Query {
            id: api::Number::new(4).unwrap(),
            text: Text::new("tokyo").unwrap(),
        });
        queue(Route::OpenResult {
            id: api::Number::new(4).unwrap(),
            action: 2,
        });
        queue(Route::Shortcut {
            id: api::Number::new(6).unwrap(),
            shortcut: 0,
        });
        let mut settings = Settings::default();
        settings
            .push("hour-format", SettingValue::text("12").unwrap())
            .unwrap();
        queue(Route::Settings(settings));
        drop(send);

        let mut frames = Vec::new();
        serve(
            &mut frames,
            &mut plugin,
            &requests,
            || clock(13, 5, 0),
            || 0,
        )
        .unwrap();
        let mut input = frames.as_slice();
        let mut faces = Vec::new();
        let mut replies = Vec::new();
        let mut results = 0;
        while !input.is_empty() {
            let Message::V01(route) = read_message(&mut input).unwrap();
            match route {
                Route::ClockView { face, .. } => faces.push(face),
                Route::ClockActivated { id, .. }
                | Route::Activated { id, .. }
                | Route::ShortcutDone { id } => replies.push(id.get()),
                Route::Results { items, .. } => {
                    assert_eq!(items.iter().next().unwrap().title.as_str(), "Tokyo 22:05");
                    results += 1;
                }
                _ => {}
            }
        }
        assert_eq!(results, 1);
        assert_eq!(replies, [2, 3, 4, 6]);
        assert!(faces.iter().flatten().any(|face| face.attention));
        assert!(faces.iter().flatten().any(|face| {
            face.text
                .as_ref()
                .is_some_and(|text| text.as_str().ends_with("PM"))
        }));
    }
}
