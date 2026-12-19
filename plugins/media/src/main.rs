mod media_source;
mod pipe;

use std::io;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::Instant;

use media_source::Picture;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};
use wisp_plugin_api::{
    self as api, Action, Art, Button, Buttons, Card, DockView, HoverCard, HoverRow, Icon, Menu,
    MenuItem, Message, Text,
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
            let (id, action, fresh) =
                match connection.received(now, now.saturating_add(2_000), ID, request)? {
                    PluginEvent::Activate {
                        id,
                        action,
                        current,
                        ..
                    } => (id, action, current),
                    PluginEvent::Environment(_) | PluginEvent::Settings(_) => continue,
                    _ => return Err("Unexpected Wisp plugin request".into()),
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
    let (title, artist) = (
        text(&state.title, api::MAX_TITLE),
        text(&state.artist, api::MAX_TITLE),
    );
    let tooltip = match (title.as_str(), artist.as_str()) {
        ("", "") => "Now playing".to_owned(),
        (title, "") => title.to_owned(),
        ("", artist) => artist.to_owned(),
        (title, artist) => format!("{title} \u{2014} {artist}"),
    };
    let (title, subtitle) = match (Text::new(&title), Text::new(&artist)) {
        (Ok(title), artist) => (title, artist.ok()),
        (Err(_), Ok(artist)) => (artist, None),
        (Err(_), Err(_)) => (Text::new("Now playing")?, None),
    };
    let (icon, action) = if state.playing {
        (Icon::Pause, PAUSE)
    } else {
        (Icon::Play, PLAY)
    };
    let mut buttons = Buttons::default();
    for (icon, action, allowed) in [
        (Icon::Previous, PREVIOUS, state.can_previous),
        (icon, action, state.can_toggle),
        (Icon::Next, NEXT, state.can_next),
    ] {
        buttons.push(Button {
            icon,
            action: allowed.then_some(Action::Plugin(action)),
            scroll: None,
            badge: None,
            graph: None,
        })?;
    }
    let mut menu = Menu::default();
    menu.push(MenuItem::default())?;
    let mut view = DockView::new(Text::new(&text(&tooltip, api::MAX_TOOLTIP))?, buttons, menu)?;
    let hover_title =
        Text::new(&text(&state.title, api::MAX_LABEL)).or_else(|_| Text::new("Now playing"))?;
    let mut hover = HoverCard::new(hover_title);
    for value in [&state.artist, &state.album] {
        if let Some(line) = Text::optional(&text(value, api::MAX_LABEL)) {
            hover.push(HoverRow::Line { text: line })?;
        }
    }
    if state.duration_ms > 0 {
        hover.push(HoverRow::Timeline {
            position_ms: state.position_ms.min(state.duration_ms),
            duration_ms: state.duration_ms,
            playing: state.playing,
        })?;
    }
    view.hover = Some(hover);
    view.card = Some(Card {
        title,
        subtitle,
        // A logo in place of art is often the browser's, not the site's, so
        // the card shows its music note instead of either.
        app: (state.picture != Some(Picture::Logo))
            .then(|| Text::optional(&text(&state.app_id, api::MAX_APP_ID)))
            .flatten(),
        art: match &state.picture {
            Some(Picture::Art(rgb)) => Art::new(media_source::ART as usize, rgb).ok(),
            _ => None,
        },
        icon: None,
        action: Some(Action::OpenNow),
        scroll: None,
        graph: None,
    });
    Ok(view)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hover_shows_track_metadata_and_optional_timeline() {
        let mut fake = media_source::State {
            title: "Track".into(),
            artist: "Artist name".into(),
            album: "Album name".into(),
            position_ms: 83_400,
            duration_ms: 225_000,
            app_id: "fixture.exe".into(),
            playing: true,
            can_toggle: true,
            can_next: true,
            can_previous: true,
            picture: None,
        };
        let first = view(fake.clone()).unwrap();
        let card = first.hover.unwrap();
        assert_eq!(card.title.as_str(), "Track");
        let mut rows = card.rows();
        for expected in ["Artist name", "Album name"] {
            assert!(matches!(rows.next(), Some(HoverRow::Line { text })
                if text.as_str() == expected));
        }
        assert!(matches!(
            rows.next(),
            Some(HoverRow::Timeline {
                position_ms: 83_400,
                duration_ms: 225_000,
                playing: true,
            })
        ));
        assert!(rows.next().is_none());

        fake.album.clear();
        fake.position_ms = 300_000;
        fake.playing = false;
        let paused = view(fake.clone()).unwrap().hover.unwrap();
        let rows: Vec<_> = paused.rows().collect();
        assert_eq!(rows.len(), 2);
        assert!(matches!(rows[0], HoverRow::Line { text } if text.as_str() == "Artist name"));
        assert!(matches!(
            rows[1],
            HoverRow::Timeline {
                position_ms: 225_000,
                duration_ms: 225_000,
                playing: false,
            }
        ));

        fake.artist.clear();
        fake.duration_ms = 0;
        assert_eq!(view(fake).unwrap().hover.unwrap().rows().len(), 0);
    }
}
