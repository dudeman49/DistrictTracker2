//! What differs between the supported games: districts, files and log format.

use std::path::Path;

use chrono::{DateTime, Local, NaiveDateTime};
use memchr::memmem::Finder;
use memchr::memrchr;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Game {
    Ttr,
    Tlopo,
}

impl Game {
    pub const ALL: [Self; 2] = [Self::Ttr, Self::Tlopo];

    pub fn name(self) -> &'static str {
        match self {
            Self::Ttr => "Toontown Rewritten",
            Self::Tlopo => "The Legend of Pirates Online",
        }
    }

    pub fn short_name(self) -> &'static str {
        match self {
            Self::Ttr => "Toontown Rewritten",
            Self::Tlopo => "TLOPO",
        }
    }

    /// Tells the games' files apart when they share a folder.
    pub fn file_prefix(self) -> &'static str {
        match self {
            Self::Ttr => "ttr-",
            Self::Tlopo => "tlopo-",
        }
    }

    /// Default name of the install folder.
    pub fn install_folder(self) -> &'static str {
        match self {
            Self::Ttr => "Toontown Rewritten",
            Self::Tlopo => "TLOPO",
        }
    }

    /// Whether a process is the game itself, not its launcher.
    pub fn is_exe(self, name: &str) -> bool {
        let names: &[&str] = match self {
            Self::Ttr => &["TTREngine64.exe", "TTREngine.exe"],
            Self::Tlopo => &["tlopo.exe"],
        };
        names.iter().any(|n| n.eq_ignore_ascii_case(name))
    }

    /// Both games keep a `logs` folder; TLOPO's is told apart by its exe.
    pub fn is_dir(self, dir: &Path) -> bool {
        dir.join("logs").is_dir() && dir.join("tlopo.exe").exists() == (self == Self::Tlopo)
    }

    /// Whether a file in the `logs` folder is a game log. TLOPO also keeps
    /// launcher and error logs there, which can be newer than the game's.
    pub fn is_log(self, file_name: &str) -> bool {
        match self {
            Self::Ttr => true,
            Self::Tlopo => file_name.starts_with("tlopo-") && file_name.ends_with(".log"),
        }
    }

    /// Texts that precede the messages of interest.
    fn needles(self) -> &'static [&'static str] {
        match self {
            Self::Ttr => &[TTR_SHARD, TTR_REQUEST, TTR_REDIRECT],
            Self::Tlopo => &[" PiratesClientRepository: "],
        }
    }
}

const TTR_SHARD: &str = ": Entering shard ";
/// Logged for every change of area, by teleport, tunnel or door.
const TTR_REQUEST: &str = ": enter(requestStatus=";
/// The server's answer when Welcome Valley was requested.
const TTR_REDIRECT: &str = ": Redirecting to zone ";

/// Welcome Valley isn't a shard but a set of zones within every shard: the game
/// says "in the 'Welcome Valley' District within 'Zoink Falls'". This id, from
/// its first zone, 22000, is only for looking up its name.
pub const WELCOME_VALLEY: u32 = 2200;

/// In the order the app lists them. TLOPO's list comes from its API; see
/// `names`.
pub const TTR_DISTRICTS: [(u32, &str); 15] = [
    (WELCOME_VALLEY, "Welcome Valley"),
    (5000, "Gulp Gulch"),
    (5010, "Splashport"),
    (5020, "Fizzlefield"),
    (5030, "Whoosh Rapids"),
    (5040, "Blam Canyon"),
    (5050, "Hiccup Hills"),
    (5060, "Splat Summit"),
    (5070, "Thwackville"),
    (5080, "Zoink Falls"),
    (5090, "Kaboom Cliffs"),
    (5100, "Bounceboro"),
    (5110, "Boingbury"),
    (5120, "Zapwood"),
    (5130, "Splatville"),
];

/// The district id is the first four digits of a nine-digit shard number.
///
/// The rest varies: TLOPO logs `404000001` for what its API calls
/// `404000000`. Requiring all digits avoids misreading a half-written line.
pub fn district_id(shard: &[u8]) -> Option<u32> {
    let digits = shard.get(..9)?;
    if !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    Some(
        digits[..4]
            .iter()
            .fold(0, |id, d| id * 10 + u32::from(d - b'0')),
    )
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Event {
    Enter(u32),
    Leave,
    /// Moved to an area that is or isn't part of Welcome Valley.
    Area {
        welcome_valley: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LogEvent {
    pub event: Event,
    /// TLOPO stamps its lines; Toontown Rewritten doesn't.
    pub time: Option<DateTime<Local>>,
}

pub struct Parser {
    game: Game,
    finders: Vec<Finder<'static>>,
}

impl Parser {
    pub fn new(game: Game) -> Self {
        Self {
            game,
            finders: game.needles().iter().map(Finder::new).collect(),
        }
    }

    /// Appends the events in a block of log text, searching the raw bytes
    /// instead of splitting and decoding every line.
    pub fn scan(&self, block: &[u8], events: &mut Vec<LogEvent>) {
        let mut found: Vec<(usize, LogEvent)> = Vec::new();
        for finder in &self.finders {
            for at in finder.find_iter(block) {
                let message = &block[at + finder.needle().len()..];
                let line = memrchr(b'\n', &block[..at]).map_or(0, |i| i + 1);
                let prefix = &block[line..at];
                let event = match self.game {
                    Game::Ttr if !is_ttr_source(prefix) => None,
                    Game::Ttr => ttr_event(finder.needle(), message),
                    Game::Tlopo => tlopo_event(message),
                };
                if let Some(event) = event {
                    let time = parse_time(prefix);
                    found.push((at, LogEvent { event, time }));
                }
            }
        }
        // Each finder goes through the whole block, so restore the log's order.
        found.sort_by_key(|(at, _)| *at);
        events.extend(found.into_iter().map(|(_, event)| event));
    }
}

/// Whether this is the source at the start of a line, like `:vlt912bac09`.
/// It used to be `:OTPClientRepository`, but the game now scrambles its names,
/// so any single word counts.
fn is_ttr_source(prefix: &[u8]) -> bool {
    prefix.split_first().is_some_and(|(first, name)| {
        let is_word = |b: &u8| b.is_ascii_alphanumeric() || *b == b'_';
        *first == b':' && !name.is_empty() && name.iter().all(is_word)
    })
}

fn ttr_event(needle: &[u8], message: &[u8]) -> Option<Event> {
    if needle == TTR_SHARD.as_bytes() {
        return district_id(message).map(Event::Enter);
    }
    let line = message.split(|b| *b == b'\n').next()?;
    let line = std::str::from_utf8(line).ok()?.trim_end();
    // Checking how each ends avoids misreading a half-written line.
    let zone = if needle == TTR_REDIRECT.as_bytes() {
        line.strip_suffix('.')?
    } else {
        let request = line.strip_suffix("})")?;
        if request_value(request, "'shardId': ")? != "None" {
            // Also changes shard, which is logged once it happens.
            return None;
        }
        request_value(request, "'zoneId': ")?
    };
    Some(Event::Area {
        // Zones without a number are private, like a player's estate.
        welcome_valley: zone.parse().is_ok_and(is_welcome_valley),
    })
}

fn request_value<'a>(request: &'a str, key: &str) -> Option<&'a str> {
    let (_, rest) = request.split_once(key)?;
    rest.split(',').next()
}

/// The game's own rule. Zone 0 asks the server for a place in it.
fn is_welcome_valley(zone: u32) -> bool {
    zone == 0 || (22_000..61_000).contains(&zone)
}

fn tlopo_event(message: &[u8]) -> Option<Event> {
    if let Some(shard) = message.strip_prefix(b"Current shard is: ") {
        return district_id(shard).map(Event::Enter);
    }
    let left = message.starts_with(b"Exiting shard") || message.starts_with(b"Exiting cleanly");
    left.then_some(Event::Leave)
}

/// Reads a `:03-13-2026 04:56:05` prefix, which is in local time.
fn parse_time(prefix: &[u8]) -> Option<DateTime<Local>> {
    let text = std::str::from_utf8(prefix).ok()?.strip_prefix(':')?;
    NaiveDateTime::parse_from_str(text, "%m-%d-%Y %H:%M:%S")
        .ok()?
        .and_local_timezone(Local)
        .earliest()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan(game: Game, text: &str) -> Vec<LogEvent> {
        let mut events = Vec::new();
        Parser::new(game).scan(text.as_bytes(), &mut events);
        events
    }

    #[test]
    fn parses_ttr_lines() {
        let entered = |id| LogEvent {
            event: Event::Enter(id),
            time: None,
        };
        // From a real log in December 2026, around an unrelated line.
        let log = "\
:vlt912bac09: Entering shard 506000001\r
:vlt912bac09(warning): Setting last known district session to: 506000000_4A34703D\r
:vlt912bac09: Entering shard 504000001\r
";
        assert_eq!(scan(Game::Ttr, log), [entered(5060), entered(5040)]);
        let old = "noise\r\n:OTPClientRepository: Entering shard 506000000\r\n";
        assert_eq!(scan(Game::Ttr, old), [entered(5060)]);
    }

    fn request(hood: &str, zone: &str, shard: &str) -> String {
        format!(
            ":vltf777d7a2: enter(requestStatus={{'loader': 'SafeZoneLoader', 'where': \
             'Playground', 'how': 'TeleportIn', 'hoodId': {hood}, 'zoneId': {zone}, \
             'shardId': {shard}, 'avId': -1}})\r\n"
        )
    }

    #[test]
    fn recognizes_welcome_valley() {
        let areas = |log: &str| -> Vec<_> {
            scan(Game::Ttr, log)
                .iter()
                .map(|e| match e.event {
                    Event::Area { welcome_valley } => welcome_valley,
                    other => panic!("{other:?}"),
                })
                .collect()
        };
        for (hood, zone, expected) in [
            ("0", "0", true),
            ("22000", "22100", true),
            ("23000", "23000", true),
            ("60000", "60999", true),
            ("2000", "2000", false),
            ("21000", "21999", false),
            ("61000", "61000", false),
            ("16000", "None", false),
            ("16000", "-1", false),
        ] {
            assert_eq!(areas(&request(hood, zone, "None")), [expected], "{zone}");
        }
        assert_eq!(
            areas(":vltf777d7a2: Redirecting to zone 22000.\r\n"),
            [true]
        );
        assert_eq!(
            areas(":vltf777d7a2: Redirecting to zone 2000.\r\n"),
            [false]
        );

        // Changing shard is left to its own line; half a line isn't read.
        assert!(areas(&request("2000", "2000", "512000001")).is_empty());
        let line = request("0", "0", "None");
        assert!(areas(&line[..line.len() - 5]).is_empty());
        assert!(areas(":vltf777d7a2: Redirecting to zone 2200").is_empty());
    }

    #[test]
    fn keeps_the_order_of_different_lines() {
        let log = [
            request("0", "0", "None"),
            ":vlt912bac09: Entering shard 512000001\r\n".into(),
            request("2000", "2000", "None"),
        ];
        let events: Vec<_> = scan(Game::Ttr, &log.concat())
            .iter()
            .map(|e| e.event)
            .collect();
        let expected = [
            Event::Area {
                welcome_valley: true,
            },
            Event::Enter(5120),
            Event::Area {
                welcome_valley: false,
            },
        ];
        assert_eq!(events, expected);
    }

    #[test]
    fn parses_tlopo_lines() {
        let log = "\
:03-18-2026 01:26:37 PiratesClientRepository: Current shard is: 412000001\r
MotionTrail task removed\r
:03-18-2026 01:26:54 PiratesClientRepository: Exiting shard..\r
:03-18-2026 01:26:54 PiratesClientRepository: Cleaning up shard objects..\r
:03-18-2026 01:27:01 PiratesClientRepository: Current shard is: 409000001\r
:03-18-2026 01:27:26 PiratesClientRepository: Exiting cleanly\r
";
        let events = scan(Game::Tlopo, log);
        let kinds: Vec<_> = events.iter().map(|e| e.event).collect();
        let expected = [
            Event::Enter(4120),
            Event::Leave,
            Event::Enter(4090),
            Event::Leave,
        ];
        assert_eq!(kinds, expected);
        let time = events[2].time.unwrap().naive_local().to_string();
        assert_eq!(time, "2026-03-18 01:27:01");
    }

    #[test]
    fn ignores_partial_and_foreign_lines() {
        for text in [
            "",
            ":OTPClientRepository: Entering shard ",
            ":OTPClientRepository: Entering shard 5060",
            ":OTPClientRepository: Entering shard abcdefghi",
            ":chat: someone said: Entering shard 506000000",
            "someone: Entering shard 506000000",
            ":03-18-2026 01:26:37 PiratesClientRepository: Current shard is: 41200",
        ] {
            assert!(scan(Game::Ttr, text).is_empty(), "{text}");
            assert!(scan(Game::Tlopo, text).is_empty(), "{text}");
        }
    }
}
