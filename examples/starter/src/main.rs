use std::io;
use std::sync::mpsc;
use std::time::Instant;

use wisp_plugin_api::{
    self as api, Action, Card, DockView, Menu, Message, Text,
    lifecycle::{Plugin, PluginEvent},
};

const ID: &str = "starter@example";
const CLICK: u16 = 1;

type Failure = Box<dyn std::error::Error>;

fn main() -> Result<(), Failure> {
    let mut args = std::env::args_os().skip(1);
    let usage = "Wisp starts this companion with --pipe <name> [--data <path>]";
    let (Some(flag), Some(name)) = (args.next(), args.next()) else {
        return Err(usage.into());
    };
    // This starter keeps the count in memory, so its data folder goes unused.
    match (args.next(), args.next(), args.next()) {
        (None, None, None) => {}
        (Some(key), Some(_), None) if key == "--data" => {}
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

    let (send, messages) = mpsc::channel();
    let reader = pipe.reader()?;
    let input = std::thread::Builder::new()
        .name("Wisp starter input".into())
        .spawn(move || {
            if let Ok(mut reader) = reader.open() {
                while let Ok(message) = read_message(&mut reader) {
                    if send.send(message).is_err() {
                        break;
                    }
                }
            }
        })?;

    let result = serve(&mut pipe, &mut connection, &messages, tick);
    connection.close(tick());
    drop(messages);
    pipe.stop();
    let _ = input.join();
    result
}

fn serve(
    mut pipe: impl io::Write,
    connection: &mut Plugin,
    messages: &mpsc::Receiver<Message>,
    tick: impl Fn() -> u64,
) -> Result<(), Failure> {
    let mut clicks = 0_u32;
    let mut published: Option<DockView> = None;
    publish(&mut pipe, connection, &mut published, clicks)?;
    loop {
        let received = tick();
        let message = match messages.recv() {
            Ok(message) => message,
            Err(_) => return Ok(()),
        };
        let event = connection.received(received, received.saturating_add(2_000), ID, message)?;
        match event {
            PluginEvent::Activate {
                id,
                action,
                current,
                ..
            } => {
                let accepted = current && action == CLICK;
                write_message(&connection.reply(tick(), id, accepted)?, &mut pipe)?;
                if accepted {
                    clicks = clicks.wrapping_add(1);
                    publish(&mut pipe, connection, &mut published, clicks)?;
                }
            }
            PluginEvent::Scroll { id, .. }
            | PluginEvent::ClockActivate { id, .. }
            | PluginEvent::NotificationActivate { id, .. }
            | PluginEvent::TileActivate { id, .. }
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
    }
}

fn publish(
    pipe: &mut impl io::Write,
    connection: &mut Plugin,
    published: &mut Option<DockView>,
    clicks: u32,
) -> Result<(), Failure> {
    let view = dock_view(clicks)?;
    if published.as_ref() != Some(&view) {
        write_message(&connection.view(Some(view.clone()))?, pipe)?;
        *published = Some(view);
    }
    Ok(())
}

fn dock_view(clicks: u32) -> Result<DockView, api::Error> {
    let card = Card {
        title: Text::new(&format!("Clicks: {clicks}"))?,
        subtitle: None,
        app: None,
        art: None,
        icon: None,
        action: Some(Action::Plugin(CLICK)),
        scroll: None,
        swipe: None,
        graph: None,
        layout: api::CardLayout::Full,
        indicator: false,
    };
    Ok(DockView::card_only(
        Text::new("Starter")?,
        card,
        Menu::default(),
    ))
}
