mod media_source;
use std::io;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};

use media_source::Picture;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};
use wisp_plugin_api::{
    self as api, Action, Art, Button, Buttons, Card, CardLayout, DockView, HoverCard, HoverRow,
    Icon, Menu, MenuItem, Message, SettingValue, Swipe, SwipeKind, Text,
    lifecycle::{Plugin, PluginEvent},
};

const ID: &str = "media@wisp";
const PLAY: u16 = 1;
const PAUSE: u16 = 2;
const PREVIOUS: u16 = 3;
const NEXT: u16 = 4;

/// The dock's shape, from the `layout` setting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Layout {
    #[default]
    Full,
    Compact,
}

/// User settings, applied as snapshots from Wisp.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Options {
    layout: Layout,
}

impl Options {
    /// Applies a full snapshot, reporting whether anything changed.
    fn apply(&mut self, settings: &api::Settings) -> bool {
        let before = *self;
        for (key, value) in settings.iter() {
            if let ("layout", SettingValue::Text(choice)) = (key, value) {
                self.layout = if choice.as_str() == "compact" {
                    Layout::Compact
                } else {
                    Layout::Full
                };
            }
        }
        *self != before
    }
}

#[allow(clippy::large_enum_variant)] // The input queue has a fixed capacity.
enum Event {
    Changed,
    Request(Message),
    Disconnected,
}

/// How long the last song stays after its player goes quiet. Browsers and
/// playlists report nothing, or a song without a name, between two songs.
const HOLD: Duration = Duration::from_secs(3);

/// The song on show, kept through the gap before the next one.
#[derive(Default)]
struct Shown {
    state: Option<media_source::State>,
    /// When a gap ends and what the player reports counts again.
    until: Option<Instant>,
}

impl Shown {
    fn update(&mut self, next: Option<media_source::State>, now: Instant) {
        let named = next
            .as_ref()
            .is_some_and(|next| !next.track.title.is_empty() || !next.track.artist.is_empty());
        if !named && self.state.is_some() && now < *self.until.get_or_insert(now + HOLD) {
            return;
        }
        self.state = next;
        self.until = None;
    }

    /// The time left in a gap.
    fn wait(&self, now: Instant) -> Option<Duration> {
        self.until.map(|until| until.saturating_duration_since(now))
    }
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

fn run(mut pipe: wisp_plugin_pipe::Pipe) -> Result<(), Box<dyn std::error::Error>> {
    let started = Instant::now();
    let tick = || started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
    let mut connection = Plugin::connected(5_000);
    let init = read_message(&mut pipe)?;
    let PluginEvent::Initialize(id) = connection.received(tick(), 5_000, ID, init)? else {
        return Err("Unexpected Wisp plugin handshake".into());
    };
    let (send, events) = mpsc::sync_channel(8);
    let reader = pipe.reader()?;
    let incoming = send.clone();
    let input = std::thread::Builder::new()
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

    let result = serve(&mut pipe, &mut connection, id, send, &events, tick);
    connection.close(tick());
    drop(events);
    pipe.stop();
    let _ = input.join();
    result
}

fn serve(
    mut pipe: &mut wisp_plugin_pipe::Pipe,
    connection: &mut Plugin,
    id: api::Number,
    send: mpsc::SyncSender<Event>,
    events: &mpsc::Receiver<Event>,
    tick: impl Fn() -> u64,
) -> Result<(), Box<dyn std::error::Error>> {
    write_message(&connection.reply(tick(), id, true)?, &mut pipe)?;
    // Handshake readiness should not depend on how soon a media app responds.
    write_message(&connection.view(None)?, &mut pipe)?;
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
    let mut options = Options::default();
    let mut shown = Shown::default();
    shown.update(media.snapshot(), Instant::now());
    let mut current = None;
    publish(&shown.state, options, &mut current, connection, &mut pipe)?;
    loop {
        let event = match shown.wait(Instant::now()) {
            None => events.recv().ok(),
            Some(wait) => match events.recv_timeout(wait) {
                Ok(event) => Some(event),
                // The gap is over: ask the player once more.
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    changed.store(true, Ordering::Release);
                    Some(Event::Changed)
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => None,
            },
        };
        let Some(event) = event.filter(|event| !matches!(event, Event::Disconnected)) else {
            break;
        };
        let mut refresh = false;
        if let Event::Request(request) = event {
            let now = tick();
            match connection.received(now, now.saturating_add(2_000), ID, request)? {
                PluginEvent::Activate {
                    id,
                    action,
                    current: fresh,
                    ..
                } => {
                    let offered = fresh
                        && current
                            .as_ref()
                            .is_some_and(|view| view.has_action(Action::Plugin(action)));
                    let accepted = offered
                        && action_from_id(action)
                            .is_some_and(|action| media.action(action).unwrap_or(false));
                    write_message(&connection.reply(tick(), id, accepted)?, &mut pipe)?;
                }
                PluginEvent::Settings(settings) => {
                    refresh = options.apply(&settings);
                }
                PluginEvent::Environment(_) => {}
                PluginEvent::Scroll { id, .. }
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
                PluginEvent::Initialize(_) => return Err("Unexpected Wisp plugin handshake".into()),
            }
        }
        if changed.swap(false, Ordering::AcqRel) {
            shown.update(media.snapshot(), Instant::now());
            refresh = true;
        }
        if refresh {
            publish(&shown.state, options, &mut current, connection, &mut pipe)?;
        }
    }
    Ok(())
}

fn publish(
    state: &Option<media_source::State>,
    options: Options,
    current: &mut Option<DockView>,
    connection: &mut Plugin,
    pipe: impl io::Write,
) -> Result<(), Box<dyn std::error::Error>> {
    let next = state
        .as_ref()
        .map(|state| view(state, options))
        .transpose()?;
    if next != *current {
        write_message(&connection.view(next.clone())?, pipe)?;
        *current = next;
    }
    Ok(())
}

fn text(value: &str, max: usize) -> String {
    let mut clean: String = value
        .chars()
        .filter(|ch| !ch.is_control())
        .map(|ch| {
            if matches!(ch, '\u{2028}' | '\u{2029}') {
                ' '
            } else {
                ch
            }
        })
        .collect();
    clean.truncate(clean.floor_char_boundary(max));
    clean.trim().to_owned()
}

fn view(state: &media_source::State, options: Options) -> Result<DockView, api::Error> {
    let (title, artist) = (
        text(&state.track.title, api::MAX_TITLE),
        text(&state.track.artist, api::MAX_TITLE),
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
    let (icon, toggle) = if state.playing {
        (Icon::Pause, PAUSE)
    } else {
        (Icon::Play, PLAY)
    };
    let compact = options.layout == Layout::Compact;
    let card = Card {
        title,
        subtitle,
        // A logo in place of art is often the browser's, not the site's, so
        // the card shows its music note instead of either.
        app: (state.track.picture != Some(Picture::Logo))
            .then(|| Text::optional(&text(&state.app_id, api::MAX_APP_ID)))
            .flatten(),
        art: match &state.track.picture {
            Some(Picture::Art(rgb)) => Art::new(media_source::ART as usize, rgb).ok(),
            _ => None,
        },
        icon: None,
        action: if compact {
            state.can_toggle.then_some(Action::Plugin(toggle))
        } else {
            Some(Action::OpenNow)
        },
        scroll: None,
        swipe: if compact { compact_swipe(state) } else { None },
        graph: None,
        layout: if compact {
            CardLayout::Compact
        } else {
            CardLayout::Full
        },
        indicator: compact && state.playing,
    };
    let mut menu = Menu::default();
    if compact {
        menu.push(menu_item(
            "Previous",
            Icon::Previous,
            PREVIOUS,
            state.can_previous,
        )?)?;
        menu.push(menu_item("Next", Icon::Next, NEXT, state.can_next)?)?;
        menu.push(MenuItem::Separator)?;
    }
    menu.push(MenuItem::default())?;
    let hover_title = Text::new(&text(&state.track.title, api::MAX_LABEL))
        .or_else(|_| Text::new("Now playing"))?;
    let mut hover = HoverCard::new(hover_title);
    for value in [&state.track.artist, &state.track.album] {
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
    let tooltip = Text::new(&text(&tooltip, api::MAX_TOOLTIP))?;
    let mut view = if compact {
        DockView::card_only(tooltip, card, menu)
    } else {
        let mut buttons = Buttons::default();
        for (icon, action, allowed) in [
            (Icon::Previous, PREVIOUS, state.can_previous),
            (icon, toggle, state.can_toggle),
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
        let mut view = DockView::new(tooltip, buttons, menu)?;
        view.card = Some(card);
        view
    };
    view.hover = Some(hover);
    Ok(view)
}

fn menu_item(label: &str, icon: Icon, action: u16, enabled: bool) -> Result<MenuItem, api::Error> {
    Ok(MenuItem::Item {
        label: Text::new(label)?,
        icon: Some(icon),
        action: Action::Plugin(action),
        checked: false,
        disabled: !enabled,
    })
}

/// The skips a compact card offers, only for the actions the session allows.
fn compact_swipe(state: &media_source::State) -> Option<Swipe> {
    let swipe = Swipe {
        previous: state.can_previous.then_some(PREVIOUS),
        next: state.can_next.then_some(NEXT),
        kind: SwipeKind::Tracks,
    };
    (swipe.previous.is_some() || swipe.next.is_some()).then_some(swipe)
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
    fn metadata_with_unicode_line_breaks_does_not_invalidate_the_view() {
        let mut state = fixture();
        Arc::get_mut(&mut state.track).unwrap().title = "Track\u{2028}name".into();
        let dock = view(&state, Options::default()).unwrap();
        assert_eq!(dock.card.unwrap().title.as_str(), "Track name");
    }

    #[test]
    fn a_gap_between_songs_keeps_the_last_one_until_the_next() {
        let title = |shown: &Shown| shown.state.as_ref().map(|state| state.track.title.clone());
        let song = |title: &str| {
            let mut state = fixture();
            let track = Arc::get_mut(&mut state.track).unwrap();
            track.title = title.into();
            track.artist.clear();
            Some(state)
        };
        let start = Instant::now();
        let after = |ms| start + Duration::from_millis(ms);
        let mut shown = Shown::default();
        shown.update(None, start);
        assert!(shown.state.is_none() && shown.wait(start).is_none());

        shown.update(song("One"), start);
        // Several reports in one gap share its end.
        shown.update(None, after(100));
        shown.update(song(""), after(1_500));
        assert_eq!(title(&shown).as_deref(), Some("One"));
        assert_eq!(shown.wait(after(1_500)), Some(Duration::from_millis(1_600)));
        shown.update(song("Two"), after(1_600));
        assert_eq!(title(&shown).as_deref(), Some("Two"));
        assert!(shown.wait(after(1_600)).is_none());

        // A player that stays quiet leaves, and one without names still shows.
        shown.update(None, after(2_000));
        shown.update(None, after(5_000));
        assert!(shown.state.is_none() && shown.wait(after(5_000)).is_none());
        shown.update(song(""), after(6_000));
        assert_eq!(title(&shown).as_deref(), Some(""));
    }

    fn fixture() -> media_source::State {
        media_source::State {
            track: Arc::new(media_source::Track {
                title: "Track".into(),
                artist: "Artist name".into(),
                album: "Album name".into(),
                picture: None,
            }),
            position_ms: 83_400,
            duration_ms: 225_000,
            app_id: "fixture.exe".into(),
            playing: true,
            can_toggle: true,
            can_next: true,
            can_previous: true,
        }
    }

    #[test]
    fn options_apply_snapshots() {
        let mut options = Options::default();
        assert_eq!(options.layout, Layout::Full);
        let mut settings = api::Settings::default();
        settings
            .push("layout", SettingValue::text("compact").unwrap())
            .unwrap();
        assert!(options.apply(&settings));
        assert_eq!(options.layout, Layout::Compact);
        assert!(!options.apply(&settings));
        let mut settings = api::Settings::default();
        settings
            .push("layout", SettingValue::text("full").unwrap())
            .unwrap();
        assert!(options.apply(&settings));
        assert_eq!(options.layout, Layout::Full);
    }

    #[test]
    fn compact_view_is_one_slot_with_toggle_and_menu_track_controls() {
        let state = fixture();
        let compact = view(
            &state,
            Options {
                layout: Layout::Compact,
            },
        )
        .unwrap();
        let card = compact.card.as_ref().unwrap();
        assert_eq!(card.layout, CardLayout::Compact);
        assert!(card.indicator);
        assert_eq!(card.action, Some(Action::Plugin(PAUSE)));
        assert_eq!(card.scroll, None);
        assert_eq!(
            card.swipe,
            Some(Swipe {
                previous: Some(PREVIOUS),
                next: Some(NEXT),
                kind: SwipeKind::Tracks,
            })
        );
        assert!(compact.buttons().is_empty());
        assert_eq!(compact.scroll_at(0), None);
        assert!(compact.has_action(Action::Plugin(PAUSE)));
        let items: Vec<_> = compact.menu.iter().collect();
        assert_eq!(items.len(), 4);
        assert!(matches!(
            items[0],
            MenuItem::Item { label, icon: Some(Icon::Previous), action: Action::Plugin(PREVIOUS), disabled: false, .. }
                if label.as_str() == "Previous"
        ));
        assert!(matches!(
            items[1],
            MenuItem::Item { label, icon: Some(Icon::Next), action: Action::Plugin(NEXT), disabled: false, .. }
                if label.as_str() == "Next"
        ));
        assert!(matches!(items[2], MenuItem::Separator));
        assert!(items[3].action() == Some(Action::OpenNow));
        assert!(compact.hover.is_some());

        let mut paused = fixture();
        paused.playing = false;
        let paused = view(
            &paused,
            Options {
                layout: Layout::Compact,
            },
        )
        .unwrap();
        let card = paused.card.as_ref().unwrap();
        assert!(!card.indicator);
        assert_eq!(card.action, Some(Action::Plugin(PLAY)));

        let mut blocked = state;
        blocked.can_toggle = false;
        blocked.can_next = false;
        blocked.can_previous = false;
        let blocked = view(
            &blocked,
            Options {
                layout: Layout::Compact,
            },
        )
        .unwrap();
        assert_eq!(blocked.card.as_ref().unwrap().action, None);
        assert_eq!(blocked.card.as_ref().unwrap().swipe, None);
        let items: Vec<_> = blocked.menu.iter().collect();
        assert!(matches!(items[1], MenuItem::Item { disabled: true, .. }));
        assert_eq!(items[1].action(), None);
    }

    #[test]
    fn full_view_keeps_three_buttons_without_a_wheel_action() {
        let view = view(&fixture(), Options::default()).unwrap();
        let card = view.card.as_ref().unwrap();
        assert_eq!(card.layout, CardLayout::Full);
        assert!(!card.indicator);
        assert_eq!(card.action, Some(Action::OpenNow));
        assert_eq!(card.scroll, None);
        assert_eq!(card.swipe, None);
        assert_eq!(view.buttons().len(), 3);
        assert_eq!(view.action_at(0), Some(Action::OpenNow));
        assert_eq!(view.scroll_at(0), None);
        assert_eq!(view.menu.iter().len(), 1);
    }

    #[test]
    fn compact_swipe_offers_only_allowed_actions() {
        let state = fixture();
        assert_eq!(
            compact_swipe(&state),
            Some(Swipe {
                previous: Some(PREVIOUS),
                next: Some(NEXT),
                kind: SwipeKind::Tracks,
            })
        );
        let mut blocked = state;
        blocked.can_previous = false;
        assert_eq!(
            compact_swipe(&blocked),
            Some(Swipe {
                previous: None,
                next: Some(NEXT),
                kind: SwipeKind::Tracks,
            })
        );
        blocked.can_next = false;
        assert_eq!(compact_swipe(&blocked), None);
    }

    #[test]
    fn hover_shows_track_metadata_and_optional_timeline() {
        let mut fake = fixture();
        let first = view(&fake, Options::default()).unwrap();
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

        Arc::get_mut(&mut fake.track).unwrap().album.clear();
        fake.position_ms = 300_000;
        fake.playing = false;
        let paused = view(&fake, Options::default()).unwrap().hover.unwrap();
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

        Arc::get_mut(&mut fake.track).unwrap().artist.clear();
        fake.duration_ms = 0;
        assert_eq!(
            view(&fake, Options::default())
                .unwrap()
                .hover
                .unwrap()
                .rows()
                .len(),
            0
        );
    }
}
