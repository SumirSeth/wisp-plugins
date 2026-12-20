mod pipe;

use std::io;
use std::sync::mpsc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use wisp_plugin_api::{
    self as api, Action, Art, Badge, Button, Buttons, DockView, HoverCard, HoverRow, Icon,
    LauncherItem, LauncherItems, Menu, MenuItem, Message, Route, Section, Text, Tile, TileIndex,
    TileState,
    lifecycle::{Plugin, PluginEvent},
};

const ID: &str = "dice@lab";
const ROLL: u16 = 1;
const FLIP: u16 = 2;
const CLEAR: u16 = 3;
const SCROLL: u16 = 4;
const ART_SIDE: usize = 12;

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

    let (send, requests) = mpsc::channel();
    let reader = pipe.reader()?;
    let input = std::thread::Builder::new()
        .name("Wisp dice input".into())
        .spawn(move || {
            if let Ok(mut reader) = reader.open() {
                while let Ok(message) = read_message(&mut reader) {
                    if send.send(message).is_err() {
                        break;
                    }
                }
            }
        })?;

    let mut luck = RealLuck::seeded();
    let result = serve(&mut pipe, &mut connection, &requests, &mut luck, tick);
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
    luck: &mut dyn Luck,
    tick: impl Fn() -> u64,
) -> Result<(), Failure> {
    let mut bag = Bag::default();
    let mut look = Look::default();
    publish(&bag, &look, connection, &mut pipe)?;
    while let Ok(message) = requests.recv() {
        let now = tick();
        let event = connection.received(now, now.saturating_add(2_000), ID, message)?;
        let mut changed = false;
        match event {
            PluginEvent::Query { id, text } => {
                let items = bag.results(text.as_str())?;
                write_message(
                    &Message::V01(Route::Results {
                        id,
                        done: true,
                        items,
                    }),
                    &mut pipe,
                )?;
            }
            PluginEvent::OpenResult { id, action } => {
                let accepted = bag.open(action, luck);
                write_message(&connection.reply(tick(), id, accepted)?, &mut pipe)?;
                changed = accepted;
            }
            PluginEvent::Activate {
                id,
                action,
                current,
                ..
            } => {
                let accepted = current && bag.act(action, luck);
                write_message(&connection.reply(tick(), id, accepted)?, &mut pipe)?;
                changed = accepted;
            }
            PluginEvent::Scroll {
                id,
                action,
                current,
                ..
            } => {
                let accepted = current && action == SCROLL;
                if accepted {
                    bag.roll(Spec::Dice { count: 1, sides: 6 }, luck);
                }
                write_message(&connection.reply(tick(), id, accepted)?, &mut pipe)?;
                changed = accepted;
            }
            PluginEvent::TileActivate {
                id,
                action,
                current,
                ..
            } => {
                let accepted = current && action == ROLL && bag.last.is_some();
                write_message(&connection.reply(tick(), id, accepted)?, &mut pipe)?;
                changed = accepted;
            }
            PluginEvent::NotificationActivate { id, action } => {
                let accepted = action == FLIP && bag.act(action, luck);
                write_message(&connection.reply(tick(), id, accepted)?, &mut pipe)?;
                if accepted {
                    publish(&bag, &look, connection, &mut pipe)?;
                }
            }
            PluginEvent::Shortcut { id, .. } => {
                bag.roll(Spec::Dice { count: 2, sides: 6 }, luck);
                write_message(&connection.shortcut_reply(tick(), id)?, &mut pipe)?;
                changed = true;
            }
            PluginEvent::Environment(environment) => {
                look.apply(&environment);
                changed = true;
            }
            PluginEvent::Settings(_) => {}
            PluginEvent::ClockActivate { id, .. } => {
                write_message(&connection.reply(tick(), id, false)?, &mut pipe)?;
            }
            PluginEvent::Initialize(_) => return Err("Unexpected Wisp plugin handshake".into()),
        }
        if changed {
            publish(&bag, &look, connection, &mut pipe)?;
            if let Some(notice) = bag.notice(connection)? {
                write_message(&notice, &mut pipe)?;
            }
        }
    }
    Ok(())
}

fn publish(
    bag: &Bag,
    look: &Look,
    connection: &mut Plugin,
    mut pipe: impl io::Write,
) -> Result<(), Failure> {
    write_message(
        &connection.section_view(Section::FIRST, Some(bag.view(look)?))?,
        &mut pipe,
    )?;
    write_message(
        &connection.tile_view(TileIndex::FIRST, Some(bag.tile()?))?,
        &mut pipe,
    )?;
    Ok(())
}

trait Luck {
    fn below(&mut self, sides: u8) -> u8;
}

struct RealLuck(u64);

impl RealLuck {
    fn seeded() -> Self {
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos() as u64)
            .unwrap_or(0x9e37_79b9_7f4a_7c15);
        Self(seed | 1)
    }
}

impl Luck for RealLuck {
    fn below(&mut self, sides: u8) -> u8 {
        let mut value = self.0;
        value ^= value << 13;
        value ^= value >> 7;
        value ^= value << 17;
        self.0 = value;
        (value % u64::from(sides.max(1))) as u8
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Spec {
    Dice { count: u8, sides: u8 },
    Coin,
}

impl Spec {
    fn label(self) -> String {
        match self {
            Self::Dice { count, sides } => format!("{count}d{sides}"),
            Self::Coin => "coin".into(),
        }
    }

    fn short(self) -> &'static str {
        match self {
            Self::Dice { sides: 6, .. } => "d6",
            Self::Dice { .. } => "d20",
            Self::Coin => "$",
        }
    }

    fn hint(self) -> &'static str {
        match self {
            Self::Dice { count, sides } => match (count, sides) {
                (1, 20) => "A twenty-sided die",
                (2, 6) => "Two six-sided dice",
                _ => "A handful of dice",
            },
            Self::Coin => "Heads or tails",
        }
    }

    fn roll(self, luck: &mut dyn Luck) -> Roll {
        match self {
            Self::Dice { count, sides } => {
                let values: Vec<u8> = (0..count).map(|_| luck.below(sides) + 1).collect();
                let total = values.iter().map(|&value| u16::from(value)).sum();
                Roll {
                    spec: self,
                    values,
                    total,
                }
            }
            Self::Coin => {
                let side = luck.below(2) + 1;
                Roll {
                    spec: self,
                    values: vec![side],
                    total: u16::from(side),
                }
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Roll {
    spec: Spec,
    values: Vec<u8>,
    total: u16,
}

impl Roll {
    fn summary(&self) -> String {
        match self.spec {
            Spec::Coin => if self.total == 1 { "Heads" } else { "Tails" }.into(),
            Spec::Dice { .. } => format!("{} = {}", self.spec.label(), self.total),
        }
    }

    fn fraction(&self) -> u16 {
        match self.spec {
            Spec::Coin => 500,
            Spec::Dice { count, sides } => {
                let most = u16::from(count) * u16::from(sides);
                self.total
                    .saturating_mul(api::PROGRESS_STEPS)
                    .checked_div(most)
                    .unwrap_or(0)
                    .min(api::PROGRESS_STEPS)
            }
        }
    }

    fn face(&self) -> u16 {
        match self.spec {
            Spec::Coin => self.total.clamp(1, 2),
            Spec::Dice { .. } => (self.total.saturating_sub(1) % 6) + 1,
        }
    }
}

#[derive(Default)]
struct Bag {
    last: Option<Roll>,
    rolls: u32,
    coins: u32,
    pending: Vec<Spec>,
}

impl Bag {
    fn roll(&mut self, spec: Spec, luck: &mut dyn Luck) {
        let roll = spec.roll(luck);
        match spec {
            Spec::Dice { .. } => self.rolls += 1,
            Spec::Coin => self.coins += 1,
        }
        self.last = Some(roll);
    }

    fn open(&mut self, action: u16, luck: &mut dyn Luck) -> bool {
        let Some(spec) = self
            .pending
            .get(usize::from(action.saturating_sub(1)))
            .copied()
        else {
            return false;
        };
        self.roll(spec, luck);
        true
    }

    fn act(&mut self, action: u16, luck: &mut dyn Luck) -> bool {
        match action {
            ROLL => self.roll(Spec::Dice { count: 2, sides: 6 }, luck),
            FLIP => self.roll(Spec::Coin, luck),
            CLEAR => self.last = None,
            _ => return false,
        }
        true
    }

    fn results(&mut self, query: &str) -> Result<LauncherItems, api::Error> {
        self.pending = offers(query);
        let mut items = LauncherItems::default();
        for (index, spec) in self.pending.iter().enumerate() {
            let mut item = LauncherItem::new(
                Text::new(&clip(
                    &format!("Roll {}", spec.label()),
                    api::MAX_LAUNCHER_TITLE,
                ))?,
                u16::try_from(index + 1).unwrap_or(u16::MAX),
            );
            item.subtitle = Text::optional(spec.hint());
            item.icon = Text::optional(spec.short()).map(Icon::Label);
            items.push(item)?;
        }
        Ok(items)
    }

    fn notice(&self, connection: &Plugin) -> Result<Option<Message>, api::Error> {
        let Some(last) = &self.last else {
            return Ok(None);
        };
        Ok(Some(connection.notify(
            Text::new("Dice Bag")?,
            Text::new(&clip(
                &format!("{} Click to flip a coin.", last.summary()),
                api::MAX_NOTICE,
            ))?,
            Some(FLIP),
        )?))
    }

    fn view(&self, look: &Look) -> Result<DockView, api::Error> {
        let summary = self
            .last
            .as_ref()
            .map(Roll::summary)
            .unwrap_or_else(|| "Ready to roll".into());
        let card_title = Text::new(&clip(&summary, api::MAX_TITLE))?;
        let mut buttons = Buttons::default();
        buttons.push(Button {
            icon: Icon::Label(Text::new("d6")?),
            action: Some(Action::Plugin(ROLL)),
            scroll: Some(SCROLL),
            badge: (self.rolls > 0).then_some(Badge::Dot),
            graph: None,
        })?;
        buttons.push(Button {
            icon: Icon::Label(Text::new("$")?),
            action: Some(Action::Plugin(FLIP)),
            scroll: None,
            badge: None,
            graph: None,
        })?;
        let mut menu = Menu::default();
        menu.push(MenuItem::new(Text::new("Roll 2d6")?, Action::Plugin(ROLL)))?;
        menu.push(MenuItem::new(
            Text::new("Flip a coin")?,
            Action::Plugin(FLIP),
        ))?;
        menu.push(MenuItem::Separator)?;
        menu.push(MenuItem::Item {
            label: Text::new("Clear")?,
            icon: None,
            action: Action::Plugin(CLEAR),
            checked: false,
            disabled: self.last.is_none(),
        })?;
        let mut view = DockView::new(
            Text::new(&clip(&format!("Dice Bag: {summary}"), api::MAX_TOOLTIP))?,
            buttons,
            menu,
        )?;
        view.card = Some(api::Card {
            title: card_title,
            subtitle: self.last.as_ref().and_then(|roll| {
                Text::new(&clip(
                    &format!("{} dice", roll.values.len()),
                    api::MAX_TITLE,
                ))
                .ok()
            }),
            app: None,
            art: self
                .last
                .as_ref()
                .and_then(|roll| dice_art(roll.face(), look)),
            icon: None,
            action: Some(Action::Plugin(ROLL)),
            scroll: None,
            swipe: None,
            graph: None,
            layout: api::CardLayout::Full,
            indicator: false,
        });
        let mut hover = HoverCard::new(Text::new("Dice Bag")?);
        hover.push(HoverRow::Text {
            label: Text::new("Rolls")?,
            value: Text::new(&self.rolls.to_string())?,
        })?;
        hover.push(HoverRow::Text {
            label: Text::new("Coins")?,
            value: Text::new(&self.coins.to_string())?,
        })?;
        if let Some(last) = &self.last {
            hover.push(HoverRow::IconText {
                icon: Icon::Label(Text::new(last.spec.short())?),
                text: Text::new(&clip(&last.summary(), api::MAX_LABEL))?,
            })?;
            hover.push(HoverRow::Line {
                text: Text::new(&clip(
                    &format!(
                        "Faces: {}",
                        last.values
                            .iter()
                            .map(u8::to_string)
                            .collect::<Vec<_>>()
                            .join(" ")
                    ),
                    api::MAX_LABEL,
                ))?,
            })?;
            hover.push(HoverRow::Progress {
                label: Text::new("Best possible")?,
                fraction: last.fraction(),
            })?;
        }
        view.hover = Some(hover);
        view.badge = (self.rolls > 0).then(|| Badge::Count(self.rolls.min(99) as u16));
        Ok(view)
    }

    fn tile(&self) -> Result<Tile, api::Error> {
        let mut tile = Tile::new(Text::new("Last roll")?);
        tile.icon = Some(Icon::Game);
        tile.state = match &self.last {
            Some(last) => TileState::Value(Text::new(&clip(&last.summary(), api::MAX_TILE_TEXT))?),
            None => TileState::Off,
        };
        tile.action = self.last.as_ref().map(|_| ROLL);
        tile.enabled = self.last.is_some();
        Ok(tile)
    }
}

fn offers(query: &str) -> Vec<Spec> {
    let query = query.trim();
    if query.is_empty() || query.eq_ignore_ascii_case("roll") {
        return vec![
            Spec::Dice { count: 2, sides: 6 },
            Spec::Dice {
                count: 1,
                sides: 20,
            },
            Spec::Coin,
        ];
    }
    parse_spec(query).into_iter().collect()
}

fn parse_spec(query: &str) -> Option<Spec> {
    let query = query.trim().to_ascii_lowercase();
    match query.as_str() {
        "coin" | "flip" | "toss" => return Some(Spec::Coin),
        _ => {}
    }
    let (count, sides) = match query.split_once('d') {
        Some((count, sides)) => (
            if count.is_empty() {
                1
            } else {
                count.parse::<u8>().ok()?
            },
            sides.parse::<u8>().ok()?,
        ),
        None => return None,
    };
    (1..=10).contains(&count).then_some(())?;
    (2..=100).contains(&sides).then_some(())?;
    Some(Spec::Dice { count, sides })
}

#[derive(Clone, Copy)]
struct Look {
    dark: bool,
    accent: [u8; 3],
}

impl Default for Look {
    fn default() -> Self {
        Self {
            dark: true,
            accent: [79, 156, 249],
        }
    }
}

impl Look {
    fn apply(&mut self, environment: &api::Environment) {
        self.dark = environment.dark;
        if environment.accent != [0; 3] {
            self.accent = environment.accent;
        }
    }
}

fn dice_art(face: u16, look: &Look) -> Option<Art> {
    let mut rgb = vec![0; ART_SIDE * ART_SIDE * 3];
    let background = if look.dark {
        [24, 26, 32]
    } else {
        [246, 247, 250]
    };
    let pip = if look.dark { look.accent } else { [30, 34, 44] };
    for y in 0..ART_SIDE {
        for x in 0..ART_SIDE {
            let border = x < 2 || y < 2 || x >= ART_SIDE - 2 || y >= ART_SIDE - 2;
            let color = if border { background } else { look.accent };
            let at = (y * ART_SIDE + x) * 3;
            rgb[at..at + 3].copy_from_slice(&color);
        }
    }
    let positions: &[(usize, usize)] = match face {
        1 => &[(6, 6)],
        2 => &[(3, 3), (8, 8)],
        3 => &[(3, 3), (6, 6), (8, 8)],
        4 => &[(3, 3), (3, 8), (8, 3), (8, 8)],
        5 => &[(3, 3), (3, 8), (6, 6), (8, 3), (8, 8)],
        _ => &[(3, 3), (3, 6), (3, 8), (8, 3), (8, 6), (8, 8)],
    };
    for &(cx, cy) in positions {
        for y in cy.saturating_sub(1)..=(cy + 1).min(ART_SIDE - 1) {
            for x in cx.saturating_sub(1)..=(cx + 1).min(ART_SIDE - 1) {
                let at = (y * ART_SIDE + x) * 3;
                rgb[at..at + 3].copy_from_slice(&pip);
            }
        }
    }
    Art::new(ART_SIDE, &rgb).ok()
}

fn clip(value: &str, max: usize) -> String {
    let clean: String = value.chars().filter(|ch| !ch.is_control()).collect();
    if clean.len() <= max {
        return clean;
    }
    let mut end = max;
    while !clean.is_char_boundary(end) {
        end -= 1;
    }
    clean[..end].trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FixedLuck(u8);

    impl Luck for FixedLuck {
        fn below(&mut self, sides: u8) -> u8 {
            let value = self.0 % sides.max(1);
            self.0 = self.0.wrapping_add(7);
            value
        }
    }

    fn connect() -> Plugin {
        let mut plugin = Plugin::connected(5_000);
        let init = Message::V01(Route::Initialize {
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
    fn parses_bounded_dice_and_coins() {
        assert_eq!(parse_spec("2d6"), Some(Spec::Dice { count: 2, sides: 6 }));
        assert_eq!(
            parse_spec("d20"),
            Some(Spec::Dice {
                count: 1,
                sides: 20
            })
        );
        assert_eq!(parse_spec(" 3D8 "), Some(Spec::Dice { count: 3, sides: 8 }));
        assert_eq!(parse_spec("coin"), Some(Spec::Coin));
        for query in ["", "d1", "0d6", "11d6", "2d101", "two d six", "roll"] {
            assert_eq!(parse_spec(query), None, "{query}");
        }
    }

    #[test]
    fn launcher_offers_defaults_and_the_asked_roll() {
        let mut bag = Bag::default();
        assert_eq!(bag.results("").unwrap(), bag.results("roll").unwrap());
        assert_eq!(bag.results("roll").unwrap().iter().count(), 3);
        assert_eq!(bag.pending.len(), 3);
        assert_eq!(bag.results("2d6").unwrap().iter().count(), 1);
        assert_eq!(bag.results("nothing").unwrap().iter().count(), 0);
        assert!(bag.pending.is_empty());
    }

    #[test]
    fn opening_a_result_rolls_the_offered_spec() {
        let mut bag = Bag::default();
        let mut luck = FixedLuck(0);
        bag.results("2d6").unwrap();
        assert!(bag.open(1, &mut luck));
        assert_eq!(bag.last.as_ref().unwrap().values.len(), 2);
        assert!(!bag.open(2, &mut luck));
        assert_eq!(bag.rolls, 1);
    }

    #[test]
    fn view_uses_every_part_and_badges_after_a_roll() {
        let mut bag = Bag::default();
        let look = Look::default();
        let empty = bag.view(&look).unwrap();
        assert_eq!(empty.parts(), 3);
        assert!(empty.badge.is_none());
        assert!(empty.card.as_ref().unwrap().art.is_none());
        bag.roll(Spec::Dice { count: 2, sides: 6 }, &mut FixedLuck(0));
        let view = bag.view(&look).unwrap();
        assert!(view.card.as_ref().unwrap().art.is_some());
        assert!(view.hover.is_some());
        assert!(view.badge.is_some());
        assert_eq!(view.parts(), 3);
    }

    #[test]
    fn coins_read_as_sides() {
        let heads = Spec::Coin.roll(&mut FixedLuck(0));
        assert_eq!((heads.summary().as_str(), heads.face()), ("Heads", 1));
        let tails = Spec::Coin.roll(&mut FixedLuck(1));
        assert_eq!((tails.summary().as_str(), tails.face()), ("Tails", 2));
    }

    #[test]
    fn serve_answers_queries_results_shortcuts_and_tiles() {
        let mut plugin = connect();
        let (send, requests) = mpsc::channel();
        let query = api::Number::new(5).unwrap();
        let queue = |route| send.send(Message::V01(route)).unwrap();
        queue(Route::Query {
            id: query,
            text: Text::new("2d6").unwrap(),
        });
        queue(Route::OpenResult {
            id: query,
            action: 1,
        });
        queue(Route::Shortcut {
            id: api::Number::new(7).unwrap(),
            shortcut: 0,
        });
        drop(send);

        let mut frames = Vec::new();
        serve(&mut frames, &mut plugin, &requests, &mut FixedLuck(0), || 0).unwrap();
        let mut input = frames.as_slice();
        let mut results = 0;
        let mut replies = Vec::new();
        let mut notices = 0;
        while !input.is_empty() {
            let Message::V01(route) = read_message(&mut input).unwrap();
            match route {
                Route::Results { items, .. } => {
                    assert_eq!(items.iter().next().unwrap().title.as_str(), "Roll 2d6");
                    results += 1;
                }
                Route::Activated {
                    id, accepted: true, ..
                }
                | Route::ShortcutDone { id } => replies.push(id.get()),
                Route::Notify { .. } => notices += 1,
                _ => {}
            }
        }
        assert_eq!(results, 1);
        assert_eq!(replies, [5, 7]);
        assert!(notices >= 2);
    }

    #[test]
    fn tile_and_menu_actions_share_the_bag() {
        let mut bag = Bag::default();
        let mut luck = FixedLuck(0);
        assert!(bag.act(ROLL, &mut luck));
        let tile = bag.tile().unwrap();
        assert_eq!(tile.action, Some(ROLL));
        assert!(matches!(tile.state, TileState::Value(_)));
        assert!(bag.act(CLEAR, &mut luck));
        assert_eq!(bag.tile().unwrap().state, TileState::Off);
        assert!(!bag.act(99, &mut luck));
    }
}
