mod pipe;

use std::io;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use windows::Win32::{
    Foundation::{FILETIME, SYSTEMTIME},
    Globalization::{GetTimeFormatEx, TIME_NOSECONDS},
    System::{
        SystemInformation::GetSystemTimeAsFileTime,
        Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTimeEx},
    },
};
use windows::core::PCWSTR;
use wisp_plugin_api::{
    self as api, Action, Button, Buttons, DockView, Icon, Menu, MenuItem, Message, Text,
    lifecycle::{Plugin, PluginEvent},
};

const ID: &str = "focus-timer@wisp";
const TIMER_ICON: u16 = 1;
const ADJUST: u16 = 1;
const STOP: u16 = 2;
const START_STOP: u8 = 0;
const DEFAULT_STEP: i64 = 5 * 60;
const MAX_SECONDS: i64 = 3 * 60 * 60;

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
    write_message(
        &connection.register_icon(TIMER_ICON, timer_icon()?)?,
        &mut pipe,
    )?;
    write_message(
        &connection.view(Some(view(None, Instant::now())?))?,
        &mut pipe,
    )?;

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
    pipe: &mut pipe::Pipe,
    connection: &mut Plugin,
    requests: &mpsc::Receiver<Message>,
    tick: impl Fn() -> u64,
) -> Result<(), Failure> {
    let mut timer: Option<Countdown> = None;
    let mut step = DEFAULT_STEP;
    let mut shown = None;
    let mut attention = false;
    loop {
        let now = Instant::now();
        if timer
            .as_ref()
            .is_some_and(|timer| timer.left(now).is_zero())
        {
            timer = None;
            write_message(&connection.view(Some(view(None, now)?))?, &mut *pipe)?;
            shown = None;
            write_message(&connection.attention(true)?, &mut *pipe)?;
            attention = true;
        }

        let request = if let Some(timer) = &timer {
            let seconds = seconds_left(timer.left(now));
            if shown != Some(seconds) {
                write_message(&connection.view(Some(view(Some(timer), now)?))?, &mut *pipe)?;
                shown = Some(seconds);
            }
            match requests.recv_timeout(timer.until_next_second(Instant::now(), seconds)) {
                Ok(request) => request,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            }
        } else {
            let Ok(request) = requests.recv() else {
                return Ok(());
            };
            request
        };

        let received = tick();
        // These two action IDs keep their meaning across countdown updates.
        // A tick can cross a request in flight without changing its target.
        let (id, accepted) =
            match connection.received(received, received.saturating_add(2_000), ID, request)? {
                PluginEvent::Scroll {
                    id,
                    action: ADJUST,
                    notches,
                    ..
                } => {
                    let now = Instant::now();
                    let left = timer
                        .as_ref()
                        .map_or(0, |timer| seconds_left(timer.left(now)));
                    let seconds = adjust(left, notches.get(), step);
                    if seconds != left {
                        timer = if seconds == 0 {
                            write_message(&connection.view(Some(view(None, now)?))?, &mut *pipe)?;
                            shown = None;
                            None
                        } else {
                            Some(Countdown::new(now, seconds)?)
                        };
                    }
                    if attention {
                        write_message(&connection.attention(false)?, &mut *pipe)?;
                        attention = false;
                    }
                    (id, true)
                }
                PluginEvent::Activate {
                    id, action: STOP, ..
                } if timer.take().is_some() => {
                    write_message(
                        &connection.view(Some(view(None, Instant::now())?))?,
                        &mut *pipe,
                    )?;
                    shown = None;
                    (id, true)
                }
                PluginEvent::Activate { id, .. } | PluginEvent::Scroll { id, .. } => (id, false),
                PluginEvent::Shortcut { id, shortcut } => {
                    if shortcut == START_STOP {
                        let now = Instant::now();
                        if timer.take().is_some() {
                            write_message(&connection.view(Some(view(None, now)?))?, &mut *pipe)?;
                            shown = None;
                        } else {
                            timer = Some(Countdown::new(now, step as u64)?);
                            if attention {
                                write_message(&connection.attention(false)?, &mut *pipe)?;
                                attention = false;
                            }
                        }
                    }
                    write_message(&connection.shortcut_reply(tick(), id)?, &mut *pipe)?;
                    continue;
                }
                PluginEvent::Settings(settings) => {
                    for (key, value) in settings.iter() {
                        if key == "step"
                            && let Some(text) = value.as_text()
                            && let Ok(minutes) = text.parse::<i64>()
                        {
                            step = minutes.clamp(1, 15) * 60;
                        }
                    }
                    continue;
                }
                PluginEvent::Environment(_) => continue,
                PluginEvent::Initialize(_) => return Err("Unexpected Wisp plugin handshake".into()),
            };
        write_message(&connection.reply(tick(), id, accepted)?, &mut *pipe)?;
    }
}

struct Countdown {
    end: Instant,
    tooltip: Text<{ api::MAX_TOOLTIP }>,
}

impl Countdown {
    fn new(now: Instant, seconds: u64) -> Result<Self, Failure> {
        Ok(Self {
            end: now + Duration::from_secs(seconds),
            tooltip: Text::new(&format!("Ends at {}", end_time(seconds)?))?,
        })
    }

    fn left(&self, now: Instant) -> Duration {
        self.end.saturating_duration_since(now)
    }

    fn until_next_second(&self, now: Instant, shown: u64) -> Duration {
        self.left(now)
            .saturating_sub(Duration::from_secs(shown.saturating_sub(1)))
    }
}

fn seconds_left(left: Duration) -> u64 {
    left.as_secs() + u64::from(left.subsec_nanos() != 0)
}

fn adjust(left: u64, notches: i16, step: i64) -> u64 {
    (left as i64 + i64::from(notches) * step).clamp(0, MAX_SECONDS) as u64
}

fn view(timer: Option<&Countdown>, now: Instant) -> Result<DockView, api::Error> {
    let mut buttons = Buttons::default();
    let mut menu = Menu::default();
    let (icon, tooltip) = if let Some(timer) = timer {
        let seconds = seconds_left(timer.left(now));
        menu.push(MenuItem::new(Text::new("Stop")?, Action::Plugin(STOP)))?;
        (
            Icon::Label(Text::new(&format!(
                "{:02}:{:02}",
                seconds / 60,
                seconds % 60
            ))?),
            timer.tooltip.clone(),
        )
    } else {
        (Icon::Custom(TIMER_ICON), Text::new("Focus Timer")?)
    };
    buttons.push(Button {
        icon,
        action: None,
        scroll: Some(ADJUST),
    })?;
    DockView::new(tooltip, buttons, menu)
}

fn timer_icon() -> Result<api::IconImage, api::Error> {
    const SIDE: usize = 32;
    let mut alpha = [0; SIDE * SIDE];
    for (index, pixel) in alpha.iter_mut().enumerate() {
        let x = (index % SIDE) as f32 + 0.5;
        let y = (index / SIDE) as f32 + 0.5;
        let mut coverage = 0;
        for dy in [-0.375, -0.125, 0.125, 0.375] {
            for dx in [-0.375, -0.125, 0.125, 0.375] {
                let x = x + dx - 16.0;
                let y = y + dy - 17.5;
                let ring = (x * x + y * y).sqrt();
                let body = (9.75..=12.0).contains(&ring);
                let crown = (x.abs() < 4.0 && (-15.5..-13.0).contains(&y))
                    || (x.abs() < 1.25 && (-14.0..-10.75).contains(&y));
                let hand = x.abs() < 1.1 && (-7.0..=1.0).contains(&y);
                coverage += u16::from(body || crown || hand);
            }
        }
        *pixel = (coverage * 255 / 16) as u8;
    }
    api::IconImage::new(SIDE, api::IconFormat::Mask, &alpha)
}

fn end_time(seconds: u64) -> Result<String, Failure> {
    let utc = unsafe { GetSystemTimeAsFileTime() };
    let end = ((u64::from(utc.dwHighDateTime) << 32) | u64::from(utc.dwLowDateTime))
        + seconds * 10_000_000;
    let end = FILETIME {
        dwLowDateTime: end as u32,
        dwHighDateTime: (end >> 32) as u32,
    };
    let mut utc = SYSTEMTIME::default();
    let mut local = SYSTEMTIME::default();
    let mut buffer = [0; 64];
    let len = unsafe {
        FileTimeToSystemTime(&end, &mut utc)?;
        SystemTimeToTzSpecificLocalTimeEx(None, &utc, &mut local)?;
        GetTimeFormatEx(
            PCWSTR::null(),
            TIME_NOSECONDS,
            Some(&local),
            PCWSTR::null(),
            Some(&mut buffer),
        )
    };
    if len > 1 {
        // Some locales use direction marks. Keep the protocol's printable text.
        Ok(String::from_utf16_lossy(&buffer[..len as usize - 1])
            .chars()
            .filter(|ch| !ch.is_control())
            .collect())
    } else {
        Ok(format!("{:02}:{:02}", local.wHour, local.wMinute))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wheel_steps_preserve_seconds_and_respect_limits() {
        assert_eq!(adjust(0, 2, DEFAULT_STEP), 600);
        assert_eq!(adjust(612, -1, DEFAULT_STEP), 312);
        assert_eq!(adjust(299, -1, DEFAULT_STEP), 0);
        assert_eq!(adjust(0, i16::MIN, DEFAULT_STEP), 0);
        assert_eq!(adjust(0, i16::MAX, DEFAULT_STEP), MAX_SECONDS as u64);
        assert_eq!(adjust(0, 1, 60), 60);
    }

    #[test]
    fn ticks_at_the_next_displayed_second() {
        let now = Instant::now();
        let timer = Countdown {
            end: now + Duration::from_millis(2_300),
            tooltip: Text::new("Ends at 10:00").unwrap(),
        };
        assert_eq!(seconds_left(timer.left(now)), 3);
        assert_eq!(timer.until_next_second(now, 3), Duration::from_millis(300));
        assert_eq!(
            timer.until_next_second(now + Duration::from_millis(300), 2),
            Duration::from_secs(1)
        );
        assert_eq!(seconds_left(timer.left(timer.end)), 0);
    }
}
