//! System Monitor: CPU and memory in one dock section, plus two Now tiles.
//!
//! Samples the system counters every two seconds and only talks to Wisp when
//! a displayed value changes. The steady-state tick formats numbers into
//! fixed stack buffers, so it does not allocate.

mod pipe;

use std::fmt::{self, Write as _};
use std::io;
use std::mem::size_of;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use windows::Win32::{
    Foundation::FILETIME,
    System::{
        SystemInformation::{GetTickCount64, GlobalMemoryStatusEx, MEMORYSTATUSEX},
        Threading::GetSystemTimes,
    },
};
use wisp_plugin_api::{
    self as api, Action, Badge, Button, Buttons, DockView, HoverCard, HoverRow, Icon, IconFormat,
    IconImage, Menu, MenuItem, Message, Section, SettingValue, Settings, Text, Tile, TileIndex,
    TileState,
    lifecycle::{Plugin, PluginEvent},
};

const ID: &str = "system-monitor@wisp";
const CPU_ICON: u16 = 1;
const MEMORY_ICON: u16 = 2;

/// How often the counters are read once running.
const SAMPLE: Duration = Duration::from_secs(2);
/// CPU stays above the alert line this long before the one alert.
const ALERT_SUSTAIN: Duration = Duration::from_secs(30);
const GIB: u64 = 1 << 30;
const SECONDS_PER_DAY: u64 = 24 * 60 * 60;

type Failure = Box<dyn std::error::Error>;

fn main() -> Result<(), Failure> {
    let mut args = std::env::args_os().skip(1);
    let usage = "Wisp starts this companion with --pipe <name> [--data <path>]";
    let (Some(flag), Some(name)) = (args.next(), args.next()) else {
        return Err(usage.into());
    };
    // System Monitor keeps nothing on disk, so its data folder goes unused.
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
        .name("Wisp system monitor input".into())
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
    let mut attention = false;
    let mut sampled = false;

    // Prime the CPU counters so the first published value covers a full
    // interval instead of reporting an empty delta as 0%.
    let _ = sampler.sample();
    let mut next_sample = now() + SAMPLE;

    loop {
        let current = now();
        if current >= next_sample {
            let notice = app.update(sampler.sample(), current);
            next_sample = current + SAMPLE;
            sampled = true;
            if let Some(cpu) = notice {
                write_message(
                    &connection.notify(
                        Text::new("System Monitor")?,
                        Text::new(alert_body(cpu, app.options.alert).as_str())?,
                        None,
                    )?,
                    &mut pipe,
                )?;
                if let Some(message) = connection.attention(true)? {
                    write_message(&message, &mut pipe)?;
                }
                attention = true;
            } else if attention && !app.alert.active() {
                if let Some(message) = connection.attention(false)? {
                    write_message(&message, &mut pipe)?;
                }
                attention = false;
            }
        }

        if sampled {
            publish(&app, connection, &mut pipe, &mut shown)?;
        }

        let wait = next_sample.saturating_duration_since(now());
        match requests.recv_timeout(wait) {
            Ok(message) => {
                let time = tick();
                let event = connection.received(time, time.saturating_add(2_000), ID, message)?;
                let outcome = app.handle(event, connection, &tick, &mut pipe)?;
                if outcome.clear_attention && attention {
                    if let Some(message) = connection.attention(false)? {
                        write_message(&message, &mut pipe)?;
                    }
                    attention = false;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
        }
    }
}

fn alert_body(cpu: u8, threshold: Option<u8>) -> Buffer<160> {
    let seconds = ALERT_SUSTAIN.as_secs();
    let mut line = Buffer::new();
    let _ = match threshold {
        Some(threshold) => write!(
            line,
            "CPU has been above {threshold}% for {seconds} seconds (now {cpu}%)."
        ),
        None => write!(
            line,
            "CPU has been busy for {seconds} seconds (now {cpu}%)."
        ),
    };
    line
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Sample {
    cpu: u8,
    memory: u8,
    used: u64,
    total: u64,
    uptime: u64,
}

trait Sampler {
    fn sample(&mut self) -> Sample;
}

/// Reads the same cheap counters every tick: no process snapshots, WMI or
/// performance counters.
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
        let (idle, total) = cpu_times();
        let cpu = match self.last.replace((idle, total)) {
            Some((last_idle, last_total)) => cpu_percent(last_idle, last_total, idle, total),
            None => 0,
        };
        let (memory, used, total) = memory();
        Sample {
            cpu,
            memory,
            used,
            total,
            uptime: unsafe { GetTickCount64() } / 1000,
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
    // Kernel time already includes idle time.
    (filetime(idle), filetime(kernel) + filetime(user))
}

fn cpu_percent(last_idle: u64, last_total: u64, idle: u64, total: u64) -> u8 {
    let elapsed = total.saturating_sub(last_total);
    if elapsed == 0 {
        return 0;
    }
    let idle = idle.saturating_sub(last_idle).min(elapsed);
    let busy = elapsed - idle;
    ((u128::from(busy) * 100 + u128::from(elapsed) / 2) / u128::from(elapsed)).min(100) as u8
}

fn memory() -> (u8, u64, u64) {
    let mut status = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    if unsafe { GlobalMemoryStatusEx(&mut status) }.is_err() {
        return (0, 0, 0);
    }
    let total = status.ullTotalPhys;
    let used = total.saturating_sub(status.ullAvailPhys);
    (percent(used, total), used, total)
}

fn percent(part: u64, whole: u64) -> u8 {
    if whole == 0 {
        return 0;
    }
    ((u128::from(part) * 100 + u128::from(whole) / 2) / u128::from(whole)).min(100) as u8
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Show {
    #[default]
    Both,
    Cpu,
    Memory,
}

impl Show {
    fn cpu(self) -> bool {
        self != Self::Memory
    }

    fn memory(self) -> bool {
        self != Self::Cpu
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Options {
    show: Show,
    /// CPU percentage that starts the alert, if any.
    alert: Option<u8>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            show: Show::Both,
            alert: None,
        }
    }
}

impl Options {
    /// Applies a full snapshot. Returns true when the alert line changed, so
    /// the pending alert can start over.
    fn apply(&mut self, settings: &Settings) -> bool {
        let mut alert_changed = false;
        for (key, value) in settings.iter() {
            match (key, value) {
                ("show", SettingValue::Text(choice)) => {
                    self.show = match choice.as_str() {
                        "cpu" => Show::Cpu,
                        "memory" => Show::Memory,
                        _ => Show::Both,
                    };
                }
                ("alert-cpu", SettingValue::Text(choice)) => {
                    let alert = match choice.as_str() {
                        "80" => Some(80),
                        "90" => Some(90),
                        "95" => Some(95),
                        _ => None,
                    };
                    alert_changed |= alert != self.alert;
                    self.alert = alert;
                }
                _ => {}
            }
        }
        alert_changed
    }
}

/// The one-alert-per-crossing state machine. It fires once after the CPU has
/// stayed at or above the line for [`ALERT_SUSTAIN`], and re-arms only after
/// the CPU drops below the line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Alert {
    above_since: Option<Instant>,
    fired: bool,
}

impl Alert {
    fn reset(&mut self) {
        *self = Self::default();
    }

    /// Returns true on the tick that fires the alert.
    fn update(&mut self, cpu: u8, threshold: Option<u8>, now: Instant) -> bool {
        let Some(threshold) = threshold else {
            self.reset();
            return false;
        };
        if cpu < threshold {
            self.reset();
            return false;
        }
        let since = *self.above_since.get_or_insert(now);
        if self.fired || now.saturating_duration_since(since) < ALERT_SUSTAIN {
            return false;
        }
        self.fired = true;
        true
    }

    fn active(&self) -> bool {
        self.fired
    }
}

#[derive(Default)]
struct App {
    options: Options,
    sample: Sample,
    alert: Alert,
}

impl App {
    /// Stores a sample. Returns the CPU value when the alert just fired.
    fn update(&mut self, sample: Sample, now: Instant) -> Option<u8> {
        self.sample = sample;
        self.alert
            .update(sample.cpu, self.options.alert, now)
            .then_some(sample.cpu)
    }

    fn tooltip(&self) -> Result<Text<{ api::MAX_TOOLTIP }>, api::Error> {
        let mut line = Buffer::<64>::new();
        let _ = match self.options.show {
            Show::Both => write!(
                line,
                "CPU {}% · Memory {}%",
                self.sample.cpu, self.sample.memory
            ),
            Show::Cpu => write!(line, "CPU {}%", self.sample.cpu),
            Show::Memory => write!(line, "Memory {}%", self.sample.memory),
        };
        Text::new(line.as_str())
    }

    fn hover(&self) -> Result<HoverCard, api::Error> {
        let mut card = HoverCard::new(Text::new("System Monitor")?);
        let cpu = percent_text(self.sample.cpu);
        card.push(HoverRow::Text {
            label: Text::new("CPU")?,
            value: Text::new(cpu.as_str())?,
        })?;
        card.push(HoverRow::Progress {
            label: Text::new("CPU load")?,
            fraction: u16::from(self.sample.cpu) * 10,
        })?;
        let memory = memory_text(self.sample.used, self.sample.total);
        card.push(HoverRow::Text {
            label: Text::new("Memory")?,
            value: Text::new(memory.as_str())?,
        })?;
        card.push(HoverRow::Progress {
            label: Text::new("Memory in use")?,
            fraction: u16::from(self.sample.memory) * 10,
        })?;
        let uptime = uptime_text(self.sample.uptime);
        let mut line = Buffer::<48>::new();
        let _ = write!(line, "Uptime {}", uptime);
        card.push(HoverRow::Line {
            text: Text::new(line.as_str())?,
        })?;
        Ok(card)
    }

    fn dock(&self) -> Result<Option<DockView>, api::Error> {
        let mut buttons = Buttons::default();
        if self.options.show.cpu() {
            buttons.push(Button {
                icon: Icon::Label(Text::new(percent_text(self.sample.cpu).as_str())?),
                action: None,
                scroll: None,
                badge: self.alert.active().then_some(Badge::Dot),
            })?;
        }
        if self.options.show.memory() {
            buttons.push(Button {
                icon: Icon::Label(Text::new(percent_text(self.sample.memory).as_str())?),
                action: None,
                scroll: None,
                badge: None,
            })?;
        }
        let mut menu = Menu::default();
        menu.push(MenuItem::new(Text::new("Open Now")?, Action::OpenNow))?;
        let mut view = DockView::new(self.tooltip()?, buttons, menu)?;
        view.hover = Some(self.hover()?);
        Ok(Some(view))
    }

    fn cpu_tile(&self) -> Result<Tile, api::Error> {
        let mut tile = Tile::new(Text::new("CPU")?);
        tile.icon = Some(Icon::Custom(CPU_ICON));
        tile.state = TileState::Value(Text::new(percent_text(self.sample.cpu).as_str())?);
        Ok(tile)
    }

    fn memory_tile(&self) -> Result<Tile, api::Error> {
        let mut tile = Tile::new(Text::new("Memory")?);
        tile.icon = Some(Icon::Custom(MEMORY_ICON));
        tile.state = TileState::Value(Text::new(percent_text(self.sample.memory).as_str())?);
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
            PluginEvent::Activate { id, .. } => {
                write_message(&connection.reply(tick(), id, false)?, &mut pipe)?;
            }
            PluginEvent::Scroll { id, .. }
            | PluginEvent::TileActivate { id, .. }
            | PluginEvent::NotificationActivate { id, .. }
            | PluginEvent::ClockActivate { id, .. } => {
                write_message(&connection.reply(tick(), id, false)?, &mut pipe)?;
            }
            PluginEvent::Shortcut { id, .. } => {
                write_message(&connection.shortcut_reply(tick(), id)?, &mut pipe)?;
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
            PluginEvent::Settings(settings) => {
                if self.options.apply(&settings) {
                    self.alert.reset();
                    outcome.clear_attention = true;
                }
            }
            PluginEvent::Environment(_) => {}
            PluginEvent::Initialize(_) => return Err("Unexpected Wisp plugin handshake".into()),
        }
        Ok(outcome)
    }
}

#[derive(Default)]
struct Outcome {
    clear_attention: bool,
}

#[derive(Default)]
struct Shown {
    dock: Option<Option<DockView>>,
    cpu_tile: Option<Option<Tile>>,
    memory_tile: Option<Option<Tile>>,
}

fn publish(
    app: &App,
    connection: &mut Plugin,
    mut pipe: impl io::Write,
    shown: &mut Shown,
) -> Result<(), Failure> {
    let dock = app.dock()?;
    if shown.dock.as_ref() != Some(&dock) {
        shown.dock = Some(dock.clone());
        write_message(&connection.section_view(Section::FIRST, dock)?, &mut pipe)?;
        if let Some(message) = connection.take_attention(Section::FIRST) {
            write_message(&message, &mut pipe)?;
        }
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

/// A fixed-capacity text buffer. Formatting into it never allocates.
struct Buffer<const N: usize> {
    bytes: [u8; N],
    len: usize,
}

impl<const N: usize> Buffer<N> {
    fn new() -> Self {
        Self {
            bytes: [0; N],
            len: 0,
        }
    }

    fn as_str(&self) -> &str {
        std::str::from_utf8(&self.bytes[..self.len]).unwrap_or("")
    }
}

impl<const N: usize> fmt::Write for Buffer<N> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let end = self.len + text.len();
        if end > N {
            return Err(fmt::Error);
        }
        self.bytes[self.len..end].copy_from_slice(text.as_bytes());
        self.len = end;
        Ok(())
    }
}

impl<const N: usize> fmt::Display for Buffer<N> {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output.write_str(self.as_str())
    }
}

fn percent_text(value: u8) -> Buffer<4> {
    let mut line = Buffer::new();
    let _ = write!(line, "{value}%");
    line
}

/// Bytes as gigabytes with one decimal, using integer tenths.
fn gigabytes_text(bytes: u64) -> Buffer<20> {
    let tenths = (u128::from(bytes) * 10 + u128::from(GIB / 2)) / u128::from(GIB);
    let mut line = Buffer::new();
    let _ = write!(line, "{}.{}", tenths / 10, tenths % 10);
    line
}

fn memory_text(used: u64, total: u64) -> Buffer<40> {
    let mut line = Buffer::new();
    let _ = write!(
        line,
        "{} / {} GB",
        gigabytes_text(used),
        gigabytes_text(total)
    );
    line
}

fn uptime_text(seconds: u64) -> Buffer<32> {
    let days = seconds / SECONDS_PER_DAY;
    let hours = seconds % SECONDS_PER_DAY / 3_600;
    let minutes = seconds % 3_600 / 60;
    let mut line = Buffer::new();
    let _ = if days > 0 {
        write!(line, "{days}d {hours}h {minutes}m")
    } else if hours > 0 {
        write!(line, "{hours}h {minutes}m")
    } else if minutes > 0 {
        write!(line, "{minutes}m")
    } else {
        write!(line, "<1m")
    };
    line
}

fn cpu_icon() -> Result<IconImage, api::Error> {
    const SIDE: usize = 16;
    let mut mask = [0u8; SIDE * SIDE];
    for y in 0..SIDE {
        for x in 0..SIDE {
            let body = (4..=11).contains(&x) && (4..=11).contains(&y);
            let border = body && (x == 4 || x == 11 || y == 4 || y == 11);
            let die = (7..=8).contains(&x) && (7..=8).contains(&y);
            let pin = ((x == 6 || x == 9) && ((2..=3).contains(&y) || (12..=13).contains(&y)))
                || ((y == 6 || y == 9) && ((2..=3).contains(&x) || (12..=13).contains(&x)));
            if border || die || pin {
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
            let outline = (2..=13).contains(&x)
                && (4..=10).contains(&y)
                && (x == 2 || x == 13 || y == 4 || y == 10);
            let chip = matches!(x, 4 | 5 | 7 | 8 | 10 | 11) && (6..=8).contains(&y);
            let pin = y == 11 && matches!(x, 3 | 6 | 9 | 12);
            if outline || chip || pin {
                mask[y * SIDE + x] = 255;
            }
        }
    }
    IconImage::new(SIDE, IconFormat::Mask, &mask)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(cpu: u8, memory: u8) -> Sample {
        Sample {
            cpu,
            memory,
            used: 8 * GIB,
            total: 16 * GIB,
            uptime: 3_600 + 12 * 60,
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

    fn view_frames(frames: &[u8]) -> usize {
        let mut input = frames;
        let mut count = 0;
        while !input.is_empty() {
            let Message::V01(route) = read_message(&mut input).unwrap();
            if matches!(
                route,
                api::Route::DockView { .. } | api::Route::TileView { .. }
            ) {
                count += 1;
            }
        }
        count
    }

    #[test]
    fn cpu_percent_is_busy_time_over_the_interval() {
        assert_eq!(cpu_percent(0, 0, 250, 1_000), 75);
        assert_eq!(cpu_percent(0, 0, 1_000, 1_000), 0);
        assert_eq!(cpu_percent(0, 0, 0, 0), 0);
        assert_eq!(cpu_percent(900, 1_000, 950, 1_100), 50);
        // A repeated read has no interval to average.
        assert_eq!(cpu_percent(0, 100, 60, 100), 0);
        // Idle time can never exceed the whole interval.
        assert_eq!(cpu_percent(0, 0, 1_200, 1_000), 0);
    }

    #[test]
    fn values_keep_their_decided_precision() {
        assert_eq!(percent_text(0).as_str(), "0%");
        assert_eq!(percent_text(100).as_str(), "100%");
        assert_eq!(gigabytes_text(0).as_str(), "0.0");
        assert_eq!(gigabytes_text(GIB).as_str(), "1.0");
        assert_eq!(gigabytes_text(16 * GIB + GIB / 10).as_str(), "16.1");
        assert_eq!(memory_text(4 * GIB, 16 * GIB).as_str(), "4.0 / 16.0 GB");
        assert_eq!(percent(0, 0), 0);
        assert_eq!(percent(1, 3), 33);
        assert_eq!(percent(2, 3), 67);
    }

    #[test]
    fn uptime_drops_empty_units() {
        assert_eq!(uptime_text(0).as_str(), "<1m");
        assert_eq!(uptime_text(59).as_str(), "<1m");
        assert_eq!(uptime_text(60).as_str(), "1m");
        assert_eq!(uptime_text(3_600 + 12 * 60).as_str(), "1h 12m");
        assert_eq!(
            uptime_text(2 * SECONDS_PER_DAY + 3 * 3_600 + 4 * 60).as_str(),
            "2d 3h 4m"
        );
    }

    #[test]
    fn settings_pick_what_shows_and_the_alert_line() {
        let mut options = Options::default();
        let mut settings = Settings::default();
        settings
            .push("show", SettingValue::text("memory").unwrap())
            .unwrap();
        settings
            .push("alert-cpu", SettingValue::text("90").unwrap())
            .unwrap();
        assert!(options.apply(&settings));
        assert_eq!(options.show, Show::Memory);
        assert_eq!(options.alert, Some(90));
        // A full snapshot with the same values changes nothing.
        assert!(!options.apply(&settings));

        let mut off = Settings::default();
        off.push("alert-cpu", SettingValue::text("off").unwrap())
            .unwrap();
        assert!(options.apply(&off));
        assert_eq!(options.alert, None);
        // Unknown choices fall back to the defaults.
        let mut odd = Settings::default();
        odd.push("show", SettingValue::text("everything").unwrap())
            .unwrap();
        odd.push("alert-cpu", SettingValue::text("70").unwrap())
            .unwrap();
        assert!(!options.apply(&odd));
        assert_eq!(options.show, Show::Both);
        assert_eq!(options.alert, None);
    }

    #[test]
    fn alert_needs_thirty_seconds_and_rearms_after_dropping() {
        let start = Instant::now();
        let mut alert = Alert::default();
        assert!(!alert.update(85, Some(80), start));
        assert!(!alert.update(85, Some(80), start + Duration::from_secs(29)));
        assert!(alert.update(85, Some(80), start + ALERT_SUSTAIN));
        // Already fired: no second alert while it stays high.
        assert!(!alert.update(95, Some(80), start + Duration::from_secs(40)));
        assert!(alert.active());
        // Dropping below the line re-arms it.
        assert!(!alert.update(79, Some(80), start + Duration::from_secs(41)));
        assert!(!alert.active());
        assert!(!alert.update(85, Some(80), start + Duration::from_secs(42)));
        assert!(!alert.update(85, Some(80), start + Duration::from_secs(71)));
        assert!(alert.update(85, Some(80), start + Duration::from_secs(72)));
    }

    #[test]
    fn turning_the_alert_off_or_changing_it_restarts_the_wait() {
        let start = Instant::now();
        let mut alert = Alert::default();
        assert!(!alert.update(90, Some(80), start));
        assert!(!alert.update(90, None, start + Duration::from_secs(20)));
        assert!(!alert.update(90, Some(80), start + Duration::from_secs(21)));
        // The 30 seconds start over at the new setting.
        assert!(!alert.update(90, Some(80), start + Duration::from_secs(50)));
        assert!(alert.update(90, Some(80), start + Duration::from_secs(51)));
    }

    #[test]
    fn publish_only_writes_when_a_displayed_value_changes() {
        let mut plugin = connect();
        let mut app = App::default();
        app.update(sample(23, 61), Instant::now());
        let mut shown = Shown::default();
        let mut frames = Vec::new();

        publish(&app, &mut plugin, &mut frames, &mut shown).unwrap();
        // The dock section and both Now tiles.
        assert_eq!(view_frames(&frames), 3);

        frames.clear();
        publish(&app, &mut plugin, &mut frames, &mut shown).unwrap();
        assert!(frames.is_empty());

        // A CPU change touches the section and the CPU tile, not the memory tile.
        app.update(sample(24, 61), Instant::now());
        publish(&app, &mut plugin, &mut frames, &mut shown).unwrap();
        assert_eq!(view_frames(&frames), 2);
    }

    #[test]
    fn dock_labels_follow_the_show_setting() {
        let mut app = App::default();
        app.update(sample(7, 8), Instant::now());
        let labels = |view: Option<DockView>| {
            view.unwrap()
                .buttons()
                .iter()
                .map(|button| match &button.icon {
                    Icon::Label(text) => text.as_str().to_owned(),
                    other => panic!("unexpected icon {other:?}"),
                })
                .collect::<Vec<_>>()
        };

        app.options.show = Show::Both;
        assert_eq!(labels(app.dock().unwrap()), ["7%", "8%"]);
        assert_eq!(
            app.dock().unwrap().unwrap().tooltip.as_str(),
            "CPU 7% · Memory 8%"
        );
        app.options.show = Show::Cpu;
        assert_eq!(labels(app.dock().unwrap()), ["7%"]);
        assert_eq!(app.dock().unwrap().unwrap().tooltip.as_str(), "CPU 7%");
        app.options.show = Show::Memory;
        assert_eq!(labels(app.dock().unwrap()), ["8%"]);
        assert_eq!(app.dock().unwrap().unwrap().tooltip.as_str(), "Memory 8%");
    }

    #[test]
    fn tiles_and_hover_show_the_same_sample() {
        let mut app = App::default();
        app.update(sample(23, 61), Instant::now());

        let cpu = app.cpu_tile().unwrap();
        assert_eq!(cpu.label.as_str(), "CPU");
        assert_eq!(cpu.state, TileState::Value(Text::new("23%").unwrap()));
        let memory = app.memory_tile().unwrap();
        assert_eq!(memory.label.as_str(), "Memory");
        assert_eq!(memory.state, TileState::Value(Text::new("61%").unwrap()));

        let card = app.hover().unwrap();
        let rows: Vec<_> = card.rows().collect();
        assert!(matches!(rows[0], HoverRow::Text { label, value }
            if label.as_str() == "CPU" && value.as_str() == "23%"));
        assert!(matches!(rows[1], HoverRow::Progress { fraction: 230, .. }));
        assert!(matches!(rows[2], HoverRow::Text { label, value }
            if label.as_str() == "Memory" && value.as_str() == "8.0 / 16.0 GB"));
        assert!(matches!(rows[3], HoverRow::Progress { fraction: 610, .. }));
        assert!(matches!(rows[4], HoverRow::Line { text }
            if text.as_str() == "Uptime 1h 12m"));
    }
}
