//! System Monitor: one sparkline chip for CPU, with CPU and memory history
//! in its hover card.
//!
//! Samples the system counters every two seconds and only talks to Wisp when
//! the view changes. The steady-state tick works in fixed stack buffers, so it
//! does not allocate.

use std::{
    fmt::{self, Write as _},
    io,
    mem::size_of,
    sync::mpsc,
    time::{Duration, Instant},
};

use windows::Win32::{
    Foundation::FILETIME,
    System::{
        SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX},
        Threading::GetSystemTimes,
    },
};
use wisp_plugin_api::{
    self as api, Action, Button, Buttons, DockView, Graph, HoverCard, HoverRow, Icon, IconFormat,
    IconImage, Menu, MenuItem, Message, Section, SettingValue, Text,
    lifecycle::{Plugin, PluginEvent},
};

const ID: &str = "system-monitor@wisp";
/// The registered pulse glyph, the fallback when the graph cannot draw.
const PULSE_ICON: u16 = 1;

/// CPU stays above the alert line this long before the one alert.
const ALERT_SUSTAIN: Duration = Duration::from_secs(30);
/// Samples kept for each sparkline: 48, so the window is 48 intervals.
const HISTORY: usize = api::MAX_GRAPH_SAMPLES;
const GIB: u64 = 1 << 30;

/// What the dock shows: the chip, the number, or both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DockMode {
    Graph,
    Both,
    Number,
}

/// What the chip and number report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Source {
    Cpu,
    Memory,
}

/// User settings, applied as snapshots from Wisp.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Options {
    dock: DockMode,
    source: Source,
    interval: Duration,
    /// CPU percentage that starts the alert, if any.
    alert: Option<u8>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            dock: DockMode::Graph,
            source: Source::Cpu,
            interval: Duration::from_secs(2),
            alert: None,
        }
    }
}

/// What a settings snapshot changed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Changed {
    view: bool,
    interval: bool,
    alert: bool,
}

impl Options {
    /// Applies a full snapshot and reports what it changed.
    fn apply(&mut self, settings: &api::Settings) -> Changed {
        let before = *self;
        for (key, value) in settings.iter() {
            match (key, value) {
                ("dock", SettingValue::Text(choice)) => {
                    self.dock = match choice.as_str() {
                        "both" => DockMode::Both,
                        "number" => DockMode::Number,
                        _ => DockMode::Graph,
                    };
                }
                ("source", SettingValue::Text(choice)) => {
                    self.source = if choice.as_str() == "memory" {
                        Source::Memory
                    } else {
                        Source::Cpu
                    };
                }
                ("interval", SettingValue::Text(choice)) => {
                    self.interval = match choice.as_str() {
                        "1" => Duration::from_secs(1),
                        "5" => Duration::from_secs(5),
                        _ => Duration::from_secs(2),
                    };
                }
                ("alert", SettingValue::Text(choice)) => {
                    self.alert = match choice.as_str() {
                        "80" => Some(80),
                        "90" => Some(90),
                        "95" => Some(95),
                        _ => None,
                    };
                }
                _ => {}
            }
        }
        Changed {
            view: *self != before,
            interval: self.interval != before.interval,
            alert: self.alert != before.alert,
        }
    }
}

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
    run(wisp_plugin_pipe::Pipe::open(&name)?)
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

fn run(mut pipe: wisp_plugin_pipe::Pipe) -> Result<(), Failure> {
    let started = Instant::now();
    let tick = || started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
    let mut connection = Plugin::connected(5_000);
    let init = read_message(&mut pipe)?;
    let PluginEvent::Initialize(id) = connection.received(tick(), 5_000, ID, init)? else {
        return Err("Unexpected Wisp plugin handshake".into());
    };
    write_message(&connection.reply(tick(), id, true)?, &mut pipe)?;
    write_message(
        &connection.register_icon(PULSE_ICON, pulse_icon()?)?,
        &mut pipe,
    )?;

    let (send, requests) = mpsc::sync_channel(1);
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

/// Wakes only for the sample timer or a message from Wisp.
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

    // Publish promptly even at a five-second interval, which can run past
    // Wisp's startup deadline. The first read primes the CPU counters.
    app.sample = sampler.sample();
    publish(&app, connection, &mut pipe, &mut shown)?;
    let mut next_sample = now() + app.options.interval;

    loop {
        let current = now();
        if current >= next_sample {
            let notice = app.update(sampler.sample(), current);
            next_sample = current + app.options.interval;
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
            publish(&app, connection, &mut pipe, &mut shown)?;
        }

        let wait = next_sample.saturating_duration_since(now());
        match requests.recv_timeout(wait) {
            Ok(message) => {
                let time = tick();
                let event = connection.received(time, time.saturating_add(2_000), ID, message)?;
                let changed = handle(&mut app, event, connection, &tick, &mut pipe)?;
                if changed.interval {
                    next_sample = now() + app.options.interval;
                }
                if changed.alert {
                    app.alert.reset();
                    if attention {
                        if let Some(message) = connection.attention(false)? {
                            write_message(&message, &mut pipe)?;
                        }
                        attention = false;
                    }
                }
                if changed.view {
                    publish(&app, connection, &mut pipe, &mut shown)?;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
        }
    }
}

fn handle(
    app: &mut App,
    event: PluginEvent,
    connection: &mut Plugin,
    tick: &impl Fn() -> u64,
    mut pipe: impl io::Write,
) -> Result<Changed, Failure> {
    let mut changed = Changed::default();
    match event {
        PluginEvent::Activate { id, .. }
        | PluginEvent::Scroll { id, .. }
        | PluginEvent::TileActivate { id, .. }
        | PluginEvent::NotificationActivate { id, .. }
        | PluginEvent::ClockActivate { id, .. }
        | PluginEvent::OpenResult { id, .. } => {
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
        PluginEvent::Settings(settings) => changed = app.options.apply(&settings),
        PluginEvent::Environment(_) => {}
        PluginEvent::Initialize(_) => return Err("Unexpected Wisp plugin handshake".into()),
    }
    Ok(changed)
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
}

trait Sampler {
    fn sample(&mut self) -> Sample;
}

/// Reads the same cheap counters every tick: no process snapshots, WMI or
/// performance counters.
struct System {
    last: Option<(u64, u64)>,
    sample: Sample,
}

impl System {
    fn new() -> Self {
        Self {
            last: None,
            sample: Sample::default(),
        }
    }
}

impl Sampler for System {
    fn sample(&mut self) -> Sample {
        if let Some((idle, total)) = cpu_times()
            && let Some((last_idle, last_total)) = self.last.replace((idle, total))
        {
            self.sample.cpu = cpu_percent(last_idle, last_total, idle, total);
        }
        if let Some((used, total)) = memory() {
            self.sample.memory = percent(used, total);
            self.sample.used = used;
            self.sample.total = total;
        }
        self.sample
    }
}

fn filetime(time: FILETIME) -> u64 {
    (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)
}

fn cpu_times() -> Option<(u64, u64)> {
    let (mut idle, mut kernel, mut user) = Default::default();
    if unsafe { GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)) }.is_err() {
        return None;
    }
    // Kernel time already includes idle time.
    Some((filetime(idle), filetime(kernel) + filetime(user)))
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

fn memory() -> Option<(u64, u64)> {
    let mut status = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    if unsafe { GlobalMemoryStatusEx(&mut status) }.is_err() {
        return None;
    }
    let total = status.ullTotalPhys;
    let used = total.saturating_sub(status.ullAvailPhys);
    Some((used, total))
}

fn percent(part: u64, whole: u64) -> u8 {
    if whole == 0 {
        return 0;
    }
    ((u128::from(part) * 100 + u128::from(whole) / 2) / u128::from(whole)).min(100) as u8
}

/// A ring of the newest samples, oldest first when read.
#[derive(Clone, Debug, PartialEq, Eq)]
struct History {
    cpu: [u8; HISTORY],
    memory: [u8; HISTORY],
    len: usize,
    next: usize,
}

impl Default for History {
    fn default() -> Self {
        Self {
            cpu: [0; HISTORY],
            memory: [0; HISTORY],
            len: 0,
            next: 0,
        }
    }
}

impl History {
    fn push(&mut self, cpu: u8, memory: u8) {
        self.cpu[self.next] = cpu.min(100);
        self.memory[self.next] = memory.min(100);
        self.next = (self.next + 1) % HISTORY;
        self.len = (self.len + 1).min(HISTORY);
    }

    fn graph(&self, source: Source) -> Result<Graph, api::Error> {
        match source {
            Source::Cpu => graph(&self.cpu, self.len, self.next, true),
            Source::Memory => graph(&self.memory, self.len, self.next, false),
        }
    }
}

/// Copies a ring's samples oldest first into a graph. CPU scales to the recent
/// peak, or [`GRAPH_FLOOR`] if higher, so an idle machine still shows its
/// shape. Memory is steady, so it keeps the true 0..100 scale.
fn graph(
    samples: &[u8; HISTORY],
    len: usize,
    next: usize,
    scale_to_peak: bool,
) -> Result<Graph, api::Error> {
    let slots = (0..len).map(|index| samples[(next + HISTORY - len + index) % HISTORY]);
    let ceiling = if scale_to_peak {
        u16::from(slots.clone().max().unwrap_or(0).max(GRAPH_FLOOR))
    } else {
        100
    }
    .max(1);
    let mut graph = Graph::default();
    for sample in slots {
        graph.push(((u16::from(sample) * 100 + ceiling / 2) / ceiling).min(100) as u8)?;
    }
    Ok(graph)
}

/// The lowest peak a graph is scaled to, in percent.
const GRAPH_FLOOR: u8 = 20;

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
    history: History,
    alert: Alert,
}

impl App {
    /// Stores a sample. Returns the CPU value when the alert just fired.
    fn update(&mut self, sample: Sample, now: Instant) -> Option<u8> {
        self.sample = sample;
        self.history.push(sample.cpu, sample.memory);
        self.alert
            .update(sample.cpu, self.options.alert, now)
            .then_some(sample.cpu)
    }

    /// The value the chip and number show.
    fn value(&self) -> u8 {
        match self.options.source {
            Source::Cpu => self.sample.cpu,
            Source::Memory => self.sample.memory,
        }
    }

    fn hover(&self) -> Result<HoverCard, api::Error> {
        let mut card = HoverCard::new(Text::new("System")?);
        card.push(HoverRow::Graph {
            label: Text::new("CPU")?,
            value: Text::new(percent_text(self.sample.cpu).as_str())?,
            graph: self.history.graph(Source::Cpu)?,
        })?;
        // Memory barely moves, so a bar says more than a flat graph.
        let mut memory = Buffer::<48>::new();
        let _ = write!(
            memory,
            "Memory {} \u{00b7} {}",
            percent_text(self.sample.memory).as_str(),
            memory_in_use_text(self.sample.used, self.sample.total).as_str()
        );
        card.push(HoverRow::Progress {
            label: Text::new(memory.as_str())?,
            fraction: u16::from(self.sample.memory.min(100)) * (api::PROGRESS_STEPS / 100),
        })?;
        Ok(card)
    }

    fn dock(&self) -> Result<DockView, api::Error> {
        let mut buttons = Buttons::default();
        if self.options.dock != DockMode::Number {
            buttons.push(Button {
                icon: Icon::Custom(PULSE_ICON),
                action: Some(Action::OpenApp(0)),
                scroll: None,
                badge: None,
                graph: Some(self.history.graph(self.options.source)?),
            })?;
        }
        if self.options.dock != DockMode::Graph {
            buttons.push(Button {
                icon: Icon::Label(Text::new(percent_text(self.value()).as_str())?),
                action: Some(Action::OpenApp(0)),
                scroll: None,
                badge: None,
                graph: None,
            })?;
        }
        let mut menu = Menu::default();
        menu.push(MenuItem::new(
            Text::new("Open Task Manager")?,
            Action::OpenApp(0),
        ))?;
        let mut view = DockView::new(Text::new("System")?, buttons, menu)?;
        view.hover = Some(self.hover()?);
        Ok(view)
    }
}

#[derive(Default)]
struct Shown {
    dock: Option<DockView>,
}

fn publish(
    app: &App,
    connection: &mut Plugin,
    mut pipe: impl io::Write,
    shown: &mut Shown,
) -> Result<(), Failure> {
    let dock = app.dock()?;
    if shown.dock.as_ref() != Some(&dock) {
        write_message(
            &connection.section_view(Section::FIRST, Some(dock.clone()))?,
            &mut pipe,
        )?;
        shown.dock = Some(dock);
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

/// Tenths of a gigabyte, rounded.
fn gigabyte_tenths(bytes: u64) -> u128 {
    (u128::from(bytes) * 10 + u128::from(GIB / 2)) / u128::from(GIB)
}

/// In use with one decimal, then the total in whole gigabytes as Windows
/// rounds installed memory.
fn memory_in_use_text(used: u64, total: u64) -> Buffer<40> {
    let used = gigabyte_tenths(used);
    let total = (u128::from(total) + u128::from(GIB / 2)) / u128::from(GIB);
    let mut line = Buffer::new();
    let _ = write!(line, "{}.{} of {total} GB", used / 10, used % 10);
    line
}

/// A simple heartbeat line: a flat trace with one pulse, drawn on a 16-unit
/// grid at the largest size the host takes, with 4x4 samples a pixel.
fn pulse_icon() -> Result<IconImage, api::Error> {
    const SIDE: usize = api::MAX_ICON_SIDE;
    const SAMPLES: usize = 4;
    const TRACE: &[(f32, f32)] = &[
        (1.0, 9.0),
        (5.5, 9.0),
        (6.5, 6.0),
        (7.5, 12.0),
        (8.5, 4.0),
        (9.5, 13.0),
        (10.5, 8.0),
        (11.5, 9.0),
        (15.0, 9.0),
    ];
    const HALF_WIDTH: f32 = 0.9;
    let near = |x: f32, y: f32| {
        TRACE.windows(2).any(|pair| {
            let ((ax, ay), (bx, by)) = (pair[0], pair[1]);
            let (dx, dy) = (bx - ax, by - ay);
            let t = (((x - ax) * dx + (y - ay) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
            let (nx, ny) = (ax + t * dx - x, ay + t * dy - y);
            nx * nx + ny * ny <= HALF_WIDTH * HALF_WIDTH
        })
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
                    hits += usize::from(near(px, py));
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

    fn sample(cpu: u8, memory: u8) -> Sample {
        Sample {
            cpu,
            memory,
            used: 7 * GIB + 3 * GIB / 10,
            total: 16 * GIB,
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
        assert_eq!(
            memory_in_use_text(7 * GIB, 16 * GIB).as_str(),
            "7.0 of 16 GB"
        );
        assert_eq!(
            memory_in_use_text(7 * GIB + 3 * GIB / 10, 16 * GIB).as_str(),
            "7.3 of 16 GB"
        );
        assert_eq!(memory_in_use_text(GIB, 16 * GIB).as_str(), "1.0 of 16 GB");
        assert_eq!(percent(0, 0), 0);
        assert_eq!(percent(1, 3), 33);
        assert_eq!(percent(2, 3), 67);
    }

    #[test]
    fn history_keeps_the_newest_samples_oldest_first() {
        let mut history = History::default();
        for value in 0..60u8 {
            history.push(value, value);
        }
        assert_eq!(history.len, HISTORY);
        // 12..=59 remain, scaled so the peak of 59 reaches the top.
        let cpu = history.graph(Source::Cpu).unwrap();
        assert_eq!(cpu.samples().len(), HISTORY);
        assert_eq!(cpu.samples()[0], 20);
        assert_eq!(cpu.samples()[HISTORY - 1], 100);
    }

    #[test]
    fn a_near_idle_graph_stays_low_under_the_floor() {
        let mut history = History::default();
        history.push(2, 2);
        history.push(4, 4);
        assert_eq!(history.graph(Source::Cpu).unwrap().samples(), [10, 20]);
    }

    #[test]
    fn history_starts_short_and_caps_samples() {
        let mut history = History::default();
        history.push(101, 101);
        assert_eq!(history.len, 1);
        assert_eq!(history.graph(Source::Cpu).unwrap().samples(), [100]);
        for _ in 0..HISTORY * 2 {
            history.push(50, 50);
        }
        assert_eq!(history.len, HISTORY);
        assert_eq!(
            history.graph(Source::Cpu).unwrap().samples(),
            [100; HISTORY]
        );
    }

    #[test]
    fn the_dock_is_one_graph_button_that_opens_task_manager() {
        let mut app = App::default();
        app.update(sample(23, 61), Instant::now());
        let view = app.dock().unwrap();
        assert_eq!(view.tooltip.as_str(), "System");
        let buttons = view.buttons();
        assert_eq!(buttons.len(), 1);
        let button = &buttons[0];
        assert_eq!(button.action, Some(Action::OpenApp(0)));
        assert_eq!(button.badge, None);
        assert_eq!(button.icon, Icon::Custom(PULSE_ICON));
        assert_eq!(button.graph.as_ref().unwrap().samples(), [100]);
        assert_eq!(view.menu.len(), 1);
        assert_eq!(view.menu[0].action(), Some(Action::OpenApp(0)));
    }

    #[test]
    fn the_hover_card_shows_a_cpu_graph_and_a_memory_bar() {
        let mut app = App::default();
        for value in [10, 20, 23] {
            app.update(sample(value, 61), Instant::now());
        }
        let card = app.hover().unwrap();
        assert_eq!(card.title.as_str(), "System");
        let rows: Vec<_> = card.rows().collect();
        assert_eq!(rows.len(), 2);
        assert!(matches!(rows[0], HoverRow::Graph { label, value, graph }
            if label.as_str() == "CPU" && value.as_str() == "23%"
                && graph.samples() == [43, 87, 100]));
        assert!(matches!(rows[1], HoverRow::Progress { label, fraction }
            if label.as_str() == "Memory 61% \u{00b7} 7.3 of 16 GB" && *fraction == 610));
    }

    #[test]
    fn publish_only_writes_when_the_view_changes() {
        let mut plugin = connect();
        let mut app = App::default();
        app.update(sample(23, 61), Instant::now());
        let mut shown = Shown::default();
        let mut frames = Vec::new();

        publish(&app, &mut plugin, &mut frames, &mut shown).unwrap();
        assert!(!frames.is_empty());

        frames.clear();
        publish(&app, &mut plugin, &mut frames, &mut shown).unwrap();
        assert!(frames.is_empty());

        app.update(sample(24, 61), Instant::now());
        publish(&app, &mut plugin, &mut frames, &mut shown).unwrap();
        assert!(!frames.is_empty());
    }

    fn settings(entries: &[(&str, SettingValue)]) -> api::Settings {
        let mut settings = api::Settings::default();
        for (key, value) in entries {
            settings.push(key, value.clone()).unwrap();
        }
        settings
    }

    #[test]
    fn dock_setting_picks_the_chip_the_number_or_both() {
        let mut app = App::default();
        app.update(sample(7, 8), Instant::now());

        // The default is the chip alone.
        let view = app.dock().unwrap();
        assert_eq!(view.buttons().len(), 1);
        assert_eq!(view.buttons()[0].icon, Icon::Custom(PULSE_ICON));

        let changed = app
            .options
            .apply(&settings(&[("dock", SettingValue::text("both").unwrap())]));
        assert!(changed.view);
        let view = app.dock().unwrap();
        assert_eq!(view.buttons().len(), 2);
        assert_eq!(view.buttons()[0].graph.as_ref().unwrap().samples(), [35]);
        assert_eq!(
            view.buttons()[1].icon,
            Icon::Label(Text::new("7%").unwrap())
        );
        assert_eq!(view.buttons()[1].action, Some(Action::OpenApp(0)));
        assert!(view.buttons()[1].graph.is_none());

        app.options.apply(&settings(&[(
            "dock",
            SettingValue::text("number").unwrap(),
        )]));
        let view = app.dock().unwrap();
        assert_eq!(view.buttons().len(), 1);
        assert_eq!(
            view.buttons()[0].icon,
            Icon::Label(Text::new("7%").unwrap())
        );
        assert!(view.buttons()[0].graph.is_none());
    }

    #[test]
    fn source_setting_picks_what_the_chip_and_number_show() {
        let mut app = App::default();
        app.update(sample(25, 60), Instant::now());

        let changed = app.options.apply(&settings(&[(
            "source",
            SettingValue::text("memory").unwrap(),
        )]));
        assert!(changed.view);
        let view = app.dock().unwrap();
        // Memory keeps the true scale, so one 60% sample stays at 60.
        assert_eq!(view.buttons()[0].graph.as_ref().unwrap().samples(), [60]);

        app.options.apply(&settings(&[(
            "dock",
            SettingValue::text("number").unwrap(),
        )]));
        let view = app.dock().unwrap();
        assert_eq!(
            view.buttons()[0].icon,
            Icon::Label(Text::new("60%").unwrap())
        );
    }

    #[test]
    fn the_memory_graph_keeps_the_true_scale_while_cpu_scales_to_its_peak() {
        let mut history = History::default();
        history.push(40, 50);
        assert_eq!(history.graph(Source::Cpu).unwrap().samples(), [100]);
        assert_eq!(history.graph(Source::Memory).unwrap().samples(), [50]);
    }

    #[test]
    fn interval_setting_changes_the_sample_period() {
        let mut options = Options::default();
        assert_eq!(options.interval, Duration::from_secs(2));
        let changed = options.apply(&settings(&[("interval", SettingValue::text("5").unwrap())]));
        assert!(changed.interval);
        assert_eq!(options.interval, Duration::from_secs(5));
        // The same value again changes nothing.
        let changed = options.apply(&settings(&[("interval", SettingValue::text("5").unwrap())]));
        assert!(!changed.interval);
        options.apply(&settings(&[("interval", SettingValue::text("1").unwrap())]));
        assert_eq!(options.interval, Duration::from_secs(1));
    }

    #[test]
    fn alert_setting_chooses_the_line() {
        let mut options = Options::default();
        assert_eq!(options.alert, None);
        for (choice, line) in [
            ("80", Some(80)),
            ("90", Some(90)),
            ("95", Some(95)),
            ("off", None),
        ] {
            options.apply(&settings(&[("alert", SettingValue::text(choice).unwrap())]));
            assert_eq!(options.alert, line, "{choice}");
        }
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
        assert!(!alert.update(90, Some(80), start + Duration::from_secs(50)));
        assert!(alert.update(90, Some(80), start + Duration::from_secs(51)));
    }

    #[test]
    fn a_settings_event_applies_while_running() {
        let mut plugin = connect();
        let mut app = App::default();
        app.update(sample(7, 8), Instant::now());
        let mut frames = Vec::new();
        let changed = handle(
            &mut app,
            PluginEvent::Settings(settings(&[
                ("dock", SettingValue::text("number").unwrap()),
                ("interval", SettingValue::text("5").unwrap()),
            ])),
            &mut plugin,
            &|| 0,
            &mut frames,
        )
        .unwrap();
        assert!(changed.view && changed.interval && !changed.alert);
        // Settings need no reply.
        assert!(frames.is_empty());
        assert_eq!(app.options.dock, DockMode::Number);
        assert_eq!(app.options.interval, Duration::from_secs(5));
    }
}
