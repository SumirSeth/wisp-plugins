use std::io;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use wisp_plugin_api::{
    self as api, Action, Button, Buttons, ClockFace, ClockInput, DockView, HoverCard, HoverRow,
    Icon, LauncherItem, LauncherItems, Menu, MenuItem, Message, Route, Section, Text,
    lifecycle::{Plugin, PluginEvent},
};

const ID: &str = "focus-timer@wisp";
const TOGGLE: u16 = 1;
const ADJUST: u16 = 2;
const RESET: u16 = 3;
const START_PAUSE: u8 = 0;
/// What start or pause runs when no timer is set.
const DEFAULT_MINUTES: u16 = 25;
const MAX_MINUTES: u16 = 180;
const SECONDS_PER_MINUTE: u64 = 60;
const SCROLL_STEP: i64 = 5 * SECONDS_PER_MINUTE as i64;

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
    let (send, requests) = mpsc::sync_channel(1);
    let reader = pipe.reader()?;
    let input = std::thread::Builder::new()
        .name("Wisp focus input".into())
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
    let mut state = TimerState::default();
    let mut shown_clock = None;
    let mut shown_section = None;
    let mut section_attention = false;
    let mut request = None;
    loop {
        let now = Instant::now();
        if state
            .timer
            .as_ref()
            .is_some_and(|timer| timer.left(now).is_zero())
        {
            state.timer = None;
            state.attention = true;
            write_message(
                &connection.notify(Text::new("Focus Timer")?, Text::new("Time is up.")?, None)?,
                &mut pipe,
            )?;
        }

        if let Some(message) = request.take() {
            let received = tick();
            let event =
                connection.received(received, received.saturating_add(2_000), ID, message)?;
            state.handle(event, now, &tick, connection, &mut pipe)?;
        }

        let display = state.timer.as_ref().map(|timer| timer.display(now));
        // With the dock icon on, the timer shows there instead of on the clock.
        let clock = if state.dock_icon {
            None
        } else {
            clock_face(display, state.attention)?
        };
        if shown_clock.as_ref() != Some(&clock) {
            write_message(&connection.clock_view(clock.clone())?, &mut pipe)?;
            shown_clock = Some(clock);
        }

        let section = state.dock_icon.then_some(display);
        let attention = state.dock_icon && state.attention;
        if section_attention != attention {
            section_attention = attention;
            if let Some(message) = connection.attention(attention)? {
                write_message(&message, &mut pipe)?;
            }
        }
        if shown_section != section {
            shown_section = section;
            write_message(&connection.view(section.map(view).transpose()?)?, &mut pipe)?;
            if let Some(message) = connection.take_attention(api::Section::FIRST) {
                write_message(&message, &mut pipe)?;
            }
        }

        request = match state
            .timer
            .as_ref()
            .and_then(|timer| timer.until_next_second(now))
        {
            Some(delay) => match requests.recv_timeout(delay.saturating_sub(now.elapsed())) {
                Ok(message) => Some(message),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            },
            None => match requests.recv() {
                Ok(message) => Some(message),
                Err(_) => return Ok(()),
            },
        };
    }
}

#[derive(Default)]
struct TimerState {
    timer: Option<Countdown>,
    dock_icon: bool,
    attention: bool,
}

impl TimerState {
    fn handle(
        &mut self,
        event: PluginEvent,
        now: Instant,
        tick: impl Fn() -> u64,
        connection: &mut Plugin,
        mut pipe: impl io::Write,
    ) -> Result<(), Failure> {
        // The controls keep their meaning as the displayed seconds change.
        let (id, accepted) = match event {
            PluginEvent::ClockActivate { id, input } => {
                match input {
                    ClockInput::Scroll(notches) => {
                        adjust_clock(&mut self.timer, now, notches.get())
                    }
                    ClockInput::Click if !self.attention => toggle(&mut self.timer, now),
                    ClockInput::Click => {}
                }
                (id, true)
            }
            PluginEvent::Scroll {
                section: Section::FIRST,
                id,
                action: ADJUST,
                notches,
                ..
            } => {
                let left = self
                    .timer
                    .as_ref()
                    .map_or(0, |timer| seconds_left(timer.left(now)));
                let seconds = adjust(left, notches.get());
                if seconds != left {
                    let paused = self.timer.as_ref().is_some_and(Countdown::paused);
                    self.timer = (seconds != 0).then(|| Countdown::new(now, seconds, paused));
                }
                (id, true)
            }
            PluginEvent::Activate {
                section: Section::FIRST,
                id,
                action: TOGGLE,
                ..
            } => {
                if !self.attention {
                    toggle(&mut self.timer, now);
                }
                (id, true)
            }
            PluginEvent::Activate {
                section: Section::FIRST,
                id,
                action: RESET,
                ..
            } => {
                self.timer = None;
                (id, true)
            }
            PluginEvent::Shortcut { id, shortcut } => {
                if shortcut == START_PAUSE {
                    toggle(&mut self.timer, now);
                    self.attention = false;
                }
                write_message(&connection.shortcut_reply(tick(), id)?, &mut pipe)?;
                return Ok(());
            }
            PluginEvent::OpenResult { id, action } => {
                let accepted = (1..=MAX_MINUTES).contains(&action);
                if accepted {
                    self.timer = Some(Countdown::new(
                        now,
                        u64::from(action) * SECONDS_PER_MINUTE,
                        false,
                    ));
                }
                (id, accepted)
            }
            PluginEvent::Query { id, text } => {
                let items = launcher_items(text.as_str())?;
                write_message(
                    &Message::V01(Route::Results {
                        id,
                        done: true,
                        items,
                    }),
                    &mut pipe,
                )?;
                return Ok(());
            }
            PluginEvent::Activate { id, .. }
            | PluginEvent::Scroll { id, .. }
            | PluginEvent::TileActivate { id, .. }
            | PluginEvent::NotificationActivate { id, .. } => (id, false),
            PluginEvent::Settings(settings) => {
                self.dock_icon = settings.iter().any(|(key, value)| {
                    key == "dock-icon" && *value == api::SettingValue::Toggle(true)
                });
                return Ok(());
            }
            PluginEvent::Environment(_) => return Ok(()),
            PluginEvent::Initialize(_) => return Err("Unexpected Wisp plugin handshake".into()),
        };
        write_message(&connection.reply(tick(), id, accepted)?, &mut pipe)?;
        if accepted {
            self.attention = false;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Display {
    seconds: u64,
    fraction: u16,
    paused: bool,
}

struct Countdown {
    end: Option<Instant>,
    remaining: Duration,
    total: Duration,
}

impl Countdown {
    fn new(now: Instant, seconds: u64, paused: bool) -> Self {
        let remaining = Duration::from_secs(seconds);
        Self {
            end: (!paused).then(|| now + remaining),
            remaining,
            total: remaining,
        }
    }

    fn paused(&self) -> bool {
        self.end.is_none()
    }

    fn left(&self, now: Instant) -> Duration {
        self.end
            .map_or(self.remaining, |end| end.saturating_duration_since(now))
    }

    fn display(&self, now: Instant) -> Display {
        let seconds = seconds_left(self.left(now));
        // Keep progress stable between displayed seconds, even when another
        // request wakes the loop. Clamp for a total with fractional seconds.
        let left = Duration::from_secs(seconds).min(self.total);
        Display {
            seconds,
            fraction: (left.as_millis() * u128::from(api::PROGRESS_STEPS) / self.total.as_millis())
                as u16,
            paused: self.paused(),
        }
    }

    fn until_next_second(&self, now: Instant) -> Option<Duration> {
        self.end.map(|_| {
            let left = self.left(now);
            left.saturating_sub(Duration::from_secs(seconds_left(left).saturating_sub(1)))
        })
    }
}

/// Move the end of the clock's countdown while keeping the time already done.
fn adjust_clock(timer: &mut Option<Countdown>, now: Instant, notches: i16) {
    let left = timer
        .as_ref()
        .map_or(Duration::ZERO, |timer| timer.left(now));
    let seconds = adjust(seconds_left(left), notches);
    let elapsed = timer
        .as_ref()
        .map_or(Duration::ZERO, |timer| timer.total - left);
    *timer = (seconds > 0).then(|| {
        let mut next = Countdown::new(now, seconds, false);
        next.total += elapsed;
        next
    });
}

fn clock_face(display: Option<Display>, attention: bool) -> Result<Option<ClockFace>, api::Error> {
    if let Some(display) = display {
        Ok(Some(ClockFace {
            text: Some(Text::new(&countdown(display.seconds))?),
            progress: Some(display.fraction),
            ..ClockFace::default()
        }))
    } else if attention {
        Ok(Some(ClockFace {
            caption: Some(Text::new("Time's up")?),
            attention: true,
            ..ClockFace::default()
        }))
    } else {
        Ok(None)
    }
}

fn toggle(timer: &mut Option<Countdown>, now: Instant) {
    if let Some(timer) = timer {
        timer.remaining = timer.left(now);
        timer.end = timer.paused().then(|| now + timer.remaining);
    } else {
        *timer = Some(Countdown::new(
            now,
            u64::from(DEFAULT_MINUTES) * SECONDS_PER_MINUTE,
            false,
        ));
    }
}

fn countdown(seconds: u64) -> String {
    if seconds >= 3600 {
        format!(
            "{}:{:02}:{:02}",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        )
    } else {
        format!("{}:{:02}", seconds / 60, seconds % 60)
    }
}

fn seconds_left(left: Duration) -> u64 {
    left.as_secs() + u64::from(left.subsec_nanos() != 0)
}

fn adjust(left: u64, notches: i16) -> u64 {
    (left as i64 + i64::from(notches) * SCROLL_STEP)
        .clamp(0, i64::from(MAX_MINUTES) * SECONDS_PER_MINUTE as i64) as u64
}

fn view(display: Option<Display>) -> Result<DockView, api::Error> {
    let mut buttons = Buttons::default();
    let mut menu = Menu::default();
    let mut hover = None;
    let (icon, tooltip) = if let Some(Display {
        seconds,
        fraction,
        paused,
    }) = display
    {
        let time = countdown(seconds);
        let status = if paused {
            format!("{time} paused")
        } else {
            format!("{time} left")
        };
        menu.push(MenuItem::new(Text::new("Reset")?, Action::Plugin(RESET)))?;
        let mut card = HoverCard::new(Text::new("Focus Timer")?);
        card.push(HoverRow::Progress {
            label: Text::new(&status)?,
            fraction,
        })?;
        hover = Some(card);
        (Icon::Label(Text::new(&time)?), Text::new(&status)?)
    } else {
        (Icon::Timer, Text::new("Focus Timer")?)
    };
    buttons.push(Button {
        icon,
        action: Some(Action::Plugin(TOGGLE)),
        scroll: Some(ADJUST),
        badge: None,
        graph: None,
    })?;
    let mut view = DockView::new(tooltip, buttons, menu)?;
    view.hover = hover;
    Ok(view)
}

fn launcher_items(query: &str) -> Result<LauncherItems, api::Error> {
    let mut items = LauncherItems::default();
    let query = query.trim();
    let custom;
    let durations: &[u16] = if query.is_empty() {
        &[25, 5, 15]
    } else if let Ok(minutes @ 1..=MAX_MINUTES) = query.parse::<u16>() {
        custom = [minutes];
        &custom
    } else {
        &[]
    };
    for &minutes in durations {
        let unit = if minutes == 1 { "minute" } else { "minutes" };
        items.push(LauncherItem::new(
            Text::new(&format!("Start {minutes} {unit}"))?,
            minutes,
        ))?;
    }
    Ok(items)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unrelated_wakes_do_not_change_progress_within_the_displayed_second() {
        let now = Instant::now();
        let timer = Countdown::new(now, 60, false);
        let early = timer.display(now + Duration::from_millis(1100));
        let late = timer.display(now + Duration::from_millis(1999));
        assert_eq!(early.seconds, late.seconds);
        assert_eq!(early.fraction, late.fraction);
        assert_ne!(
            late.fraction,
            timer.display(now + Duration::from_secs(2)).fraction
        );
    }

    #[test]
    fn wheel_steps_preserve_seconds_and_respect_limits() {
        assert_eq!(adjust(0, 2), 600);
        assert_eq!(adjust(612, -1), 312);
        assert_eq!(adjust(299, -1), 0);
        assert_eq!(adjust(0, i16::MIN), 0);
        assert_eq!(adjust(0, i16::MAX), 10_800);
    }

    #[test]
    fn countdown_drops_the_leading_zero() {
        assert_eq!(countdown(298), "4:58");
        assert_eq!(countdown(65), "1:05");
        assert_eq!(countdown(3900), "1:05:00");
        assert_eq!(countdown(3600), "1:00:00");
        assert_eq!(countdown(0), "0:00");
    }

    #[test]
    fn pause_keeps_partial_seconds_and_resume_uses_them() {
        let now = Instant::now();
        let mut timer = Some(Countdown::new(now, 3, false));
        let later = now + Duration::from_millis(700);
        assert_eq!(
            timer.as_ref().unwrap().until_next_second(later),
            Some(Duration::from_millis(300))
        );
        toggle(&mut timer, later);
        let resume = now + Duration::from_secs(10);
        assert_eq!(
            timer.as_ref().unwrap().left(resume),
            Duration::from_millis(2300)
        );
        assert_eq!(timer.as_ref().unwrap().until_next_second(resume), None);
        toggle(&mut timer, resume);
        assert_eq!(
            timer.unwrap().left(resume + Duration::from_millis(2300)),
            Duration::ZERO
        );
    }

    #[test]
    fn launcher_and_shortcut_share_the_countdown() {
        let mut plugin = Plugin::connected(5_000);
        let init = Message::V01(Route::Initialize {
            id: api::Number::MIN,
            plugin: api::PluginId::parse(ID).unwrap(),
        });
        let PluginEvent::Initialize(id) = plugin.received(0, 5_000, ID, init).unwrap() else {
            panic!("expected initialize");
        };
        plugin.reply(0, id, true).unwrap();

        let query = api::Number::new(8).unwrap();
        let shortcut = api::Number::new(3).unwrap();
        let (send, requests) = mpsc::channel();
        let queue = |route| send.send(Message::V01(route)).unwrap();
        let mut settings = api::Settings::default();
        settings
            .push("dock-icon", api::SettingValue::Toggle(true))
            .unwrap();
        queue(Route::Settings(settings));
        queue(Route::Query {
            id: query,
            text: Text::new("5").unwrap(),
        });
        queue(Route::OpenResult {
            id: query,
            action: 5,
        });
        queue(Route::Shortcut {
            id: shortcut,
            shortcut: START_PAUSE,
        });
        drop(send);

        let mut frames = Vec::new();
        serve(&mut frames, &mut plugin, &requests, || 0).unwrap();
        let mut input = frames.as_slice();
        let mut statuses = Vec::new();
        let mut replies = Vec::new();
        while !input.is_empty() {
            let Message::V01(route) = read_message(&mut input).unwrap();
            match route {
                Route::DockView {
                    view: Some(view), ..
                } => statuses.push(view.tooltip.as_str().to_owned()),
                Route::Results {
                    id,
                    done: true,
                    items,
                } => {
                    assert_eq!(items.iter().next().unwrap().action, 5);
                    replies.push(id);
                }
                Route::Activated {
                    id, accepted: true, ..
                }
                | Route::ShortcutDone { id } => replies.push(id),
                _ => {}
            }
        }
        assert_eq!(replies, [query, query, shortcut]);
        assert_eq!(statuses, ["Focus Timer", "5:00 left", "5:00 paused"]);
    }

    #[test]
    fn clock_adjustment_preserves_elapsed_time_and_starts_a_paused_timer() {
        let start = Instant::now();
        let mut timer = Some(Countdown::new(start, 600, false));
        let now = start + Duration::from_millis(120_500);
        toggle(&mut timer, now);
        adjust_clock(&mut timer, now, 1);
        let next = timer.as_ref().unwrap();
        assert!(!next.paused());
        assert_eq!(next.left(now), Duration::from_secs(780));
        assert_eq!(next.total - next.left(now), Duration::from_millis(120_500));
        assert_eq!(next.display(now).fraction, 866);
        adjust_clock(&mut timer, now, -3);
        assert!(timer.is_none());

        let done = clock_face(None, true).unwrap().unwrap();
        assert!(done.attention);
        assert!(done.text.is_none() && done.progress.is_none());
        assert_eq!(done.caption.unwrap().as_str(), "Time's up");
    }

    #[test]
    fn the_clock_publishes_with_the_dock_icon_off_by_default() {
        use std::num::NonZeroI16;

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
        send.send(Message::V01(Route::ClockActivate {
            id: api::Number::new(2).unwrap(),
            input: ClockInput::Scroll(NonZeroI16::new(1).unwrap()),
        }))
        .unwrap();
        send.send(Message::V01(Route::ClockActivate {
            id: api::Number::new(3).unwrap(),
            input: ClockInput::Click,
        }))
        .unwrap();
        for enabled in [true, false] {
            let mut settings = api::Settings::default();
            settings
                .push("dock-icon", api::SettingValue::Toggle(enabled))
                .unwrap();
            send.send(Message::V01(Route::Settings(settings))).unwrap();
        }
        send.send(Message::V01(Route::ClockActivate {
            id: api::Number::new(4).unwrap(),
            input: ClockInput::Scroll(NonZeroI16::new(-1).unwrap()),
        }))
        .unwrap();
        drop(send);

        let mut frames = Vec::new();
        serve(&mut frames, &mut plugin, &requests, || 0).unwrap();
        let mut input = frames.as_slice();
        let mut faces = Vec::new();
        let mut sections = Vec::new();
        let mut replies = Vec::new();
        while !input.is_empty() {
            let Message::V01(route) = read_message(&mut input).unwrap();
            match route {
                Route::ClockView { face, .. } => faces.push(
                    face.and_then(|face| face.text)
                        .map(|text| text.as_str().to_owned()),
                ),
                Route::DockView { view, .. } => {
                    sections.push(view.map(|view| view.tooltip.as_str().to_owned()))
                }
                Route::ClockActivated { id, accepted: true } => replies.push(id.get()),
                _ => {}
            }
        }
        assert_eq!(
            faces,
            [
                None,
                Some("5:00".into()),
                // The dock icon takes the timer off the clock, then gives it back.
                None,
                Some("5:00".into()),
                None
            ]
        );
        assert_eq!(sections, [Some("5:00 paused".into()), None]);
        assert_eq!(replies, [2, 3, 4]);
    }

    #[test]
    fn launcher_offers_bounded_durations_only() {
        let defaults = launcher_items("").unwrap();
        assert!(defaults.iter().map(|item| item.action).eq([25, 5, 15]));
        let custom = launcher_items(" 1 ").unwrap();
        let item = custom.iter().next().unwrap();
        assert_eq!(item.title.as_str(), "Start 1 minute");
        assert_eq!(item.action, 1);
        for query in ["focus", "0", "181", "notes"] {
            assert_eq!(launcher_items(query).unwrap().iter().count(), 0);
        }
    }
}
