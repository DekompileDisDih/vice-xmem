//! The settings of the in-game menu (`F1`; `VICTORY_MENU=0` turns it off): the
//! ones the README lists for `run.conf`. The menu shows and edits `run.conf`
//! itself (`VICTORY_MENU_FILE`), keeping every other line as it is; a commented
//! or missing line is not set. Every setting takes effect at the next start.

use std::path::Path;

/// One setting, from `run.conf.default`: a `run.conf` variable, what it does,
/// the values the menu cycles through (besides "not set") and what applies
/// when nothing sets it.
#[derive(Clone, Debug, PartialEq)]
pub struct Setting {
    pub name: String,
    pub help: String,
    pub choices: Vec<String>,
    pub default: String,
}

/// The settings in the text of `run.conf.default`: comment lines above a
/// `NAME=default` line describe it, and `# choices: a|b|c` lists its values
/// (else `0|1`). Anything that isn't a plain variable name is skipped.
pub fn parse_defs(text: &str) -> Vec<Setting> {
    let mut out = Vec::new();
    let (mut help, mut choices): (Vec<&str>, Option<Vec<String>>) = (Vec::new(), None);
    for line in text.lines().map(str::trim) {
        if let Some(c) = line.strip_prefix('#') {
            let c = c.trim();
            if let Some(list) = c.strip_prefix("choices:") {
                choices = Some(list.split('|').map(|v| v.trim().to_owned()).collect());
            } else if !c.is_empty() {
                help.push(c);
            }
        } else if let Some((name, default)) = line.split_once('=') {
            let plain = |s: &str, extra: &str| {
                s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || extra.contains(c))
            };
            if !name.is_empty() && plain(name, "_") && plain(default, "-_.") {
                out.push(Setting {
                    name: name.to_owned(),
                    help: help.join(" "),
                    choices: choices
                        .take()
                        .unwrap_or_else(|| vec!["0".into(), "1".into()]),
                    default: default.to_owned(),
                });
            }
            help.clear();
            choices = None;
        } else {
            help.clear();
            choices = None;
        }
    }
    out
}

/// The rows below the settings.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    /// Save, close the game and start it again.
    Restart,
    /// Save and close the game.
    Quit,
}

impl Action {
    pub fn label(self) -> &'static str {
        match self {
            Action::Restart => "Save and restart game",
            Action::Quit => "Quit game",
        }
    }

    pub fn help(self) -> &'static str {
        match self {
            Action::Restart => "Enter: closes the game and starts it again with the settings.",
            Action::Quit => "Enter: closes the game. The settings are already saved.",
        }
    }
}

/// The file whose presence at exit asks `run.sh` to start the game again, in
/// the menu's state folder (`VICTORY_MENU_STATE`).
pub fn restart_flag(state: &Path) -> std::path::PathBuf {
    state.join("restart")
}

/// The file the game lists the settings it turned off in: `NAME=reason`
/// lines, rewritten at every start.
pub fn attention_file(state: &Path) -> std::path::PathBuf {
    state.join("attention")
}

/// Where the restart flag and the attention list go.
pub fn state_dir() -> Option<std::path::PathBuf> {
    std::env::var_os("VICTORY_MENU_STATE").map(Into::into)
}

/// Forgets the settings turned off by an earlier start.
pub fn clear_attention() {
    if let Some(state) = state_dir() {
        let _ = std::fs::remove_file(attention_file(&state));
    }
}

/// The game turned `name` off for this run (`reason`) instead of failing:
/// said on the console, and listed for the menu to mark.
pub fn needs_attention(name: &str, reason: &str) {
    eprintln!("VIctory: {name} is off: {reason}");
    let Some(state) = state_dir() else { return };
    let line = format!("{name}={}\n", reason.replace(['\n', '\r'], " "));
    let path = attention_file(&state);
    let _ = std::fs::create_dir_all(&state);
    let mut text = std::fs::read_to_string(&path).unwrap_or_default();
    text.push_str(&line);
    let _ = std::fs::write(path, text);
}

/// What `needs_attention` listed: (name, reason).
pub fn read_attention(path: &Path) -> Vec<(String, String)> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|(n, r)| (n.to_owned(), r.to_owned()))
        .collect()
}

static OPEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether the menu is open: the title gets no keyboard or mouse input then.
pub fn is_open() -> bool {
    OPEN.load(std::sync::atomic::Ordering::Relaxed)
}

pub fn set_open(open: bool) {
    OPEN.store(open, std::sync::atomic::Ordering::Relaxed);
}

/// Whether the menu is enabled (`VICTORY_MENU=0` turns it off; on by default).
pub fn enabled() -> bool {
    std::env::var("VICTORY_MENU").map_or(true, |v| v.trim() != "0")
}

/// The menu's state: a value (or none) for each setting, and the selected
/// row.
pub struct Menu {
    pub settings: Vec<Setting>,
    /// What the menu shows: the run.conf value, or the preset's.
    values: Vec<Option<String>>,
    /// What run.conf is to set: the user's own value, never a preset's.
    explicit: Vec<Option<String>>,
    /// `presets/<preset>.conf` values, by preset name.
    presets: Vec<(String, Vec<(String, String)>)>,
    /// Settings the game turned off at this start, and why.
    pub attention: Vec<(String, String)>,
    pub selected: usize,
}

impl Menu {
    /// The values `conf` (the text of `run.conf`) sets; a setting it does not
    /// set has none, and its default or preset applies.
    pub fn new(settings: Vec<Setting>, conf: &str) -> Menu {
        let explicit: Vec<Option<String>> =
            settings.iter().map(|s| set_in(conf, &s.name)).collect();
        Menu {
            settings,
            values: explicit.clone(),
            explicit,
            presets: Vec::new(),
            attention: Vec::new(),
            selected: 0,
        }
    }

    /// `defs`: `run.conf.default`; `conf`: `run.conf`; `state`: the folder of
    /// the attention list.
    pub fn load(defs: &Path, conf: &Path, state: &Path) -> Menu {
        let defs_text = std::fs::read_to_string(defs).unwrap_or_default();
        let conf_text = std::fs::read_to_string(conf).unwrap_or_default();
        let mut menu = Menu::new(parse_defs(&defs_text), &conf_text);
        menu.presets = load_presets(defs, &menu.settings);
        menu.fill_from_preset();
        menu.attention = read_attention(&attention_file(state));
        menu
    }

    /// Fills rows the menu file and environment leave unset from the selected
    /// preset, so the menu shows the values that will apply.
    fn fill_from_preset(&mut self) {
        let Some(row) = self.preset_row() else { return };
        let Some(name) = self.values[row].clone() else {
            return;
        };
        let Some((_, values)) = self.presets.iter().find(|(n, _)| *n == name) else {
            return;
        };
        let values = values.clone();
        for (name, value) in values {
            let Some(row) = self.settings.iter().position(|s| s.name == name) else {
                continue;
            };
            if self.values[row].is_none() {
                self.values[row] = Some(value);
            }
        }
    }

    /// Applies the selected preset after its row changed, clearing the rows
    /// the old preset set first.
    fn apply_preset_change(&mut self) {
        let Some(row) = self.preset_row() else { return };
        self.clear_preset_values();
        self.explicit[row] = self.values[row].clone();
        let Some(name) = self.values[row].clone() else {
            return;
        };
        let Some((_, values)) = self.presets.iter().find(|(n, _)| *n == name) else {
            return;
        };
        let values = values.clone();
        for (name, value) in values {
            let Some(row) = self.settings.iter().position(|s| s.name == name) else {
                continue;
            };
            self.values[row] = Some(value);
        }
    }

    fn preset_row(&self) -> Option<usize> {
        self.settings
            .iter()
            .position(|s| s.name == "VICTORY_PRESET")
    }

    fn clear_preset_values(&mut self) {
        let mut names = Vec::new();
        for (_, values) in &self.presets {
            for (name, _) in values {
                if !names.contains(name) {
                    names.push(name.clone());
                }
            }
        }
        for (row, setting) in self.settings.iter().enumerate() {
            if setting.name != "VICTORY_PRESET" && names.contains(&setting.name) {
                self.values[row] = None;
                self.explicit[row] = None;
            }
        }
    }

    /// Why the game turned `row`'s setting off at this start, if it did.
    pub fn attention_for(&self, row: usize) -> Option<&str> {
        let name = &self.settings.get(row)?.name;
        self.attention
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, r)| r.as_str())
    }

    /// The rows: each setting, then the actions.
    pub fn rows(&self) -> usize {
        self.settings.len() + 2
    }

    /// The action the selected row is, if it is not a setting.
    pub fn action(&self) -> Option<Action> {
        match self.selected.checked_sub(self.settings.len()) {
            Some(0) => Some(Action::Restart),
            Some(_) => Some(Action::Quit),
            None => None,
        }
    }

    pub fn up(&mut self) {
        let n = self.rows();
        self.selected = (self.selected + n - 1) % n;
    }

    pub fn down(&mut self) {
        self.selected = (self.selected + 1) % self.rows();
    }

    /// The selected setting to its next (`step` 1) or previous (-1) value;
    /// "not set" sits before the first and after the last.
    pub fn change(&mut self, step: i32) {
        let Some((name, choices)) = self
            .settings
            .get(self.selected)
            .map(|s| (s.name.clone(), s.choices.clone()))
        else {
            // The action row takes no value.
            return;
        };
        let at = match &self.values[self.selected] {
            None => 0,
            Some(v) => choices.iter().position(|c| c == v).map_or(0, |i| i + 1),
        };
        let n = choices.len() as i32 + 1;
        let next = (at as i32 + step).rem_euclid(n) as usize;
        self.values[self.selected] = (next > 0).then(|| choices[next - 1].clone());
        self.explicit[self.selected] = self.values[self.selected].clone();
        if name == "VICTORY_PRESET" {
            self.apply_preset_change();
        } else if self.values[self.selected].is_none() {
            self.fill_from_preset();
        }
    }

    pub fn reset(&mut self) {
        let preset = self
            .settings
            .get(self.selected)
            .is_some_and(|s| s.name == "VICTORY_PRESET");
        if let Some(v) = self.values.get_mut(self.selected) {
            *v = None;
        }
        if let Some(v) = self.explicit.get_mut(self.selected) {
            *v = None;
        }
        if preset {
            self.clear_preset_values();
        } else {
            self.fill_from_preset();
        }
    }

    pub fn value(&self, row: usize) -> Option<&str> {
        self.values[row].as_deref()
    }

    /// What applies for `row`: its value, else the default (`true`).
    pub fn effective(&self, row: usize) -> (&str, bool) {
        match self.value(row) {
            Some(v) => (v, false),
            None => (&self.settings[row].default, true),
        }
    }

    /// `conf` with the lines of the settings whose value differs from what it
    /// sets changed; every other line is kept as it is.
    pub fn apply(&self, conf: &str) -> String {
        let mut lines: Vec<String> = conf.lines().map(str::to_owned).collect();
        for (setting, value) in self.settings.iter().zip(&self.explicit) {
            if set_in(conf, &setting.name) != *value {
                edit(&mut lines, &setting.name, value.as_deref());
            }
        }
        lines.iter().map(|l| format!("{l}\n")).collect()
    }

    /// Writes the changes to `run.conf`, by way of a file next to it.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let old = match std::fs::read_to_string(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            read => read?,
        };
        let new = self.apply(&old);
        if new == old {
            return Ok(());
        }
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let aside = path.with_extension("conf.new");
        std::fs::write(&aside, new)?;
        std::fs::rename(aside, path)
    }
}

/// The name and value text of a line that sets a variable.
fn assignment(line: &str) -> Option<(&str, &str)> {
    let line = line.trim();
    if line.starts_with('#') {
        return None;
    }
    line.strip_prefix("export ").unwrap_or(line).split_once('=')
}

/// What `conf` sets `name` to (its last line for it): none if no line does,
/// or the value is not a plain word the menu can show.
fn set_in(conf: &str, name: &str) -> Option<String> {
    let (_, value) = conf
        .lines()
        .rev()
        .filter_map(assignment)
        .find(|(n, _)| *n == name)?;
    let value = value.split(" #").next().unwrap_or_default().trim();
    let value = ['"', '\'']
        .iter()
        .find_map(|&q| value.strip_prefix(q)?.strip_suffix(q))
        .unwrap_or(value);
    let plain = value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
    (!value.is_empty() && plain).then(|| value.to_owned())
}

/// Sets `name` in `lines` (its last line that sets it, else its commented
/// `#NAME=` line, else a new one), or comments out every line that does.
fn edit(lines: &mut Vec<String>, name: &str, value: Option<&str>) {
    let sets = |l: &String| assignment(l).is_some_and(|(n, _)| n == name);
    let Some(value) = value else {
        for line in lines.iter_mut().filter(|l| sets(l)) {
            line.insert(0, '#');
        }
        return;
    };
    let new = format!("{name}={value}");
    let commented = format!("#{name}=");
    let at = lines
        .iter()
        .rposition(sets)
        .or_else(|| lines.iter().position(|l| l.starts_with(&commented)));
    match at {
        Some(at) => lines[at] = new,
        None => lines.push(new),
    }
}

/// The plain `NAME=value` settings `conf` sets, in the order of `settings`.
fn parse(settings: &[Setting], conf: &str) -> Vec<(String, String)> {
    settings
        .iter()
        .filter_map(|s| set_in(conf, &s.name).map(|v| (s.name.clone(), v)))
        .collect()
}

/// Reads `presets/<preset>.conf` next to `run.conf.default` for each choice of
/// `VICTORY_PRESET`.
fn load_presets(defs: &Path, settings: &[Setting]) -> Vec<(String, Vec<(String, String)>)> {
    let Some(choice) = settings.iter().find(|s| s.name == "VICTORY_PRESET") else {
        return Vec::new();
    };
    let dir = defs.parent().unwrap_or(Path::new("."));
    choice
        .choices
        .iter()
        .filter_map(|name| {
            let text =
                std::fs::read_to_string(dir.join("presets").join(format!("{name}.conf"))).ok()?;
            Some((name.clone(), parse(settings, &text)))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEFS: &str = "# header\n\n# Warm up.\n# More.\nVICTORY_WARM=\n\n# Size.\n# choices: a|b\nVICTORY_OUTPUT=a\nbad name=1\nMUTE=\n";

    fn menu(conf: &str) -> Menu {
        Menu::new(parse_defs(DEFS), conf)
    }

    #[test]
    fn the_defaults_file_gives_names_help_choices_and_defaults() {
        let s = parse_defs(DEFS);
        assert_eq!(s.len(), 3);
        assert_eq!(s[0].name, "VICTORY_WARM");
        assert_eq!(s[0].help, "Warm up. More.");
        assert_eq!(s[0].choices, ["0", "1"]);
        assert_eq!(s[1].choices, ["a", "b"]);
        assert_eq!(s[1].default, "a");
        assert_eq!(s[2].help, "");
    }

    #[test]
    fn the_real_defaults_file_parses() {
        let text = include_str!("../../../run.conf.default");
        let s = parse_defs(text);
        assert!(s.len() >= 24);
        assert!(
            s.iter()
                .all(|s| !s.help.is_empty() && !s.choices.is_empty())
        );
        assert!(
            s.iter()
                .any(|s| s.name == "VICTORY_OUTPUT" && s.default == "2560x1440")
        );
        for (name, default) in [
            ("VICTORY_PILLARBOX", ""),
            ("VICTORY_LOD_SCALE", "1.0"),
            ("VICTORY_SMALL_CULL", "1.0"),
            ("VICTORY_VEHICLE_LOD_BIAS", "0.0"),
        ] {
            assert!(
                s.iter().any(|s| s.name == name && s.default == default),
                "missing {name}={default} in run.conf.default"
            );
        }
    }

    #[test]
    fn all_real_defaults_choices_round_trip() {
        let settings = parse_defs(include_str!("../../../run.conf.default"));
        for (row, setting) in settings.iter().enumerate() {
            for choice in &setting.choices {
                let conf = format!("{}={choice}\n", setting.name);
                let menu = Menu::new(settings.clone(), &conf);
                assert_eq!(
                    menu.value(row),
                    Some(choice.as_str()),
                    "{}={choice} should round-trip through set_in()",
                    setting.name
                );
                assert_eq!(menu.apply(&conf), conf);
            }
        }
    }

    #[test]
    fn presets_load_from_the_files_next_to_the_defaults() {
        const PRESETS: &str = "# Preset.\n# choices: potato|low\nVICTORY_PRESET=\n\n# LOD.\nVICTORY_LOD_SCALE=1.0\n\n# Cull.\nVICTORY_SMALL_CULL=1.0\n";
        let dir = tempfile::tempdir().unwrap();
        let defs = dir.path().join("run.conf.default");
        std::fs::write(&defs, PRESETS).unwrap();
        std::fs::create_dir(dir.path().join("presets")).unwrap();
        std::fs::write(
            dir.path().join("presets/potato.conf"),
            "VICTORY_LOD_SCALE=0.05\nVICTORY_SMALL_CULL=16.0\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("presets/low.conf"),
            "VICTORY_LOD_SCALE=0.1\n",
        )
        .unwrap();
        let settings = parse_defs(PRESETS);
        let presets = load_presets(&defs, &settings);
        assert_eq!(presets.len(), 2);
        assert_eq!(presets[0].0, "potato");
        assert_eq!(
            presets[0].1,
            [
                ("VICTORY_LOD_SCALE".to_owned(), "0.05".to_owned()),
                ("VICTORY_SMALL_CULL".to_owned(), "16.0".to_owned()),
            ]
        );
        assert_eq!(
            presets[1].1,
            [("VICTORY_LOD_SCALE".to_owned(), "0.1".to_owned())]
        );
    }

    #[test]
    fn the_real_presets_load_next_to_the_defaults() {
        let defs = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../run.conf.default");
        let settings = parse_defs(include_str!("../../../run.conf.default"));
        let presets = load_presets(&defs, &settings);
        assert_eq!(
            presets.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(),
            ["potato", "low", "medium", "high", "ultra"]
        );
        assert!(
            presets
                .iter()
                .all(|(_, values)| values.iter().any(|(n, _)| n == "VICTORY_LOD_SCALE"))
        );

        let mut menu = Menu::new(
            parse_defs(include_str!("../../../run.conf.default")),
            "VICTORY_PRESET=potato\n",
        );
        menu.presets = presets;
        menu.fill_from_preset();
        let row = menu
            .settings
            .iter()
            .position(|s| s.name == "VICTORY_LOD_SCALE")
            .unwrap();
        assert_eq!(menu.value(row), Some("0.05"));
    }

    #[test]
    fn a_preset_fills_and_clears_the_rows_it_owns() {
        const PRESETS: &str = "# Preset.\n# choices: potato|low\nVICTORY_PRESET=\n\n# LOD.\nVICTORY_LOD_SCALE=1.0\n\n# Cull.\nVICTORY_SMALL_CULL=1.0\n";
        let mut m = Menu::new(parse_defs(PRESETS), "");
        m.presets = vec![
            (
                "potato".into(),
                vec![
                    ("VICTORY_LOD_SCALE".into(), "0.05".into()),
                    ("VICTORY_SMALL_CULL".into(), "16.0".into()),
                ],
            ),
            (
                "low".into(),
                vec![("VICTORY_LOD_SCALE".into(), "0.1".into())],
            ),
        ];
        m.selected = 0;
        m.change(1);
        assert_eq!(m.value(0), Some("potato"));
        assert_eq!(m.value(1), Some("0.05"));
        assert_eq!(m.value(2), Some("16.0"));
        m.change(1);
        assert_eq!(m.value(0), Some("low"));
        assert_eq!(m.value(1), Some("0.1"));
        assert_eq!(m.value(2), None);
        m.change(1);
        assert_eq!(m.value(0), None);
        assert_eq!(m.value(1), None);
        assert_eq!(m.value(2), None);
    }

    #[test]
    fn cycles_through_unset_and_the_choices() {
        let mut m = menu("");
        assert_eq!(m.effective(0), ("", true));
        m.change(1);
        assert_eq!(m.value(0), Some("0"));
        m.change(1);
        assert_eq!(m.value(0), Some("1"));
        m.change(1);
        assert_eq!(m.value(0), None);
        m.change(-1);
        assert_eq!(m.value(0), Some("1"));
        m.reset();
        assert_eq!(m.effective(1), ("a", true));
    }

    #[test]
    fn the_values_are_those_run_conf_sets() {
        let m = menu("GAME=/x\n#MUTE=1\nVICTORY_OUTPUT=a\nexport VICTORY_OUTPUT=\"b\" # big\n");
        assert_eq!(m.value(1), Some("b"));
        assert_eq!(m.value(2), None);
        assert_eq!(m.value(0), None);
    }

    #[test]
    fn saving_changes_only_the_lines_of_changed_settings() {
        let conf = "GAME=/a b\n# Warm.\n#VICTORY_WARM=\nVICTORY_OUTPUT=a\nOTHER=$HOME\n";
        let mut m = menu(conf);
        assert_eq!(m.apply(conf), conf);
        m.change(1);
        m.down();
        m.reset();
        m.down();
        m.change(-1);
        assert_eq!(
            m.apply(conf),
            "GAME=/a b\n# Warm.\nVICTORY_WARM=0\n#VICTORY_OUTPUT=a\nOTHER=$HOME\nMUTE=1\n"
        );
    }

    #[test]
    fn a_value_the_menu_cannot_show_is_left_alone() {
        let conf = "MUTE=$(date)\nEVIL=1\n";
        assert_eq!(menu(conf).value(2), None);
        assert_eq!(menu(conf).apply(conf), conf);
    }

    #[test]
    fn choosing_a_preset_writes_only_the_preset_line() {
        const PRESETS: &str =
            "# Preset.\n# choices: potato|low\nVICTORY_PRESET=\n\n# LOD.\nVICTORY_LOD_SCALE=1.0\n";
        let dir = tempfile::tempdir().unwrap();
        let defs = dir.path().join("run.conf.default");
        std::fs::write(&defs, PRESETS).unwrap();
        std::fs::create_dir(dir.path().join("presets")).unwrap();
        std::fs::write(
            dir.path().join("presets/potato.conf"),
            "VICTORY_LOD_SCALE=0.05\n",
        )
        .unwrap();
        let conf = "VICTORY_LOD_SCALE=0.8\n";
        let conf_path = dir.path().join("run.conf");
        std::fs::write(&conf_path, conf).unwrap();
        let mut m = Menu::load(&defs, &conf_path, dir.path());
        m.selected = m
            .settings
            .iter()
            .position(|s| s.name == "VICTORY_PRESET")
            .unwrap();
        m.change(1);
        let edited = m.apply(conf);
        assert!(edited.contains("VICTORY_PRESET=potato"));
        assert!(edited.contains("#VICTORY_LOD_SCALE=0.8"));
        assert!(!edited.contains("VICTORY_LOD_SCALE=0.05"));
    }

    #[test]
    fn save_keeps_the_rest_of_run_conf() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.conf");
        std::fs::write(&path, "GAME=/x\n#VICTORY_OUTPUT=a\n").unwrap();
        let mut m = menu("GAME=/x\n#VICTORY_OUTPUT=a\n");
        m.selected = 1;
        m.change(2);
        m.save(&path).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "GAME=/x\nVICTORY_OUTPUT=b\n"
        );
    }

    #[test]
    fn rows_the_game_turned_off_are_marked() {
        let dir = std::env::temp_dir().join(format!("victory-menu-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(attention_file(&dir), "MUTE=needs a sound card\nOTHER=x\n").unwrap();
        let defs = dir.join("defs");
        std::fs::write(&defs, DEFS).unwrap();
        let m = Menu::load(&defs, &dir.join("run.conf"), &dir);
        assert_eq!(m.attention_for(2), Some("needs a sound card"));
        assert_eq!(m.attention_for(0), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn selection_wraps() {
        let mut m = menu("");
        m.up();
        assert_eq!(m.action(), Some(Action::Quit));
        m.up();
        assert_eq!(m.action(), Some(Action::Restart));
        m.change(1);
        m.reset();
        assert_eq!(m.apply(""), "");
        m.up();
        assert_eq!(m.selected, 2);
        m.down();
        m.down();
        m.down();
        assert_eq!(m.selected, 0);
        assert_eq!(m.action(), None);
        assert_eq!(restart_flag(Path::new("local")), Path::new("local/restart"));
    }
}
