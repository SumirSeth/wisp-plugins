mod pipe;

use std::io;
use std::mem::size_of;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use windows::Win32::{
    Foundation::FILETIME,
    System::{
        SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX},
        Threading::GetSystemTimes,
    },
};
use wisp_plugin_api::{
    self as api, Action, Art, Badge, Button, Buttons, Card, DockView, HoverCard, HoverRow, Icon,
    IconFormat, IconImage, Menu, MenuItem, Message, Section, SettingValue, Settings, Text, Tile,
    TileIndex, TileState,
    lifecycle::{Plugin, PluginEvent},
};

const ID: &str = "pulse@lab";
const CPU_ICON: u16 = 1;
const MEMORY_ICON: u16 = 2;
const REFRESH_CPU: u16 = 1;
const REFRESH_MEMORY: u16 = 2;
const SCROLL: u16 = 3;
const ART_SIDE: usize = 10;
const MEGABYTE: u64 = 1_048_576;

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
    write_message(&connection.register_icon(CPU_ICON, cpu_icon()?)?, &mut pipe)?;
    write_message(
        &connection.register_icon(MEMORY_ICON, memory_icon()?)?,
        &mut pipe,
    )?;

    let (send, requests) = mpsc::channel();
    let reader = pipe.reader()?;
    let input = std::thread::Builder::new()
        .name("Wisp pulse input".into())
        .spawn(move || {
            if let Ok(mut reader) = reader.open() {
                while let Ok(message) = read_message(&mut reader) {
                    if send.send(message).is_err() {
                        break;
                    }
                }
            }
        })?;

    let result = serve(
        &mut pipe,
        &mut connection,
        &requests,
        &mut System::new(),
        Instant::now,
        tick,
    );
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
    sampler: &mut dyn Sampler,
    now: impl Fn() -> Instant,
    tick: impl Fn() -> u64,
) -> Result<(), Failure> {
    let mut app = App::default();
    let mut shown = Shown::default();
    publish(&app, now(), connection, &mut pipe, &mut shown)?;
    let mut next_sample = now();
    let mut notice = None;
    loop {
        let current = now();
        if current >= next_sample {
            notice = app.update(sampler.sample(), current);
            next_sample = current + app.options.interval;
        }
        publish(&app, now(), connection, &mut pipe, &mut shown)?;
        if let Some(cpu) = notice.take() {
            write_message(
                &connection.notify(
                    Text::new("CPU busy")?,
                    Text::new(&clip(
                        &format!("CPU at {cpu}%, above the {}% warn line.", app.options.warn),
                        api::MAX_NOTICE,
                    ))?,
                    Some(REFRESH_CPU),
                )?,
                &mut pipe,
            )?;
            if !app.look.reduced_motion
                && let Some(message) = connection.attention(true)?
            {
                write_message(&message, &mut pipe)?;
            }
        }
        let wait = next_sample.saturating_duration_since(now());
        match requests.recv_timeout(wait) {
            Ok(message) => {
                let time = tick();
                let event = connection.received(time, time.saturating_add(2_000), ID, message)?;
                let outcome = app.handle(event, connection, &tick, &mut pipe)?;
                if outcome.reschedule {
                    next_sample = now();
                }
                if outcome.clear_attention
                    && let Some(message) = connection.attention(false)?
                {
                    write_message(&message, &mut pipe)?;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Sample {
    cpu: u8,
    memory: u8,
    used_mb: u64,
    total_mb: u64,
}

trait Sampler {
    fn sample(&mut self) -> Sample;
}

struct System {
    last: Option<(u64, u64)>,
}

impl System {
    fn new() -> Self {
        Self { last: None }
    }
}

impl Sampler for System {
    fn sample(&mut self) -> Sample {
        let (memory, used_mb, total_mb) = memory();
        let (idle, total) = cpu_times();
        let cpu = match self.last.replace((idle, total)) {
            Some((last_idle, last_total)) if total > last_total => {
                let elapsed = total - last_total;
                let busy = elapsed.saturating_sub(idle.saturating_sub(last_idle));
                ((busy * 100) / elapsed).min(100) as u8
            }
            _ => 0,
        };
        Sample {
            cpu,
            memory,
            used_mb,
            total_mb,
        }
    }
}

fn filetime(time: FILETIME) -> u64 {
    (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)
}

fn cpu_times() -> (u64, u64) {
    let (mut idle, mut kernel, mut user) = Default::default();
    if unsafe { GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)) }.is_err() {
        return (0, 0);
    }
    (filetime(idle), filetime(kernel) + filetime(user))
}

fn memory() -> (u8, u64, u64) {
    let mut status = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    if unsafe { GlobalMemoryStatusEx(&mut status) }.is_err() {
        return (0, 0, 0);
    }
    (
        status.dwMemoryLoad.min(100) as u8,
        status.ullTotalPhys.saturating_sub(status.ullAvailPhys) / MEGABYTE,
        status.ullTotalPhys / MEGABYTE,
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Unit {
    Percent,
    Bar,
}

impl Unit {
    fn text(self, value: u8) -> String {
        match self {
            Self::Percent => format!("{value}%"),
            Self::Bar => {
                let filled = usize::from(value) / 10;
                format!("{}{}", "#".repeat(filled), "-".repeat(10 - filled))
            }
        }
    }

    fn short(self, value: u8) -> String {
        match self {
            Self::Percent => format!("{value}%"),
            Self::Bar => format!("{}/10", value / 10),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Options {
    show_cpu: bool,
    warn: u8,
    unit: Unit,
    memory_label: String,
    interval: Duration,
    accent: [u8; 3],
    log_folder: String,
    token: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            show_cpu: true,
            warn: 80,
            unit: Unit::Percent,
            memory_label: "Memory".into(),
            interval: Duration::from_secs(2),
            accent: [79, 156, 249],
            log_folder: String::new(),
            token: false,
        }
    }
}

impl Options {
    fn apply(&mut self, settings: &Settings) {
        for (key, value) in settings.iter() {
            match (key, value) {
                ("show-cpu", SettingValue::Toggle(show)) => self.show_cpu = *show,
                ("warn-percent", SettingValue::Number(warn)) => {
                    self.warn = (*warn).clamp(1, 100) as u8
                }
                ("unit", SettingValue::Text(unit)) => {
                    self.unit = if unit.as_str() == "bar" {
                        Unit::Bar
                    } else {
                        Unit::Percent
                    };
                }
                ("label", SettingValue::Text(label)) => {
                    let label = clip(label.as_str(), api::MAX_LABEL);
                    self.memory_label = if label.trim().is_empty() {
                        "Memory".into()
                    } else {
                        label
                    };
                }
                ("sample-seconds", SettingValue::Number(seconds)) => {
                    self.interval = Duration::from_secs((*seconds).clamp(1, 10) as u64)
                }
                ("accent", SettingValue::Color(color)) => {
                    if let Some(value) = parse_color(color.as_str()) {
                        self.accent = value;
                    }
                }
                ("log-folder", SettingValue::Path(folder)) => {
                    self.log_folder = folder.as_str().to_owned()
                }
                ("token", SettingValue::Secret(token)) => self.token = !token.as_str().is_empty(),
                _ => {}
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Look {
    dark: bool,
    accent: [u8; 3],
    dpi: u16,
    reduced_motion: bool,
}

impl Default for Look {
    fn default() -> Self {
        Self {
            dark: true,
            accent: [79, 156, 249],
            dpi: 96,
            reduced_motion: false,
        }
    }
}

impl Look {
    fn apply(&mut self, environment: &api::Environment) {
        self.dark = environment.dark;
        if environment.accent != [0; 3] {
            self.accent = environment.accent;
        }
        self.dpi = environment.dpi.get();
        self.reduced_motion = environment.reduced_motion;
    }
}

struct App {
    options: Options,
    look: Look,
    sample: Sample,
    sampled_at: Instant,
    high: bool,
    memory_high: bool,
}

impl Default for App {
    fn default() -> Self {
        Self {
            options: Options::default(),
            look: Look::default(),
            sample: Sample::default(),
            sampled_at: Instant::now(),
            high: false,
            memory_high: false,
        }
    }
}

impl App {
    /// Returns the CPU value when it just crossed the warn line upward.
    fn update(&mut self, sample: Sample, now: Instant) -> Option<u8> {
        let was = self.high;
        self.sample = sample;
        self.sampled_at = now;
        self.high = sample.cpu >= self.options.warn;
        self.memory_high = sample.memory >= self.options.warn;
        (self.high && !was).then_some(sample.cpu)
    }

    fn art(&self, value: u8) -> Option<Art> {
        let mut rgb = vec![0; ART_SIDE * ART_SIDE * 3];
        let background = if self.look.dark {
            [22, 24, 30]
        } else {
            [244, 245, 248]
        };
        let height = usize::from(value) * (ART_SIDE - 2) / 100;
        for y in 0..ART_SIDE {
            for x in 0..ART_SIDE {
                let bar = x > 0 && x < ART_SIDE - 1 && y >= ART_SIDE - 1 - height;
                let color = if bar { self.options.accent } else { background };
                let at = (y * ART_SIDE + x) * 3;
                rgb[at..at + 3].copy_from_slice(&color);
            }
        }
        Art::new(ART_SIDE, &rgb).ok()
    }

    fn cpu_hover(&self, now: Instant) -> Result<HoverCard, api::Error> {
        let cpu = self.sample.cpu;
        let mut card = HoverCard::new(Text::new("System pulse")?);
        card.push(HoverRow::Text {
            label: Text::new("CPU")?,
            value: Text::new(&self.options.unit.text(cpu))?,
        })?;
        card.push(HoverRow::IconText {
            icon: Icon::Custom(CPU_ICON),
            text: Text::new(if self.high {
                "Above the warn line"
            } else {
                "Under the warn line"
            })?,
        })?;
        card.push(HoverRow::Progress {
            label: Text::new("Load")?,
            fraction: u16::from(cpu) * 10,
        })?;
        card.push(HoverRow::Line {
            text: Text::new(&clip(
                &format!(
                    "{} of {} GB in use",
                    gigabytes(self.sample.used_mb),
                    gigabytes(self.sample.total_mb)
                ),
                api::MAX_LABEL,
            ))?,
        })?;
        let position = now
            .saturating_duration_since(self.sampled_at)
            .as_millis()
            .min(u128::from(u32::MAX)) as u32;
        let duration = self
            .options
            .interval
            .as_millis()
            .clamp(1, u128::from(u32::MAX)) as u32;
        card.push(HoverRow::Timeline {
            position_ms: position.min(duration),
            duration_ms: duration,
            playing: !self.look.reduced_motion,
        })?;
        card.push(HoverRow::Text {
            label: Text::new("Display")?,
            value: Text::new(&format!(
                "{} dpi, {}",
                self.look.dpi,
                if self.look.dark { "dark" } else { "light" }
            ))?,
        })?;
        if !self.options.log_folder.is_empty() {
            card.push(HoverRow::Line {
                text: Text::new(&clip(
                    &format!("Logs: {}", self.options.log_folder),
                    api::MAX_LABEL,
                ))?,
            })?;
        }
        card.push(HoverRow::Line {
            text: Text::new(if self.options.token {
                "Token set"
            } else {
                "Token empty"
            })?,
        })?;
        Ok(card)
    }

    fn memory_hover(&self) -> Result<HoverCard, api::Error> {
        let mut card = HoverCard::new(Text::new(&self.options.memory_label)?);
        card.push(HoverRow::Text {
            label: Text::new("Memory")?,
            value: Text::new(&format!("{}%", self.sample.memory))?,
        })?;
        card.push(HoverRow::Progress {
            label: Text::new("In use")?,
            fraction: u16::from(self.sample.memory) * 10,
        })?;
        card.push(HoverRow::Line {
            text: Text::new(&clip(
                &format!(
                    "{} of {} GB",
                    gigabytes(self.sample.used_mb),
                    gigabytes(self.sample.total_mb)
                ),
                api::MAX_LABEL,
            ))?,
        })?;
        Ok(card)
    }

    fn cpu_view(&self, now: Instant) -> Result<DockView, api::Error> {
        let cpu = self.sample.cpu;
        let shown = self.options.unit.text(cpu);
        let mut buttons = Buttons::default();
        buttons.push(Button {
            icon: Icon::Custom(CPU_ICON),
            action: Some(Action::Plugin(REFRESH_CPU)),
            scroll: Some(SCROLL),
            badge: self.high.then_some(Badge::Dot),
        })?;
        let mut menu = Menu::default();
        menu.push(MenuItem::new(
            Text::new("Refresh")?,
            Action::Plugin(REFRESH_CPU),
        ))?;
        menu.push(MenuItem::Separator)?;
        menu.push(MenuItem::new(Text::new("Open Now")?, Action::OpenNow))?;
        let mut view = DockView::new(
            Text::new(&clip(
                &format!("CPU {shown} · {}", self.memory_summary()),
                api::MAX_TOOLTIP,
            ))?,
            buttons,
            menu,
        )?;
        view.card = Some(Card {
            title: Text::new("CPU")?,
            subtitle: Text::optional(&shown),
            app: None,
            art: self.art(cpu),
            icon: Some(Icon::Custom(CPU_ICON)),
            action: Some(Action::Plugin(REFRESH_CPU)),
            scroll: Some(SCROLL),
        });
        view.hover = Some(self.cpu_hover(now)?);
        view.badge = self.high.then(|| Badge::Count(u16::from(cpu)));
        Ok(view)
    }

    fn memory_view(&self) -> Result<DockView, api::Error> {
        let mut buttons = Buttons::default();
        buttons.push(Button {
            icon: Icon::CustomAccent(MEMORY_ICON),
            action: Some(Action::Plugin(REFRESH_MEMORY)),
            scroll: None,
            badge: self.memory_high.then_some(Badge::Dot),
        })?;
        let mut menu = Menu::default();
        menu.push(MenuItem::new(
            Text::new("Refresh")?,
            Action::Plugin(REFRESH_MEMORY),
        ))?;
        menu.push(MenuItem::new(Text::new("Open Now")?, Action::OpenNow))?;
        let mut view = DockView::new(
            Text::new(&clip(
                &format!("{} {}%", self.options.memory_label, self.sample.memory),
                api::MAX_TOOLTIP,
            ))?,
            buttons,
            menu,
        )?;
        view.card = Some(Card {
            title: Text::new(&self.options.memory_label)?,
            subtitle: Text::new(&format!(
                "{} / {} GB",
                gigabytes(self.sample.used_mb),
                gigabytes(self.sample.total_mb)
            ))
            .ok(),
            app: None,
            art: self.art(self.sample.memory),
            icon: Some(Icon::CustomAccent(MEMORY_ICON)),
            action: Some(Action::Plugin(REFRESH_MEMORY)),
            scroll: Some(SCROLL),
        });
        view.hover = Some(self.memory_hover()?);
        view.badge = self
            .memory_high
            .then(|| Badge::Count(u16::from(self.sample.memory)));
        Ok(view)
    }

    fn recheck(&mut self) {
        self.high = self.sample.cpu >= self.options.warn;
        self.memory_high = self.sample.memory >= self.options.warn;
    }

    fn memory_summary(&self) -> String {
        format!("{} {}%", self.options.memory_label, self.sample.memory)
    }

    fn cpu_tile(&self) -> Result<Tile, api::Error> {
        let mut tile = Tile::new(Text::new("CPU")?);
        tile.icon = Some(Icon::Custom(CPU_ICON));
        tile.state = TileState::Value(Text::new(&clip(
            &self.options.unit.short(self.sample.cpu),
            api::MAX_TILE_TEXT,
        ))?);
        tile.action = Some(REFRESH_CPU);
        Ok(tile)
    }

    fn memory_tile(&self) -> Result<Tile, api::Error> {
        let mut tile = Tile::new(Text::new(&clip(
            &self.options.memory_label,
            api::MAX_LABEL,
        ))?);
        tile.icon = Some(Icon::CustomAccent(MEMORY_ICON));
        tile.state = if self.memory_high {
            TileState::On
        } else if self.sample.total_mb == 0 {
            TileState::Off
        } else {
            TileState::Value(Text::new(&clip(
                &format!("{}%", self.sample.memory),
                api::MAX_TILE_TEXT,
            ))?)
        };
        tile.action = Some(REFRESH_MEMORY);
        Ok(tile)
    }

    fn handle(
        &mut self,
        event: PluginEvent,
        connection: &mut Plugin,
        tick: &impl Fn() -> u64,
        mut pipe: impl io::Write,
    ) -> Result<Outcome, Failure> {
        let mut outcome = Outcome::default();
        match event {
            PluginEvent::Activate {
                id,
                action,
                current,
                ..
            } => {
                let accepted = current && matches!(action, REFRESH_CPU | REFRESH_MEMORY);
                if accepted {
                    outcome.reschedule = true;
                    outcome.clear_attention = true;
                }
                write_message(&connection.reply(tick(), id, accepted)?, &mut pipe)?;
            }
            PluginEvent::Scroll {
                id,
                action,
                notches,
                current,
                ..
            } => {
                let accepted = current && action == SCROLL;
                if accepted {
                    let warn = i16::from(self.options.warn) + notches.get() * 5;
                    self.options.warn = warn.clamp(1, 100) as u8;
                    self.recheck();
                    outcome.clear_attention = true;
                }
                write_message(&connection.reply(tick(), id, accepted)?, &mut pipe)?;
            }
            PluginEvent::TileActivate {
                id,
                action,
                current,
                ..
            } => {
                let accepted = current && matches!(action, REFRESH_CPU | REFRESH_MEMORY);
                if accepted {
                    outcome.reschedule = true;
                    outcome.clear_attention = true;
                }
                write_message(&connection.reply(tick(), id, accepted)?, &mut pipe)?;
            }
            PluginEvent::NotificationActivate { id, action } => {
                let accepted = action == REFRESH_CPU;
                outcome.reschedule = accepted;
                outcome.clear_attention = accepted;
                write_message(&connection.reply(tick(), id, accepted)?, &mut pipe)?;
            }
            PluginEvent::Shortcut { id, .. } => {
                write_message(&connection.shortcut_reply(tick(), id)?, &mut pipe)?;
                write_message(
                    &connection.notify(
                        Text::new("System Pulse")?,
                        Text::new(&clip(
                            &format!("CPU {}%, memory {}%.", self.sample.cpu, self.sample.memory),
                            api::MAX_NOTICE,
                        ))?,
                        Some(REFRESH_CPU),
                    )?,
                    &mut pipe,
                )?;
                if !self.look.reduced_motion
                    && let Some(message) = connection.attention(true)?
                {
                    write_message(&message, &mut pipe)?;
                }
            }
            PluginEvent::Settings(settings) => {
                self.options.apply(&settings);
                self.recheck();
                outcome.reschedule = true;
            }
            PluginEvent::Environment(environment) => self.look.apply(&environment),
            PluginEvent::ClockActivate { id, .. } => {
                write_message(&connection.reply(tick(), id, false)?, &mut pipe)?;
            }
            PluginEvent::Query { id, .. } => {
                write_message(
                    &Message::V01(api::Route::Results {
                        id,
                        done: true,
                        items: api::LauncherItems::default(),
                    }),
                    &mut pipe,
                )?;
            }
            PluginEvent::OpenResult { id, .. } => {
                write_message(&connection.reply(tick(), id, false)?, &mut pipe)?;
            }
            PluginEvent::Initialize(_) => return Err("Unexpected Wisp plugin handshake".into()),
        }
        Ok(outcome)
    }
}

#[derive(Default)]
struct Outcome {
    reschedule: bool,
    clear_attention: bool,
}

#[derive(Default)]
struct Shown {
    cpu: Option<Option<DockView>>,
    memory: Option<Option<DockView>>,
    cpu_tile: Option<Option<Tile>>,
    memory_tile: Option<Option<Tile>>,
}

fn publish(
    app: &App,
    now: Instant,
    connection: &mut Plugin,
    mut pipe: impl io::Write,
    shown: &mut Shown,
) -> Result<(), Failure> {
    let cpu = if app.options.show_cpu {
        Some(app.cpu_view(now)?)
    } else {
        None
    };
    if shown.cpu.as_ref() != Some(&cpu) {
        shown.cpu = Some(cpu.clone());
        write_message(&connection.section_view(Section::FIRST, cpu)?, &mut pipe)?;
        if let Some(message) = connection.take_attention(Section::FIRST) {
            write_message(&message, &mut pipe)?;
        }
    }
    let memory = Section::new(1).unwrap_or(Section::FIRST);
    let memory_view = Some(app.memory_view()?);
    if shown.memory.as_ref() != Some(&memory_view) {
        shown.memory = Some(memory_view.clone());
        write_message(&connection.section_view(memory, memory_view)?, &mut pipe)?;
    }
    let cpu_tile = Some(app.cpu_tile()?);
    if shown.cpu_tile.as_ref() != Some(&cpu_tile) {
        shown.cpu_tile = Some(cpu_tile.clone());
        write_message(
            &connection.tile_view(TileIndex::FIRST, cpu_tile)?,
            &mut pipe,
        )?;
    }
    let memory_tile = Some(app.memory_tile()?);
    if shown.memory_tile.as_ref() != Some(&memory_tile) {
        shown.memory_tile = Some(memory_tile.clone());
        write_message(
            &connection.tile_view(TileIndex::new(1).unwrap_or(TileIndex::FIRST), memory_tile)?,
            &mut pipe,
        )?;
    }
    Ok(())
}

fn cpu_icon() -> Result<IconImage, api::Error> {
    const SIDE: usize = 16;
    let mut mask = [0u8; SIDE * SIDE];
    for y in 0..SIDE {
        for x in 0..SIDE {
            let body = (3..13).contains(&x) && (3..13).contains(&y);
            let border = body && (!(5..=10).contains(&x) || !(5..=10).contains(&y));
            let pins = ((x == 2 || x == 13) && (5..=10).contains(&y))
                || ((y == 2 || y == 13) && (5..=10).contains(&x));
            if border || pins {
                mask[y * SIDE + x] = 255;
            }
        }
    }
    IconImage::new(SIDE, IconFormat::Mask, &mask)
}

fn memory_icon() -> Result<IconImage, api::Error> {
    const SIDE: usize = 16;
    let mut mask = [0u8; SIDE * SIDE];
    for y in 0..SIDE {
        for x in 0..SIDE {
            let bar = (3..13).contains(&x) && matches!(y, 4 | 5 | 8 | 9 | 12);
            let edge = (3..13).contains(&x) && (4..=12).contains(&y) && (x == 3 || x == 12);
            if bar || edge {
                mask[y * SIDE + x] = 255;
            }
        }
    }
    IconImage::new(SIDE, IconFormat::Mask, &mask)
}

fn gigabytes(megabytes: u64) -> String {
    format!("{:.1}", megabytes as f64 / 1024.0)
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

    struct Fake {
        samples: Vec<Sample>,
        index: usize,
    }

    impl Sampler for Fake {
        fn sample(&mut self) -> Sample {
            let sample = self.samples[self.index.min(self.samples.len() - 1)];
            self.index += 1;
            sample
        }
    }

    fn sample(cpu: u8, memory: u8) -> Sample {
        Sample {
            cpu,
            memory,
            used_mb: 4_096,
            total_mb: 16_384,
        }
    }

    fn connect() -> Plugin {
        let mut plugin = Plugin::connected(5_000);
        let init = Message::V01(api::Route::Initialize {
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
    fn every_setting_kind_lands_in_the_options() {
        let mut options = Options::default();
        let mut settings = Settings::default();
        settings
            .push("show-cpu", SettingValue::Toggle(false))
            .unwrap();
        settings
            .push("warn-percent", SettingValue::Number(65))
            .unwrap();
        settings
            .push("unit", SettingValue::text("bar").unwrap())
            .unwrap();
        settings
            .push("label", SettingValue::text("RAM").unwrap())
            .unwrap();
        settings
            .push("sample-seconds", SettingValue::Number(5))
            .unwrap();
        settings
            .push("accent", SettingValue::color("#112233").unwrap())
            .unwrap();
        settings
            .push("log-folder", SettingValue::path("C:\\logs").unwrap())
            .unwrap();
        settings
            .push("token", SettingValue::secret("s3cret").unwrap())
            .unwrap();
        options.apply(&settings);
        assert!(!options.show_cpu);
        assert_eq!(options.warn, 65);
        assert_eq!(options.unit, Unit::Bar);
        assert_eq!(options.memory_label, "RAM");
        assert_eq!(options.interval, Duration::from_secs(5));
        assert_eq!(options.accent, [17, 34, 51]);
        assert_eq!(options.log_folder, "C:\\logs");
        assert!(options.token);
    }

    #[test]
    fn hover_card_carries_every_row_kind() {
        let mut app = App::default();
        app.update(sample(40, 30), Instant::now());
        let card = app.cpu_hover(Instant::now()).unwrap();
        let mut kinds = [false; 5];
        for row in card.rows() {
            match row {
                HoverRow::Text { .. } => kinds[0] = true,
                HoverRow::IconText { .. } => kinds[1] = true,
                HoverRow::Progress { .. } => kinds[2] = true,
                HoverRow::Line { .. } => kinds[3] = true,
                HoverRow::Timeline { .. } => kinds[4] = true,
            }
        }
        assert!(kinds.iter().all(|kind| *kind), "{kinds:?}");
    }

    #[test]
    fn notices_only_fire_when_crossing_the_warn_line_upward() {
        let mut app = App::default();
        let now = Instant::now();
        assert_eq!(app.update(sample(50, 20), now), None);
        assert_eq!(app.update(sample(85, 20), now), Some(85));
        assert_eq!(app.update(sample(90, 20), now), None);
        assert_eq!(app.update(sample(10, 20), now), None);
        assert_eq!(app.update(sample(80, 20), now), Some(80));
    }

    #[test]
    fn art_and_bars_stay_inside_their_bounds() {
        let app = App::default();
        let art = app.art(100).unwrap();
        assert_eq!(art.side(), ART_SIDE);
        assert_eq!(art.rgb().len(), ART_SIDE * ART_SIDE * 3);
        assert_eq!(Unit::Percent.text(7), "7%");
        assert_eq!(Unit::Bar.text(30), "###-------");
        assert_eq!(Unit::Bar.short(100), "10/10");
    }

    #[test]
    fn fake_samples_drive_views_settings_and_a_shortcut() {
        let mut plugin = connect();
        let (send, requests) = mpsc::channel();
        let queue = |route| send.send(Message::V01(route)).unwrap();
        let mut settings = Settings::default();
        settings
            .push("show-cpu", SettingValue::Toggle(false))
            .unwrap();
        settings
            .push("warn-percent", SettingValue::Number(50))
            .unwrap();
        queue(api::Route::Settings(settings));
        queue(api::Route::Shortcut {
            id: api::Number::new(7).unwrap(),
            shortcut: 0,
        });
        drop(send);

        let mut frames = Vec::new();
        let mut fake = Fake {
            samples: vec![sample(10, 20), sample(60, 70)],
            index: 0,
        };
        serve(
            &mut frames,
            &mut plugin,
            &requests,
            &mut fake,
            Instant::now,
            || 0,
        )
        .unwrap();
        let mut input = frames.as_slice();
        let mut hid_cpu = false;
        let mut notices = 0;
        let mut shortcuts = 0;
        while !input.is_empty() {
            let Message::V01(route) = read_message(&mut input).unwrap();
            match route {
                api::Route::DockView {
                    section,
                    view: None,
                    ..
                } if section == Section::FIRST => hid_cpu = true,
                api::Route::Notify { .. } => notices += 1,
                api::Route::ShortcutDone { .. } => shortcuts += 1,
                _ => {}
            }
        }
        assert!(hid_cpu);
        assert!(notices >= 1);
        assert_eq!(shortcuts, 1);
    }
}
