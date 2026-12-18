mod pipe;

use std::io;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use wisp_plugin_api::{
    self as api, Action, Button, Buttons, DockView, HoverCard, HoverRow, Icon, LauncherItem,
    LauncherItems, Menu, MenuItem, Message, Route, Section, Text, Tile, TileIndex, TileState,
    lifecycle::{Plugin, PluginEvent},
};

const ID: &str = "focus-timer@wisp";
const TOGGLE: u16 = 1;
const ADJUST: u16 = 2;
const RESET: u16 = 3;
const START_PAUSE: u8 = 0;
const FOCUS_MINUTES: u16 = 25;
const BREAK_MINUTES: u16 = 5;
const MAX_MINUTES: u16 = 180;
const SECONDS_PER_MINUTE: u64 = 60;
const SCROLL_STEP: i64 = 5 * SECONDS_PER_MINUTE as i64;

type Failure = Box<dyn std::error::Error>;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let (Some(flag), Some(name), None) = (args.next(), args.next(), args.next()) else {
        return Err("Wisp starts this companion with --pipe <name>".into());
    };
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
    let mut timer: Option<Countdown> = None;
    let mut shown = None;
    let mut attention = false;
    let mut request = None;
    loop {
        let now = Instant::now();
        if timer
            .as_ref()
            .is_some_and(|timer| timer.left(now).is_zero())
        {
            timer = None;
            attention = true;
            write_message(&connection.attention(true)?, &mut pipe)?;
            write_message(
                &connection.notify(Text::new("Focus Timer")?, Text::new("Time is up.")?, None)?,
                &mut pipe,
            )?;
        }

        if let Some(message) = request.take() {
            let received = tick();
            let event =
                connection.received(received, received.saturating_add(2_000), ID, message)?;
            // Action IDs stay stable as the displayed seconds and revisions change.
            let (reply, used_timer) = match event {
                PluginEvent::Scroll {
                    section: Section::FIRST,
                    id,
                    action: ADJUST,
                    notches,
                    ..
                } => {
                    let left = timer
                        .as_ref()
                        .map_or(0, |timer| seconds_left(timer.left(now)));
                    let seconds = adjust(left, notches.get());
                    if seconds != left {
                        let paused = timer.as_ref().is_some_and(Countdown::paused);
                        timer = (seconds != 0).then(|| Countdown::new(now, seconds, paused));
                    }
                    (connection.reply(tick(), id, true)?, true)
                }
                PluginEvent::Activate {
                    section: Section::FIRST,
                    id,
                    action: TOGGLE,
                    ..
                } => {
                    if !attention {
                        toggle(&mut timer, now);
                    }
                    (connection.reply(tick(), id, true)?, true)
                }
                PluginEvent::Activate {
                    section: Section::FIRST,
                    id,
                    action: RESET,
                    ..
                } => {
                    timer = None;
                    (connection.reply(tick(), id, true)?, true)
                }
                PluginEvent::TileActivate {
                    tile: TileIndex::FIRST,
                    id,
                    action: TOGGLE,
                    ..
                } => {
                    toggle(&mut timer, now);
                    (connection.reply(tick(), id, true)?, true)
                }
                PluginEvent::Shortcut { id, shortcut } => {
                    if shortcut == START_PAUSE {
                        toggle(&mut timer, now);
                    }
                    (
                        connection.shortcut_reply(tick(), id)?,
                        shortcut == START_PAUSE,
                    )
                }
                PluginEvent::OpenResult { id, action } => {
                    let accepted = (1..=MAX_MINUTES).contains(&action);
                    if accepted {
                        timer = Some(Countdown::new(
                            now,
                            u64::from(action) * SECONDS_PER_MINUTE,
                            false,
                        ));
                    }
                    (connection.reply(tick(), id, accepted)?, accepted)
                }
                PluginEvent::Query { id, text } => (
                    Message::V01(Route::Results {
                        id,
                        done: true,
                        items: launcher_items(text.as_str())?,
                    }),
                    false,
                ),
                PluginEvent::Activate { id, .. }
                | PluginEvent::Scroll { id, .. }
                | PluginEvent::TileActivate { id, .. } => {
                    (connection.reply(tick(), id, false)?, false)
                }
                PluginEvent::Settings(_) | PluginEvent::Environment(_) => continue,
                PluginEvent::Initialize(_) => return Err("Unexpected Wisp plugin handshake".into()),
            };
            write_message(&reply, &mut pipe)?;
            if used_timer && attention {
                attention = false;
                write_message(&connection.attention(false)?, &mut pipe)?;
            }
        }

        let display = timer.as_ref().map(|timer| timer.display(now));
        if shown != Some(display) {
            shown = Some(display);
            write_message(&connection.view(Some(view(display)?))?, &mut pipe)?;
            write_message(
                &connection.tile_view(
                    TileIndex::FIRST,
                    Some(tile(display.map(|display| display.seconds))?),
                )?,
                &mut pipe,
            )?;
        }

        request = match timer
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

#[derive(Clone, Copy, PartialEq, Eq)]
struct Display {
    seconds: u64,
    fraction: u16,
    paused: bool,
}

struct Countdown {
    end: Option<Instant>,
    remaining: Duration,
    total: u64,
}

impl Countdown {
    fn new(now: Instant, seconds: u64, paused: bool) -> Self {
        let remaining = Duration::from_secs(seconds);
        Self {
            end: (!paused).then(|| now + remaining),
            remaining,
            total: seconds,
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
        Display {
            seconds,
            fraction: (seconds * u64::from(api::PROGRESS_STEPS) / self.total) as u16,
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

fn toggle(timer: &mut Option<Countdown>, now: Instant) {
    if let Some(timer) = timer {
        timer.remaining = timer.left(now);
        timer.end = timer.paused().then(|| now + timer.remaining);
    } else {
        *timer = Some(Countdown::new(
            now,
            u64::from(FOCUS_MINUTES) * SECONDS_PER_MINUTE,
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
    })?;
    let mut view = DockView::new(tooltip, buttons, menu)?;
    view.hover = hover;
    Ok(view)
}

fn tile(remaining: Option<u64>) -> Result<Tile, api::Error> {
    let mut tile = Tile::new(Text::new("Focus Timer")?);
    tile.icon = Some(Icon::Timer);
    tile.action = Some(TOGGLE);
    if let Some(seconds) = remaining {
        tile.state = TileState::Value(Text::new(&countdown(seconds))?);
    }
    Ok(tile)
}

fn launcher_items(query: &str) -> Result<LauncherItems, api::Error> {
    let mut items = LauncherItems::default();
    let query = query.trim();
    // The host sends the bare keyword only through the global query route.
    if query.eq_ignore_ascii_case("focus") {
        items.push(LauncherItem::new(
            Text::new("Start 25 minutes")?,
            FOCUS_MINUTES,
        ))?;
        items.push(LauncherItem::new(
            Text::new("Start 5 minute break")?,
            BREAK_MINUTES,
        ))?;
    } else if let Ok(minutes @ 1..=MAX_MINUTES) = query.parse::<u16>() {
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
    fn launcher_tile_and_shortcut_share_the_countdown() {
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
        let tile_click = api::Number::new(2).unwrap();
        let shortcut = api::Number::new(3).unwrap();
        let (send, requests) = mpsc::channel();
        let queue = |route| send.send(Message::V01(route)).unwrap();
        queue(Route::Query {
            id: query,
            text: Text::new("5").unwrap(),
        });
        queue(Route::OpenResult {
            id: query,
            action: 5,
        });
        queue(Route::TileActivate {
            tile: TileIndex::FIRST,
            id: tile_click,
            revision: api::Number::new(2).unwrap(),
            action: TOGGLE,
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
                | Route::TileActivated {
                    id, accepted: true, ..
                }
                | Route::ShortcutDone { id } => replies.push(id),
                _ => {}
            }
        }
        assert_eq!(replies, [query, query, tile_click, shortcut]);
        assert_eq!(
            statuses,
            ["Focus Timer", "5:00 left", "5:00 paused", "5:00 left"]
        );
    }

    #[test]
    fn launcher_offers_presets_and_bounded_durations() {
        let presets = launcher_items("FOCUS").unwrap();
        assert_eq!(
            presets.iter().map(|item| item.action).collect::<Vec<_>>(),
            [25, 5]
        );
        let custom = launcher_items(" 1 ").unwrap();
        let item = custom.iter().next().unwrap();
        assert_eq!(item.title.as_str(), "Start 1 minute");
        assert_eq!(item.action, 1);
        for query in ["0", "181", "notes"] {
            assert_eq!(launcher_items(query).unwrap().iter().count(), 0);
        }
    }
}
