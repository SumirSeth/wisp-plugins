mod media_source;
mod pipe;

use std::io;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::Instant;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};
use wisp_plugin_api::{
    self as api, Action, Button, Buttons, DockView, Icon, Menu, MenuItem, Message, Text,
    lifecycle::{Plugin, PluginEvent},
};

const ID: &str = "media@wisp";
const PLAY: u16 = 1;
const PAUSE: u16 = 2;
const PREVIOUS: u16 = 3;
const NEXT: u16 = 4;

#[allow(clippy::large_enum_variant)] // The input queue has a fixed capacity.
enum Event {
    Changed,
    Request(Message),
    Disconnected,
}

struct Apartment;

impl Apartment {
    fn init() -> windows::core::Result<Self> {
        unsafe { RoInitialize(RO_INIT_MULTITHREADED)? };
        Ok(Self)
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { RoUninitialize() };
    }
}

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

fn run(mut pipe: pipe::Pipe) -> Result<(), Box<dyn std::error::Error>> {
    let started = Instant::now();
    let tick = || started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
    let mut connection = Plugin::connected(5_000);
    let result = serve(&mut pipe, &mut connection, tick);
    connection.close(tick());
    pipe.stop();
    result
}

fn serve(
    mut pipe: &mut pipe::Pipe,
    connection: &mut Plugin,
    tick: impl Fn() -> u64,
) -> Result<(), Box<dyn std::error::Error>> {
    let init = read_message(&mut pipe)?;
    let PluginEvent::Initialize(id) = connection.received(tick(), 5_000, ID, init)? else {
        return Err("Unexpected Wisp plugin handshake".into());
    };
    let (send, events) = mpsc::sync_channel(8);
    let reader = pipe.reader()?;
    let incoming = send.clone();
    let _reader = std::thread::Builder::new()
        .name("Wisp media input".into())
        .spawn(move || {
            if let Ok(mut input) = reader.open() {
                while let Ok(request) = read_message(&mut input) {
                    if incoming.send(Event::Request(request)).is_err() {
                        return;
                    }
                }
            }
            let _ = incoming.send(Event::Disconnected);
        })?;
    let _apartment = Apartment::init()?;
    let changed = Arc::new(AtomicBool::new(false));
    let mut media = media_source::Media::new({
        let changed = changed.clone();
        move || {
            if !changed.swap(true, Ordering::AcqRel) {
                let _ = send.try_send(Event::Changed);
            }
        }
    })?;
    write_message(&connection.reply(tick(), id, true)?, &mut pipe)?;
    let mut current = media.snapshot().map(view).transpose()?;
    write_message(&connection.view(current.clone())?, &mut pipe)?;
    while let Ok(event) = events.recv() {
        if matches!(event, Event::Disconnected) {
            break;
        }
        if changed.swap(false, Ordering::AcqRel) {
            let next = media.snapshot().map(view).transpose()?;
            if next != current {
                write_message(&connection.view(next.clone())?, &mut pipe)?;
                current = next;
            }
        }
        if let Event::Request(request) = event {
            let now = tick();
            let PluginEvent::Activate {
                id,
                action,
                current: fresh,
            } = connection.received(now, now.saturating_add(2_000), ID, request)?
            else {
                return Err("Unexpected Wisp plugin request".into());
            };
            let offered = fresh
                && current
                    .as_ref()
                    .is_some_and(|view| view.has_action(Action::Plugin(action)));
            let accepted = offered
                && action_from_id(action)
                    .is_some_and(|action| media.action(action).unwrap_or(false));
            write_message(&connection.reply(tick(), id, accepted)?, &mut pipe)?;
        }
    }
    Ok(())
}

fn text(value: &str, max: usize) -> String {
    let mut clean: String = value.chars().filter(|ch| !ch.is_control()).collect();
    clean.truncate(clean.floor_char_boundary(max));
    clean.trim().to_owned()
}

fn view(state: media_source::State) -> Result<DockView, api::Error> {
    let mut tooltip = match (state.title.trim(), state.artist.trim()) {
        ("", "") => String::new(),
        (title, "") => title.to_owned(),
        ("", artist) => artist.to_owned(),
        (title, artist) => format!("{title} ? {artist}"),
    };
    tooltip = text(&tooltip, api::MAX_TOOLTIP);
    if tooltip.is_empty() {
        tooltip = "Now playing".into();
    }
    let app = text(&state.app_id, api::MAX_APP_ID);
    let (icon, action) = if state.playing {
        (Icon::Pause, PAUSE)
    } else {
        (Icon::Play, PLAY)
    };
    let mut buttons = Buttons::default();
    buttons.push(Button {
        icon: Text::new(&app).map_or(Icon::Music, Icon::App),
        action: Some(Action::OpenNow),
    })?;
    buttons.push(Button {
        icon,
        action: state.can_toggle.then_some(Action::Plugin(action)),
    })?;
    let mut menu = Menu::default();
    if state.can_previous {
        menu.push(MenuItem {
            label: Text::new("Previous track")?,
            action: Action::Plugin(PREVIOUS),
        })?;
    }
    if state.can_next {
        menu.push(MenuItem {
            label: Text::new("Next track")?,
            action: Action::Plugin(NEXT),
        })?;
    }
    menu.push(MenuItem::default())?;
    DockView::new(Text::new(&tooltip)?, buttons, menu)
}

fn action_from_id(id: u16) -> Option<media_source::Action> {
    use media_source::Action::*;
    match id {
        PLAY => Some(Play),
        PAUSE => Some(Pause),
        PREVIOUS => Some(Previous),
        NEXT => Some(Next),
        _ => None,
    }
}
