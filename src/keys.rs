//! Keyboard shortcuts the user changed. The bundled mpv/portable_config/input.conf is never
//! written. The user's lines live in data/input.conf, in mpv's own format, and count after the
//! bundled ones: a key bound there wins, and "KEY ignore" takes a bundled key away.

use std::path::{Path, PathBuf};

const BUNDLED: &str = include_str!("../assets/portable_config/input.conf");
pub const PROFILES: &[&str] = &["PotPlayer", "mpv default"];

/// One line of the bundled file.
#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    /// None: a menu entry without a key ("#" in the key column).
    pub key: Option<String>,
    pub cmd: String,
    /// Text after "#!": the entry in the on-video menu.
    pub menu: Option<String>,
    /// Heading the line stands under ("# playback").
    pub group: String,
}

/// One row of the editor: a command with every key that runs it.
#[derive(Clone, Debug, PartialEq)]
pub struct Action {
    pub cmd: String,
    pub label: String,
    pub group: String,
    /// Key and whether it comes from the user's file.
    pub keys: Vec<(String, bool)>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Keys {
    pub bundled: Vec<Line>,
    /// The user's lines in file order: key, command.
    pub user: Vec<(String, String)>,
}

/// One spelling per key: modifiers in a fixed order, names of special keys in capitals.
pub fn norm(key: &str) -> String {
    let key = key.trim();
    let (mods, base) = match key.char_indices().rev().skip(1).find(|(_, c)| *c == '+') {
        Some((i, _)) => (&key[..i], &key[i + 1..]),
        None => ("", key),
    };
    let has = |m: &str| mods.split('+').any(|x| x.eq_ignore_ascii_case(m));
    let mut out = String::new();
    for m in ["Ctrl", "Alt", "Shift", "Meta"] {
        if has(m) {
            out += m;
            out.push('+');
        }
    }
    out + &if base.chars().count() > 1 { base.to_uppercase() } else { base.to_string() }
}

/// "KEY command #! menu" -> the three parts. None for blank lines and plain comments.
fn split_line(line: &str) -> Option<(Option<String>, String, Option<String>)> {
    let line = line.trim();
    let (key, rest) = line.split_once(char::is_whitespace)?;
    // a menu entry has its command in the command column; a comment that mentions "#!" has not
    if key == "#" && !(rest.contains("#!") && rest.starts_with(char::is_whitespace)) || key.starts_with('#') && key != "#" {
        return None;
    }
    let (cmd, menu) = match rest.split_once("#!") {
        Some((c, m)) => (c.trim(), Some(m.trim().to_string())),
        None => (rest.trim(), None),
    };
    (!cmd.is_empty()).then(|| ((key != "#").then(|| norm(key)), cmd.to_string(), menu))
}

pub fn parse_bundled(text: &str) -> Vec<Line> {
    let mut group = String::new();
    let mut out = Vec::new();
    for line in text.lines() {
        match split_line(line) {
            Some((key, cmd, menu)) => out.push(Line { key, cmd, menu, group: group.clone() }),
            None => {
                // a short comment line is a heading; the three lines at the top of the file are not
                let t = line.trim().trim_start_matches('#').trim();
                if line.trim_start().starts_with("# ") && !t.is_empty() && t.len() <= 40 && !t.contains('.') && !out.is_empty() {
                    let mut c = t.chars();
                    group = c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default();
                }
            }
        }
    }
    out
}

pub fn parse_user(text: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for line in text.lines() {
        if let Some((Some(key), cmd, _)) = split_line(line) {
            out.retain(|(k, _)| *k != key);
            out.push((key, cmd));
        }
    }
    out
}

/// A command as a short label when the menu has no text for it. Commands the app has no words
/// for show as mpv writes them.
fn plain(cmd: &str) -> String {
    let first = cmd.split(';').next().unwrap_or(cmd).trim();
    let first = first.trim_start_matches("no-osd ").trim_start_matches("script-message tqp ").trim_start_matches("script-binding ");
    let w: Vec<&str> = first.split_whitespace().collect();
    let num = |t: &str| t.parse::<f64>().ok();
    let amount = |v: f64| format!("{}", (v.abs() * 100.0).round() / 100.0);
    // what a property is called, its unit, and the words for less and more
    fn named(prop: &str) -> Option<(&str, &'static str, &'static str, &'static str)> {
        Some(match prop {
            "volume" => ("Volume", "", "down", "up"),
            "speed" => ("Speed", "", "down", "up"),
            "audio-delay" => ("Audio", " s", "earlier", "later"),
            "sub-delay" => ("Subtitles", " s", "earlier", "later"),
            "sub-pos" => ("Subtitles", "", "up", "down"),
            "sub-scale" => ("Subtitle size", "", "down", "up"),
            "chapter" => ("Chapter", "", "back", "forward"),
            "hue" | "gamma" | "brightness" | "contrast" | "saturation" => (prop, "", "down", "up"),
            "video-zoom" => ("Zoom", "", "out", "in"),
            "video-pan-x" => ("Picture", "", "left", "right"),
            "video-pan-y" => ("Picture", "", "up", "down"),
            "video-scale-x" => ("Picture width", "", "down", "up"),
            "video-scale-y" => ("Picture height", "", "down", "up"),
            "panscan" => ("Crop to fill", "", "less", "more"),
            _ => return None,
        })
    }
    let cap = |t: &str| {
        let mut c = t.chars();
        c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
    };
    match w.as_slice() {
        ["seek", n] | ["seek", n, "exact"] if num(n).is_some() => {
            let v = num(n).unwrap();
            format!("Seek {} s {}", amount(v), if v < 0.0 { "back" } else { "forward" })
        }
        ["seek", n, "absolute-percent"] => format!("Go to {n} % of the episode"),
        ["sub-seek", n] if num(n).is_some() => format!("Go to the {} subtitle line", if num(n).unwrap() < 0.0 { "previous" } else { "next" }),
        ["add", "chapter", n] if num(n).is_some() => format!("{} chapter", if num(n).unwrap() < 0.0 { "Previous" } else { "Next" }),
        ["add", prop, n] | ["colour", prop, n] if num(n).is_some() && named(prop).is_some() => {
            let (name, unit, less, more) = named(prop).unwrap();
            let v = num(n).unwrap();
            format!("{} {} by {}{unit}", cap(name), if v < 0.0 { less } else { more }, amount(v))
        }
        ["colour", "reset"] => "Colour back to normal".into(),
        ["set", "speed", "1" | "1.0"] => "Normal speed".into(),
        ["set", "audio-delay", "0"] => "Audio delay back to 0".into(),
        ["set", "sub-pos", "100"] => "Subtitles back to their place".into(),
        ["set", "ab-loop-a", "no"] if cmd.contains("ab-loop-b no") => "Loop: remove both points".into(),
        ["set", "ab-loop-a", "no"] => "Loop: remove the start point".into(),
        ["set", "ab-loop-b", "no"] => "Loop: remove the end point".into(),
        ["set", "ab-loop-a", _] => "Loop: start point here".into(),
        ["set", "ab-loop-b", _] => "Loop: end point here".into(),
        ["ab-loop"] => "Loop: set start, end, then remove".into(),
        ["cycle", "pause"] => "Play / Pause".into(),
        ["cycle", "audio"] => "Next audio track".into(),
        ["cycle", "sub"] => "Next subtitle track".into(),
        ["cycle", "sub", "down"] => "Previous subtitle track".into(),
        ["cycle", "sub-visibility"] => "Show or hide subtitles".into(),
        ["cycle", "mute"] => "Mute".into(),
        ["cycle", "deinterlace"] => "Deinterlace on or off".into(),
        ["frame-step"] => "One frame forward".into(),
        ["frame-back-step"] => "One frame back".into(),
        ["screenshot", ..] => "Save the frame as a picture".into(),
        ["show-progress"] => "Show the position".into(),
        ["stats/display-stats"] => "Show playback figures for a moment".into(),
        ["stats/display-stats-toggle"] => "Show or hide playback figures".into(),
        ["uosc/menu"] => "Open the menu on the video".into(),
        ["exit-fullscreen"] => "Leave fullscreen".into(),
        ["toggle-fullscreen"] => "Fullscreen on or off".into(),
        ["next"] => "Next episode".into(),
        ["prev"] => "Previous episode".into(),
        ["stop"] => "Stop".into(),
        ["on-top"] => "Keep the window on top".into(),
        ["mini"] => "Picture-in-picture on or off".into(),
        ["sleep", "extend"] => "Sleep timer: add time".into(),
        _ => first.to_string(),
    }
}

impl Keys {
    pub fn user_file(data: &Path) -> PathBuf {
        data.join("input.conf")
    }

    /// Reads the bundled file next to mpv (the copy inside the exe when it is missing) and the user's file.
    pub fn load(resources: &Path, data: &Path) -> Keys {
        let bundled = std::fs::read_to_string(resources.join("mpv").join("portable_config").join("input.conf")).unwrap_or_else(|_| BUNDLED.to_string());
        Keys { bundled: parse_bundled(&bundled), user: parse_user(&std::fs::read_to_string(Keys::user_file(data)).unwrap_or_default()) }
    }

    /// The command a key runs now. "ignore" counts as no command.
    pub fn command(&self, key: &str) -> Option<&str> {
        let key = norm(key);
        let cmd = match self.user.iter().find(|(k, _)| *k == key) {
            Some((_, c)) => c.as_str(),
            None => self.bundled.iter().find(|l| l.key.as_deref() == Some(key.as_str()))?.cmd.as_str(),
        };
        (cmd != "ignore").then_some(cmd)
    }

    /// The app's own command behind a key: "toggle-options" for "script-message tqp toggle-options".
    pub fn app_command(&self, key: &str) -> Option<&str> {
        self.command(key)?.strip_prefix("script-message tqp ")
    }

    fn label(&self, cmd: &str) -> String {
        // "More > " only places an entry in the right-click menu: the shortcut list leaves it out
        self.bundled
            .iter()
            .find(|l| l.cmd == cmd && l.menu.is_some())
            .and_then(|l| l.menu.as_deref().map(|m| m.strip_prefix("More > ").unwrap_or(m).to_string()))
            .unwrap_or_else(|| plain(cmd))
    }

    /// Every command with its keys: the bundled ones in file order, then commands only the user's file has.
    pub fn actions(&self) -> Vec<Action> {
        let mut out: Vec<Action> = Vec::new();
        for l in self.bundled.iter().filter(|l| l.cmd != "ignore") {
            if !out.iter().any(|a| a.cmd == l.cmd) {
                out.push(Action { cmd: l.cmd.clone(), label: self.label(&l.cmd), group: l.group.clone(), keys: Vec::new() });
            }
            if let Some(k) = l.key.as_ref().filter(|k| !self.user.iter().any(|(u, _)| u == *k)) {
                out.iter_mut().find(|a| a.cmd == l.cmd).unwrap().keys.push((k.clone(), false));
            }
        }
        for (k, cmd) in self.user.iter().filter(|(_, c)| c != "ignore") {
            if !out.iter().any(|a| a.cmd == *cmd) {
                out.push(Action { cmd: cmd.clone(), label: plain(cmd), group: "Added".into(), keys: Vec::new() });
            }
            out.iter_mut().find(|a| a.cmd == *cmd).unwrap().keys.push((k.clone(), true));
        }
        out
    }

    /// Label of the command a key runs now, when it is another command than `cmd`: the conflict to warn about.
    pub fn taken_by(&self, key: &str, cmd: &str) -> Option<String> {
        self.command(key).filter(|c| *c != cmd).map(|c| self.label(c))
    }

    /// Gives `key` to `cmd`. Whatever the key ran before loses it.
    pub fn bind(&mut self, key: &str, cmd: &str) {
        let key = norm(key);
        self.user.retain(|(k, _)| *k != key);
        // the bundled file already says so: no line needed
        if self.bundled.iter().find(|l| l.key.as_deref() == Some(key.as_str())).is_none_or(|l| l.cmd != cmd) {
            self.user.push((key, cmd.to_string()));
        }
    }

    /// Takes `key` away from its command.
    pub fn unbind(&mut self, key: &str) {
        let key = norm(key);
        self.user.retain(|(k, _)| *k != key);
        if self.bundled.iter().any(|l| l.key.as_deref() == Some(key.as_str()) && l.cmd != "ignore") {
            self.user.push((key, "ignore".into()));
        }
    }

    /// The user's file as text. Empty when nothing was changed.
    pub fn user_text(&self) -> String {
        if self.user.is_empty() {
            return String::new();
        }
        let mut out = String::from("# Keys changed in Options > Keyboard shortcuts. mpv input.conf format.\n# These lines count after mpv/portable_config/input.conf. \"KEY ignore\" takes a key away.\n");
        for (k, c) in &self.user {
            out += &format!("{k} {c}\n");
        }
        out
    }

    /// The file mpv reads when the user changed keys: the bundled lines, then the user's lines.
    /// Menu entries carry the key that runs them now, so the on-video menu shows the right key.
    pub fn merged_text(&self) -> String {
        let mut out = String::from("# Written by the app at each start of playback from mpv/portable_config/input.conf and data/input.conf.\n# Changes made here are lost. Edit data/input.conf.\n");
        let mut used: Vec<&str> = Vec::new();
        for l in &self.bundled {
            let overridden = l.key.as_ref().is_some_and(|k| self.user.iter().any(|(u, _)| u == k));
            let key = match &l.key {
                Some(k) if !overridden => Some(k.as_str()),
                // a key of the user's for the same command, shown once
                _ => self.user.iter().find(|(k, c)| *c == l.cmd && !used.contains(&k.as_str())).map(|(k, _)| k.as_str()).filter(|_| l.menu.is_some()),
            };
            if let Some(k) = key.filter(|_| l.key.is_none() || overridden) {
                used.push(k);
            }
            match (key, &l.menu) {
                (Some(k), Some(m)) => out += &format!("{k} {} #! {m}\n", l.cmd),
                (Some(k), None) => out += &format!("{k} {}\n", l.cmd),
                (None, Some(m)) => out += &format!("# {} #! {m}\n", l.cmd),
                (None, None) => {}
            }
        }
        out += "# from data/input.conf\n";
        for (k, c) in &self.user {
            out += &format!("{k} {c}\n");
        }
        out
    }

    /// Writes data/input.conf, or removes it when nothing is changed.
    pub fn save(&self, data: &Path) -> std::io::Result<()> {
        let file = Keys::user_file(data);
        if self.user.is_empty() {
            return match std::fs::remove_file(&file) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            };
        }
        std::fs::write(file, self.user_text())
    }

    /// The lines of a profile. "PotPlayer" is the bundled layout, so it has none.
    pub fn profile(name: &str) -> Vec<(String, String)> {
        if name != "mpv default" {
            return Vec::new();
        }
        MPV_DEFAULT.iter().map(|(k, c)| (norm(k), c.to_string())).collect()
    }
}

/// mpv's own keys for the things it has, with the app's commands where the app does the work.
const MPV_DEFAULT: &[(&str, &str)] = &[
    ("p", "cycle pause; script-binding uosc/flash-pause-indicator"),
    ("q", "script-message tqp stop"),
    ("f", "script-message tqp toggle-fullscreen"),
    ("ENTER", "script-message tqp next"),
    (">", "script-message tqp next"),
    ("<", "script-message tqp prev"),
    ("UP", "seek 60"),
    ("DOWN", "seek -60"),
    ("Shift+LEFT", "seek -1 exact"),
    ("Shift+RIGHT", "seek 1 exact"),
    ("PGUP", "add chapter 1"),
    ("PGDWN", "add chapter -1"),
    ("Shift+PGUP", "seek 600"),
    ("Shift+PGDWN", "seek -600"),
    ("[", "multiply speed 1/1.1"),
    ("]", "multiply speed 1.1"),
    ("{", "multiply speed 0.5"),
    ("}", "multiply speed 2.0"),
    ("BS", "set speed 1.0"),
    (".", "frame-step"),
    (",", "frame-back-step"),
    ("9", "no-osd add volume -2; script-binding uosc/flash-volume"),
    ("0", "no-osd add volume 2; script-binding uosc/flash-volume"),
    ("/", "no-osd add volume -2; script-binding uosc/flash-volume"),
    ("*", "no-osd add volume 2; script-binding uosc/flash-volume"),
    ("1", "script-message tqp colour contrast -1"),
    ("2", "script-message tqp colour contrast 1"),
    ("3", "script-message tqp colour brightness -1"),
    ("4", "script-message tqp colour brightness 1"),
    ("5", "add gamma -1"),
    ("6", "add gamma 1"),
    ("7", "script-message tqp colour saturation -1"),
    ("8", "script-message tqp colour saturation 1"),
    ("z", "add sub-delay -0.1"),
    ("Z", "add sub-delay 0.1"),
    ("x", "add sub-delay 0.1"),
    ("Ctrl++", "add audio-delay 0.1"),
    ("Ctrl+-", "add audio-delay -0.1"),
    ("r", "add sub-pos -1"),
    ("R", "add sub-pos 1"),
    ("t", "add sub-pos 1"),
    ("j", "cycle sub"),
    ("J", "cycle sub down"),
    ("SHARP", "cycle audio"),
    ("T", "script-message tqp on-top"),
    ("S", "screenshot video"),
    ("Ctrl+s", "screenshot window"),
    ("l", "ab-loop"),
    ("L", "cycle-values loop-file inf no"),
    ("d", "cycle deinterlace"),
    ("A", "cycle-values video-aspect-override \"16:9\" \"4:3\" \"2.35:1\" \"no\""),
    ("o", "show-progress"),
    ("i", "script-binding stats/display-stats"),
    ("I", "script-binding stats/display-stats-toggle"),
    ("w", "add panscan -0.1"),
    ("W", "add panscan 0.1"),
    ("e", "add panscan 0.1"),
    ("Alt+LEFT", "add video-pan-x 0.1"),
    ("Alt+RIGHT", "add video-pan-x -0.1"),
    ("Alt+UP", "add video-pan-y 0.1"),
    ("Alt+DOWN", "add video-pan-y -0.1"),
    ("Alt++", "add video-zoom 0.1"),
    ("Alt+-", "add video-zoom -0.1"),
    ("Alt+BS", "set video-zoom 0; set video-pan-x 0; set video-pan-y 0"),
];

#[cfg(test)]
mod tests {
    use super::*;

    fn keys() -> Keys {
        Keys { bundled: parse_bundled(BUNDLED), user: Vec::new() }
    }

    #[test]
    fn key_names_have_one_spelling() {
        assert_eq!(norm("alt+ctrl+left"), "Ctrl+Alt+LEFT");
        assert_eq!(norm("Ctrl++"), "Ctrl++");
        assert_eq!(norm("+"), "+");
        assert_eq!((norm("a"), norm("A"), norm("pgdwn"), norm("Shift+F5")), ("a".into(), "A".into(), "PGDWN".into(), "Shift+F5".into()));
    }

    #[test]
    fn bundled_file_is_read() {
        let k = keys();
        assert_eq!(k.command("SPACE"), Some("cycle pause; script-binding uosc/flash-pause-indicator"));
        assert_eq!(k.command("Q"), None); // "Q ignore"
        assert_eq!(k.app_command("F5"), Some("toggle-options"));
        assert_eq!(k.app_command("F11"), Some("toggle-fullscreen"));
        let a = k.actions();
        let next = a.iter().find(|a| a.cmd == "script-message tqp next").unwrap();
        assert_eq!(next.label, "Next episode (this one counts as watched)");
        assert_eq!(next.keys.iter().map(|k| k.0.as_str()).collect::<Vec<_>>(), ["PGDWN", "n", "MBTN_FORWARD"]);
        assert_eq!(next.group, "Playback");
        assert!(a.iter().any(|a| a.group == "Subtitles") && a.iter().all(|a| a.cmd != "ignore"));
        // a menu entry without a key is an action without keys
        assert!(a.iter().any(|a| a.cmd == "script-message tqp fps" && a.keys.is_empty()));
    }

    #[test]
    fn rebind_conflict_unbind_reset() {
        let mut k = keys();
        // F7 is free; F4 runs Stop
        assert_eq!(k.taken_by("F7", "script-message tqp next"), None);
        assert_eq!(k.taken_by("F4", "script-message tqp next").as_deref(), Some("Stop (the episode stays in the playlist)"));
        assert_eq!(k.taken_by("PGDWN", "script-message tqp next"), None); // its own key
        k.bind("F4", "script-message tqp next");
        assert_eq!(k.app_command("F4"), Some("next"));
        let stop = |k: &Keys| k.actions().into_iter().find(|a| a.cmd == "script-message tqp stop").unwrap().keys;
        assert!(stop(&k).is_empty());
        // taking a bundled key away needs an "ignore" line; giving it back needs none
        k.unbind("PGDWN");
        assert_eq!(k.command("PGDWN"), None);
        assert!(k.user.contains(&("PGDWN".to_string(), "ignore".to_string())));
        k.bind("PGDWN", "script-message tqp next");
        assert_eq!(k.user, vec![("F4".to_string(), "script-message tqp next".to_string())]);
        // the file round-trips
        assert_eq!(parse_user(&k.user_text()), k.user);
        // the merged file: bundled F4 line is a menu entry without a key, the user's line comes last
        let merged = k.merged_text();
        assert!(merged.contains("# script-message tqp stop #! More > Stop (the episode stays in the playlist)\n"));
        assert!(merged.trim_end().ends_with("F4 script-message tqp next"));
        assert!(!merged.lines().any(|l| l.starts_with("F4 script-message tqp stop")));
        // a user key for a menu entry that had none shows in the menu
        k.bind("F9", "script-message tqp fps");
        assert!(k.merged_text().contains("F9 script-message tqp fps #! More > Stats > FPS counter\n"));
        // a user key on a bundled key: unbinding removes the user's line and the bundled one returns
        k.user.clear();
        k.bind("F4", "seek 10");
        k.user.retain(|(key, _)| key != "F4");
        assert_eq!(k.app_command("F4"), Some("stop"));
        assert_eq!(k.user_text(), "");
    }

    #[test]
    fn profiles() {
        assert!(Keys::profile("PotPlayer").is_empty());
        let p = Keys::profile("mpv default");
        let mut seen = std::collections::HashSet::new();
        for (key, cmd) in &p {
            assert!(seen.insert(key.clone()), "key twice: {key}");
            assert!(!cmd.is_empty() && !key.contains(' '));
        }
        let mut k = keys();
        k.user = p;
        assert_eq!(k.app_command("f"), Some("toggle-fullscreen"));
        assert_eq!(k.command("UP"), Some("seek 60"));
        assert_eq!((plain("seek -5"), plain("no-osd add volume 5; script-binding uosc/flash-volume")), ("Seek 5 s back".to_string(), "Volume up by 5".to_string()));
        assert_eq!((plain("script-message tqp colour contrast -1"), plain("add sub-delay 0.1"), plain("vf toggle hflip")), ("Contrast down by 1".to_string(), "Subtitles later by 0.1 s".to_string(), "vf toggle hflip".to_string()));
        // every action of the app that had a key is still listed
        assert!(k.actions().iter().any(|a| a.cmd == "seek 60" && a.label == "Seek 60 s forward" && a.group == "Added"));
        assert_eq!(parse_user(&k.user_text()), k.user);
    }
}
