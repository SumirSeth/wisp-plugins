//! System Monitor: one sparkline chip for CPU, with CPU and memory history
//! in its hover card.
//!
//! Samples the system counters every two seconds and only talks to Wisp when
//! the view changes. The steady-state tick works in fixed stack buffers, so it
//! does not allocate.

mod pipe;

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
    IconImage, Menu, MenuItem, Message, Section, Text,
    lifecycle::{Plugin, PluginEvent},
};

const ID: &str = "system-monitor@wisp";
/// The registered pulse glyph, the fallback when the graph cannot draw.
const PULSE_ICON: u16 = 1;

/// How often the counters are read once running.
const SAMPLE: Duration = Duration::from_secs(2);
/// Samples kept for each sparkline: about 96 seconds.
const HISTORY: usize = api::MAX_GRAPH_SAMPLES;
const GIB: u64 = 1 << 30;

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
    write_message(
        &connection.register_icon(PULSE_ICON, pulse_icon()?)?,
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

    // Prime the CPU counters so the first sample covers a full interval
    // instead of reporting an empty delta as 0%.
    let _ = sampler.sample();
    let mut next_sample = now() + SAMPLE;

    loop {
        let current = now();
        if current >= next_sample {
            app.update(sampler.sample());
            next_sample = current + SAMPLE;
            publish(&app, connection, &mut pipe, &mut shown)?;
        }

        let wait = next_sample.saturating_duration_since(now());
        match requests.recv_timeout(wait) {
            Ok(message) => {
                let time = tick();
                let event = connection.received(time, time.saturating_add(2_000), ID, message)?;
                handle(event, connection, &tick, &mut pipe)?;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
        }
    }
}

fn handle(
    event: PluginEvent,
    connection: &mut Plugin,
    tick: &impl Fn() -> u64,
    mut pipe: impl io::Write,
) -> Result<(), Failure> {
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
        PluginEvent::Settings(_) | PluginEvent::Environment(_) => {}
        PluginEvent::Initialize(_) => return Err("Unexpected Wisp plugin handshake".into()),
    }
    Ok(())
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

/// A ring of the newest samples, oldest first when read.
#[derive(Clone, Debug, PartialEq, Eq)]
struct History {
    cpu: [u8; HISTORY],
    len: usize,
    next: usize,
}

impl Default for History {
    fn default() -> Self {
        Self {
            cpu: [0; HISTORY],
            len: 0,
            next: 0,
        }
    }
}

impl History {
    fn push(&mut self, cpu: u8) {
        self.cpu[self.next] = cpu.min(100);
        self.next = (self.next + 1) % HISTORY;
        self.len = (self.len + 1).min(HISTORY);
    }

    /// The CPU history scaled to its recent peak, so an idle machine still
    /// shows its shape while the floor keeps a near-idle line low and calm.
    fn cpu_graph(&self) -> Result<Graph, api::Error> {
        graph(&self.cpu, self.len, self.next)
    }
}

/// Copies a ring's samples oldest first into a graph, scaled so the peak,
/// or [`GRAPH_FLOOR`] if higher, reaches the top.
fn graph(samples: &[u8; HISTORY], len: usize, next: usize) -> Result<Graph, api::Error> {
    let slots = (0..len).map(|index| samples[(next + HISTORY - len + index) % HISTORY]);
    let ceiling = u16::from(slots.clone().max().unwrap_or(0).max(GRAPH_FLOOR));
    let mut graph = Graph::default();
    for sample in slots {
        graph.push(((u16::from(sample) * 100 + ceiling / 2) / ceiling).min(100) as u8)?;
    }
    Ok(graph)
}

/// The lowest peak a graph is scaled to, in percent.
const GRAPH_FLOOR: u8 = 20;

#[derive(Default)]
struct App {
    sample: Sample,
    history: History,
}

impl App {
    fn update(&mut self, sample: Sample) {
        self.sample = sample;
        self.history.push(sample.cpu);
    }

    fn hover(&self) -> Result<HoverCard, api::Error> {
        let mut card = HoverCard::new(Text::new("System")?);
        card.push(HoverRow::Graph {
            label: Text::new("CPU")?,
            value: Text::new(percent_text(self.sample.cpu).as_str())?,
            graph: self.history.cpu_graph()?,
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
        buttons.push(Button {
            icon: Icon::Custom(PULSE_ICON),
            action: Some(Action::OpenApp(0)),
            scroll: None,
            badge: None,
            graph: Some(self.history.cpu_graph()?),
        })?;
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

/// A simple heartbeat line: a flat trace with one pulse.
fn pulse_icon() -> Result<IconImage, api::Error> {
    const SIDE: usize = 16;
    const TRACE: &[(usize, usize)] = &[
        (1, 8),
        (2, 8),
        (3, 8),
        (4, 8),
        (5, 8),
        (6, 5),
        (7, 11),
        (8, 3),
        (9, 12),
        (10, 7),
        (11, 8),
        (12, 8),
        (13, 8),
        (14, 8),
    ];
    let mut mask = [0u8; SIDE * SIDE];
    for &(x, y) in TRACE {
        for dy in 0..2 {
            if y + dy < SIDE {
                mask[(y + dy) * SIDE + x] = 255;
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
            history.push(value);
        }
        assert_eq!(history.len, HISTORY);
        // 12..=59 remain, scaled so the peak of 59 reaches the top.
        let cpu = history.cpu_graph().unwrap();
        assert_eq!(cpu.samples().len(), HISTORY);
        assert_eq!(cpu.samples()[0], 20);
        assert_eq!(cpu.samples()[HISTORY - 1], 100);
    }

    #[test]
    fn a_near_idle_graph_stays_low_under_the_floor() {
        let mut history = History::default();
        history.push(2);
        history.push(4);
        assert_eq!(history.cpu_graph().unwrap().samples(), [10, 20]);
    }

    #[test]
    fn history_starts_short_and_caps_samples() {
        let mut history = History::default();
        history.push(101);
        assert_eq!(history.len, 1);
        assert_eq!(history.cpu_graph().unwrap().samples(), [100]);
        for _ in 0..HISTORY * 2 {
            history.push(50);
        }
        assert_eq!(history.len, HISTORY);
        assert_eq!(history.cpu_graph().unwrap().samples(), [100; HISTORY]);
    }

    #[test]
    fn the_dock_is_one_graph_button_that_opens_task_manager() {
        let mut app = App::default();
        app.update(sample(23, 61));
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
            app.update(sample(value, 61));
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
        app.update(sample(23, 61));
        let mut shown = Shown::default();
        let mut frames = Vec::new();

        publish(&app, &mut plugin, &mut frames, &mut shown).unwrap();
        assert!(!frames.is_empty());

        frames.clear();
        publish(&app, &mut plugin, &mut frames, &mut shown).unwrap();
        assert!(frames.is_empty());

        app.update(sample(24, 61));
        publish(&app, &mut plugin, &mut frames, &mut shown).unwrap();
        assert!(!frames.is_empty());
    }
}
