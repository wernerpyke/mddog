use std::collections::BTreeMap;

use crate::term::Key;

#[cfg(target_os = "macos")]
const COPY: &str = "Cmd-c";

#[cfg(not(target_os = "macos"))]
const COPY: &str = "Super-c";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cmd {
    LineDown,
    LineUp,
    HalfDown,
    HalfUp,
    ScreenDown,
    ScreenUp,
    Top,
    Bottom,
    ScrollLeft,
    ScrollRight,
    Back,
    Forward,
    Find,
    NextMatch,
    PrevMatch,
    ToggleToc,
    NextSection,
    PrevSection,
    TocDown,
    TocUp,
    FilePicker,
    Edit,
    CopySource,
    LinkLabels,
    ToggleWrap,
    ToggleGutter,
    ThemePicker,
    Reload,
    Help,
    Quit,
    PreviewLineDown,
    PreviewLineUp,
    PreviewScreenDown,
    PreviewScreenUp,
}

const ALL: &[(Cmd, &str, &[&str])] = &[
    (Cmd::LineDown, "line_down", &["↓", "j", "Ctrl-e"]),
    (Cmd::LineUp, "line_up", &["↑", "k", "Ctrl-y"]),
    (Cmd::HalfDown, "half_down", &["d", "Ctrl-d"]),
    (Cmd::HalfUp, "half_up", &["u", "Ctrl-u"]),
    (Cmd::ScreenDown, "screen_down", &["Space", "PgDn", "Ctrl-f"]),
    (Cmd::ScreenUp, "screen_up", &["PgUp", "Ctrl-b"]),
    (Cmd::Top, "top", &["gg", "Home"]),
    (Cmd::Bottom, "bottom", &["G", "End"]),
    (Cmd::ScrollLeft, "scroll_left", &["←", "h"]),
    (Cmd::ScrollRight, "scroll_right", &["→", "l"]),
    (Cmd::Back, "back", &["Backspace", "Ctrl-o"]),
    (Cmd::Forward, "forward", &["Tab"]),
    (Cmd::Find, "find", &["/"]),
    (Cmd::NextMatch, "next_match", &["n"]),
    (Cmd::PrevMatch, "prev_match", &["N"]),
    (Cmd::ToggleToc, "toggle_toc", &["t", "Ctrl-t"]),
    (Cmd::NextSection, "next_section", &["J", "]]"]),
    (Cmd::PrevSection, "prev_section", &["K", "[["]),
    (Cmd::TocDown, "toc_down", &[]),
    (Cmd::TocUp, "toc_up", &[]),
    (Cmd::FilePicker, "file_picker", &["Ctrl-p"]),
    (Cmd::Edit, "edit", &["e"]),
    (Cmd::CopySource, "copy_source", &["c"]),
    (Cmd::LinkLabels, "link_labels", &["f"]),
    (Cmd::ToggleWrap, "toggle_wrap", &["w"]),
    (Cmd::ToggleGutter, "toggle_gutter", &["L"]),
    (Cmd::ThemePicker, "theme_picker", &["T"]),
    (Cmd::Reload, "reload", &["r"]),
    (Cmd::Help, "help", &["?"]),
    (Cmd::Quit, "quit", &["q"]),
    (Cmd::PreviewLineDown, "preview_line_down", &["Ctrl-e"]),
    (Cmd::PreviewLineUp, "preview_line_up", &["Ctrl-y"]),
    (Cmd::PreviewScreenDown, "preview_screen_down", &["Ctrl-f"]),
    (Cmd::PreviewScreenUp, "preview_screen_up", &["Ctrl-b"]),
];

impl Cmd {
    pub fn name(self) -> &'static str {
        ALL.iter().find(|(c, _, _)| *c == self).map_or("", |(_, n, _)| n)
    }

    pub const fn preview(self) -> bool {
        matches!(self, Cmd::PreviewLineDown | Cmd::PreviewLineUp | Cmd::PreviewScreenDown | Cmd::PreviewScreenUp)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Look {
    Wait(char),
    Cmd(Cmd),
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bind {
    One(Key),
    Two(char, char),
}

impl Bind {
    pub fn keys(self) -> Vec<Key> {
        match self {
            Bind::One(k) => vec![k],
            Bind::Two(a, b) => vec![Key::Char(a), Key::Char(b)],
        }
    }

    fn overlaps(self, other: Bind) -> bool {
        match (self, other) {
            (Bind::One(Key::Char(c)), Bind::Two(a, _)) | (Bind::Two(a, _), Bind::One(Key::Char(c))) => a == c,
            _ => self == other,
        }
    }

    pub fn name(self) -> String {
        let named = match self {
            Bind::Two(a, b) => return format!("{a}{b}"),
            Bind::One(Key::Char(' ')) => "Space",
            Bind::One(Key::Char(c)) => return c.to_string(),
            Bind::One(Key::Ctrl('i')) => "Tab",
            Bind::One(Key::Ctrl(c)) => return format!("Ctrl-{c}"),
            Bind::One(Key::Up) => "↑",
            Bind::One(Key::Down) => "↓",
            Bind::One(Key::Left) => "←",
            Bind::One(Key::Right) => "→",
            Bind::One(Key::PageUp) => "PgUp",
            Bind::One(Key::PageDown) => "PgDn",
            Bind::One(Key::Home) => "Home",
            Bind::One(Key::End) => "End",
            Bind::One(Key::Backspace) => "Backspace",
            Bind::One(_) => "",
        };
        named.into()
    }
}

/// A key the file list types with or runs its own action on, so a preview command can't take it.
fn listed(b: Bind) -> bool {
    matches!(b, Bind::One(Key::Char(_) | Key::Backspace | Key::Ctrl('t' | 'g' | 'u' | 'w')) | Bind::Two(..))
}

fn plain(c: char) -> bool {
    !c.is_control() && !c.is_whitespace() && !c.is_ascii_digit()
}

pub fn parse(name: &str) -> Option<Bind> {
    let key = match name.to_ascii_lowercase().as_str() {
        "space" => Key::Char(' '),
        "tab" => Key::Ctrl('i'),
        "backspace" => Key::Backspace,
        "pgup" => Key::PageUp,
        "pgdn" => Key::PageDown,
        "home" => Key::Home,
        "end" => Key::End,
        "up" | "↑" => Key::Up,
        "down" | "↓" => Key::Down,
        "left" | "←" => Key::Left,
        "right" | "→" => Key::Right,
        lower => {
            if let Some(rest) = lower.strip_prefix("ctrl-") {
                let mut cs = rest.chars();
                return match (cs.next(), cs.next()) {
                    (Some(c), None) if c.is_ascii_lowercase() && !"czhjm".contains(c) => Some(Bind::One(Key::Ctrl(c))),
                    _ => None,
                };
            }
            let mut cs = name.chars();
            return match (cs.next(), cs.next(), cs.next()) {
                (Some(c), None, None) if plain(c) => Some(Bind::One(Key::Char(c))),
                (Some(a), Some(b), None) if plain(a) && plain(b) => Some(Bind::Two(a, b)),
                _ => None,
            };
        }
    };
    Some(Bind::One(key))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Keymap(Vec<(Bind, Cmd)>);

impl Default for Keymap {
    fn default() -> Keymap {
        Keymap(ALL.iter().flat_map(|(cmd, _, keys)| keys.iter().filter_map(|k| parse(k)).map(|b| (b, *cmd))).collect())
    }
}

impl Keymap {
    pub fn build(table: &BTreeMap<String, Vec<String>>, unknown: &mut Vec<String>, notes: &mut Vec<String>) -> Keymap {
        let mut set: Vec<(Bind, Cmd)> = vec![];
        let mut named = vec![];
        let mut refused = vec![];
        for (name, keys) in table {
            let Some(&(cmd, _, _)) = ALL.iter().find(|(_, n, _)| n == name) else {
                unknown.push(format!("keys.{name}"));
                continue;
            };
            let mut parsed = keys.is_empty();
            for k in keys {
                match parse(k).filter(|b| !cmd.preview() || !listed(*b)) {
                    Some(b) => {
                        parsed = true;
                        if !set.contains(&(b, cmd)) {
                            set.push((b, cmd));
                        }
                    }
                    None => refused.push(format!("keys.{name} can't use \"{k}\", ignored")),
                }
            }
            if parsed {
                named.push(cmd);
            }
        }
        let clash = |i: usize| set.iter().enumerate().any(|(j, &(b, c))| j != i && c.preview() == set[i].1.preview() && b.overlaps(set[i].0));
        let keep: Vec<bool> = (0..set.len()).map(|i| !clash(i)).collect();
        for (i, &(a, ca)) in set.iter().enumerate() {
            for &(b, cb) in &set[i + 1..] {
                if ca.preview() == cb.preview() && a.overlaps(b) {
                    notes.push(match a == b {
                        true => format!("{} is in both keys.{} and keys.{}, so it does neither", a.name(), ca.name(), cb.name()),
                        false => format!("{} in keys.{} and {} in keys.{} clash, so neither works", a.name(), ca.name(), b.name(), cb.name()),
                    });
                }
            }
        }
        notes.extend(refused);
        let mut map: Vec<(Bind, Cmd)> = Keymap::default().0.into_iter().filter(|(d, c)| !named.contains(c) && !set.iter().any(|(b, x)| x.preview() == c.preview() && b.overlaps(*d))).collect();
        map.extend(set.iter().zip(keep).filter(|(_, k)| *k).map(|(x, _)| *x));
        Keymap(map)
    }

    pub fn get(&self, b: Bind) -> Option<Cmd> {
        self.0.iter().find(|(x, c)| *x == b && !c.preview()).map(|(_, c)| *c)
    }

    pub fn preview(&self, key: Key) -> Option<Cmd> {
        self.0.iter().find(|(x, c)| *x == Bind::One(key) && c.preview()).map(|(_, c)| *c)
    }

    pub fn key(&self, key: Key) -> Option<Cmd> {
        self.get(Bind::One(key))
    }

    pub fn leads(&self, c: char) -> bool {
        self.0.iter().any(|(b, cmd)| !cmd.preview() && matches!(b, Bind::Two(a, _) if *a == c))
    }

    pub fn binds(&self, cmd: Cmd) -> impl Iterator<Item = Bind> + '_ {
        self.0.iter().filter(move |(_, c)| *c == cmd).map(|(b, _)| *b)
    }

    pub fn hint(&self, cmd: Cmd) -> Option<Bind> {
        let binds = || self.binds(cmd);
        binds().find(|b| matches!(b, Bind::One(Key::Char(_)))).or_else(|| binds().find(|b| matches!(b, Bind::One(_)))).or_else(|| binds().next())
    }

    pub fn look(&self, held: Option<char>, key: Key) -> Look {
        if let Some(cmd) = self.two(held, key) {
            return Look::Cmd(cmd);
        }
        match key {
            Key::Char(c) if self.leads(c) => Look::Wait(c),
            _ => self.key(key).map_or(Look::None, Look::Cmd),
        }
    }

    pub fn quits_in(&self, keys: &[Key]) -> bool {
        let mut held = None;
        keys.iter().any(|&k| {
            let look = self.look(held.take(), k);
            if let Look::Wait(c) = look {
                held = Some(c);
            }
            k == Key::Ctrl('c') || look == Look::Cmd(Cmd::Quit)
        })
    }

    pub fn two(&self, held: Option<char>, key: Key) -> Option<Cmd> {
        match (held, key) {
            (Some(p), Key::Char(c)) => self.get(Bind::Two(p, c)),
            _ => None,
        }
    }

    pub fn leads_to(&self, c: char, cmd: Cmd) -> bool {
        self.binds(cmd).any(|b| matches!(b, Bind::Two(a, _) if a == c))
    }

    pub fn names(&self, cmd: Cmd) -> Vec<String> {
        self.binds(cmd).map(Bind::name).collect()
    }

    pub fn row_keys(&self, row: &Row) -> Vec<String> {
        let mut keys = row.cmd.map(|c| self.names(c)).unwrap_or_default();
        keys.extend(row.fixed.iter().map(|k| (*k).to_string()));
        keys
    }
}

pub struct Row {
    pub cmd: Option<Cmd>,
    pub fixed: &'static [&'static str],
    pub what: &'static str,
}

pub struct Section {
    pub name: &'static str,
    pub rows: &'static [Row],
}

const fn cmd(cmd: Cmd, fixed: &'static [&'static str], what: &'static str) -> Row {
    Row { cmd: Some(cmd), fixed, what }
}

const fn row(fixed: &'static [&'static str], what: &'static str) -> Row {
    Row { cmd: None, fixed, what }
}

pub const SECTIONS: &[Section] = &[
    Section {
        name: "Scroll",
        rows: &[
            cmd(Cmd::LineDown, &[], "Down a line"),
            cmd(Cmd::LineUp, &[], "Up a line"),
            cmd(Cmd::HalfDown, &[], "Down half a screen"),
            cmd(Cmd::HalfUp, &[], "Up half a screen"),
            cmd(Cmd::ScreenDown, &[], "Down a screen"),
            cmd(Cmd::ScreenUp, &[], "Up a screen"),
            cmd(Cmd::Top, &[], "To the top"),
            cmd(Cmd::Bottom, &[], "To the bottom"),
            cmd(Cmd::ScrollLeft, &[], "Wide code and tables left"),
            cmd(Cmd::ScrollRight, &[], "Wide code and tables right"),
            cmd(Cmd::Back, &[], "Back to before a jump or the last file"),
            cmd(Cmd::Forward, &[], "Forward again after going back"),
        ],
    },
    Section {
        name: "Mouse",
        rows: &[
            row(&["wheel"], "Scroll 3 lines"),
            row(&["Shift-wheel", "drag its bar"], "Scroll a code block or table sideways"),
            row(&["click a link"], "Open it, or go to a # link's heading"),
            row(&["click a button"], "Copy code, toggle details, zoom diagrams"),
            row(&["drag"], "Select text"),
            row(&["double-click"], "Select a word"),
            row(&[COPY], "Copy the selection"),
            row(&["click a hint"], "Run the key it names in the bottom row"),
        ],
    },
    Section {
        name: "Find in page",
        rows: &[
            cmd(Cmd::Find, &[], "Find text on the page"),
            cmd(Cmd::NextMatch, &["Enter"], "Next match"),
            cmd(Cmd::PrevMatch, &[], "Previous match"),
            row(&["Esc"], "Clear the matches or close the contents"),
            row(&["Ctrl-u"], "In the prompt, clear it"),
            row(&["Ctrl-w"], "In the prompt, delete a word"),
        ],
    },
    Section {
        name: "Contents",
        rows: &[
            cmd(Cmd::ToggleToc, &[], "Show or hide the table of contents"),
            row(&["1-9"], "Jump to section N, again for subsections"),
            cmd(Cmd::NextSection, &[], "Next section"),
            cmd(Cmd::PrevSection, &[], "Previous section"),
            cmd(Cmd::TocDown, &[], "Scroll the list down"),
            cmd(Cmd::TocUp, &[], "Scroll the list up"),
            row(&["wheel", "drag its bar"], "Scroll the list"),
            row(&["click an entry"], "Jump to that section"),
        ],
    },
    Section {
        name: "Other",
        rows: &[
            cmd(Cmd::FilePicker, &[], "Fuzzy file picker for Markdowns in the current repo or directory"),
            cmd(Cmd::Edit, &[], "Edit in $EDITOR (vi if unset) and reload"),
            cmd(Cmd::CopySource, &[], "Copy the entire Markdown source"),
            cmd(Cmd::LinkLabels, &[], "Activate this then type a label to 'click' on a link or button on the page without using your mouse"),
            cmd(Cmd::ToggleWrap, &[], "Wrap long code lines"),
            cmd(Cmd::ToggleGutter, &[], "Show or hide source line numbers"),
            cmd(Cmd::ThemePicker, &[], "Theme picker"),
            cmd(Cmd::Reload, &[], "Reload the page, config and theme files"),
            cmd(Cmd::Help, &[], "Show or hide this list"),
            row(&["Ctrl-z"], "Pause from anywhere, fg to resume"),
            cmd(Cmd::Quit, &["Ctrl-c"], "Quit"),
        ],
    },
];

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{ALL, Bind, Cmd, Keymap, parse};
    use crate::term::Key;

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn linux_names_the_super_key_for_copy() {
        let rows = || super::SECTIONS.iter().flat_map(|s| s.rows);
        assert!(rows().any(|r| r.fixed == ["Super-c"]) && !rows().any(|r| r.fixed.contains(&"Cmd-c")));
    }

    #[test]
    fn the_wheel_line_states_the_wheel_step() {
        let wheel = super::SECTIONS.iter().flat_map(|s| s.rows).find(|r| r.fixed == ["wheel"]).unwrap();
        assert!(wheel.what.contains(&format!("Scroll {} lines", super::super::app::WHEEL)));
    }

    fn build(toml: &[(&str, &[&str])]) -> (Keymap, Vec<String>, Vec<String>) {
        let table: BTreeMap<String, Vec<String>> = toml.iter().map(|(k, v)| ((*k).to_string(), v.iter().map(|s| (*s).to_string()).collect())).collect();
        let (mut unknown, mut notes) = (vec![], vec![]);
        let map = Keymap::build(&table, &mut unknown, &mut notes);
        (map, unknown, notes)
    }

    #[test]
    fn every_default_key_parses_and_names_itself() {
        for (_, _, keys) in ALL {
            for k in *keys {
                assert_eq!(parse(k).map(Bind::name).as_deref(), Some(*k), "{k}");
            }
        }
    }

    #[test]
    fn key_names_are_read_as_help_prints_them() {
        assert_eq!(parse("b"), Some(Bind::One(Key::Char('b'))));
        assert_eq!(parse("B"), Some(Bind::One(Key::Char('B'))));
        assert_eq!(parse("ctrl-B"), Some(Bind::One(Key::Ctrl('b'))));
        for up in ["Up", "up", "↑"] {
            assert_eq!(parse(up), Some(Bind::One(Key::Up)));
        }
        assert_eq!(parse("pgup"), Some(Bind::One(Key::PageUp)));
        assert_eq!(parse("SPACE"), Some(Bind::One(Key::Char(' '))));
        assert_eq!(parse("tab"), Some(Bind::One(Key::Ctrl('i'))));
        assert_eq!(parse("Ctrl-i"), parse("Tab"));
        assert_eq!(parse("Tab").map(Bind::name).as_deref(), Some("Tab"));
        assert_eq!(parse("zz"), Some(Bind::Two('z', 'z')));
    }

    #[test]
    fn fixed_and_unknown_keys_are_refused() {
        for k in ["Ctrl-c", "Ctrl-z", "Ctrl-j", "Ctrl-h", "Ctrl-m", "Ctrl-1", "Enter", "Esc", "1", "a1", "Foo", "abc", "", " "] {
            assert_eq!(parse(k), None, "{k}");
        }
    }

    #[test]
    fn a_configured_tab_wins_over_forward() {
        assert_eq!(Keymap::default().key(Key::Ctrl('i')), Some(Cmd::Forward));
        for tab in ["Tab", "Ctrl-i"] {
            let (map, _, notes) = build(&[("next_section", &[tab])]);
            assert_eq!(map.key(Key::Ctrl('i')), Some(Cmd::NextSection));
            assert_eq!(notes, [""; 0]);
        }
    }

    #[test]
    fn listed_keys_replace_the_defaults() {
        let (map, unknown, notes) = build(&[("screen_up", &["b"])]);
        assert_eq!(map.names(Cmd::ScreenUp), ["b"]);
        assert_eq!(map.key(Key::PageUp), None);
        assert_eq!(map.names(Cmd::ScreenDown), ["Space", "PgDn", "Ctrl-f"]);
        assert!(unknown.is_empty() && notes.is_empty());
    }

    #[test]
    fn a_config_key_is_taken_from_its_default_command() {
        let (map, _, _) = build(&[("toggle_wrap", &["e"])]);
        assert_eq!(map.key(Key::Char('e')), Some(Cmd::ToggleWrap));
        assert!(map.names(Cmd::Edit).is_empty());
    }

    #[test]
    fn an_empty_list_unbinds() {
        let (map, _, _) = build(&[("quit", &[])]);
        assert!(map.names(Cmd::Quit).is_empty());
        assert_eq!(map.key(Key::Char('q')), None);
    }

    #[test]
    fn a_key_in_two_commands_does_neither() {
        let (map, _, notes) = build(&[("back", &["b", "H"]), ("screen_up", &["b"])]);
        assert_eq!(map.key(Key::Char('b')), None);
        assert_eq!(map.names(Cmd::Back), ["H"]);
        assert!(map.names(Cmd::ScreenUp).is_empty());
        assert_eq!(notes, ["b is in both keys.back and keys.screen_up, so it does neither"]);
    }

    #[test]
    fn clashes_are_named_before_refused_keys() {
        let (_, _, notes) = build(&[("back", &["Foo", "b"]), ("screen_up", &["b"])]);
        assert_eq!(notes, ["b is in both keys.back and keys.screen_up, so it does neither", "keys.back can't use \"Foo\", ignored"]);
    }

    #[test]
    fn a_key_takes_the_sequences_it_starts_and_the_key_that_starts_it() {
        let (map, _, _) = build(&[("toggle_wrap", &["g"]), ("bottom", &["ee"])]);
        assert!(map.names(Cmd::Top) == ["Home"] && !map.leads('g'));
        assert!(map.names(Cmd::Edit).is_empty() && map.leads('e'));
        let (_, _, notes) = build(&[("toggle_wrap", &["z"]), ("bottom", &["zz"])]);
        assert_eq!(notes, ["zz in keys.bottom and z in keys.toggle_wrap clash, so neither works"]);
    }

    #[test]
    fn a_key_and_a_sequence_it_starts_in_one_command_clash() {
        let (map, _, notes) = build(&[("top", &["g", "gg", "Home"])]);
        assert_eq!(map.names(Cmd::Top), ["Home"]);
        assert!(!map.leads('g'));
        assert_eq!(notes, ["g in keys.top and gg in keys.top clash, so neither works"]);
    }

    #[test]
    fn typed_ahead_keys_quit_as_the_page_reads_them() {
        let chars = |s: &str| s.chars().map(Key::Char).collect::<Vec<_>>();
        assert!(Keymap::default().quits_in(&chars("jq")));
        assert!(Keymap::default().quits_in(&[Key::Ctrl('c')]));
        let (map, _, _) = build(&[("quit", &[])]);
        assert!(!map.quits_in(&chars("q")) && map.quits_in(&[Key::Ctrl('c')]));
        let (map, _, _) = build(&[("top", &["zx"]), ("quit", &["x"])]);
        assert!(!map.quits_in(&chars("zx")) && map.quits_in(&chars("ax")));
        let (map, _, _) = build(&[("quit", &["qq"])]);
        assert!(!map.quits_in(&chars("q")) && map.quits_in(&chars("qq")));
    }

    #[test]
    fn a_command_whose_keys_all_fail_keeps_its_defaults() {
        let (map, _, notes) = build(&[("quit", &["Esc"])]);
        assert_eq!(map.names(Cmd::Quit), ["q"]);
        assert_eq!(notes, ["keys.quit can't use \"Esc\", ignored"]);
        let (map, _, _) = build(&[("quit", &["Esc", "x"])]);
        assert_eq!(map.names(Cmd::Quit), ["x"]);
    }

    #[test]
    fn the_docs_list_every_command_in_order() {
        let names: Vec<&str> = ALL.iter().map(|(_, n, _)| *n).collect();
        let mdx = include_str!("../../website/content/docs/config.mdx");
        let section = mdx.split("## Key bindings").nth(1).unwrap_or("").split("\n## ").next().unwrap_or("");
        let table: Vec<&str> = section.lines().filter_map(|l| l.strip_prefix("| `")?.split('`').next()).collect();
        assert_eq!(table, names, "config.mdx key table");
        let toml = include_str!("../../config.example.toml");
        let list = toml.split("# Commands:").nth(1).unwrap_or("").split('.').next().unwrap_or("");
        let listed: Vec<&str> = list.split([',', '#', ' ', '\n']).filter(|w| !w.is_empty()).collect();
        assert_eq!(listed, names, "config.example.toml command list");
    }

    #[test]
    fn preview_keys_are_apart_from_the_page_s_and_never_printable() {
        let map = Keymap::default();
        assert_eq!(map.key(Key::Ctrl('e')), Some(Cmd::LineDown));
        assert_eq!(map.preview(Key::Ctrl('e')), Some(Cmd::PreviewLineDown));
        assert_eq!(map.preview(Key::Ctrl('b')), Some(Cmd::PreviewScreenUp));
        assert_eq!((map.key(Key::Ctrl('f')), map.preview(Key::Ctrl('f'))), (Some(Cmd::ScreenDown), Some(Cmd::PreviewScreenDown)));
        assert_eq!(map.preview(Key::Char('j')), None);
        let (map, _, notes) = build(&[("preview_line_down", &["Down", "j", "jj"]), ("line_down", &["Down"])]);
        assert_eq!(map.names(Cmd::PreviewLineDown), ["↓"]);
        assert_eq!(map.key(Key::Down), Some(Cmd::LineDown));
        assert_eq!(map.preview(Key::Ctrl('e')), None);
        assert_eq!(notes, ["keys.preview_line_down can't use \"j\", ignored", "keys.preview_line_down can't use \"jj\", ignored"]);
        let (map, _, notes) = build(&[("preview_screen_down", &["Ctrl-t", "Ctrl-g", "Ctrl-u", "Ctrl-w", "Backspace", "PgDn"])]);
        assert_eq!(map.names(Cmd::PreviewScreenDown), ["PgDn"]);
        assert_eq!(notes.len(), 5, "{notes:?}");
        let (map, _, notes) = build(&[("preview_line_up", &["Ctrl-e"])]);
        assert!(notes.is_empty() && map.preview(Key::Ctrl('e')) == Some(Cmd::PreviewLineUp) && map.preview(Key::Ctrl('y')).is_none());
        assert_eq!(map.key(Key::Ctrl('e')), Some(Cmd::LineDown), "the page keeps its own Ctrl-e");
        let (map, _, notes) = build(&[("preview_line_down", &["Ctrl-i"])]);
        assert!(notes.is_empty() && map.preview(Key::Ctrl('i')) == Some(Cmd::PreviewLineDown));
        assert_eq!(map.key(Key::Ctrl('i')), Some(Cmd::Forward), "the page keeps Tab");
    }

    #[test]
    fn unknown_commands_and_keys_are_reported() {
        let (map, unknown, notes) = build(&[("nope", &["b"]), ("back", &["Foo", "H"])]);
        assert_eq!(unknown, ["keys.nope"]);
        assert_eq!(notes, ["keys.back can't use \"Foo\", ignored"]);
        assert_eq!(map.names(Cmd::Back), ["H"]);
    }

    #[test]
    fn hints_name_a_character_key_first_then_any_key_then_a_sequence() {
        let map = Keymap::default();
        assert_eq!(map.hint(Cmd::LineDown), Some(Bind::One(Key::Char('j'))));
        assert_eq!(map.hint(Cmd::FilePicker), Some(Bind::One(Key::Ctrl('p'))));
        assert_eq!(map.hint(Cmd::Top), Some(Bind::One(Key::Home)));
        let (map, _, _) = build(&[("find", &["ss"])]);
        assert_eq!(map.hint(Cmd::Find), Some(Bind::Two('s', 's')));
    }
}
