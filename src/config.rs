//! User settings, stored as TOML in the per-user config folder.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::{env, fs, io};

use serde::{Deserialize, Serialize};

use crate::games::{Game, TTR_DISTRICTS};
use crate::names::Names;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Output {
    pub enabled: bool,
    /// Relative to the output folder, or an absolute path.
    pub file: String,
    /// See `Place::fill_in`.
    pub template: String,
}

impl Output {
    pub fn new(file: &str, template: &str) -> Self {
        Self {
            enabled: true,
            file: file.into(),
            template: template.into(),
        }
    }
}

/// Where a player is, as the text files tell it.
pub struct Place {
    pub game: Game,
    pub id: u32,
    pub district: String,
    /// How long they've been there, if that is known.
    pub time: Option<String>,
}

impl Place {
    /// Replaces `{district}`, `{id}`, `{game}` and `{time}`.
    pub fn fill_in(&self, template: &str) -> String {
        let text = match &self.time {
            Some(time) => template.replace("{time}", time),
            None => without_time(template),
        };
        text.replace("{id}", &self.id.to_string())
            .replace("{game}", self.game.short_name())
            .replace("{district}", &self.district)
    }
}

/// Leaves out `{time}` along with any brackets around it.
fn without_time(template: &str) -> String {
    if !template.contains("{time}") {
        return template.into();
    }
    ["({time})", "[{time}]", "{time}"]
        .iter()
        .fold(template.to_string(), |text, part| {
            text.replace(&format!(" {part}"), "").replace(part, "")
        })
        .trim()
        .into()
}

/// How `{time}` is written.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimeStyle {
    /// `4m`, `1h 04m`
    #[default]
    Units,
    /// `7s`, `4m 07s`, `1h 04m 07s`
    UnitsSeconds,
    /// `0:04`, `1:04`
    Clock,
    /// `0:07`, `4:07`, `1:04:07`
    ClockSeconds,
    /// `TimeFormat::custom`
    Custom,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TimeFormat {
    pub style: TimeStyle,
    /// Has `{h}`, `{m}` and `{s}`, or `{hh}`, `{mm}` and `{ss}` for at least
    /// two digits. Kept when another style is chosen.
    pub custom: String,
}

impl Default for TimeFormat {
    fn default() -> Self {
        Self {
            style: TimeStyle::default(),
            custom: "{h}:{mm}:{ss}".into(),
        }
    }
}

impl TimeFormat {
    pub fn format(&self, seconds: i64) -> String {
        let (h, m, s) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
        match self.style {
            TimeStyle::Units if h == 0 => format!("{m}m"),
            TimeStyle::Units => format!("{h}h {m:02}m"),
            TimeStyle::UnitsSeconds => match (h, m) {
                (0, 0) => format!("{s}s"),
                (0, m) => format!("{m}m {s:02}s"),
                _ => format!("{h}h {m:02}m {s:02}s"),
            },
            TimeStyle::Clock => format!("{h}:{m:02}"),
            TimeStyle::ClockSeconds if h == 0 => format!("{m}:{s:02}"),
            TimeStyle::ClockSeconds => format!("{h}:{m:02}:{s:02}"),
            TimeStyle::Custom => self.fill_in_custom(seconds),
        }
    }

    /// What a unit that isn't used would show goes to the next smaller one, so
    /// `{m} min` counts on after an hour.
    fn fill_in_custom(&self, seconds: i64) -> String {
        let mut text = self.custom.clone();
        let mut left = seconds;
        for (short, long, size) in [
            ("{h}", "{hh}", 3600),
            ("{m}", "{mm}", 60),
            ("{s}", "{ss}", 1),
        ] {
            if text.contains(short) || text.contains(long) {
                let count = left / size;
                left %= size;
                text = text
                    .replace(short, &count.to_string())
                    .replace(long, &format!("{count:02}"));
            }
        }
        text
    }

    pub fn shows_seconds(&self) -> bool {
        match self.style {
            TimeStyle::Units | TimeStyle::Clock => false,
            TimeStyle::UnitsSeconds | TimeStyle::ClockSeconds => true,
            TimeStyle::Custom => self.custom.contains("{s}") || self.custom.contains("{ss}"),
        }
    }

    /// Whether a custom format has any time in it.
    pub fn is_valid(&self) -> bool {
        self.style != TimeStyle::Custom || self.format(0) != self.custom
    }
}

/// What the shared file shows while both games are in a district.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BothOpen {
    /// The one whose district changed last.
    #[default]
    Latest,
    Ttr,
    Tlopo,
    /// Both, each on its own line.
    Each,
}

/// Which text files are written.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputMode {
    /// Each game's own files.
    Individual,
    /// One file that follows whichever game is being played.
    #[default]
    Unified,
}

/// The file for `OutputMode::Unified`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Shared {
    /// Relative to the output folder, or an absolute path.
    pub file: String,
    /// See `Place::fill_in`.
    pub template: String,
    pub offline_text: String,
    pub both_open: BothOpen,
}

impl Default for Shared {
    fn default() -> Self {
        Self {
            file: "now-playing.txt".into(),
            template: "{district}".into(),
            offline_text: String::new(),
            both_open: BothOpen::default(),
        }
    }
}

/// Where the text files go.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputFolder {
    /// Next to the app.
    #[default]
    Tracker,
    /// Each game's own folder. The unified file belongs to no game, so it goes
    /// next to the app instead.
    Game,
    /// The one the user chose.
    Custom,
}

/// The folder the app is in, or the one for its settings if files can't be
/// written there, as in Program Files.
fn tracker_dir() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        env::current_exe()
            .ok()
            .and_then(|exe| Some(exe.parent()?.to_path_buf()))
            .filter(|dir| is_writable(dir))
            .unwrap_or_else(Config::dir)
    })
}

/// Only trying it tells for sure.
fn is_writable(dir: &Path) -> bool {
    let probe = dir.join(format!("district-tracker-{}.tmp", std::process::id()));
    let created = fs::File::create_new(&probe).is_ok();
    created && fs::remove_file(&probe).is_ok()
}

/// How long past visits stay in the history.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeepHistory {
    /// Until the app closes.
    Session,
    Month,
    #[default]
    Year,
    Forever,
}

/// What to call a visit to Welcome Valley, which is within a district.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ValleyText {
    #[default]
    Both,
    Valley,
    District,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GameConfig {
    pub enabled: bool,
    /// Folder containing `logs`, if the user chose one. Otherwise, or if it
    /// no longer exists, the game is found automatically.
    pub game_dir: Option<PathBuf>,
    pub outputs: Vec<Output>,
    /// What the files say while the player isn't in a district.
    pub offline_text: String,
    /// What the files say in Welcome Valley; only used for Toontown Rewritten.
    pub welcome_valley: ValleyText,
    /// Names that add to or override the known ones (keys are ids).
    pub custom_districts: BTreeMap<String, String>,
}

impl Default for GameConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            game_dir: None,
            outputs: vec![Output::new("district.txt", "{district}")],
            offline_text: String::new(),
            welcome_valley: ValleyText::default(),
            custom_districts: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub always_on_top: bool,
    pub start_with_windows: bool,
    pub check_for_updates: bool,
    /// Whether minimizing hides the window, leaving an icon by the clock.
    pub minimize_to_tray: bool,
    /// Whether the close button does that too, instead of closing the app.
    pub close_to_tray: bool,
    /// Whether pausing a game clears its text. If not, the last district stays
    /// until the game closes.
    pub hide_when_paused: bool,
    pub keep_history: KeepHistory,
    pub output_mode: OutputMode,
    pub output_folder: OutputFolder,
    /// For `OutputFolder::Custom`. Kept when another is chosen.
    pub custom_folder: Option<PathBuf>,
    pub time_format: TimeFormat,
    pub shared: Shared,
    pub ttr: GameConfig,
    pub tlopo: GameConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            always_on_top: false,
            start_with_windows: false,
            check_for_updates: true,
            minimize_to_tray: true,
            close_to_tray: false,
            hide_when_paused: true,
            keep_history: KeepHistory::default(),
            output_mode: OutputMode::default(),
            output_folder: OutputFolder::default(),
            custom_folder: None,
            time_format: TimeFormat::default(),
            shared: Shared::default(),
            ttr: GameConfig::default(),
            tlopo: GameConfig::default(),
        }
    }
}

impl Config {
    /// Folder for settings, the saved TLOPO district list and the history.
    pub fn dir() -> PathBuf {
        let base = env::var_os("APPDATA")
            .map(PathBuf::from)
            .or_else(|| env::home_dir().map(|h| h.join(".config")))
            .unwrap_or_default();
        base.join("District Tracker")
    }

    pub fn game(&self, game: Game) -> &GameConfig {
        match game {
            Game::Ttr => &self.ttr,
            Game::Tlopo => &self.tlopo,
        }
    }

    pub fn game_mut(&mut self, game: Game) -> &mut GameConfig {
        match game {
            Game::Ttr => &mut self.ttr,
            Game::Tlopo => &mut self.tlopo,
        }
    }

    /// Loads settings; a missing file just means defaults.
    pub fn load(path: &Path) -> Result<Self, String> {
        match fs::read_to_string(path) {
            Ok(text) => {
                Self::parse(&text).map_err(|e| format!("{} is invalid: {e}", path.display()))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(format!("Can't read {}: {e}", path.display())),
        }
    }

    fn parse(text: &str) -> Result<Self, String> {
        let message = |e: toml::de::Error| e.message().to_string();
        let mut config: Self = toml::from_str(text).map_err(message)?;
        let table: toml::Table = toml::from_str(text).map_err(message)?;
        if table.contains_key("outputs") {
            // Before TLOPO support, the Toontown settings were at the top.
            config.ttr = toml::from_str(text).map_err(message)?;
        }
        if !table.contains_key("output_mode") {
            // From before the choice existed: OBS may be reading these files.
            config.output_mode = OutputMode::Individual;
        }
        Ok(config)
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let text = toml::to_string_pretty(self).map_err(|e| e.to_string())?;
        path.parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|()| fs::write(path, text))
            .map_err(|e| format!("Can't save {}: {e}", path.display()))
    }

    /// The folder both games' files go in, or `None` for each game's own.
    pub fn output_dir(&self) -> Option<&Path> {
        match (self.output_folder, &self.custom_folder) {
            (OutputFolder::Game, _) if self.output_mode == OutputMode::Individual => None,
            (OutputFolder::Custom, Some(dir)) => Some(dir),
            _ => Some(tracker_dir()),
        }
    }

    /// The one file for both games, if that is what's written.
    pub fn shared_path(&self) -> Option<PathBuf> {
        if self.output_mode != OutputMode::Unified {
            return None;
        }
        Some(self.output_dir()?.join(&self.shared.file))
    }

    /// A game's settings with only the files that should be written, and full
    /// paths for those that don't go in the game's folder.
    pub fn active(&self, game: Game) -> GameConfig {
        let mut config = self.game(game).clone();
        if self.output_mode == OutputMode::Unified {
            config.outputs.clear();
        }
        if let Some(dir) = self.output_dir() {
            for output in &mut config.outputs {
                output.file = in_shared_folder(dir, game, &output.file);
            }
        }
        config
    }

    /// Two entries writing one file would keep overwriting each other.
    pub fn duplicate_output(&self) -> Option<PathBuf> {
        let mut seen = HashSet::new();
        Game::ALL
            .into_iter()
            .map(|game| (game, self.active(game)))
            .filter(|(_, config)| config.enabled)
            .flat_map(|(game, config)| {
                // The games never share a folder, so any two names will do
                // for one that is found automatically.
                let found = Path::new(game.install_folder());
                config.output_paths(config.game_dir.as_deref().unwrap_or(found))
            })
            .find(|path| !seen.insert(path.to_string_lossy().to_lowercase()))
    }
}

/// Puts the game in the file's name, as both games may use the same one. A
/// full path was typed on purpose, so that stays as it is.
fn in_shared_folder(dir: &Path, game: Game, file: &str) -> String {
    let path = Path::new(file);
    let path = match path.file_name() {
        Some(name) if path.is_relative() => {
            let name = format!("{}{}", game.file_prefix(), name.to_string_lossy());
            dir.join(path.with_file_name(name))
        }
        _ => dir.join(path),
    };
    path.to_string_lossy().into_owned()
}

impl GameConfig {
    /// The files to write when the game is in `dir`.
    pub fn output_paths(&self, dir: &Path) -> Vec<PathBuf> {
        let enabled = self.outputs.iter().filter(|o| o.enabled);
        enabled.map(|o| dir.join(&o.file)).collect()
    }

    /// The chosen folder, if it is still there.
    pub fn chosen_dir(&self) -> Option<&Path> {
        self.game_dir.as_deref().filter(|d| d.join("logs").is_dir())
    }
}

/// The game's own list, by id, without the user's changes.
pub fn known_districts(game: Game, tlopo_names: &Names) -> Vec<(u32, &str)> {
    match game {
        Game::Ttr => TTR_DISTRICTS.to_vec(),
        Game::Tlopo => tlopo_names
            .iter()
            .map(|(id, n)| (*id, n.as_str()))
            .collect(),
    }
}

/// Looks up a name: the user's own first, then the game's list.
pub fn district_name<'a>(
    config: &'a GameConfig,
    game: Game,
    tlopo_names: &'a Names,
    id: u32,
) -> Option<&'a str> {
    let known = || match game {
        Game::Ttr => TTR_DISTRICTS.iter().find(|(d, _)| *d == id).map(|d| d.1),
        Game::Tlopo => tlopo_names.get(&id).map(String::as_str),
    };
    config
        .custom_districts
        .get(&id.to_string())
        .map(String::as_str)
        .or_else(known)
}

/// Accepts the game folder, or its `logs` folder picked by mistake.
pub fn normalize_game_dir(picked: &Path) -> Option<PathBuf> {
    if picked.join("logs").is_dir() {
        return Some(picked.to_path_buf());
    }
    let is_logs = picked
        .file_name()
        .is_some_and(|n| n.eq_ignore_ascii_case("logs"));
    if is_logs {
        picked.parent().map(Path::to_path_buf)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn place(minutes: Option<i64>) -> Place {
        let time = minutes.map(|m| TimeFormat::default().format(m * 60));
        Place {
            game: Game::Ttr,
            id: 5120,
            district: "Zapwood".into(),
            time,
        }
    }

    #[test]
    fn fills_in_templates() {
        let text = |minutes, template| place(minutes).fill_in(template);
        assert_eq!(text(Some(0), "{district} ({time})"), "Zapwood (0m)");
        assert_eq!(text(Some(65), "{time} in {id}"), "1h 05m in 5120");
        assert_eq!(
            text(Some(5), "{game}: {district}"),
            "Toontown Rewritten: Zapwood"
        );
        // An unknown time doesn't leave empty brackets behind.
        assert_eq!(text(None, "{district} ({time})"), "Zapwood");
        assert_eq!(text(None, "{district} [{time}]!"), "Zapwood!");
        assert_eq!(text(None, "{time} {district}"), "Zapwood");
        assert_eq!(text(None, " {district} "), " Zapwood ");
    }

    #[test]
    fn formats_time() {
        use TimeStyle::*;
        let times = [7, 247, 3847, 90_000];
        for (style, custom, expected) in [
            (Units, "", ["0m", "4m", "1h 04m", "25h 00m"]),
            (
                UnitsSeconds,
                "",
                ["7s", "4m 07s", "1h 04m 07s", "25h 00m 00s"],
            ),
            (Clock, "", ["0:00", "0:04", "1:04", "25:00"]),
            (ClockSeconds, "", ["0:07", "4:07", "1:04:07", "25:00:00"]),
            (
                Custom,
                "{h}h {m}m {s}s",
                ["0h 0m 7s", "0h 4m 7s", "1h 4m 7s", "25h 0m 0s"],
            ),
            (Custom, "{m} min", ["0 min", "4 min", "64 min", "1500 min"]),
            (
                Custom,
                "{hh}.{mm}.{ss}",
                ["00.00.07", "00.04.07", "01.04.07", "25.00.00"],
            ),
            (Custom, "{h}:{s}", ["0:7", "0:247", "1:247", "25:0"]),
        ] {
            let custom = custom.into();
            let format = TimeFormat { style, custom };
            assert_eq!(times.map(|t| format.format(t)), expected);
            assert!(format.is_valid());
        }
        let custom = "{x} hours".into();
        let style = Custom;
        assert!(!TimeFormat { style, custom }.is_valid());
    }

    #[test]
    fn only_new_settings_get_the_default_file() {
        let one = Output::new("district.txt", "{district}");
        assert_eq!(GameConfig::default().outputs, std::slice::from_ref(&one));

        // Those saved when there were two keep both.
        let mut config = Config::default();
        let second = Output::new("district2.txt", "District: {district}");
        config.ttr.outputs.push(second.clone());
        let text = toml::to_string_pretty(&config).unwrap();
        assert_eq!(Config::parse(&text).unwrap().ttr.outputs, [one, second]);
    }

    #[test]
    fn survives_toml_round_trip() {
        let mut config = Config::default();
        config.tlopo.game_dir = Some(r"C:\Games\TLOPO".into());
        config.ttr.enabled = false;
        config.ttr.welcome_valley = ValleyText::District;
        config.keep_history = KeepHistory::Forever;
        config.hide_when_paused = false;
        config.time_format.style = TimeStyle::ClockSeconds;
        config.time_format.custom = "{m} min".into();
        config.shared.both_open = BothOpen::Each;
        config.shared.file = "both.txt".into();
        config.output_folder = OutputFolder::Custom;
        config.custom_folder = Some(r"D:\Stream".into());
        config
            .ttr
            .custom_districts
            .insert("5140".into(), "New Place".into());
        let text = toml::to_string_pretty(&config).unwrap();
        assert_eq!(Config::parse(&text).unwrap(), config);
    }

    #[test]
    fn reads_settings_from_before_tlopo() {
        let old = r#"
            always_on_top = true
            game_dir = 'C:\TTR'
            [[outputs]]
            enabled = true
            file = "mine.txt"
            template = "In {district}"
            [custom_districts]
            5140 = "New Place"
        "#;
        let config = Config::parse(old).unwrap();
        assert!(config.always_on_top && config.ttr.enabled);
        assert_eq!(config.ttr.game_dir, Some(r"C:\TTR".into()));
        assert_eq!(
            config.ttr.outputs,
            [Output::new("mine.txt", "In {district}")]
        );
        assert_eq!(config.ttr.custom_districts["5140"], "New Place");
        assert_eq!(config.tlopo, GameConfig::default());
        assert_eq!(config.shared, Shared::default());
        assert_eq!(config.output_mode, OutputMode::Individual);
        assert_eq!(config.output_folder, OutputFolder::Tracker);
        assert_eq!(Config::default().output_mode, OutputMode::Unified);
        assert!(config.minimize_to_tray && config.hide_when_paused && config.check_for_updates);
    }

    #[test]
    fn custom_names_win() {
        let names = Names::from([(4040, "Cortos".into())]);
        let mut config = GameConfig::default();
        let name = |c: &GameConfig, g, id| district_name(c, g, &names, id).map(str::to_string);
        assert_eq!(name(&config, Game::Tlopo, 4040).as_deref(), Some("Cortos"));
        assert_eq!(name(&config, Game::Ttr, 4040), None);
        assert_eq!(
            name(&config, Game::Ttr, 5060).as_deref(),
            Some("Splat Summit")
        );
        config.custom_districts.insert("4040".into(), "Mine".into());
        assert_eq!(name(&config, Game::Tlopo, 4040).as_deref(), Some("Mine"));
    }

    #[test]
    fn puts_files_in_the_chosen_folder() {
        let exe = env::current_exe().unwrap();
        let next_to_exe = exe.parent().unwrap();
        let mut config = Config::default();
        assert_eq!(
            config.shared_path(),
            Some(next_to_exe.join("now-playing.txt"))
        );
        assert!(config.active(Game::Ttr).outputs.is_empty());

        // The games' files have the same names, but can't be the same file.
        config.output_mode = OutputMode::Individual;
        let paths = |c: &Config, g| c.active(g).output_paths(Path::new(r"C:\Game"));
        assert_eq!(config.shared_path(), None);
        assert_eq!(
            paths(&config, Game::Ttr)[0],
            next_to_exe.join("ttr-district.txt")
        );
        assert_eq!(config.duplicate_output(), None);

        config.output_folder = OutputFolder::Custom;
        assert_eq!(config.output_dir(), Some(next_to_exe), "none chosen yet");
        config.custom_folder = Some(r"D:\Stream".into());
        config.tlopo.outputs[0].file = r"live\now.txt".into();
        let mine = Output::new(r"E:\mine.txt", "{district}");
        config.tlopo.outputs.push(mine);
        assert_eq!(
            paths(&config, Game::Tlopo),
            [
                Path::new(r"D:\Stream\live\tlopo-now.txt"),
                Path::new(r"E:\mine.txt")
            ]
        );

        config.output_folder = OutputFolder::Game;
        assert_eq!(
            paths(&config, Game::Ttr)[0],
            Path::new(r"C:\Game\district.txt")
        );
        config.output_mode = OutputMode::Unified;
        assert_eq!(
            config.shared_path(),
            Some(next_to_exe.join("now-playing.txt"))
        );
    }

    #[test]
    fn notices_folders_it_cannot_write_to() {
        assert!(is_writable(&env::temp_dir()));
        assert!(!is_writable(Path::new(r"C:\no such folder")));
    }

    #[test]
    fn finds_outputs_that_collide() {
        let mut config = Config {
            output_mode: OutputMode::Individual,
            output_folder: OutputFolder::Game,
            ..Config::default()
        };
        config.ttr.game_dir = Some("a".into());
        config.tlopo.game_dir = Some("b".into());
        assert_eq!(config.duplicate_output(), None);
        config.tlopo.game_dir = Some("A".into());
        assert!(config.duplicate_output().is_some());
        config.tlopo.enabled = false;
        assert_eq!(config.duplicate_output(), None);

        let mut config = Config {
            output_mode: OutputMode::Individual,
            output_folder: OutputFolder::Game,
            ..Config::default()
        };
        config.ttr.outputs.push(Output::new("District.txt", "{id}"));
        assert!(
            config.duplicate_output().is_some(),
            "same file, unknown folder"
        );
        config.output_mode = OutputMode::Unified;
        assert_eq!(config.duplicate_output(), None, "those aren't written");
    }
}
