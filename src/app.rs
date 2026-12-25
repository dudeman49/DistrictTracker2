//! The window: a live view and a settings view.

use std::env;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use chrono::{DateTime, Local};
use eframe::egui::{
    self, Align, Button, Color32, Frame, Layout, Margin, RichText, ScrollArea, TextEdit, Ui,
    ViewportCommand, WindowLevel,
};

use crate::clock::clock;
use crate::config::{
    BothOpen, Config, KeepHistory, Output, OutputFolder, OutputMode, Shared, TimeFormat, TimeStyle,
    ValleyText, district_name, known_districts, normalize_game_dir,
};
use crate::games::{Game, WELCOME_VALLEY};
use crate::mouse::limit_redraws;
use crate::names::Names;
use crate::system::{APP_NAME, MINIMIZED_ARG, open_page, set_start_with_windows};
use crate::tracker::{Snapshot, Tracker, Visit};
use crate::tray::Tray;
use crate::updates::{DOWNLOAD_PAGE, Updates, Version};

const CARD_TEXT: Color32 = Color32::WHITE;
/// Longer than a frame, too short to notice.
const REDRAW_MARGIN: Duration = Duration::from_millis(50);
const CARD_SUBTEXT: Color32 = Color32::from_rgb(226, 232, 238);

const LIGHT_ON: Color32 = Color32::from_rgb(40, 220, 90);
const LIGHT_OFF: Color32 = Color32::from_rgb(235, 50, 45);

fn card_color(game: Game) -> Color32 {
    match game {
        Game::Ttr => Color32::from_rgb(28, 88, 140),
        Game::Tlopo => Color32::from_rgb(122, 60, 34),
    }
}

/// How long a copy button says it worked.
const COPIED_FOR: Duration = Duration::from_secs(2);

const ID_WIDTH: f32 = 50.0;

const TEMPLATE_HELP: &str = "{district}, {id}, {game} and {time} are filled in for you.";

#[derive(Clone, Copy, PartialEq)]
enum View {
    Tracker,
    Districts,
    Settings,
}

/// A change to a game's district list: a new name for one it has, or a
/// district it doesn't have.
#[derive(Clone, Default)]
struct DistrictEdit {
    id: String,
    name: String,
    /// Added since the last save. Stays in its own row while the id is typed,
    /// even once it matches a listed district.
    added: bool,
}

/// Settings being edited; nothing takes effect until saved.
struct Draft {
    config: Config,
    districts: [Vec<DistrictEdit>; Game::ALL.len()],
}

impl Draft {
    fn new(config: &Config) -> Self {
        let edits = |g| {
            let custom = config.game(g).custom_districts.iter();
            custom
                .map(|(id, name)| DistrictEdit {
                    id: id.clone(),
                    name: name.clone(),
                    added: false,
                })
                .collect()
        };
        Self {
            config: config.clone(),
            districts: Game::ALL.map(edits),
        }
    }

    fn finish(&self, tlopo_names: &Names) -> Result<Config, String> {
        let mut config = self.config.clone();
        let individual = config.output_mode == OutputMode::Individual;
        for game in Game::ALL {
            let known = known_districts(game, tlopo_names);
            let settings = config.game_mut(game);
            for output in &mut settings.outputs {
                output.file = output.file.trim().to_string();
                if output.file.is_empty() && individual {
                    return Err(format!(
                        "{}: every text file needs a name.",
                        game.short_name()
                    ));
                }
            }
            settings.custom_districts.clear();
            for edit in &self.districts[game as usize] {
                let (id, name) = (edit.id.trim(), edit.name.trim());
                if name.is_empty() && !edit.added && is_listed(&known, id) {
                    // Clearing a listed district's name means its usual one.
                    continue;
                }
                let valid_id = id.len() == 4 && id.bytes().all(|b| b.is_ascii_digit());
                if !valid_id || name.is_empty() {
                    return Err(format!(
                        "{}: each added district needs a 4-digit id and a name.",
                        game.short_name()
                    ));
                }
                let old = settings.custom_districts.insert(id.into(), name.into());
                if old.is_some() {
                    return Err(format!("{}: {id} is named twice.", game.short_name()));
                }
            }
        }
        config.shared.file = config.shared.file.trim().to_string();
        if config.shared.file.is_empty() && config.output_mode == OutputMode::Unified {
            return Err("The unified file needs a name.".into());
        }
        if config.output_folder == OutputFolder::Custom && config.custom_folder.is_none() {
            return Err("Choose a folder for the text files.".into());
        }
        if !config.time_format.is_valid() {
            return Err("The custom time format needs {h}, {m} or {s}.".into());
        }
        if let Some(path) = config.duplicate_output() {
            return Err(format!("{} is used more than once.", path.display()));
        }
        Ok(config)
    }
}

pub struct App {
    config: Config,
    config_path: PathBuf,
    tracker: Tracker,
    updates: Updates,
    /// The version the user doesn't want to hear about for now.
    dismissed: Option<Version>,
    view: View,
    /// Shown in the Districts and Settings views.
    settings_game: Game,
    /// Whether Settings shows what isn't about one game.
    general_settings: bool,
    tray: Option<Tray>,
    /// The first click on "Clear history" only asks.
    confirm_clear: bool,
    draft: Draft,
    message: Option<String>,
    /// The last copied text and when.
    copied: Option<(String, Instant)>,
    start_minimized: bool,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let ctx = &cc.egui_ctx;
        ctx.all_styles_mut(|style| {
            style.spacing.item_spacing = egui::vec2(8.0, 8.0);
            style.spacing.button_padding = egui::vec2(10.0, 5.0);
        });

        let config_path = Config::dir().join("config.toml");
        let (config, mut message) = match Config::load(&config_path) {
            Ok(config) => (config, None),
            Err(e) => (Config::default(), Some(e)),
        };
        if config.start_with_windows {
            // Follows the exe if it was moved.
            message = message.or(start_with_windows(true));
        }
        apply_window_level(ctx, config.always_on_top);
        limit_redraws(cc);
        let mut tray = Tray::new(cc);
        if let Some(tray) = &mut tray {
            tray.set_options(config.minimize_to_tray, config.close_to_tray);
        }

        let repaint = ctx.clone();
        let tracker = Tracker::start(config.clone(), Config::dir(), move || {
            repaint.request_repaint();
        });
        let repaint = ctx.clone();
        let updates = Updates::start(config.check_for_updates, move || repaint.request_repaint());
        Self {
            updates,
            dismissed: None,
            draft: Draft::new(&config),
            config,
            config_path,
            tracker,
            view: View::Tracker,
            settings_game: Game::Ttr,
            general_settings: true,
            tray,
            confirm_clear: false,
            message,
            copied: None,
            start_minimized: env::args().any(|arg| arg == MINIMIZED_ARG),
        }
    }

    fn save_and_apply(&mut self) {
        self.message = self.config.save(&self.config_path).err();
        self.tracker.set_config(self.config.clone());
        self.updates.set_enabled(self.config.check_for_updates);
    }

    /// Applies a change made outside Settings, keeping any unsaved edits there.
    fn change_now(&mut self, change: impl Fn(&mut Config)) {
        change(&mut self.config);
        change(&mut self.draft.config);
        self.save_and_apply();
    }

    fn pick_game_dir(&mut self, game: Game) -> Option<PathBuf> {
        let picked = rfd::FileDialog::new()
            .set_title(format!("Choose your {} folder", game.name()))
            .pick_folder()?;
        let dir = normalize_game_dir(&picked);
        self.message = dir
            .is_none()
            .then(|| format!("{} has no logs folder inside it.", picked.display()));
        dir
    }

    fn tracker_view(&mut self, ui: &mut Ui, state: &Snapshot) {
        ui.horizontal(|ui| {
            ui.label("Track");
            for game in Game::ALL {
                let mut enabled = self.config.game(game).enabled;
                if ui.checkbox(&mut enabled, game.short_name()).changed() {
                    self.change_now(|c| c.game_mut(game).enabled = enabled);
                }
            }
        });

        let enabled = Game::ALL.map(|g| self.config.game(g).enabled);
        if !enabled.contains(&true) {
            ui.weak("Turn on a game to start tracking.");
            return;
        }
        if let Some(path) = self.config.shared_path() {
            ui.horizontal(|ui| {
                ui.label("Text file for both games");
                self.copy_button(ui, "Copy file path for OBS", path.display().to_string());
            });
        }
        for game in Game::ALL {
            if !self.config.game(game).enabled {
                continue;
            }
            if state.status(game).game_dir.is_some() {
                self.card(ui, state, game);
            } else {
                self.not_found(ui, game);
            }
        }
        ui.add_space(4.0);
        ui.strong("History");
        let current = Game::ALL.map(|g| state.current(g));
        let is_current = |v: &Visit| current.iter().flatten().any(|c| std::ptr::eq(*c, v));
        let visits: Vec<_> = state
            .visits
            .iter()
            .rev()
            .filter(|v| enabled[v.game as usize] && !v.hidden)
            .map(|v| (v, is_current(v)))
            .collect();
        if visits.is_empty() {
            ui.weak("Districts you visit will be listed here.");
        } else {
            self.history(ui, state, &visits, !enabled.contains(&false));
        }
    }

    fn not_found(&mut self, ui: &mut Ui, game: Game) {
        ui.horizontal(|ui| {
            ui.strong(game.name());
            let color = ui.visuals().text_color();
            active_light(ui, Err("The game wasn't found"), color);
        });
        ui.label("Not found. Start the game and it will be picked up by itself.");
        if ui.button("Choose its folder…").clicked()
            && let Some(dir) = self.pick_game_dir(game)
        {
            self.change_now(|c| c.game_mut(game).game_dir = Some(dir.clone()));
        }
    }

    fn card(&mut self, ui: &mut Ui, state: &Snapshot, game: Game) {
        Frame::new()
            .fill(card_color(game))
            .corner_radius(8)
            .inner_margin(Margin::symmetric(16, 12))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 4.0;
                let sub = |text: &str| RichText::new(text).color(CARD_SUBTEXT);
                let status = state.status(game);
                let visit = state.current(game);
                let known = visit.and_then(|v| self.known_name(state, game, v.id));
                let district = visit.map(|v| display_name(known, v.id));
                let in_valley = visit.is_some_and(|v| v.welcome_valley);
                let valley = self.known_name(state, game, WELCOME_VALLEY);
                let now = Local::now();

                let (title, detail) = match visit {
                    Some(visit) => (
                        valley
                            .filter(|_| in_valley)
                            .map(str::to_string)
                            .or_else(|| district.clone())
                            .unwrap_or_default(),
                        match visit.entered {
                            Some(t) => {
                                format!("Here for {} (since {})", duration(now - t), clock(t, now))
                            }
                            None => "Entered before tracking started".into(),
                        },
                    ),
                    None if status.paused => (
                        "Paused".into(),
                        if self.config.hide_when_paused {
                            "Your stream shows this game as not being played.".into()
                        } else {
                            "Your stream keeps the last district until the game closes.".into()
                        },
                    ),
                    None if status.running => (
                        "Not in a district".into(),
                        "Waiting for the game to enter one.".into(),
                    ),
                    None => (
                        "Not playing".into(),
                        "Start the game and tracking begins by itself.".into(),
                    ),
                };
                ui.horizontal(|ui| {
                    ui.label(sub(game.name()));
                    active_light(ui, status.check_active(), CARD_SUBTEXT);
                });
                ui.label(RichText::new(title).color(CARD_TEXT).size(28.0).strong());
                if in_valley && let Some(district) = &district {
                    ui.label(sub(&format!("In the {district} district")));
                }
                ui.label(sub(&detail));
                let unknown = visit.filter(|_| known.is_none()).map(|v| v.id);
                let config = self.config.game(game);
                if unknown.is_some() {
                    let note = match (in_valley, config.welcome_valley) {
                        (true, ValleyText::Both) => {
                            "That district has no name yet, so your stream leaves it out."
                        }
                        (true, ValleyText::Valley) => "That district has no name yet.",
                        _ => "It has no name yet, so your stream shows nothing.",
                    };
                    ui.label(sub(note));
                }

                let full_name = visit.and_then(|v| state.place_name(config, v, ValleyText::Both));
                let output = status.game_dir.as_ref().and_then(|dir| {
                    let paths = self.config.active(game).output_paths(dir);
                    Some(paths.first()?.display().to_string())
                });
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    if let Some(path) = output {
                        self.copy_button(ui, "Copy file path for OBS", path);
                    }
                    let text = if status.paused {
                        "Resume tracking"
                    } else {
                        "Pause tracking"
                    };
                    if ui.button(text).clicked() {
                        self.tracker.set_paused(game, !status.paused);
                    }
                    if let Some(name) = full_name {
                        self.copy_button(ui, "Copy name", name);
                    }
                    if let Some(id) = unknown
                        && ui.button("Name this district").clicked()
                    {
                        self.view = View::Districts;
                        self.settings_game = game;
                        self.add_district(game, id.to_string());
                    }
                });
            });
    }

    fn copy_button(&mut self, ui: &mut Ui, label: &str, text: String) {
        let copied = self.copied.as_ref().and_then(|(last, at)| {
            let left = COPIED_FOR.checked_sub(at.elapsed())?;
            (*last == text).then_some(left)
        });
        if let Some(left) = copied {
            ui.ctx().request_repaint_after(left);
        }
        let label = if copied.is_some() { "Copied" } else { label };
        if ui.button(label).on_hover_text(&text).clicked() {
            ui.ctx().copy_text(text.clone());
            self.copied = Some((text, Instant::now()));
        }
    }

    /// Lists visits, each with whether it's where the player is now.
    fn history(&self, ui: &mut Ui, state: &Snapshot, visits: &[(&Visit, bool)], show_game: bool) {
        let now = Local::now();
        let row_height = ui.spacing().interact_size.y;
        // Only the visible rows are laid out, however long the history gets.
        ScrollArea::vertical().auto_shrink(false).show_rows(
            ui,
            row_height,
            visits.len(),
            |ui, rows| {
                for &(visit, is_current) in &visits[rows] {
                    ui.horizontal(|ui| {
                        ui.set_min_height(row_height);
                        let config = self.config.game(visit.game);
                        let name = state.place_name(config, visit, ValleyText::Both);
                        let name = display_name(name.as_deref(), visit.id);
                        let name = RichText::new(name);
                        ui.label(if is_current { name.strong() } else { name });
                        if show_game {
                            ui.weak(visit.game.short_name());
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.weak(visit_time(visit, is_current, now));
                        });
                    });
                }
            },
        );
    }

    fn known_name<'a>(&'a self, state: &'a Snapshot, game: Game, id: u32) -> Option<&'a str> {
        district_name(self.config.game(game), game, &state.tlopo_names, id)
    }

    fn update_notice(&mut self, ui: &mut Ui) {
        let Some(version) = self.updates.newer() else {
            return;
        };
        if !self.config.check_for_updates || self.dismissed == Some(version) {
            return;
        }
        egui::Panel::top("update").show(ui, |ui| {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.strong(format!("Version {version} is available"));
                let download = ui
                    .button("Download")
                    .on_hover_text("Close the tracker before replacing the old file with it");
                if download.clicked() && !open_page(DOWNLOAD_PAGE) {
                    self.message = Some(format!("Can't open {DOWNLOAD_PAGE}"));
                }
                if ui.button("Later").clicked() {
                    self.dismissed = Some(version);
                }
            });
            ui.add_space(6.0);
        });
    }

    fn general_view(&mut self, ui: &mut Ui, state: &Snapshot) {
        let config = &mut self.draft.config;
        ui.checkbox(&mut config.start_with_windows, "Start with Windows")
            .on_hover_text("Starts minimized");
        ui.checkbox(&mut config.always_on_top, "Keep window on top");
        ui.checkbox(
            &mut config.minimize_to_tray,
            "Minimize to an icon by the clock",
        );
        ui.checkbox(
            &mut config.close_to_tray,
            "Keep running by the clock when closed",
        )
        .on_hover_text("To quit, right-click the icon");
        ui.checkbox(
            &mut config.hide_when_paused,
            "Hide the district while tracking is paused",
        )
        .on_hover_text("If off, your stream keeps the last district until the game closes");
        ui.checkbox(&mut config.check_for_updates, "Tell me about new versions")
            .on_hover_text("Asks GitHub once a day");

        ui.add_space(12.0);
        ui.strong("Output mode");
        ui.horizontal(|ui| {
            for (mode, label) in [
                (OutputMode::Individual, "Individual files"),
                (OutputMode::Unified, "Single unified file"),
            ] {
                ui.selectable_value(&mut config.output_mode, mode, label);
            }
        });
        match config.output_mode {
            OutputMode::Individual => {
                ui.weak("Each game has its own text files. Change them in the game's tab above.");
            }
            OutputMode::Unified => {
                ui.weak("One text file follows whichever game you're playing.");
                shared_editor(ui, &mut config.shared);
            }
        }
        folder_editor(ui, config);
        time_editor(ui, &mut config.time_format);

        ui.add_space(12.0);
        ui.strong("Keep history for");
        ui.horizontal_wrapped(|ui| {
            for (choice, label) in [
                (KeepHistory::Session, "Until closed"),
                (KeepHistory::Month, "30 days"),
                (KeepHistory::Year, "1 year"),
                (KeepHistory::Forever, "Forever"),
            ] {
                ui.radio_value(&mut config.keep_history, choice, label);
            }
        });
        let count = state.visits.iter().filter(|v| !v.hidden).count();
        ui.horizontal(|ui| {
            if self.confirm_clear {
                ui.label(format!("Delete all {count} visits for good?"));
                if ui.button("Delete").clicked() {
                    self.tracker.clear_history();
                    self.confirm_clear = false;
                }
                if ui.button("Keep").clicked() {
                    self.confirm_clear = false;
                }
            } else if ui
                .add_enabled(count > 0, Button::new("Clear history"))
                .clicked()
            {
                self.confirm_clear = true;
            }
        });

        ui.add_space(12.0);
        ui.weak(format!("{APP_NAME} {}", Version::current()));
    }

    fn settings_view(&mut self, ui: &mut Ui, state: &Snapshot) {
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.general_settings, true, "General");
            for game in Game::ALL {
                let shown = !self.general_settings && self.settings_game == game;
                if ui.selectable_label(shown, game.short_name()).clicked() {
                    self.general_settings = false;
                    self.settings_game = game;
                }
            }
        });
        ui.separator();
        if self.general_settings {
            ScrollArea::vertical()
                .id_salt("general")
                .auto_shrink(false)
                .show(ui, |ui| self.general_view(ui, state));
            return;
        }

        let game = self.settings_game;
        ScrollArea::vertical()
            .id_salt(game as usize)
            .auto_shrink(false)
            .show(ui, |ui| {
                ui.strong("Game folder");
                let chosen = self.draft.config.game(game).game_dir.clone();
                let found = state.status(game).game_dir.as_ref();
                ui.label(match (&chosen, found) {
                    (Some(dir), _) => dir.display().to_string(),
                    (None, Some(dir)) if self.config.game(game).game_dir.is_none() => {
                        format!("{} (found automatically)", dir.display())
                    }
                    (None, _) => "Found automatically when the game is installed".into(),
                });
                ui.horizontal(|ui| {
                    if ui.button("Choose folder…").clicked()
                        && let Some(dir) = self.pick_game_dir(game)
                    {
                        self.draft.config.game_mut(game).game_dir = Some(dir);
                    }
                    if chosen.is_some() && ui.button("Find automatically").clicked() {
                        self.draft.config.game_mut(game).game_dir = None;
                    }
                });

                ui.add_space(12.0);
                ui.strong("Text files");
                let individual = self.draft.config.output_mode == OutputMode::Individual;
                if individual {
                    ui.weak(TEMPLATE_HELP);
                    if self.draft.config.output_dir().is_some() {
                        let prefix = game.file_prefix();
                        ui.weak(format!(
                            "\"{prefix}\" goes before each name, as both games' files share a folder."
                        ));
                    }
                    let config = self.draft.config.game_mut(game);
                    outputs_editor(ui, &mut config.outputs);
                    offline_editor(ui, &mut config.offline_text);
                } else {
                    ui.weak("Both games use the single unified file. Change it under General.");
                }
                if game == Game::Ttr {
                    ui.add_space(12.0);
                    ui.strong("In Welcome Valley, show");
                    let text = &mut self.draft.config.ttr.welcome_valley;
                    ui.horizontal(|ui| {
                        for (choice, label, example) in [
                            (ValleyText::Both, "Both", "Welcome Valley (Zoink Falls)"),
                            (ValleyText::Valley, "Only Welcome Valley", "Welcome Valley"),
                            (ValleyText::District, "Only the district", "Zoink Falls"),
                        ] {
                            ui.radio_value(text, choice, label)
                                .on_hover_text(format!("Like \"{example}\""));
                        }
                    });
                }
            });
    }

    fn names_status(&self, ui: &mut Ui, state: &Snapshot) {
        let status = &state.names_status;
        let count = state.tlopo_names.len();
        ui.weak(match (status.updated, &status.error) {
            (_, Some(e)) => format!("{count} saved districts. {e}"),
            (Some(t), None) => {
                format!("{count} districts, updated {}", clock(t, Local::now()))
            }
            (None, None) => format!("{count} saved districts, not updated yet"),
        });
        let can_update = self.config.tlopo.enabled && !status.updating;
        let text = if status.updating {
            "Updating…"
        } else {
            "Update now"
        };
        if ui.add_enabled(can_update, Button::new(text)).clicked() {
            self.tracker.refresh_names();
        }
    }

    fn game_tabs(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            for game in Game::ALL {
                ui.selectable_value(&mut self.settings_game, game, game.short_name());
            }
        });
        ui.separator();
    }

    fn add_district(&mut self, game: Game, id: String) {
        let edits = &mut self.draft.districts[game as usize];
        if id.is_empty() || edits.iter().all(|e| e.id != id) {
            edits.push(DistrictEdit {
                id,
                added: true,
                ..DistrictEdit::default()
            });
        }
    }

    fn districts_view(&mut self, ui: &mut Ui, state: &Snapshot) {
        self.game_tabs(ui);
        let game = self.settings_game;
        match game {
            Game::Ttr => {
                ui.weak("This game has no automatic updates, so add or rename districts here.");
            }
            Game::Tlopo => {
                ui.weak("Updates automatically. Names you change here are kept.");
                self.names_status(ui, state);
            }
        }
        if ui.button("Add district").clicked() {
            self.add_district(game, String::new());
        }

        let known = known_districts(game, &state.tlopo_names);
        let here = state.current(game);
        let is_here =
            |id| here.is_some_and(|v| v.id == id || v.welcome_valley && id == WELCOME_VALLEY);
        let edits = &mut self.draft.districts[game as usize];
        ScrollArea::vertical()
            .id_salt(("districts", game as usize))
            .auto_shrink(false)
            .show(ui, |ui| {
                // Welcome Valley stays on top, even above added districts.
                let first = known.iter().take_while(|k| k.0 == WELCOME_VALLEY);
                let (first, rest) = known.split_at(first.count());
                for &(id, name) in first {
                    listed_district(ui, edits, id, name, is_here(id));
                }
                added_districts(ui, edits, &known);
                for &(id, name) in rest {
                    listed_district(ui, edits, id, name, is_here(id));
                }
            });
    }

    fn save_bar(&mut self, ui: &mut Ui, state: &Snapshot) {
        ui.horizontal(|ui| {
            let finished = self.draft.finish(&state.tlopo_names);
            let changed = finished.as_ref() != Ok(&self.config);
            if ui.add_enabled(changed, Button::new("Save")).clicked() {
                match finished {
                    Ok(config) => {
                        apply_window_level(ui.ctx(), config.always_on_top);
                        if let Some(tray) = &mut self.tray {
                            tray.set_options(config.minimize_to_tray, config.close_to_tray);
                        }
                        let autostart = config.start_with_windows;
                        let autostart_changed = autostart != self.config.start_with_windows;
                        self.draft = Draft::new(&config);
                        self.config = config;
                        self.save_and_apply();
                        if autostart_changed && let Some(e) = start_with_windows(autostart) {
                            self.message = Some(e);
                        }
                    }
                    Err(e) => self.message = Some(e),
                }
            }
            if ui.add_enabled(changed, Button::new("Discard")).clicked() {
                self.draft = Draft::new(&self.config);
                self.message = None;
            }
        });
    }

    /// Where the player is, for the icon by the clock.
    fn tray_tip(&self, state: &Snapshot) -> String {
        let places = Game::ALL.into_iter().filter_map(|game| {
            let visit = state.current(game)?;
            let name = state.place_name(self.config.game(game), visit, ValleyText::Both);
            Some(format!(
                "{}: {}",
                game.short_name(),
                display_name(name.as_deref(), visit.id)
            ))
        });
        let lines: Vec<_> = places.collect();
        if lines.is_empty() {
            return APP_NAME.into();
        }
        lines.join("\n")
    }

    fn status_bar(&self, ui: &mut Ui, state: &Snapshot) {
        let error_color = ui.visuals().error_fg_color;
        if let Some(message) = &self.message {
            ui.colored_label(error_color, message);
        }
        for error in state.errors.iter().flatten() {
            ui.colored_label(error_color, error);
        }
        for game in Game::ALL {
            let status = state.status(game);
            if !self.config.game(game).enabled || status.game_dir.is_none() {
                continue;
            }
            let file = status.log_file.as_ref().and_then(|f| f.file_name());
            if let Some(error) = &status.error {
                ui.colored_label(error_color, error);
            } else if status.paused {
                ui.weak(format!("{} is paused", game.short_name()));
            } else if let Some(file) = file {
                ui.weak(format!("Reading {}", file.to_string_lossy()));
            } else {
                ui.weak(format!(
                    "No {} logs yet. Start the game.",
                    game.short_name()
                ));
            }
        }
    }
}

impl eframe::App for App {
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.tracker.stop();
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        if self.start_minimized {
            // The window is only shown, undoing this, after the first frame.
            if ui.ctx().cumulative_frame_nr() > 0 {
                self.start_minimized = false;
                let to_tray = self.config.minimize_to_tray;
                if !(to_tray && self.tray.as_ref().is_some_and(Tray::hide)) {
                    ui.ctx().send_viewport_cmd(ViewportCommand::Minimized(true));
                }
            } else {
                ui.ctx().request_repaint();
            }
        }
        let state = self.tracker.snapshot();
        let mut hidden = false;
        if self.tray.is_some() {
            let tip = self.tray_tip(&state);
            if let Some(tray) = &mut self.tray {
                tray.set_tip(&tip);
                hidden = tray.is_hidden();
            }
        }
        if self.view == View::Tracker
            && !hidden
            && !ui.input(|i| i.viewport().minimized == Some(true))
        {
            // The tracker repaints on changes; only running timers need more.
            if let Some(wait) = next_timer_change(&state, Local::now()) {
                ui.ctx().request_repaint_after(wait);
            }
        }

        egui::Panel::top("tabs").show(ui, |ui| {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.selectable_value(&mut self.view, View::Tracker, "Tracker");
                ui.selectable_value(&mut self.view, View::Districts, "Districts");
                ui.selectable_value(&mut self.view, View::Settings, "Settings");
            });
            ui.add_space(6.0);
        });
        self.update_notice(ui);
        egui::Panel::bottom("status").show(ui, |ui| {
            ui.add_space(6.0);
            if self.view != View::Tracker {
                self.save_bar(ui, &state);
            }
            self.status_bar(ui, &state);
            ui.add_space(6.0);
        });
        egui::CentralPanel::default().show(ui, |ui| match self.view {
            View::Tracker => self.tracker_view(ui, &state),
            View::Districts => self.districts_view(ui, &state),
            View::Settings => self.settings_view(ui, &state),
        });
    }
}

/// A light at the right end of the row: green while the game is tracked, else
/// red. The word is for those who can't tell the colors apart.
fn active_light(ui: &mut Ui, active: Result<(), &str>, text_color: Color32) {
    let (color, word) = match active {
        Ok(()) => (LIGHT_ON, "Active"),
        Err(_) => (LIGHT_OFF, "Inactive"),
    };
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        let (rect, light) = ui.allocate_exact_size(egui::Vec2::splat(18.0), egui::Sense::hover());
        let painter = ui.painter();
        painter.circle_filled(rect.center(), 9.0, color.gamma_multiply(0.35));
        painter.circle(rect.center(), 6.0, color, (1.0, Color32::WHITE));
        let word = ui.label(RichText::new(word).color(text_color));
        (light | word).on_hover_text(active.err().unwrap_or("Following your district"));
    });
}

fn is_listed(known: &[(u32, &str)], id: &str) -> bool {
    id.parse()
        .is_ok_and(|id: u32| known.iter().any(|k| k.0 == id))
}

/// Rows for districts that aren't in the game's list.
fn added_districts(ui: &mut Ui, edits: &mut Vec<DistrictEdit>, known: &[(u32, &str)]) {
    let mut remove = None;
    for (i, edit) in edits.iter_mut().enumerate() {
        if !edit.added && is_listed(known, &edit.id) {
            continue;
        }
        ui.horizontal(|ui| {
            ui.add(
                TextEdit::singleline(&mut edit.id)
                    .hint_text("Id")
                    .desired_width(ID_WIDTH),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button("Remove").clicked() {
                    remove = Some(i);
                }
                ui.add(
                    TextEdit::singleline(&mut edit.name)
                        .hint_text("Name")
                        .desired_width(f32::INFINITY),
                );
            });
        });
    }
    if let Some(i) = remove {
        edits.remove(i);
    }
}

/// A row for a district in the game's list. Only a changed name is stored, so
/// the rest keep following the list.
fn listed_district(
    ui: &mut Ui,
    edits: &mut Vec<DistrictEdit>,
    id: u32,
    known: &str,
    is_here: bool,
) {
    let id_text = id.to_string();
    let edited = edits.iter().position(|e| !e.added && e.id == id_text);
    let mut name = edited.map_or(known, |i| &edits[i].name).to_string();
    ui.push_id(id, |ui| {
        ui.horizontal(|ui| {
            // Lines up with the id fields of added districts.
            let size = egui::vec2(ID_WIDTH + 8.0, ui.spacing().interact_size.y);
            let label = RichText::new(&id_text);
            let label = if is_here {
                label.strong()
            } else {
                label.weak()
            };
            let label = ui.add_sized(size, egui::Label::new(label));
            if is_here {
                label.on_hover_text("You are here");
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let reset = ui
                    .add_enabled(edited.is_some(), Button::new("Reset"))
                    .on_hover_text(format!("Back to \"{known}\""))
                    .clicked();
                let field = TextEdit::singleline(&mut name)
                    .hint_text(known.to_string())
                    .desired_width(f32::INFINITY);
                let changed = ui.add(field).changed();
                if !reset && !changed {
                    return;
                }
                match edited {
                    Some(i) if reset || name == known => {
                        edits.remove(i);
                    }
                    Some(i) => edits[i].name = name,
                    None => edits.push(DistrictEdit {
                        id: id_text,
                        name,
                        added: false,
                    }),
                }
            });
        });
    });
}

fn folder_editor(ui: &mut Ui, config: &mut Config) {
    ui.add_space(12.0);
    ui.strong("Output folder");
    let individual = config.output_mode == OutputMode::Individual;
    let mut choice = config.output_folder;
    if choice == OutputFolder::Game && !individual {
        // What it falls back to; the choice returns with the mode.
        choice = OutputFolder::Tracker;
    }
    let mut pick = false;
    ui.horizontal_wrapped(|ui| {
        for (folder, label) in [
            (OutputFolder::Tracker, "Next to the tracker"),
            (OutputFolder::Game, "Game folders"),
            (OutputFolder::Custom, "Custom folder"),
        ] {
            if folder == OutputFolder::Game && !individual {
                continue;
            }
            if ui.radio(choice == folder, label).clicked() {
                config.output_folder = folder;
                pick = folder == OutputFolder::Custom && config.custom_folder.is_none();
            }
        }
    });
    ui.horizontal_wrapped(|ui| {
        if config.output_folder == OutputFolder::Custom {
            pick |= ui.button("Choose folder…").clicked();
        }
        ui.weak(match config.output_dir() {
            _ if config.output_folder == OutputFolder::Custom && config.custom_folder.is_none() => {
                "No folder chosen yet".into()
            }
            Some(dir) => dir.display().to_string(),
            None => "Each game's files go in the folder it's installed in.".into(),
        });
    });
    if pick {
        let mut dialog = rfd::FileDialog::new().set_title("Choose a folder for the text files");
        if let Some(dir) = &config.custom_folder {
            dialog = dialog.set_directory(dir);
        }
        config.custom_folder = dialog.pick_folder().or(config.custom_folder.take());
    }
}

fn time_editor(ui: &mut Ui, format: &mut TimeFormat) {
    ui.add_space(12.0);
    ui.strong("Time format");
    ui.weak("How {time} looks in your text files.");
    ui.horizontal_wrapped(|ui| {
        for (style, label, hint) in [
            (TimeStyle::Units, "1h 04m", "Hours and minutes"),
            (TimeStyle::UnitsSeconds, "1h 04m 07s", "With seconds"),
            (TimeStyle::Clock, "1:04", "Hours and minutes"),
            (TimeStyle::ClockSeconds, "1:04:07", "With seconds"),
            (TimeStyle::Custom, "Custom", "Write your own"),
        ] {
            ui.radio_value(&mut format.style, style, label)
                .on_hover_text(hint);
        }
    });
    if format.style == TimeStyle::Custom {
        ui.horizontal(|ui| {
            ui.add(
                TextEdit::singleline(&mut format.custom)
                    .hint_text("{h}:{mm}:{ss}")
                    .desired_width(160.0),
            );
            // 1 hour, 4 minutes and 7 seconds, as above.
            ui.label(format!("Looks like: {}", format.format(3847)));
        });
        ui.weak("{h}, {m} and {s} are the numbers; {hh}, {mm} and {ss} have two digits.");
    }
}

fn shared_editor(ui: &mut Ui, shared: &mut Shared) {
    ui.weak(TEMPLATE_HELP);
    ui.horizontal(|ui| {
        ui.add(
            TextEdit::singleline(&mut shared.file)
                .hint_text("File name")
                .desired_width(120.0),
        );
        ui.add(
            TextEdit::singleline(&mut shared.template)
                .hint_text("Text")
                .desired_width(f32::INFINITY),
        );
    });
    offline_editor(ui, &mut shared.offline_text);
    ui.label("When both games are in a district, show");
    ui.horizontal_wrapped(|ui| {
        for (choice, label) in [
            (BothOpen::Latest, "The last one to change"),
            (BothOpen::Each, "Both, on two lines"),
            (BothOpen::Ttr, "Toontown Rewritten"),
            (BothOpen::Tlopo, "TLOPO"),
        ] {
            ui.radio_value(&mut shared.both_open, choice, label);
        }
    });
}

/// `more` adds buttons after the fields.
fn output_editor(ui: &mut Ui, output: &mut Output, more: impl FnOnce(&mut Ui)) {
    ui.horizontal(|ui| {
        ui.checkbox(&mut output.enabled, "")
            .on_hover_text("Write this file");
        ui.add(
            TextEdit::singleline(&mut output.file)
                .hint_text("File name")
                .desired_width(120.0),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            more(ui);
            ui.add(
                TextEdit::singleline(&mut output.template)
                    .hint_text("Text")
                    .desired_width(f32::INFINITY),
            );
        });
    });
}

fn offline_editor(ui: &mut Ui, text: &mut String) {
    ui.horizontal(|ui| {
        ui.label("When not playing");
        ui.add(
            TextEdit::singleline(text)
                .hint_text("Nothing")
                .desired_width(f32::INFINITY),
        );
    });
}

fn outputs_editor(ui: &mut Ui, outputs: &mut Vec<Output>) {
    let mut remove = None;
    for (i, output) in outputs.iter_mut().enumerate() {
        output_editor(ui, output, |ui| {
            if ui.button("Remove").clicked() {
                remove = Some(i);
            }
        });
    }
    if let Some(i) = remove {
        outputs.remove(i);
    }
    if ui.button("Add text file").clicked() {
        outputs.push(Output::new("", "{district}"));
    }
}

/// Returns a message if it failed.
fn start_with_windows(enabled: bool) -> Option<String> {
    let result = set_start_with_windows(enabled);
    result.err().map(|e| format!("Can't change startup: {e}"))
}

fn apply_window_level(ctx: &egui::Context, on_top: bool) {
    let level = if on_top {
        WindowLevel::AlwaysOnTop
    } else {
        WindowLevel::Normal
    };
    ctx.send_viewport_cmd(ViewportCommand::WindowLevel(level));
}

fn display_name(known: Option<&str>, id: u32) -> String {
    known.map_or_else(|| format!("Unknown ({id})"), str::to_string)
}

/// How long until the shown durations should be redrawn. Every timer that shows
/// seconds changes on the same tick, so two games cost no more than one.
fn next_timer_change(state: &Snapshot, now: DateTime<Local>) -> Option<Duration> {
    Game::ALL
        .iter()
        .filter_map(|g| state.current(*g)?.entered)
        .map(|entered| until_change(entered, now))
        .min()
}

fn until_change(entered: DateTime<Local>, now: DateTime<Local>) -> Duration {
    let ms = (now - entered).num_milliseconds().max(0).unsigned_abs();
    // Durations of an hour or more are shown in minutes.
    let left = if ms < 3_600_000 {
        1_000 - u64::from(now.timestamp_subsec_millis()) % 1_000
    } else {
        60_000 - ms % 60_000
    };
    // egui wakes up to a frame early; before the change, that would only
    // redraw the same text over and over until it's time.
    Duration::from_millis(left) + REDRAW_MARGIN
}

fn visit_time(visit: &Visit, is_current: bool, now: DateTime<Local>) -> String {
    match (visit.entered, visit.left) {
        (Some(from), Some(to)) => {
            format!("{}, stayed {}", clock(from, now), duration(to - from))
        }
        (Some(from), None) if is_current => {
            format!("{}, {} so far", clock(from, now), duration(now - from))
        }
        (Some(from), None) => clock(from, now),
        (None, Some(to)) => format!("left {}", clock(to, now)),
        (None, None) if is_current => "now".into(),
        // The log has no times, so all that is known is when it was read.
        (None, None) => format!("before {}", clock(visit.seen, now)),
    }
}

fn duration(d: chrono::TimeDelta) -> String {
    let s = d.num_seconds().max(0);
    match (s / 3600, s / 60 % 60, s % 60) {
        (0, 0, s) => format!("{s}s"),
        (0, m, s) => format!("{m}m {s:02}s"),
        (h, m, _) => format!("{h}h {m:02}m"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn formats_times() {
        let f = |s| duration(chrono::TimeDelta::seconds(s));
        assert_eq!(f(-5), "0s");
        assert_eq!(f(59), "59s");
        assert_eq!(f(125), "2m 05s");
        assert_eq!(f(3_720), "1h 02m");
    }

    #[test]
    fn redraws_after_the_text_changed() {
        let start = Local.with_ymd_and_hms(2026, 3, 13, 4, 0, 0).unwrap();
        let ms = chrono::TimeDelta::milliseconds;
        for (entered, now, expected) in [
            (0, 5_200, 850),
            (700, 5_200, 850), // on the same tick as the one above
            (0, 5_000, 1_050),
            (0, 3_600_000 + 59_000, 1_050),
        ] {
            let wait = until_change(start + ms(entered), start + ms(now));
            assert_eq!(wait, Duration::from_millis(expected), "{entered} {now}");
        }
    }

    #[test]
    fn draft_checks_edits() {
        let names = Names::from([(4040, "Cortos".into())]);
        let edit = |id: &str, name: &str, added| DistrictEdit {
            id: id.into(),
            name: name.into(),
            added,
        };
        let mut draft = Draft::new(&Config::default());
        assert_eq!(draft.finish(&names), Ok(Config::default()));

        let tlopo = Game::Tlopo as usize;
        draft.districts[tlopo] = vec![edit("51", "Short", true)];
        assert!(draft.finish(&names).is_err());
        draft.districts[tlopo] = vec![edit("4140", "New", true), edit("4040", "Mine", false)];
        let config = draft.finish(&names).unwrap();
        assert_eq!(config.tlopo.custom_districts["4140"], "New");
        assert_eq!(config.tlopo.custom_districts["4040"], "Mine");
        assert!(config.ttr.custom_districts.is_empty());

        // The same district can't have two names.
        draft.districts[tlopo].push(edit("4040", "Again", true));
        assert!(draft.finish(&names).is_err());

        // Clearing a name restores a listed district, but not an added one.
        draft.districts[tlopo] = vec![edit("4040", " ", false)];
        assert_eq!(draft.finish(&names), Ok(Config::default()));
        draft.districts[tlopo] = vec![edit("4140", "", false)];
        assert!(draft.finish(&names).is_err());

        draft.districts[tlopo].clear();
        draft.config.time_format.style = TimeStyle::Custom;
        assert!(draft.finish(&names).is_ok());
        draft.config.time_format.custom = "soon".into();
        assert!(draft.finish(&names).is_err());
        draft.config.time_format = TimeFormat::default();
        draft.config.output_mode = OutputMode::Individual;
        draft.config.ttr.outputs.push(Output::new(" ", "x"));
        assert!(draft.finish(&names).is_err());
    }
}
