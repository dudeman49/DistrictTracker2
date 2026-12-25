//! Follows each enabled game's newest log and keeps its output files current.
//!
//! Runs on its own thread so tracking continues while the window is minimized.
//! An idle poll costs two file-metadata lookups per game; files are only read
//! when the log grew, and the window is only woken when something changed.
//!
//! A log doesn't say whether its game still runs, so that is checked too:
//! nobody should see an old district on stream.

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::mem;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use chrono::{DateTime, Local, TimeDelta};
use memchr::memrchr;
use serde::{Deserialize, Serialize};

use crate::config::{
    BothOpen, Config, GameConfig, KeepHistory, Place, TimeFormat, ValleyText, district_name,
};
use crate::games::{Event, Game, LogEvent, Parser, WELCOME_VALLEY};
use crate::history;
use crate::names::{self, Names};
use crate::system::{self, GameProcess};

const POLL_INTERVAL: Duration = Duration::from_secs(1);
const SECOND_MARGIN: Duration = Duration::from_millis(5);
/// How many polls between checks that normally find nothing: whether an older
/// log became the newest, whether an output file was edited or deleted, and
/// whether a game started. Listing processes is by far the most expensive of
/// these, but a new or growing log triggers that one right away.
const POLLS_PER_RECHECK: u32 = 15;
const READ_CHUNK: usize = 64 * 1024;

/// On login TLOPO logs a default district just before the chosen one.
const PASSING_THROUGH: TimeDelta = TimeDelta::seconds(2);

/// Names of the files in the app's own folder.
const NAMES_CACHE: &str = "tlopo-districts.json";
const HISTORY: &str = "history.jsonl";

const NAMES_REFRESH: Duration = Duration::from_secs(60 * 60);
const NAMES_RETRY: Duration = Duration::from_secs(5 * 60);
const NAMES_REFRESH_IF_UNKNOWN: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Visit {
    pub game: Game,
    pub id: u32,
    /// Whether this was in Welcome Valley, within the district.
    #[serde(default)]
    pub welcome_valley: bool,
    /// `None` when it happened before the app started and the log has no times.
    pub entered: Option<DateTime<Local>>,
    pub left: Option<DateTime<Local>>,
    /// When the app first read about it.
    pub seen: DateTime<Local>,
    /// The log it is from, and how many visits came before it there. Together
    /// they recognize a visit when a log is read again after a restart.
    log: Arc<str>,
    index: u32,
    /// Dropped from the history, but kept so it won't be added again.
    #[serde(default)]
    pub hidden: bool,
}

impl Visit {
    fn place(&self) -> (u32, bool) {
        (self.id, self.welcome_valley)
    }

    fn is_same(&self, other: &Self) -> bool {
        (self.game, &self.log, self.index) == (other.game, &other.log, other.index)
            && self.place() == other.place()
    }

    /// Whole seconds spent there so far.
    fn seconds(&self, now: DateTime<Local>) -> Option<i64> {
        Some((now - self.entered?).num_seconds().max(0))
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct GameStatus {
    /// The game's last visit, as an index into `Snapshot::visits`.
    last: Option<usize>,
    /// Whether that is where the player is now.
    in_district: bool,
    pub running: bool,
    /// Whether the user paused it. The rest stays as it was then.
    pub paused: bool,
    /// Where the game was found, or the folder the user chose.
    pub game_dir: Option<PathBuf>,
    pub log_file: Option<PathBuf>,
    pub error: Option<String>,
}

impl GameStatus {
    /// Whether districts are being followed right now. If not, says why.
    pub fn check_active(&self) -> Result<(), &str> {
        match (&self.error, &self.log_file) {
            _ if self.paused => Err("Tracking is paused"),
            (Some(error), _) => Err(error),
            _ if !self.running => Err("The game isn't running"),
            (None, None) => Err("The game has no log yet"),
            (None, Some(_)) => Ok(()),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct NamesStatus {
    pub updating: bool,
    pub updated: Option<DateTime<Local>>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    /// Oldest first.
    pub visits: Vec<Visit>,
    games: [GameStatus; Game::ALL.len()],
    pub tlopo_names: Names,
    pub names_status: NamesStatus,
    /// What went wrong with the shared file or the saved history.
    pub errors: [Option<String>; 2],
    /// Goes up whenever `visits` changes.
    revision: u64,
}

impl Snapshot {
    pub fn status(&self, game: Game) -> &GameStatus {
        &self.games[game as usize]
    }

    fn status_mut(&mut self, game: Game) -> &mut GameStatus {
        &mut self.games[game as usize]
    }

    fn current_index(&self, game: Game) -> Option<usize> {
        let status = self.status(game);
        status.last.filter(|_| status.in_district)
    }

    pub fn current(&self, game: Game) -> Option<&Visit> {
        self.current_index(game).map(|i| &self.visits[i])
    }

    /// What to write about a visit, unless it has no name yet: no name beats a
    /// wrong one.
    fn place(
        &self,
        config: &GameConfig,
        format: &TimeFormat,
        visit: &Visit,
        now: DateTime<Local>,
    ) -> Option<Place> {
        Some(Place {
            game: visit.game,
            id: visit.id,
            district: self.place_name(config, visit, config.welcome_valley)?,
            time: visit.seconds(now).map(|s| format.format(s)),
        })
    }

    /// The name of where a visit was, if it has one. In Welcome Valley, `text`
    /// decides between names like `Welcome Valley (Zoink Falls)` and its parts.
    pub fn place_name(
        &self,
        config: &GameConfig,
        visit: &Visit,
        text: ValleyText,
    ) -> Option<String> {
        let name = |id| district_name(config, visit.game, &self.tlopo_names, id);
        let district = name(visit.id);
        if !visit.welcome_valley || text == ValleyText::District {
            return district.map(str::to_string);
        }
        let valley = name(WELCOME_VALLEY)?;
        Some(match district {
            Some(district) if text == ValleyText::Both => format!("{valley} ({district})"),
            _ => valley.to_string(),
        })
    }

    fn leave(&mut self, game: Game, time: Option<DateTime<Local>>) {
        if let Some(i) = self.current_index(game) {
            // A visit read again may already have its end.
            self.visits[i].left = self.visits[i].left.max(time);
            self.status_mut(game).in_district = false;
            self.revision += 1;
        }
    }

    /// `next` is how many visits came before in this log.
    fn enter(
        &mut self,
        game: Game,
        place: (u32, bool),
        (log, next): (&Arc<str>, &mut u32),
        logged: Option<DateTime<Local>>,
        (now, live): (DateTime<Local>, bool),
    ) {
        if let Some(i) = self.current_index(game) {
            let visit = &mut self.visits[i];
            if visit.place() == place {
                return;
            }
            if let (Some(from), Some(to)) = (visit.entered, logged)
                && to - from <= PASSING_THROUGH
            {
                (visit.id, visit.welcome_valley) = place;
                self.revision += 1;
                return;
            }
        }
        let time = logged.or(live.then_some(now));
        self.leave(game, time);
        self.visits.push(Visit {
            game,
            id: place.0,
            welcome_valley: place.1,
            entered: time,
            left: None,
            seen: now,
            log: log.clone(),
            index: *next,
            hidden: false,
        });
        *next += 1;
        let last = self.visits.len() - 1;
        let status = self.status_mut(game);
        (status.last, status.in_district) = (Some(last), true);
        self.revision += 1;
    }

    /// Undoes `leave`.
    fn resume(&mut self, game: Game) {
        if let Some(i) = self.status(game).last {
            self.visits[i].left = None;
            // The history may have been cleared in the meantime.
            self.visits[i].hidden = false;
            self.status_mut(game).in_district = true;
            self.revision += 1;
        }
    }

    /// Forgets where the player was, but not the history.
    fn forget(&mut self, game: Game) {
        *self.status_mut(game) = GameStatus::default();
    }

    /// Combines the visits from `start`, which come from reading one log from
    /// its beginning, with what was saved about that log earlier.
    fn merge_saved(&mut self, game: Game, start: usize) {
        let read = self.visits.split_off(start);
        let Some(last) = read.last().cloned() else {
            return;
        };
        let mut saved = self
            .visits
            .iter()
            .filter(|v| v.game == game && v.log == last.log);
        let first_saved = saved.next().map(|v| v.index);
        for mut visit in read {
            if let Some(old) = self.visits.iter_mut().rfind(|v| v.is_same(&visit)) {
                visit.entered = visit.entered.or(old.entered);
                visit.left = visit.left.max(old.left);
                visit.seen = old.seen;
                visit.hidden = old.hidden;
                *old = visit;
            } else if first_saved.is_none_or(|first| visit.index > first) {
                self.visits.push(visit);
            } // else it was dropped from the history
        }
        self.status_mut(game).last = self.visits.iter().rposition(|v| v.is_same(&last));
        self.revision += 1;
    }

    /// Drops visits from the history, except where the player is now.
    fn drop_visits(&mut self, unwanted: impl Fn(&Visit) -> bool) {
        let last = Game::ALL.map(|g| self.visits.iter().rposition(|v| v.game == g));
        let current = Game::ALL.map(|g| self.current_index(g));
        let mut kept = Vec::new();
        let mut moved = vec![None; self.visits.len()];
        for (i, mut visit) in mem::take(&mut self.visits).into_iter().enumerate() {
            if !current.contains(&Some(i)) && unwanted(&visit) {
                if !last.contains(&Some(i)) {
                    continue;
                }
                // Its log may be read again; this marks how far that got.
                visit.hidden = true;
            }
            moved[i] = Some(kept.len());
            kept.push(visit);
        }
        self.visits = kept;
        for status in &mut self.games {
            status.last = status.last.and_then(|i| moved[i]);
        }
        self.revision += 1;
    }

    /// Keeps visits from `start` on out of the history, except where the player
    /// is now.
    fn hide_from(&mut self, start: usize, game: Game) {
        let current = self.current_index(game);
        for (i, visit) in self.visits.iter_mut().enumerate().skip(start) {
            visit.hidden |= Some(i) != current;
        }
        self.revision += 1;
    }

    fn drop_before(&mut self, oldest: Option<DateTime<Local>>) {
        if let Some(oldest) = oldest {
            let is_old = |v: &Visit| v.left.or(v.entered).unwrap_or(v.seen) < oldest;
            if self.visits.iter().any(|v| !v.hidden && is_old(v)) {
                self.drop_visits(is_old);
            }
        }
    }
}

/// Reads only what was appended since the last poll.
struct LogTailer {
    game: Game,
    logs_dir: PathBuf,
    parser: Parser,
    /// Changes when a log is created, so the folder is rarely listed.
    dir_modified: Option<SystemTime>,
    file: Option<PathBuf>,
    offset: u64,
    /// Holds an unfinished last line between polls.
    buffer: Vec<u8>,
}

impl LogTailer {
    fn new(game: Game, logs_dir: PathBuf) -> Self {
        Self {
            game,
            logs_dir,
            parser: Parser::new(game),
            dir_modified: None,
            file: None,
            offset: 0,
            buffer: Vec::new(),
        }
    }

    /// Appends new events and returns whether a different log was started.
    /// Events found before an error are kept, as they won't be read again.
    fn poll(&mut self, recheck: bool, events: &mut Vec<LogEvent>) -> io::Result<bool> {
        let mut new_log = false;
        let dir_modified = fs::metadata(&self.logs_dir)?.modified()?;
        if recheck || self.file.is_none() || self.dir_modified != Some(dir_modified) {
            let newest = newest_log(self.game, &self.logs_dir)?;
            self.dir_modified = Some(dir_modified);
            if newest != self.file {
                self.file = newest;
                new_log = true;
            }
        }
        let Some(path) = &self.file else {
            return Ok(new_log);
        };
        let len = match fs::metadata(path) {
            Ok(meta) => meta.len(),
            Err(e) => {
                // Probably deleted: look for another log next time.
                self.file = None;
                return Err(e);
            }
        };
        new_log |= len < self.offset;
        if new_log {
            self.offset = 0;
            self.buffer.clear();
        }
        if len != self.offset {
            let mut file = File::open(path)?;
            file.seek(SeekFrom::Start(self.offset))?;
            self.read_to_end(&mut file, events)?;
        }
        Ok(new_log)
    }

    fn read_to_end(&mut self, file: &mut File, events: &mut Vec<LogEvent>) -> io::Result<()> {
        loop {
            let kept = self.buffer.len();
            self.buffer.resize(kept + READ_CHUNK, 0);
            let result = file.read(&mut self.buffer[kept..]);
            let read = *result.as_ref().unwrap_or(&0);
            self.buffer.truncate(kept + read);
            result?;
            if read == 0 {
                break;
            }
            self.offset += read as u64;
            if let Some(newline) = memrchr(b'\n', &self.buffer[kept..]) {
                let complete = kept + newline + 1;
                self.parser.scan(&self.buffer[..complete], events);
                self.buffer.drain(..complete);
            }
        }
        // The last line may never get its newline. Seeing it again once it
        // does is harmless because repeats are ignored.
        self.parser.scan(&self.buffer, events);
        Ok(())
    }
}

fn newest_log(game: Game, dir: &Path) -> io::Result<Option<PathBuf>> {
    let mut newest = None;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if !game.is_log(&entry.file_name().to_string_lossy()) {
            continue;
        }
        let path = entry.path();
        // `DirEntry::metadata` can be stale on Windows while the game holds
        // the log open; `fs::metadata` asks the file itself.
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        if meta.is_file() {
            newest = newest.max(Some((meta.modified()?, path)));
        }
    }
    Ok(newest.map(|(_, path)| path))
}

type FindProcess = dyn Fn(Game, Option<&Path>) -> Option<GameProcess> + Send;

/// How to find games on this computer; replaced in tests.
struct Lookup {
    /// Looks for a running game, optionally only in one folder.
    process: Box<FindProcess>,
    install: fn(Game) -> Option<PathBuf>,
}

/// The part of `Config` that both games share.
#[derive(Clone)]
struct Options {
    hide_when_paused: bool,
    time_format: TimeFormat,
}

impl Options {
    fn new(config: &Config) -> Self {
        Self {
            hide_when_paused: config.hide_when_paused,
            time_format: config.time_format.clone(),
        }
    }
}

struct Pause {
    since: DateTime<Local>,
    /// Whether the player was in a district when it began.
    in_district: bool,
    /// That visit, until the game closes.
    visit: Option<Visit>,
}

/// Tracks one game. Has no thread of its own, so it can be tested directly.
struct Engine {
    game: Game,
    config: GameConfig,
    lookup: Lookup,
    /// `None` until the game's folder is found.
    tailer: Option<LogTailer>,
    dir: PathBuf,
    process: Option<GameProcess>,
    /// The log grows but no process was found, so go by the log alone.
    assume_running: bool,
    /// The shard the player is in, also while visiting Welcome Valley.
    shard: Option<u32>,
    /// How many visits the current log has had so far.
    visits_in_log: u32,
    /// The last visit was ended only because the game wasn't running.
    suspended: bool,
    /// Whether the current log was read before, so new lines are happening now.
    caught_up: bool,
    paused: Option<Pause>,
    options: Options,
    /// Whether what is read next happened during a pause.
    after_pause: bool,
    events: Vec<LogEvent>,
    polls: u32,
    /// The `{time}` in the output files, if any of them has it.
    time_shown: Option<String>,
    /// Whether the output files need checking before the next recheck.
    outputs_stale: bool,
}

impl Engine {
    fn new(game: Game, config: &GameConfig, options: Options, lookup: Lookup) -> Self {
        Self {
            game,
            config: config.clone(),
            lookup,
            tailer: None,
            dir: PathBuf::new(),
            process: None,
            assume_running: false,
            shard: None,
            visits_in_log: 0,
            time_shown: None,
            suspended: false,
            caught_up: false,
            paused: None,
            options,
            after_pause: false,
            events: Vec::new(),
            polls: 0,
            outputs_stale: true,
        }
    }

    /// Stops following the log until `unpause`.
    fn pause(&mut self, state: &mut Snapshot, now: DateTime<Local>) {
        if self.paused.is_some() {
            return;
        }
        let visit = state.current(self.game).cloned();
        self.paused = Some(Pause {
            since: now,
            in_district: visit.is_some(),
            visit,
        });
        self.outputs_stale = true;
        state.leave(self.game, Some(now));
        state.status_mut(self.game).paused = true;
    }

    /// Whether there is anything to do before the user changes something.
    fn needs_polling(&self) -> bool {
        self.paused.as_ref().is_none_or(|pause| {
            self.outputs_stale || pause.visit.is_some() && !self.options.hide_when_paused
        })
    }

    /// `tick` during a pause: only keeps the files right.
    fn tick_paused(&mut self, state: &mut Snapshot, now: DateTime<Local>) -> bool {
        if let Some(pause) = &mut self.paused
            && pause.visit.is_some()
            && self.process.as_ref().is_some_and(|p| !p.is_alive())
        {
            pause.visit = None;
            self.outputs_stale = true;
        }
        if !self.outputs_stale || self.tailer.is_none() {
            self.outputs_stale = false;
            return false;
        }
        let error = self.write_outputs(state, now).err();
        self.outputs_stale = error.is_some();
        let status = state.status_mut(self.game);
        let changed = status.error != error;
        status.error = error;
        changed
    }

    /// What the text files should say, with when the player got there.
    fn place(
        &self,
        state: &Snapshot,
        now: DateTime<Local>,
    ) -> Option<(Place, Option<DateTime<Local>>)> {
        let (visit, now) = match &self.paused {
            None => (state.current(self.game)?, now),
            Some(_) if self.options.hide_when_paused => return None,
            Some(pause) => (pause.visit.as_ref()?, pause.since),
        };
        let format = &self.options.time_format;
        let place = state.place(&self.config, format, visit, now)?;
        Some((place, visit.entered))
    }

    /// Goes on from where the log was left, so only what is new gets read.
    fn unpause(&mut self, state: &mut Snapshot) {
        let Some(pause) = self.paused.take() else {
            return;
        };
        state.status_mut(self.game).paused = false;
        if pause.in_district {
            state.resume(self.game);
        }
        self.after_pause = self.tailer.is_some();
        self.caught_up = false;
        self.outputs_stale = true;
        // Look for the game and its newest log right away.
        self.polls = 0;
    }

    /// Returns whether anything in `state` changed.
    fn tick(&mut self, state: &mut Snapshot, now: DateTime<Local>) -> bool {
        if self.paused.is_some() {
            return self.tick_paused(state, now);
        }
        let recheck = self.polls.is_multiple_of(POLLS_PER_RECHECK);
        self.polls = self.polls.wrapping_add(1);

        let was_running = self.process.is_some();
        self.process.take_if(|p| !p.is_alive());
        if self.process.is_none() && (recheck || was_running) {
            self.search();
        }
        let started = self.process.is_some() && !was_running;
        let mut changed = false;
        if recheck || started {
            changed |= self.locate(state, now);
        }
        let Some(tailer) = &mut self.tailer else {
            return changed;
        };

        let (old_file, old_offset) = (tailer.file.clone(), tailer.offset);
        let result = tailer.poll(recheck, &mut self.events);
        let new_log = matches!(result, Ok(true));
        let grew = self.caught_up && (tailer.file != old_file || tailer.offset > old_offset);
        let log_file = tailer.file.clone();
        let mut error = result
            .err()
            .map(|e| format!("Can't read {}: {e}", tailer.logs_dir.display()));

        // The last lines of a game that just closed don't count as activity.
        if grew && !was_running && self.process.is_none() && !self.assume_running {
            self.search();
            self.assume_running = self.process.is_none();
            if self.assume_running && self.suspended && !new_log {
                state.resume(self.game);
                changed = true;
            }
            self.suspended = false;
        }

        changed |= new_log || !self.events.is_empty();
        if new_log {
            state.leave(self.game, Some(now));
            self.shard = None;
            self.visits_in_log = 0;
        }
        let live = self.caught_up.then_some(now);
        let known_visits = state.visits.len();
        let log: Arc<str> = log_file
            .as_ref()
            .and_then(|f| f.file_name())
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned())
            .into();
        for LogEvent { event, time } in self.events.drain(..) {
            match event {
                Event::Enter(id) => {
                    self.shard = Some(id);
                    let log = (&log, &mut self.visits_in_log);
                    state.enter(self.game, (id, false), log, time, (now, self.caught_up));
                }
                Event::Area { welcome_valley } => {
                    let here = match self.shard {
                        Some(shard) => Some((shard, welcome_valley)),
                        // The game always logs the shard first, but if it ever
                        // doesn't, this much is still known.
                        None => welcome_valley.then_some((WELCOME_VALLEY, false)),
                    };
                    if let Some(here) = here {
                        let log = (&log, &mut self.visits_in_log);
                        state.enter(self.game, here, log, time, (now, self.caught_up));
                    }
                }
                Event::Leave => state.leave(self.game, time.or(live)),
            }
        }
        if !self.caught_up {
            state.merge_saved(self.game, known_visits);
        }
        if mem::take(&mut self.after_pause) && state.visits.len() > known_visits {
            state.hide_from(known_visits, self.game);
        }
        let running = self.process.is_some() || self.assume_running;
        if let Some(i) = state.current_index(self.game)
            && running
        {
            // It may have been saved as over when the app closed.
            state.visits[i].left = None;
        }
        if !running && state.current(self.game).is_some() {
            let last_written = || {
                let modified = fs::metadata(log_file.as_ref()?).ok()?.modified().ok()?;
                Some(modified.into())
            };
            state.leave(self.game, live.or_else(last_written));
            self.suspended = true;
            changed = true;
        }
        self.caught_up = true;

        let time = state
            .current(self.game)
            .filter(|_| self.writes_time())
            .and_then(|visit| visit.seconds(now))
            .map(|s| self.options.time_format.format(s));
        if changed || recheck || self.outputs_stale || time != self.time_shown {
            self.time_shown = time;
            let written = self.write_outputs(state, now);
            self.outputs_stale = written.is_err();
            error = error.or(written.err());
        }
        let old = state.status(self.game);
        let status = GameStatus {
            last: old.last,
            in_district: old.in_district,
            running,
            paused: false,
            game_dir: Some(self.dir.clone()),
            log_file,
            error,
        };
        if *old != status {
            *state.status_mut(self.game) = status;
            changed = true;
        }
        changed
    }

    fn search(&mut self) {
        self.process = (self.lookup.process)(self.game, self.config.chosen_dir());
        if self.process.is_some() {
            self.assume_running = false;
        }
    }

    /// Finds the game's folder: the chosen one, else the one the game runs
    /// from, else wherever it is installed. Returns whether it changed.
    fn locate(&mut self, state: &mut Snapshot, now: DateTime<Local>) -> bool {
        let current = || {
            let found = self.tailer.is_some() && self.game.is_dir(&self.dir);
            found.then(|| self.dir.clone())
        };
        let dir = self
            .config
            .chosen_dir()
            .map(Path::to_path_buf)
            .or_else(|| self.process.as_ref().map(|p| p.dir.clone()))
            .or_else(current)
            .or_else(|| (self.lookup.install)(self.game));
        let Some(dir) = dir else { return false };
        if self.tailer.is_some() && dir == self.dir {
            return false;
        }
        self.clear_outputs(&[]);
        state.leave(self.game, Some(now));
        self.tailer = Some(LogTailer::new(self.game, dir.join("logs")));
        self.dir = dir;
        self.caught_up = false;
        self.after_pause = false;
        self.suspended = false;
        self.assume_running = false;
        self.shard = None;
        self.visits_in_log = 0;
        true
    }

    fn writes_time(&self) -> bool {
        let mut outputs = self.config.outputs.iter();
        outputs.any(|o| o.enabled && o.template.contains("{time}"))
    }

    fn write_outputs(&self, state: &Snapshot, now: DateTime<Local>) -> Result<(), String> {
        let place = self.place(state, now).map(|(place, _)| place);
        let mut result = Ok(());
        for output in self.config.outputs.iter().filter(|o| o.enabled) {
            let text = match &place {
                Some(place) => place.fill_in(&output.template),
                None => self.config.offline_text.clone(),
            };
            let path = self.dir.join(&output.file);
            if let Err(e) = write_if_different(&path, &text) {
                result = Err(format!("Can't write {}: {e}", path.display()));
            }
        }
        result
    }

    /// Shows the offline text in every file, except those to `keep`, because
    /// nothing will update them any more.
    fn clear_outputs(&self, keep: &[PathBuf]) {
        if self.tailer.is_none() {
            return;
        }
        for path in self.config.output_paths(&self.dir) {
            if !keep.contains(&path) && path.exists() {
                // Best effort: the folder itself may be gone.
                let _ = write_if_different(&path, &self.config.offline_text);
            }
        }
    }

    fn set_config(&mut self, config: &GameConfig) {
        self.clear_outputs(&config.output_paths(&self.dir));
        self.config = config.clone();
        self.outputs_stale = true;
    }

    fn in_unknown_district(&self, state: &Snapshot) -> bool {
        state.current(self.game).is_some_and(|v| {
            district_name(&self.config, self.game, &state.tlopo_names, v.id).is_none()
        })
    }
}

fn write_if_different(path: &Path, text: &str) -> io::Result<()> {
    if fs::read(path).is_ok_and(|old| old == text.as_bytes()) {
        return Ok(());
    }
    fs::write(path, text)
}

enum Message {
    Config(Box<Config>),
    RefreshNames,
    ClearHistory,
    Pause(Game, bool),
    Names(Result<Names, String>),
    /// Clears the output files, then drops the sender to say so.
    Stop(Sender<()>),
}

struct Worker {
    config: Config,
    engines: [Option<Engine>; Game::ALL.len()],
    state: Snapshot,
    /// Where the app keeps its files.
    app_dir: PathBuf,
    /// The shared file's text, once written.
    shared_text: Option<String>,
    /// `Snapshot::revision` when the history was last saved; `None` if it
    /// couldn't be read, so as not to overwrite it.
    saved_revision: Option<u64>,
    polls: u32,
    /// When names were last requested, successfully or not.
    names_requested: Option<Instant>,
    tx: Sender<Message>,
}

impl Worker {
    fn new(config: Config, app_dir: PathBuf, tx: Sender<Message>) -> Self {
        let mut state = Snapshot {
            tlopo_names: names::load_cache(&app_dir.join(NAMES_CACHE)),
            ..Snapshot::default()
        };
        let mut saved_revision = Some(state.revision);
        if config.keep_history != KeepHistory::Session {
            match history::load(&app_dir.join(HISTORY)) {
                Ok(visits) => {
                    state.visits = visits;
                    state.drop_before(config.keep_history.oldest(Local::now()));
                }
                Err(e) => {
                    state.errors[1] = Some(e);
                    saved_revision = None;
                }
            }
        }
        Self {
            engines: Game::ALL.map(|g| start_engine(g, &config)),
            config,
            state,
            app_dir,
            shared_text: None,
            saved_revision,
            polls: 0,
            names_requested: None,
            tx,
        }
    }

    fn run(mut self, rx: &Receiver<Message>, publish: impl Fn(&Snapshot)) {
        let mut changed = true;
        loop {
            for engine in self.engines.iter_mut().flatten() {
                changed |= engine.tick(&mut self.state, Local::now());
            }
            changed |= self.refresh_names_if_due();
            changed |= self.write_shared(Local::now());
            changed |= self.save_history();
            if changed {
                publish(&self.state);
            }
            let message = if self.engines.iter().flatten().any(Engine::needs_polling) {
                match rx.recv_timeout(self.until_next_poll(Local::now())) {
                    Ok(message) => Some(message),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            } else {
                // Nothing to track: sleep until the user changes that.
                match rx.recv() {
                    Ok(message) => Some(message),
                    Err(_) => return,
                }
            };
            changed = message.is_some();
            match message {
                Some(Message::Config(config)) => self.reconfigure(*config),
                Some(Message::RefreshNames) => self.names_requested = None,
                Some(Message::ClearHistory) => self.state.drop_visits(|_| true),
                Some(Message::Pause(game, paused)) => self.set_paused(game, paused),
                Some(Message::Names(result)) => self.receive_names(result),
                Some(Message::Stop(_done)) => {
                    self.stop(Local::now());
                    return;
                }
                None => {}
            }
        }
    }

    /// If the seconds are shown, this is just after the next one, as polling at
    /// any other moment could skip one now and then.
    fn until_next_poll(&self, now: DateTime<Local>) -> Duration {
        if !self.config.time_format.shows_seconds() {
            return POLL_INTERVAL;
        }
        let shared =
            self.config.shared_path().is_some() && self.config.shared.template.contains("{time}");
        let engines = self.engines.iter().flatten();
        engines
            .filter(|e| e.paused.is_none() && (shared || e.writes_time()))
            .filter_map(|e| {
                let here_for = now - self.state.current(e.game)?.entered?;
                let into_second = here_for.num_milliseconds().rem_euclid(1000);
                Some(Duration::from_millis(1000 - into_second as u64) + SECOND_MARGIN)
            })
            .min()
            .unwrap_or(POLL_INTERVAL)
    }

    fn set_paused(&mut self, game: Game, paused: bool) {
        let Some(engine) = &mut self.engines[game as usize] else {
            return;
        };
        if paused {
            engine.pause(&mut self.state, Local::now());
        } else {
            engine.unpause(&mut self.state);
        }
    }

    /// Clears the text files, and ends the visits: if the app isn't opened
    /// again before the next session, this is the last that is known.
    fn stop(&mut self, now: DateTime<Local>) {
        for engine in self.engines.iter().flatten() {
            engine.clear_outputs(&[]);
        }
        self.clear_shared();
        for game in Game::ALL {
            self.state.leave(game, Some(now));
        }
        self.save_history();
    }

    /// Returns whether there is a new error or an old one is over.
    fn write_shared(&mut self, now: DateTime<Local>) -> bool {
        let recheck = self.polls.is_multiple_of(POLLS_PER_RECHECK);
        self.polls = self.polls.wrapping_add(1);
        let Some(path) = self.config.shared_path() else {
            return self.state.errors[0].take().is_some();
        };
        let text = self.shared_text(now);
        if !recheck && self.shared_text.as_ref() == Some(&text) {
            return false;
        }
        let write = || {
            path.parent().map_or(Ok(()), fs::create_dir_all)?;
            write_if_different(&path, &text)
        };
        let error = write()
            .err()
            .map(|e| format!("Can't write {}: {e}", path.display()));
        self.shared_text = error.is_none().then_some(text);
        let changed = self.state.errors[0] != error;
        self.state.errors[0] = error;
        changed
    }

    fn shared_text(&self, now: DateTime<Local>) -> String {
        let shared = &self.config.shared;
        let mut places: Vec<_> = Game::ALL
            .into_iter()
            .filter_map(|g| {
                let engine = self.engines[g as usize].as_ref()?;
                let (place, entered) = engine.place(&self.state, now)?;
                // A game that is being tracked goes before a paused one.
                Some((place, (engine.paused.is_none(), entered)))
            })
            .collect();
        if places.len() > 1 {
            match shared.both_open {
                // A visit from before the app started counts as the oldest.
                BothOpen::Latest => {
                    places.sort_by_key(|(_, order)| *order);
                    places.drain(..places.len() - 1);
                }
                BothOpen::Ttr => places.retain(|(p, _)| p.game == Game::Ttr),
                BothOpen::Tlopo => places.retain(|(p, _)| p.game == Game::Tlopo),
                BothOpen::Each => {}
            }
        }
        if places.is_empty() {
            return shared.offline_text.clone();
        }
        let lines: Vec<_> = places
            .iter()
            .map(|(place, _)| place.fill_in(&shared.template))
            .collect();
        lines.join("\r\n")
    }

    fn clear_shared(&mut self) {
        self.shared_text = None;
        if let Some(path) = self.config.shared_path()
            && path.exists()
        {
            // Best effort, as for the games' files.
            let _ = write_if_different(&path, &self.config.shared.offline_text);
        }
    }

    /// Saves the history if it changed. Returns whether there is a new error
    /// or an old one is over.
    fn save_history(&mut self) -> bool {
        if self
            .saved_revision
            .is_none_or(|saved| saved == self.state.revision)
        {
            return false;
        }
        self.saved_revision = Some(self.state.revision);
        let path = self.app_dir.join(HISTORY);
        let result = if self.config.keep_history == KeepHistory::Session {
            history::delete(&path)
        } else {
            history::save(&path, &self.state.visits)
        };
        let error = result.err();
        let changed = self.state.errors[1] != error;
        self.state.errors[1] = error;
        changed
    }

    fn reconfigure(&mut self, config: Config) {
        if self.config.shared_path() != config.shared_path() {
            self.clear_shared();
        }
        // Have it written again, as the text may differ.
        self.shared_text = None;
        if self.config.keep_history != config.keep_history {
            let oldest = config.keep_history.oldest(Local::now());
            self.state.drop_before(oldest);
            // Save it even if nothing was dropped.
            self.state.revision += 1;
        }
        for game in Game::ALL {
            let (old, new) = (self.config.game(game), &config.active(game));
            let engine = &mut self.engines[game as usize];
            match engine {
                Some(engine) if new.enabled && old.game_dir == new.game_dir => {
                    engine.options = Options::new(&config);
                    engine.set_config(new);
                }
                _ => {
                    if let Some(engine) = engine {
                        engine.clear_outputs(&[]);
                    }
                    self.state.leave(game, Some(Local::now()));
                    self.state.forget(game);
                    *engine = start_engine(game, &config);
                }
            }
        }
        self.config = config;
    }

    /// Returns whether a request was started.
    fn refresh_names_if_due(&mut self) -> bool {
        let status = &self.state.names_status;
        if !self.config.tlopo.enabled || status.updating {
            return false;
        }
        let unknown = self.engines[Game::Tlopo as usize]
            .as_ref()
            .is_some_and(|e| e.in_unknown_district(&self.state));
        let wait = if unknown {
            NAMES_REFRESH_IF_UNKNOWN
        } else if status.error.is_some() {
            NAMES_RETRY
        } else {
            NAMES_REFRESH
        };
        if self.names_requested.is_some_and(|t| t.elapsed() < wait) {
            return false;
        }
        self.names_requested = Some(Instant::now());
        self.state.names_status.updating = true;
        // A slow or missing connection must not hold up tracking.
        let tx = self.tx.clone();
        thread::spawn(move || {
            let _ = tx.send(Message::Names(names::fetch()));
        });
        true
    }

    fn receive_names(&mut self, result: Result<Names, String>) {
        let status = &mut self.state.names_status;
        status.updating = false;
        match result {
            Ok(latest) => {
                status.updated = Some(Local::now());
                status.error = None;
                // Merge, so past visits keep their names if one is retired.
                let mut merged = self.state.tlopo_names.clone();
                merged.extend(latest);
                if merged != self.state.tlopo_names {
                    if let Err(e) = names::save_cache(&self.app_dir.join(NAMES_CACHE), &merged) {
                        status.error = Some(format!("Can't save the district list: {e}"));
                    }
                    self.state.tlopo_names = merged;
                    if let Some(engine) = &mut self.engines[Game::Tlopo as usize] {
                        engine.outputs_stale = true;
                    }
                }
            }
            Err(e) => status.error = Some(format!("Can't update the district list: {e}")),
        }
    }
}

fn start_engine(game: Game, config: &Config) -> Option<Engine> {
    let lookup = Lookup {
        process: Box::new(system::find_game),
        install: system::find_install,
    };
    let options = Options::new(config);
    let config = config.active(game);
    config
        .enabled
        .then(|| Engine::new(game, &config, options, lookup))
}

pub struct Tracker {
    state: Arc<Mutex<Arc<Snapshot>>>,
    tx: Sender<Message>,
}

impl Tracker {
    /// `app_dir` is where the app keeps its files. `on_change` runs after
    /// every change, e.g. to repaint the window.
    pub fn start(config: Config, app_dir: PathBuf, on_change: impl Fn() + Send + 'static) -> Self {
        let (tx, rx) = mpsc::channel();
        let worker = Worker::new(config, app_dir, tx.clone());
        let shared = Arc::new(Mutex::new(Arc::new(worker.state.clone())));
        let published = shared.clone();
        thread::spawn(move || {
            worker.run(&rx, |state| {
                *lock(&published) = Arc::new(state.clone());
                on_change();
            });
        });
        Self { state: shared, tx }
    }

    pub fn snapshot(&self) -> Arc<Snapshot> {
        lock(&self.state).clone()
    }

    pub fn set_config(&self, config: Config) {
        // Fails only if the thread is gone, which means the app is closing.
        let _ = self.tx.send(Message::Config(Box::new(config)));
    }

    /// Clears the output files. Waits, but not so long that closing hangs.
    pub fn stop(&self) {
        let (done, wait) = mpsc::channel();
        if self.tx.send(Message::Stop(done)).is_ok() {
            let _ = wait.recv_timeout(Duration::from_secs(2));
        }
    }

    pub fn clear_history(&self) {
        let _ = self.tx.send(Message::ClearHistory);
    }

    /// Lasts until the app is closed or the game is turned off.
    pub fn set_paused(&self, game: Game, paused: bool) {
        let _ = self.tx.send(Message::Pause(game, paused));
    }

    pub fn refresh_names(&self) {
        let _ = self.tx.send(Message::RefreshNames);
    }
}

fn lock<T>(state: &Mutex<T>) -> MutexGuard<'_, T> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Output, OutputFolder, OutputMode, TimeStyle};
    use std::io::Write;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Session {
        dir: PathBuf,
        engine: Engine,
        state: Snapshot,
        running: Arc<AtomicBool>,
    }

    fn options() -> Options {
        Options::new(&Config::default())
    }

    /// Finds a game in `dir` while `running` is set, and no installed games.
    fn lookup(dir: &Path, running: &Arc<AtomicBool>) -> Lookup {
        let (dir, running) = (dir.to_path_buf(), running.clone());
        Lookup {
            process: Box::new(move |_, _| {
                let alive = running.clone();
                running
                    .load(Ordering::Relaxed)
                    .then(|| GameProcess::new(dir.clone(), move || alive.load(Ordering::Relaxed)))
            }),
            install: |_| None,
        }
    }

    impl Session {
        fn new(game: Game, name: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("district-tracker-{}-{name}", std::process::id()));
            fs::create_dir_all(dir.join("logs")).unwrap();
            let config = GameConfig {
                game_dir: Some(dir.clone()),
                ..GameConfig::default()
            };
            let running = Arc::new(AtomicBool::new(true));
            Self {
                engine: Engine::new(game, &config, options(), lookup(&dir, &running)),
                dir,
                state: Snapshot::default(),
                running,
            }
        }

        /// Appends to a log; the highest `order` is the newest file.
        fn log(&self, file: &str, order: u64, text: &str) {
            let mut f = File::options()
                .create(true)
                .append(true)
                .open(self.dir.join("logs").join(file))
                .unwrap();
            f.write_all(text.as_bytes()).unwrap();
            f.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000 + order))
                .unwrap();
        }

        fn tick(&mut self) -> bool {
            let changed = self.engine.tick(&mut self.state, Local::now());
            assert_eq!(self.state.status(self.engine.game).error, None);
            changed
        }

        fn set_running(&self, running: bool) {
            self.running.store(running, Ordering::Relaxed);
        }

        fn current(&self) -> Option<&Visit> {
            self.state.current(self.engine.game)
        }

        fn ids(&self) -> Vec<u32> {
            self.state.visits.iter().map(|v| v.id).collect()
        }

        fn output(&self, file: &str) -> Option<String> {
            fs::read_to_string(self.dir.join(file)).ok()
        }
    }

    impl Drop for Session {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn ttr(id: u32) -> String {
        format!(":vlt912bac09: Entering shard {id}00001\r\n")
    }

    fn tlopo(time: &str, message: &str) -> String {
        format!(":03-18-2026 {time} PiratesClientRepository: {message}\r\n")
    }

    #[test]
    fn catches_up_then_follows_new_lines() {
        let mut s = Session::new(Game::Ttr, "follow");
        s.log("a.log", 1, &format!("noise\n{}{}", ttr(5000), ttr(5060)));
        assert!(s.tick());
        assert_eq!(s.ids(), [5000, 5060]);
        assert_eq!(s.current().unwrap().entered, None);
        assert_eq!(s.output("district.txt").unwrap(), "Splat Summit");
        assert_eq!(s.output("district2.txt"), None);

        s.log("a.log", 2, &ttr(5120));
        assert!(s.tick());
        assert!(!s.tick(), "nothing new should not wake the window");
        assert_eq!(s.ids(), [5000, 5060, 5120]);
        assert!(s.state.visits[1].left.is_some());
        assert!(s.current().unwrap().entered.is_some());
        assert_eq!(s.output("district.txt").unwrap(), "Zapwood");
    }

    #[test]
    fn follows_visits_to_welcome_valley() {
        let area = |zone: u32| {
            format!(
                ":vltf777d7a2: enter(requestStatus={{'hoodId': {zone}, 'zoneId': {zone}, \
                 'shardId': None, 'avId': -1}})\r\n"
            )
        };
        let mut s = Session::new(Game::Ttr, "valley");
        s.log("a.log", 1, &(ttr(5080) + &area(5000)));
        s.tick();
        assert_eq!(s.output("district.txt").unwrap(), "Zoink Falls");

        s.log("a.log", 2, &area(0));
        s.tick();
        let shown = |s: &Session| s.output("district.txt").unwrap();
        assert_eq!(shown(&s), "Welcome Valley (Zoink Falls)");
        s.log("a.log", 3, &area(22100));
        s.tick();
        assert_eq!(s.ids(), [5080, 5080], "still there");

        // The files follow the setting right away.
        for (text, expected) in [
            (ValleyText::Valley, "Welcome Valley"),
            (ValleyText::District, "Zoink Falls"),
            (ValleyText::Both, "Welcome Valley (Zoink Falls)"),
        ] {
            let mut config = s.engine.config.clone();
            config.welcome_valley = text;
            s.engine.set_config(&config);
            s.tick();
            assert_eq!(shown(&s), expected);
        }

        // Back to the same district, which logs no shard.
        s.log("a.log", 4, &area(2000));
        s.tick();
        assert_eq!(shown(&s), "Zoink Falls");

        // And from there to another one.
        s.log("a.log", 5, &area(0));
        s.tick();
        s.log("a.log", 6, &(ttr(5120) + &area(2000)));
        s.tick();
        assert_eq!(shown(&s), "Zapwood");
        let places: Vec<_> = s
            .state
            .visits
            .iter()
            .map(|v| (v.id, v.welcome_valley))
            .collect();
        let expected = [
            (5080, false),
            (5080, true),
            (5080, false),
            (5080, true),
            (5120, false),
        ];
        assert_eq!(places, expected);

        // A district without a name is left out.
        s.log("a.log", 7, &(ttr(5140) + &area(0)));
        s.tick();
        assert_eq!(shown(&s), "Welcome Valley");
    }

    #[test]
    fn handles_lines_split_across_polls() {
        let mut s = Session::new(Game::Ttr, "split");
        let line = ttr(5120);
        s.log("a.log", 1, &line[..line.len() - 6]);
        s.tick();
        assert!(s.ids().is_empty());
        // Whole number but no newline yet, then the newline.
        s.log("a.log", 2, &line[line.len() - 6..line.len() - 2]);
        s.tick();
        assert_eq!(s.ids(), [5120]);
        s.log("a.log", 3, "\r\n");
        s.tick();
        assert_eq!(s.ids(), [5120]);
    }

    #[test]
    fn finds_lines_across_read_chunks() {
        let mut s = Session::new(Game::Ttr, "chunks");
        let line = ttr(5120);
        // Put the line across the first chunk boundary, then a line longer
        // than a chunk before the last one.
        let mut log = "x".repeat(READ_CHUNK - line.len() / 2);
        log.push('\n');
        log += &line;
        log += &"y".repeat(READ_CHUNK * 2);
        log.push('\n');
        log += &ttr(5130);
        s.log("a.log", 1, &log);
        s.tick();
        assert_eq!(s.ids(), [5120, 5130]);
    }

    #[test]
    fn switches_to_a_newer_log() {
        let mut s = Session::new(Game::Ttr, "rotate");
        s.log("a.log", 1, &ttr(5000));
        s.tick();
        s.log("b.log", 2, "starting\n");
        // Checks the fallback too: this works even if the folder's own
        // modified time didn't change.
        for _ in 0..POLLS_PER_RECHECK {
            s.tick();
        }
        assert_eq!(s.current(), None);
        assert_eq!(s.output("district.txt").unwrap(), "");
        s.log("b.log", 3, &ttr(5000));
        s.tick();
        assert_eq!(s.ids(), [5000, 5000]);
    }

    #[test]
    fn rereads_a_truncated_log() {
        let mut s = Session::new(Game::Ttr, "truncate");
        s.log("a.log", 1, &format!("long preamble\n{}", ttr(5000)));
        s.tick();
        fs::write(s.dir.join("logs/a.log"), ttr(5010)).unwrap();
        s.tick();
        assert_eq!(s.ids(), [5000, 5010]);
    }

    #[test]
    fn restores_deleted_output() {
        let mut s = Session::new(Game::Ttr, "restore");
        s.log("a.log", 1, &ttr(5130));
        s.tick();
        fs::remove_file(s.dir.join("district.txt")).unwrap();
        for _ in 0..POLLS_PER_RECHECK {
            s.tick();
        }
        assert_eq!(s.output("district.txt").unwrap(), "Splatville");
    }

    #[test]
    fn reports_missing_logs_folder_once() {
        let mut s = Session::new(Game::Ttr, "missing");
        s.tick();
        fs::remove_dir(s.dir.join("logs")).unwrap();
        assert!(s.engine.tick(&mut s.state, Local::now()));
        assert!(s.state.status(Game::Ttr).error.is_some());
        assert!(!s.engine.tick(&mut s.state, Local::now()));
    }

    #[test]
    fn follows_a_tlopo_session() {
        let mut s = Session::new(Game::Tlopo, "tlopo");
        s.state.tlopo_names = Names::from([(4060, "Fragilles".into())]);
        let log = [
            tlopo("04:56:05", "Current shard is: 409000001"),
            tlopo("04:56:06", "Current shard is: 406000001"),
            tlopo("04:57:02", "Current shard is: 406000001"),
        ];
        s.log("tlopo-a.log", 1, &log.concat());
        s.tick();
        assert_eq!(s.ids(), [4060], "the default district is skipped");
        let entered = s.current().unwrap().entered.unwrap();
        assert_eq!(entered.format("%H:%M:%S").to_string(), "04:56:05");
        assert_eq!(s.output("district.txt").unwrap(), "Fragilles");

        s.log("tlopo-a.log", 2, &tlopo("05:06:12", "Exiting cleanly"));
        assert!(s.tick());
        assert_eq!(s.current(), None);
        let left = s.state.visits[0].left.unwrap();
        assert_eq!(left.format("%H:%M:%S").to_string(), "05:06:12");
        assert_eq!(s.output("district.txt").unwrap(), "");
    }

    #[test]
    fn shows_offline_text_unless_the_game_runs() {
        let mut s = Session::new(Game::Ttr, "offline");
        s.engine.config.offline_text = "Offline".into();
        s.set_running(false);
        s.log("a.log", 1, &ttr(5000));
        s.tick();
        assert_eq!(s.current(), None, "that session is over");
        assert!(s.state.visits[0].left.is_some());
        assert_eq!(s.output("district.txt").unwrap(), "Offline");

        s.set_running(true);
        s.log("b.log", 2, &ttr(5060));
        s.tick();
        assert_eq!(s.output("district.txt").unwrap(), "Splat Summit");

        // Closing writes some last lines, which must not look like playing.
        s.set_running(false);
        s.log("b.log", 3, "bye\n");
        assert!(s.tick());
        assert_eq!(s.output("district.txt").unwrap(), "Offline");
        for _ in 0..POLLS_PER_RECHECK {
            s.tick();
        }
        assert!(!s.state.status(Game::Ttr).running);
        assert!(s.state.status(Game::Ttr).check_active().is_err());
        assert_eq!(s.ids(), [5000, 5060]);
    }

    #[test]
    fn trusts_a_growing_log_when_no_process_is_found() {
        let mut s = Session::new(Game::Ttr, "fallback");
        s.set_running(false);
        s.log("a.log", 1, &ttr(5000));
        s.tick();
        assert_eq!(s.current(), None);
        s.log("a.log", 2, "still here\n");
        s.tick();
        assert_eq!(s.current().unwrap().id, 5000);
        assert_eq!(s.output("district.txt").unwrap(), "Gulp Gulch");
    }

    #[test]
    fn finds_the_game_once_it_starts() {
        let mut s = Session::new(Game::Ttr, "discover");
        s.set_running(false);
        s.engine = Engine::new(
            Game::Ttr,
            &GameConfig::default(),
            options(),
            lookup(&s.dir, &s.running),
        );
        s.log("a.log", 1, &ttr(5130));
        assert!(!s.tick());
        assert_eq!(s.state.status(Game::Ttr).game_dir, None);

        s.set_running(true);
        for _ in 0..POLLS_PER_RECHECK {
            s.tick();
        }
        assert_eq!(s.state.status(Game::Ttr).game_dir.as_ref(), Some(&s.dir));
        assert_eq!(s.output("district.txt").unwrap(), "Splatville");
    }

    #[test]
    fn ignores_other_files_in_the_tlopo_logs_folder() {
        let mut s = Session::new(Game::Tlopo, "others");
        let line = tlopo("04:56:05", "Current shard is: 404000001");
        s.log("tlopo-a.log", 1, &line);
        s.log("compile-audit.log", 2, "newer, but not a game log\n");
        s.tick();
        s.log("stderr.log", 3, "");
        for _ in 0..POLLS_PER_RECHECK {
            s.tick();
        }
        assert_eq!(s.ids(), [4040]);
        assert!(s.current().is_some());
    }

    fn worker(session: &Session) -> Worker {
        let mut config = Config::default();
        for game in Game::ALL {
            // One folder for both games, so their files need different names.
            let c = config.game_mut(game);
            c.game_dir = Some(session.dir.clone());
            if game == Game::Ttr {
                c.outputs = vec![Output::new("ttr.txt", "{district}")];
            }
        }
        let app_dir = session.dir.join("app");
        config.output_folder = OutputFolder::Custom;
        config.custom_folder = Some(app_dir.clone());
        let mut worker = Worker::new(config, app_dir, mpsc::channel().0);
        worker.names_requested = Some(Instant::now());
        for engine in worker.engines.iter_mut().flatten() {
            engine.lookup = lookup(&session.dir, &session.running);
        }
        worker
    }

    fn individual(mut w: Worker) -> Worker {
        let mut config = w.config.clone();
        config.output_mode = OutputMode::Individual;
        config.output_folder = OutputFolder::Game;
        w.reconfigure(config);
        w
    }

    /// One turn of `Worker::run`, a while after the start.
    fn turn(w: &mut Worker, minutes: i64) {
        let now = Local::now() + TimeDelta::minutes(minutes);
        for engine in w.engines.iter_mut().flatten() {
            engine.tick(&mut w.state, now);
        }
        w.write_shared(now);
        w.save_history();
        assert_eq!(w.state.errors, [None, None]);
    }

    fn shared(s: &Session) -> String {
        s.output("app/now-playing.txt").unwrap()
    }

    fn tick_tlopo(worker: &mut Worker) {
        let engine = worker.engines[Game::Tlopo as usize].as_mut().unwrap();
        engine.tick(&mut worker.state, Local::now());
    }

    #[test]
    fn new_names_update_the_files_and_cache() {
        let s = Session::new(Game::Tlopo, "names");
        s.log(
            "tlopo-a.log",
            1,
            &tlopo("04:56:05", "Current shard is: 404000001"),
        );
        let mut w = individual(worker(&s));
        tick_tlopo(&mut w);
        assert_eq!(s.output("district.txt").unwrap(), "");

        w.receive_names(Ok(Names::from([(4040, "Cortos".into())])));
        tick_tlopo(&mut w);
        assert_eq!(s.output("district.txt").unwrap(), "Cortos");
        assert_eq!(
            names::load_cache(&w.app_dir.join(NAMES_CACHE)),
            w.state.tlopo_names
        );

        // A failure keeps the list; a renamed district is picked up.
        w.receive_names(Err("offline".into()));
        assert!(w.state.names_status.error.is_some());
        assert_eq!(w.state.tlopo_names.len(), 1);
        w.receive_names(Ok(Names::from([(4040, "Renamed".into())])));
        tick_tlopo(&mut w);
        assert_eq!(s.output("district.txt").unwrap(), "Renamed");
    }

    #[test]
    fn toggling_a_game_off_and_on_starts_it_fresh() {
        let s = Session::new(Game::Tlopo, "toggle");
        s.log(
            "tlopo-a.log",
            1,
            &tlopo("04:56:05", "Current shard is: 404000001"),
        );
        let mut w = individual(worker(&s));
        tick_tlopo(&mut w);
        assert_eq!(w.state.visits.len(), 1);

        let on = w.config.clone();
        let mut off = on.clone();
        off.tlopo.enabled = false;
        w.reconfigure(off);
        assert!(w.engines[Game::Tlopo as usize].is_none());
        assert!(w.state.current(Game::Tlopo).is_none());
        assert_eq!(s.output("district.txt").unwrap(), "");
        assert!(!w.refresh_names_if_due());

        w.reconfigure(on);
        tick_tlopo(&mut w);
        assert_eq!(w.state.visits.len(), 1, "read again, but not added twice");
    }

    #[test]
    fn a_renamed_output_leaves_no_old_district_behind() {
        let s = Session::new(Game::Tlopo, "rename");
        let line = tlopo("04:56:05", "Current shard is: 404000001");
        s.log("tlopo-a.log", 1, &line);
        let mut w = individual(worker(&s));
        w.receive_names(Ok(Names::from([(4040, "Cortos".into())])));
        tick_tlopo(&mut w);
        let mut config = w.config.clone();
        config.tlopo.outputs[0].file = "new.txt".into();
        w.reconfigure(config);
        tick_tlopo(&mut w);
        assert_eq!(s.output("district.txt").unwrap(), "");
        assert_eq!(s.output("new.txt").unwrap(), "Cortos");
    }

    #[test]
    fn shared_file_follows_the_game_being_played() {
        let s = Session::new(Game::Ttr, "shared");
        let mut w = worker(&s);
        w.state.tlopo_names = Names::from([(4040, "Cortos".into())]);
        turn(&mut w, 0);
        assert_eq!(shared(&s), "");

        s.log("a.log", 1, "starting\n");
        s.log("tlopo-b.log", 2, "starting\n");
        // Each game takes its newest file, so give Toontown its own again.
        s.log("a.log", 3, "");
        turn(&mut w, 0);
        s.log("a.log", 4, &ttr(5120));
        turn(&mut w, 1);
        assert_eq!(shared(&s), "Zapwood");

        // Toontown came last, then TLOPO does.
        let time = (Local::now() + TimeDelta::minutes(2)).format("%m-%d-%Y %H:%M:%S");
        let line = format!(":{time} PiratesClientRepository: Current shard is: 404000001\r\n");
        s.log("tlopo-b.log", 3, &line);
        turn(&mut w, 2);
        assert_eq!(shared(&s), "Cortos");

        for (both_open, expected) in [
            (BothOpen::Ttr, "Zapwood"),
            (BothOpen::Tlopo, "Cortos"),
            (BothOpen::Each, "Zapwood\r\nCortos"),
        ] {
            let mut config = w.config.clone();
            config.shared.both_open = both_open;
            w.reconfigure(config);
            turn(&mut w, 2);
            assert_eq!(shared(&s), expected);
        }

        let mut config = w.config.clone();
        config.shared.template = "{game}: {district}, {time}".into();
        config.shared.both_open = BothOpen::Ttr;
        w.reconfigure(config);
        turn(&mut w, 64);
        assert_eq!(shared(&s), "Toontown Rewritten: Zapwood, 1h 03m");

        // Turned off, moved, and closed, it never keeps an old district.
        let mut config = w.config.clone();
        config.shared.file = "moved.txt".into();
        w.reconfigure(config);
        assert_eq!(shared(&s), "");
        turn(&mut w, 64);
        assert!(s.output("app/moved.txt").unwrap().contains("Zapwood"));
        w.stop(Local::now());
        assert_eq!(s.output("app/moved.txt").unwrap(), "");
    }

    #[test]
    fn writes_only_the_chosen_files() {
        let s = Session::new(Game::Ttr, "mode");
        s.log("a.log", 1, &ttr(5120));
        let mut w = worker(&s);
        turn(&mut w, 0);
        assert_eq!(shared(&s), "Zapwood");
        assert_eq!(s.output("ttr.txt"), None);

        // Switching empties what is no longer kept up to date.
        let mut w = individual(w);
        turn(&mut w, 0);
        assert_eq!(shared(&s), "");
        assert_eq!(s.output("ttr.txt").unwrap(), "Zapwood");

        let mut config = w.config.clone();
        config.output_mode = OutputMode::Unified;
        config.output_folder = OutputFolder::Custom;
        w.reconfigure(config);
        turn(&mut w, 0);
        assert_eq!(shared(&s), "Zapwood");
        assert_eq!(s.output("ttr.txt").unwrap(), "");
        assert_eq!(w.state.visits.len(), 1, "tracking went on");

        // Another folder does the same.
        let mut config = w.config.clone();
        config.output_mode = OutputMode::Individual;
        w.reconfigure(config);
        turn(&mut w, 0);
        assert_eq!(shared(&s), "");
        assert_eq!(s.output("app/ttr-ttr.txt").unwrap(), "Zapwood");
        let mut w = individual(w);
        turn(&mut w, 0);
        assert_eq!(s.output("app/ttr-ttr.txt").unwrap(), "");
        assert_eq!(s.output("ttr.txt").unwrap(), "Zapwood");
    }

    #[test]
    fn shows_time_in_a_games_own_file() {
        let mut s = Session::new(Game::Ttr, "minutes");
        s.engine.config.outputs[0].template = "{district} ({time})".into();
        s.log("a.log", 1, &ttr(5000));
        s.tick();
        let shown = |s: &Session| s.output("district.txt").unwrap();
        assert_eq!(shown(&s), "Gulp Gulch", "unknown for how long");
        s.log("a.log", 2, &ttr(5120));
        s.tick();
        assert_eq!(shown(&s), "Zapwood (0m)");
        let later = Local::now() + TimeDelta::minutes(12);
        assert!(!s.engine.tick(&mut s.state, later), "only the file changed");
        assert_eq!(shown(&s), "Zapwood (12m)");
    }

    fn history(w: &Worker) -> Vec<(u32, bool, bool)> {
        let shown = w.state.visits.iter().filter(|v| !v.hidden);
        shown
            .map(|v| (v.id, v.entered.is_some(), v.left.is_some()))
            .collect()
    }

    #[test]
    fn history_survives_a_restart() {
        let s = Session::new(Game::Ttr, "history");
        s.log("a.log", 1, &ttr(5000));
        let mut w = worker(&s);
        turn(&mut w, 0);
        s.log("a.log", 2, &ttr(5120));
        turn(&mut w, 1);
        s.log("a.log", 3, &ttr(5080));
        turn(&mut w, 2);
        let before = [(5000, false, true), (5120, true, true), (5080, true, false)];
        assert_eq!(history(&w), before);
        let entered = w.state.current(Game::Ttr).unwrap().entered;
        w.stop(Local::now() + TimeDelta::minutes(3));

        // Same session: nothing twice, and the times are still known.
        let mut w = worker(&s);
        turn(&mut w, 4);
        assert_eq!(history(&w), before);
        assert_eq!(w.state.current(Game::Ttr).unwrap().entered, entered);

        // Moved on while the app was closed.
        w.stop(Local::now() + TimeDelta::minutes(5));
        s.log("a.log", 4, &ttr(5060));
        let mut w = worker(&s);
        turn(&mut w, 6);
        assert_eq!(history(&w)[2..], [(5080, true, true), (5060, false, false)]);

        // A new session, started while the app was closed.
        w.stop(Local::now() + TimeDelta::minutes(7));
        s.log("b.log", 5, &ttr(5000));
        let mut w = worker(&s);
        turn(&mut w, 8);
        assert_eq!(history(&w).len(), 5);
        assert_eq!(
            history(&w)[3..],
            [(5060, false, true), (5000, false, false)]
        );
    }

    #[test]
    fn cleared_history_stays_cleared() {
        let s = Session::new(Game::Ttr, "clear");
        s.log("a.log", 1, &(ttr(5000) + &ttr(5120)));
        let mut w = worker(&s);
        turn(&mut w, 0);
        w.state.drop_visits(|_| true);
        assert_eq!(history(&w), [(5120, false, false)], "you are here");
        turn(&mut w, 0);
        s.set_running(false);
        turn(&mut w, 1);
        w.state.drop_visits(|_| true);
        assert!(history(&w).is_empty());
        turn(&mut w, 1);
        w.stop(Local::now());

        let mut w = worker(&s);
        turn(&mut w, 2);
        assert!(history(&w).is_empty(), "not read again from the log");
        s.set_running(true);
        s.log("a.log", 2, &ttr(5080));
        for _ in 0..POLLS_PER_RECHECK {
            turn(&mut w, 3);
        }
        assert_eq!(history(&w), [(5080, true, false)]);
    }

    #[test]
    fn history_is_kept_as_long_as_chosen() {
        let s = Session::new(Game::Ttr, "keep");
        s.log("a.log", 1, &(ttr(5000) + &ttr(5120)));
        let mut w = worker(&s);
        turn(&mut w, 0);
        let day = |n| Local::now() - TimeDelta::days(n);
        (w.state.visits[0].entered, w.state.visits[0].left) = (Some(day(41)), Some(day(40)));
        let file = "app/history.jsonl";
        for (keep, visits, saved) in [
            (KeepHistory::Forever, 2, true),
            (KeepHistory::Session, 2, false),
            (KeepHistory::Month, 1, true),
        ] {
            let mut config = w.config.clone();
            config.keep_history = keep;
            w.reconfigure(config);
            turn(&mut w, 0);
            assert_eq!(history(&w).len(), visits, "{keep:?}");
            assert_eq!(s.output(file).is_some(), saved, "{keep:?}");
        }
        // Damage loses only the damaged line.
        let text = s.output(file).unwrap();
        fs::write(s.dir.join(file), format!("{{broken\n{text}")).unwrap();
        assert_eq!(history::load(&s.dir.join(file)).unwrap().len(), 1);
    }

    /// Point `DT_REAL_LOGS` at a folder of real TLOPO logs to run this.
    #[test]
    #[ignore = "needs real logs"]
    fn reads_real_tlopo_logs() {
        let dir = PathBuf::from(std::env::var_os("DT_REAL_LOGS").unwrap());
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let mut tailer = LogTailer::new(Game::Tlopo, PathBuf::new());
            let mut events = Vec::new();
            let start = Instant::now();
            tailer
                .read_to_end(&mut File::open(&path).unwrap(), &mut events)
                .unwrap();
            let took = start.elapsed();
            let enters = events
                .iter()
                .filter(|e| matches!(e.event, Event::Enter(_)))
                .count();
            assert!(events.iter().all(|e| e.time.is_some()));
            let expected = String::from_utf8_lossy(&fs::read(&path).unwrap())
                .matches("Current shard is: ")
                .count();
            assert_eq!(enters, expected, "{}", path.display());
            println!("{:>9} bytes {enters:>3} enters {took:?}", tailer.offset);
        }
    }

    #[test]
    fn says_whether_tracking_is_active() {
        let mut status = GameStatus::default();
        assert!(status.check_active().is_err());
        status.running = true;
        assert!(status.check_active().is_err(), "nothing to read yet");
        status.log_file = Some("a.log".into());
        assert_eq!(status.check_active(), Ok(()));
        status.error = Some("Can't read it".into());
        assert_eq!(status.check_active(), Err("Can't read it"));
    }

    #[test]
    fn pausing_clears_the_stream_and_resuming_catches_up() {
        let s = Session::new(Game::Ttr, "pause");
        s.log("a.log", 1, &ttr(5120));
        let mut w = individual(worker(&s));
        let text = || s.output("ttr.txt").unwrap();
        let shown = |w: &Worker| -> Vec<u32> {
            let visits = w.state.visits.iter();
            visits.filter(|v| !v.hidden).map(|v| v.id).collect()
        };
        turn(&mut w, 0);
        assert_eq!(text(), "Zapwood");

        w.set_paused(Game::Ttr, true);
        turn(&mut w, 1);
        assert_eq!(text(), "");
        assert!(w.state.current(Game::Ttr).is_none());
        assert!(w.state.status(Game::Ttr).check_active().is_err());
        assert!(!w.state.status(Game::Tlopo).paused);

        // Changing settings doesn't end the pause.
        w.reconfigure(w.config.clone());
        turn(&mut w, 1);
        assert_eq!(text(), "");

        // Nothing happened: still in the same visit.
        w.set_paused(Game::Ttr, false);
        turn(&mut w, 2);
        assert_eq!(text(), "Zapwood");
        assert_eq!(shown(&w), [5120]);
        assert!(w.state.current(Game::Ttr).unwrap().left.is_none());
        assert_eq!(w.state.status(Game::Ttr).check_active(), Ok(()));

        // Only where the player ended up is added.
        w.set_paused(Game::Ttr, true);
        s.log("a.log", 2, &(ttr(5060) + &ttr(5080)));
        turn(&mut w, 3);
        assert_eq!(text(), "");
        w.set_paused(Game::Ttr, false);
        turn(&mut w, 4);
        assert_eq!(text(), "Zoink Falls");
        assert_eq!(shown(&w), [5120, 5080]);
        assert_eq!(w.state.current(Game::Ttr).unwrap().entered, None);
        s.log("a.log", 3, &ttr(5100));
        turn(&mut w, 5);
        assert_eq!(text(), "Bounceboro");
        assert_eq!(shown(&w), [5120, 5080, 5100]);

        // The game was closed during the pause.
        w.set_paused(Game::Ttr, true);
        s.set_running(false);
        w.set_paused(Game::Ttr, false);
        turn(&mut w, 6);
        assert_eq!(text(), "");
        assert!(w.state.current(Game::Ttr).is_none());

        // ... and started again during another.
        w.set_paused(Game::Ttr, true);
        s.set_running(true);
        s.log("b.log", 9, &ttr(5000));
        w.set_paused(Game::Ttr, false);
        turn(&mut w, 7);
        assert_eq!(text(), "Gulp Gulch");
    }

    #[test]
    fn a_paused_district_can_stay_until_the_game_closes() {
        let s = Session::new(Game::Ttr, "pause-keep");
        s.log("a.log", 1, &ttr(5120));
        let mut w = individual(worker(&s));
        let hide = |w: &mut Worker, hide| {
            let mut config = w.config.clone();
            config.hide_when_paused = hide;
            config.ttr.outputs[0].template = "{district} ({time})".into();
            w.reconfigure(config);
        };
        let polls = |w: &Worker| w.engines[0].as_ref().unwrap().needs_polling();
        let text = || s.output("ttr.txt").unwrap();
        turn(&mut w, 0);
        s.log("a.log", 2, &ttr(5080));
        turn(&mut w, 0);
        hide(&mut w, false);
        w.set_paused(Game::Ttr, true);
        s.log("a.log", 3, &ttr(5060));
        turn(&mut w, 9);
        assert_eq!(text(), "Zoink Falls (0m)", "neither moves nor counts on");
        assert!(polls(&w));

        // The setting works at once, both ways.
        hide(&mut w, true);
        turn(&mut w, 10);
        assert_eq!(text(), "");
        assert!(!polls(&w), "nothing left to do");
        hide(&mut w, false);
        turn(&mut w, 11);
        assert_eq!(text(), "Zoink Falls (0m)");

        // Also in the shared file, where a tracked game goes first.
        let mut config = w.config.clone();
        config.output_mode = OutputMode::Unified;
        config.output_folder = OutputFolder::Custom;
        w.reconfigure(config);
        turn(&mut w, 11);
        assert_eq!(shared(&s), "Zoink Falls");
        w.state.tlopo_names = Names::from([(4040, "Cortos".into())]);
        let line = tlopo("04:56:05", "Current shard is: 404000001");
        s.log("tlopo-b.log", 4, &line);
        for engine in w.engines.iter_mut().flatten() {
            engine.polls = 0;
        }
        turn(&mut w, 11);
        assert_eq!(shared(&s), "Cortos");
        w.set_paused(Game::Tlopo, true);
        let mut w = individual(w);

        s.set_running(false);
        turn(&mut w, 12);
        assert_eq!(text(), "", "the game closed");
        assert!(!polls(&w));
        s.set_running(true);
        w.set_paused(Game::Ttr, false);
        // Toontown takes the newest file, whichever game's it is.
        s.log("a.log", 5, "");
        turn(&mut w, 13);
        assert_eq!(text(), "Splat Summit", "where it went meanwhile");
    }

    #[test]
    fn seconds_are_written_as_they_pass() {
        let s = Session::new(Game::Ttr, "seconds");
        s.log("a.log", 1, "starting\n");
        let mut w = worker(&s);
        turn(&mut w, 0);
        s.log("a.log", 2, &ttr(5120));
        turn(&mut w, 0);
        assert_eq!(w.until_next_poll(Local::now()), POLL_INTERVAL);

        let mut config = w.config.clone();
        config.shared.template = "{district} {time}".into();
        config.time_format.style = TimeStyle::ClockSeconds;
        w.reconfigure(config.clone());
        let entered = w.state.current(Game::Ttr).unwrap().entered.unwrap();
        let after = |ms| entered + TimeDelta::milliseconds(ms);
        for (ms, wait) in [(5, 1000), (2_400, 605), (2_999, 6)] {
            assert_eq!(w.until_next_poll(after(ms)), Duration::from_millis(wait));
        }
        w.write_shared(after(3_847_010));
        assert_eq!(shared(&s), "Zapwood 1:04:07");
        w.write_shared(after(3_848_010));
        assert_eq!(shared(&s), "Zapwood 1:04:08");

        // The same for a game's own file.
        config.output_mode = OutputMode::Individual;
        config.output_folder = OutputFolder::Game;
        config.ttr.outputs[0].template = "{time}".into();
        w.reconfigure(config);
        for (ms, text) in [(61_010, "1:01"), (62_010, "1:02")] {
            let engine = w.engines[0].as_mut().unwrap();
            engine.tick(&mut w.state, after(ms));
            assert_eq!(s.output("ttr.txt").unwrap(), text);
        }
        assert!(w.until_next_poll(after(2_400)) < POLL_INTERVAL);
        w.set_paused(Game::Ttr, true);
        assert_eq!(w.until_next_poll(after(2_400)), POLL_INTERVAL);
    }
}
