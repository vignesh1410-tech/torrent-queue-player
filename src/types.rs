//! Types shared by the UI (main.rs) and the backend (backend.rs).
use serde::{Deserialize, Serialize};

/// (source id, file index inside that torrent)
pub type EpId = (usize, usize);

pub const SHADER_PRESETS: &[&str] = &["auto", "off", "fast", "balanced", "quality", "ultra", "soft", "denoise", "detail", "rtx", "fsr", "nis", "custom"];

/// Stages of a custom enhancement stack: (value, name shown).
pub const STACK_CLEAN: &[(&str, &str)] = &[("none", "None"), ("restore-soft", "Restore, soft"), ("restore", "Restore"), ("denoise", "Denoise")];
pub const STACK_UPSCALE: &[(&str, &str)] = &[
    ("none", "None (scaler only)"),
    ("a4k-s", "Anime4K 2x, small"),
    ("a4k-m", "Anime4K 2x, medium"),
    ("a4k-l", "Anime4K 2x, large"),
    ("fsrcnnx8", "FSRCNNX 2x, 8 layers"),
    ("fsrcnnx16", "FSRCNNX 2x, 16 layers"),
    ("fsr", "FSR"),
    ("nis", "NIS"),
    ("rtx", "RTX Video"),
];
pub const STACK_SHARPEN: &[(&str, &str)] = &[("none", "None"), ("adaptive", "Adaptive sharpen")];

/// A custom enhancement: one clean-up stage, one upscaler, one sharpener, always in that order.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Stack {
    pub clean: String,
    pub upscale: String,
    pub sharpen: String,
    /// Strength of the adaptive sharpener (0.5 is the bundled value).
    pub strength: f64,
}

impl Default for Stack {
    fn default() -> Self {
        Self { clean: "none".into(), upscale: "none".into(), sharpen: "none".into(), strength: 0.5 }
    }
}

/// A stack the user saved under a name.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MyStack {
    pub name: String,
    pub stack: Stack,
}

impl Stack {
    fn new(clean: &str, upscale: &str, sharpen: &str) -> Self {
        Self { clean: clean.into(), upscale: upscale.into(), sharpen: sharpen.into(), strength: 0.5 }
    }

    /// Unknown values become "none". RTX Video runs as a video filter before any shader, so it
    /// takes no clean-up stage; without a usable RTX adapter it falls back to the scaler.
    pub fn normalised(mut self, rtx_ok: bool) -> Self {
        let known = |list: &[(&str, &str)], v: &str| list.iter().any(|o| o.0 == v);
        if !known(STACK_CLEAN, &self.clean) {
            self.clean = "none".into();
        }
        if !known(STACK_UPSCALE, &self.upscale) {
            self.upscale = "none".into();
        }
        if !known(STACK_SHARPEN, &self.sharpen) {
            self.sharpen = "none".into();
        }
        if self.upscale == "rtx" {
            if rtx_ok {
                self.clean = "none".into();
            } else {
                self.upscale = "none".into();
            }
        }
        self.strength = ((if self.strength.is_finite() { self.strength } else { 0.5 }).clamp(0.1, 1.5) * 100.0).round() / 100.0;
        self
    }

    /// The stack as one word, used where a preset name is used: "custom:restore:fsr:adaptive:0.50".
    pub fn key(&self) -> String {
        format!("custom:{}:{}:{}:{:.2}", self.clean, self.upscale, self.sharpen, self.strength)
    }

    pub fn from_key(key: &str) -> Option<Self> {
        let mut p = key.strip_prefix("custom:")?.split(':');
        Some(Self { clean: p.next()?.into(), upscale: p.next()?.into(), sharpen: p.next()?.into(), strength: p.next()?.parse().ok()? })
    }

    /// Shader files in the order they run. Anime4K stages get its highlight clamp first.
    pub fn files(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if self.clean != "none" || self.upscale.starts_with("a4k-") {
            out.push("Anime4K_Clamp_Highlights");
        }
        match self.clean.as_str() {
            "restore-soft" => out.push("Anime4K_Restore_CNN_Soft_M"),
            "restore" => out.push("Anime4K_Restore_CNN_M"),
            "denoise" => out.push("Anime4K_Denoise_Bilateral_Mode"),
            _ => {}
        }
        match self.upscale.as_str() {
            "a4k-s" => out.push("Anime4K_Upscale_CNN_x2_S"),
            "a4k-m" => out.push("Anime4K_Upscale_CNN_x2_M"),
            "a4k-l" => out.push("Anime4K_Upscale_CNN_x2_L"),
            "fsrcnnx8" => out.push("FSRCNNX_x2_8-0-4-1"),
            "fsrcnnx16" => out.push("FSRCNNX_x2_16-0-4-1"),
            "fsr" => out.push("FSR"),
            "nis" => out.push("NVScaler"),
            _ => {} // "rtx" is a video filter, not a shader
        }
        if self.sharpen == "adaptive" {
            out.push("adaptive-sharpen");
        }
        out
    }

    /// Rough GPU load, by the size of the networks in the stack.
    pub fn load(&self) -> &'static str {
        let clean = if self.clean == "none" { 0 } else { 1 };
        let up = match self.upscale.as_str() {
            "a4k-s" | "fsrcnnx8" => 1,
            "a4k-m" | "fsrcnnx16" => 2,
            "a4k-l" => 3,
            _ => 0,
        };
        let sharp = if self.sharpen == "none" { 0 } else { 1 };
        match clean + up + sharp {
            0 | 1 => "light",
            2 | 3 => "medium",
            _ => "heavy",
        }
    }

    /// The stages nearest to a preset, so the dropdowns can show what the preset is made of.
    pub fn of_preset(preset: &str) -> Self {
        match preset {
            "fast" => Self::new("restore", "a4k-s", "none"),
            "balanced" => Self::new("restore", "a4k-m", "none"),
            "quality" | "ultra" => Self::new("restore", "a4k-l", "none"),
            "soft" => Self::new("restore-soft", "a4k-m", "none"),
            "denoise" => Self::new("denoise", "a4k-m", "none"),
            "detail" => Self::new("none", "fsrcnnx16", "adaptive"),
            "detail8" => Self::new("none", "fsrcnnx8", "adaptive"),
            "fsr" => Self::new("none", "fsr", "none"),
            "nis" => Self::new("none", "nis", "none"),
            "rtx" => Self::new("none", "rtx", "none"),
            _ => Self::default(),
        }
    }
}
pub const ON_START: &[&str] = &["continue paused", "continue playing", "do nothing"];
pub const HWDECS: &[&str] = &["auto-safe", "nvdec", "d3d11va", "no"];

/// A track the user chose by hand; it is looked for again in every following video.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TrackPick {
    pub lang: String,
    pub title: String,
    /// Position among the tracks of its kind, from 0.
    pub ordinal: usize,
}

/// mpv language codes for a language name ("English") or a list of codes ("jpn,ja").
pub fn lang_codes(text: &str) -> Vec<String> {
    let t = text.trim().to_lowercase();
    let known: &[&str] = match t.as_str() {
        "english" | "eng" | "en" => &["eng", "en", "english"],
        "japanese" | "jpn" | "ja" => &["jpn", "ja", "japanese"],
        "spanish" | "spa" | "es" => &["spa", "es", "spanish"],
        "french" | "fra" | "fre" | "fr" => &["fra", "fre", "fr", "french"],
        "german" | "deu" | "ger" | "de" => &["deu", "ger", "de", "german"],
        "hindi" | "hin" | "hi" => &["hin", "hi", "hindi"],
        "tamil" | "tam" | "ta" => &["tam", "ta", "tamil"],
        "korean" | "kor" | "ko" => &["kor", "ko", "korean"],
        "chinese" | "zho" | "chi" | "zh" => &["zho", "chi", "zh", "chinese"],
        _ => &[],
    };
    if known.is_empty() {
        t.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect()
    } else {
        known.iter().map(|x| x.to_string()).collect()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Episodes downloaded ahead of the current one.
    pub prefetch: usize,
    pub autoplay: bool,
    pub autodelete: bool,
    /// Quitting mpv past this percentage counts as watched.
    pub watched_percent: f64,
    pub fullscreen: bool,
    pub shader: String,
    /// Stages used while `shader` is "custom".
    pub stack: Stack,
    /// Up to 3 stacks saved under a name.
    pub my_stacks: Vec<MyStack>,
    pub scale: String,
    pub deband: bool,
    pub interpolation: bool,
    pub hwdec: String,
    /// Render on the NVIDIA adapter when the machine has one (hybrid laptops default to the iGPU).
    /// Adapter mpv renders on: "auto", or part of an adapter name (hybrid laptops default to the iGPU).
    pub gpu: String,
    /// -100..=100
    pub brightness: i32,
    pub contrast: i32,
    pub saturation: i32,
    pub gamma: i32,
    /// Unsharp mask strength, 0.0..=2.0 (0 = off).
    pub sharpen: f64,
    /// Deband strength, 0..=100 (mpv deband-threshold).
    pub deband_threshold: i32,
    /// Grain added after debanding, 0..=100 (mpv deband-grain).
    pub deband_grain: i32,
    /// Anti-ringing for the scaler, 0.0..=1.0.
    pub antiring: f64,
    /// 0..=130
    pub volume: f64,
    pub mute: bool,
    /// Seconds; positive delays the sound.
    pub audio_delay: f64,
    /// Even out loud and quiet parts.
    pub normalise: bool,
    /// Compress dynamics so quiet scenes are audible at low volume.
    pub night_mode: bool,
    /// Lift the speech band.
    pub voice_boost: bool,
    /// dB, -12..=12.
    pub bass: i32,
    pub treble: i32,
    pub sub_visible: bool,
    pub sub_delay: f64,
    pub sub_scale: f64,
    /// 0 = top, 100 = bottom.
    pub sub_pos: i32,
    /// 0.25..=3.0
    pub speed: f64,
    /// Applies to torrents added after the change.
    pub download_dir: String,
    /// Side panels expanded (otherwise a thin rail).
    /// Small FPS / dropped-frame readout on the video.
    pub show_fps: bool,
    pub left_open: bool,
    pub right_open: bool,
    /// Speed limits in KB/s, 0 = unlimited.
    pub down_limit_kbps: u32,
    pub up_limit_kbps: u32,
    /// Show the file chooser when a torrent is added.
    pub ask_files: bool,
    /// Preferred audio language: a name ("English") or mpv codes ("jpn,ja").
    pub audio_lang: String,
    pub sub_lang: String,
    /// Audio track chosen by hand in a video; used for the following videos until reset.
    pub audio_pick: Option<TrackPick>,
    pub sub_pick: Option<TrackPick>,
    /// What happens at app start with the episode that was open at last exit (one of ON_START).
    pub on_start: String,
    /// Keep the playback speed between runs (otherwise each run starts at 1.0).
    pub remember_speed: bool,
    /// Window position and size at last exit: x, y, width, height in points.
    pub window: Option<[f32; 4]>,
    /// Options sections folded by the user (titles).
    pub collapsed: Vec<String>,
    /// Upload pieces to other peers.
    pub upload: bool,
    /// Watched episodes kept on disk (the most recent ones) so they can still be uploaded.
    pub keep_seed: usize,
    /// Folder for screenshots; empty = "screenshots" next to the app.
    pub screenshot_dir: String,
    /// Subtitle font size in mpv units (scaled to a 720 px high picture).
    pub sub_font_size: i32,
    /// One of SUB_COLOURS (name).
    pub sub_colour: String,
    /// Subtitle outline thickness.
    pub sub_outline: f64,
    /// Apply size, colour and outline to styled (ASS) subtitles too.
    pub sub_override: bool,
    /// Highest volume in percent, 100..=300.
    pub volume_max: i32,
    /// Downloads stop while the download drive has less free space than this, in GB (0 = no check).
    pub min_free_gb: f64,
    /// Speed limits by time of day: the night pair applies from `night_start` to `day_start`.
    pub sched_on: bool,
    /// "07:00"
    pub day_start: String,
    /// "23:00"
    pub night_start: String,
    pub night_down_kbps: u32,
    pub night_up_kbps: u32,
    /// Search pages entered by the user. None comes with the app.
    pub search_sites: Vec<SearchSite>,
    /// One request to GitHub at each start: is there a newer release?
    pub update_check_start: bool,
    /// A newer release is installed while nothing plays, without a click.
    pub update_auto: bool,
    /// Torrent files without playable data get the Windows Hidden attribute.
    pub hide_emptied: bool,
    /// "Next episode" card: seconds before the end at which it appears (0 = never).
    pub next_card_secs: u32,
    /// Picture, sound and subtitle style are remembered per show.
    pub per_show: bool,
    /// Address of the filler list page; %s stands for the show name in lower case with hyphens.
    pub filler_url: String,
    /// Mini player: size of the window in points, and where it was last.
    pub mini_size: (f32, f32),
    pub mini_pos: Option<(f32, f32)>,
    /// Folder for saved clips (empty = "clips" next to the app).
    pub clip_dir: String,
    /// Peer connections go out over the adapters ticked in `net_adapters`. Read at start.
    pub multi_net: bool,
    pub net_adapters: Vec<NetChoice>,
    /// Sections whose first-run fold state was applied (see `fold_new_sections`).
    pub sections_seen: Vec<String>,
    /// Equaliser gain per band in dB, -12..=12, for EQ_BANDS.
    pub eq: Vec<i32>,
    /// What happens when the last episode of the playlist ends (one of AFTER_QUEUE).
    pub after_queue: String,
}

/// Sections that start folded. The second list holds the ones added after version 1.0.
pub const FOLDED_AT_FIRST: &[&str] =
    &["Colour", "Audio", "Subtitles", "Playback", "Watching", "Uploading", "Downloads", "Torrents", "Keyboard shortcuts", "Windows", "About", "Networks", "History", "Search"];
const FOLDED_SINCE_1_0: &[&str] = &["Colour", "Audio", "Subtitles", "Playback", "Watching", "Uploading", "Downloads", "Torrents"];

impl Settings {
    /// Settings saved by an older version do not know the newer sections: fold each of those once.
    /// Sections the user has seen keep the state the user gave them.
    pub fn fold_new_sections(&mut self, from_file: bool) {
        if from_file && self.sections_seen.is_empty() {
            // a file from before this list existed: the user has seen the sections of version 1.0
            self.sections_seen = FOLDED_SINCE_1_0.iter().map(|t| t.to_string()).collect();
        }
        for t in FOLDED_AT_FIRST {
            if !self.sections_seen.iter().any(|s| s == t) {
                self.sections_seen.push(t.to_string());
                if !self.collapsed.iter().any(|c| c == t) {
                    self.collapsed.push(t.to_string());
                }
            }
        }
    }
}

pub const FILLER_URL: &str = "https://www.animefillerlist.com/shows/%s";

/// A search page of a web site: the address holds %s where the search words go.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SearchSite {
    pub name: String,
    pub url: String,
}

/// "07:30" -> 450 minutes since midnight.
pub fn parse_hm(text: &str) -> Option<u16> {
    let (h, m) = text.trim().split_once(':')?;
    if h.is_empty() || h.len() > 2 || m.len() != 2 || !h.bytes().chain(m.bytes()).all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (h, m): (u16, u16) = (h.parse().ok()?, m.parse().ok()?);
    (h < 24 && m < 60).then_some(h * 60 + m)
}

/// Whether `now` lies in the hours from `from` to `to` (minutes since midnight). The hours may
/// pass midnight. Equal times mean the whole day.
pub fn in_window(now: u16, from: u16, to: u16) -> bool {
    if from == to {
        true
    } else if from < to {
        (from..to).contains(&now)
    } else {
        now >= from || now < to
    }
}

/// Hours of "Download everything": both fields empty (any time) or both a time.
pub fn every_valid(from: &str, to: &str) -> bool {
    (from.trim().is_empty() && to.trim().is_empty()) || (parse_hm(from).is_some() && parse_hm(to).is_some())
}

pub fn every_runs(now: u16, from: &str, to: &str) -> bool {
    match (parse_hm(from), parse_hm(to)) {
        (Some(a), Some(b)) => in_window(now, a, b),
        _ => from.trim().is_empty() && to.trim().is_empty(),
    }
}

/// Percent-encoding of search words for a web address.
pub fn url_encode(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            b' ' => out.push('+'),
            _ => out += &format!("%{b:02X}"),
        }
    }
    out
}

/// The address a search opens: the site's template with the words in place of %s.
/// None when the template is not an http(s) address with %s, or the words are empty.
pub fn search_url(template: &str, words: &str) -> Option<String> {
    let t = template.trim();
    let web = t.starts_with("https://") || t.starts_with("http://");
    (web && t.contains("%s") && !t.contains(char::is_whitespace) && !words.trim().is_empty()).then(|| t.replace("%s", &url_encode(words.trim())))
}

/// What the window shows about updates.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UpdateView {
    /// Newer version found, "1.9.0"; empty when none is known.
    pub available: String,
    /// The release has the zip and its SHA-256 file, so the app can install it.
    pub installable: bool,
    /// What the update is doing now; empty when nothing runs.
    pub busy: String,
    pub error: String,
    /// Answer to "Check for updates".
    pub note: String,
    /// "Later" was clicked: no note for the rest of this run.
    pub later: bool,
}

/// What was watched on one day.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DayStat {
    /// "2026-12-12"
    pub date: String,
    /// Seconds of playback (pauses and waiting for data do not count).
    pub secs: f64,
    /// Episodes that reached the watched mark.
    pub eps: u32,
}

/// Season and episode of one file, read from its path inside the torrent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EpNum {
    /// From "S02E05", "S2 - 05", "Season 2" or "2nd Season" in the name or in a folder name, or a
    /// folder "S2". Specials have season 0.
    pub season: Option<u32>,
    pub episode: Option<u32>,
    /// Season 0, a folder "Specials", "OVA", "OAD", "Movies" or "Extras", or "OVA" / "OAD" in the name.
    pub special: bool,
}

/// The one parser for season and episode. Every list, label and range in the app uses it.
pub fn parse_episode(path: &str) -> EpNum {
    use regex::Regex;
    use std::sync::LazyLock;
    static SE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)(?:^|[^a-z0-9])s(\d{1,2})[ ._-]?e\d").unwrap());
    static S_DASH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)(?:^|[^a-z0-9])s(\d{1,2}) +- +(\d{1,4})(?:v\d)?(?:[^\d]|$)").unwrap());
    static SEASON: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)season[ ._]*(\d{1,2})(?:[^\d]|$)").unwrap());
    static NTH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)(?:^|[^a-z0-9])(\d{1,2})(?:st|nd|rd|th)[ ._-]*season").unwrap());
    static S_DIR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^s(\d{1,2})$").unwrap());
    static SPECIAL_DIR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^(?:specials?|ovas?|oads?|oavs?|movies?|extras?)(?:[^a-z]|$)").unwrap());
    static SPECIAL_NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)(?:^|[^a-z0-9])(?:ova|oad|oav)(?:[^a-z]|$)").unwrap());
    let norm = path.replace('\\', "/");
    let mut parts: Vec<&str> = norm.split('/').filter(|p| !p.is_empty()).collect();
    let name = parts.pop().unwrap_or("");
    let num = |c: regex::Captures, i: usize| c[i].parse::<u32>().ok();
    let mut episode = episode_number(name);
    let mut season = SE.captures(name).and_then(|c| num(c, 1));
    if season.is_none() {
        if let Some(c) = S_DASH.captures(name) {
            episode = c[2].parse().ok();
            season = num(c, 1);
        }
    }
    let in_name = season.is_some();
    let named = |text: &str| NTH.captures(text).or_else(|| SEASON.captures(text)).and_then(|c| num(c, 1));
    season = season.or_else(|| named(name)).or_else(|| parts.iter().rev().copied().find_map(|dir| named(dir).or_else(|| S_DIR.captures(dir).and_then(|c| num(c, 1)))));
    let special = season == Some(0) || parts.iter().any(|d| SPECIAL_DIR.is_match(d)) || (!in_name && SPECIAL_NAME.is_match(name));
    EpNum { season: if special { Some(0) } else { season }, episode, special }
}

/// "S2 E1" for an episode of a torrent with two or more seasons; None for every other file.
pub fn ep_tag(season: Option<u32>, number: Option<u32>) -> Option<String> {
    match (season, number) {
        (Some(s), Some(n)) if s > 0 => Some(format!("S{s} E{n}")),
        _ => None,
    }
}

/// Best-effort episode number from a file name.
pub fn episode_number(name: &str) -> Option<u32> {
    use regex::Regex;
    use std::sync::LazyLock;
    static SE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)s\d{1,2}[ ._-]?e(\d{1,4})").unwrap());
    static EP: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)(?:^|[^a-z])(?:episode|ep|e)[ ._-]*(\d{1,4})(?:[^\d]|$)").unwrap());
    static DASH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r" - (\d{1,4})(?:v\d)?(?:[^\d]|$)").unwrap());
    static NUM: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)(?:^|[^a-z0-9])(\d{1,4})(?:v\d)?(?:[^a-z0-9]|$)").unwrap());

    // drop extension and [group] / (info) tags
    let stem = name.rsplit_once('.').map(|x| x.0).unwrap_or(name);
    let mut clean = String::new();
    let mut depth = 0;
    for c in stem.chars() {
        match c {
            '[' | '(' => depth += 1,
            ']' | ')' => {
                depth = (depth - 1).max(0);
                clean.push(' ');
            }
            _ if depth == 0 => clean.push(c),
            _ => {}
        }
    }
    let cap = |re: &Regex| re.captures(&clean).and_then(|c| c[1].parse::<u32>().ok());
    cap(&SE).or_else(|| cap(&EP)).or_else(|| cap(&DASH)).or_else(|| {
        NUM.captures_iter(&clean)
            .filter_map(|c| c[1].parse::<u32>().ok())
            .find(|n| ![264, 265, 480, 540, 576, 720, 1080, 2160].contains(n))
    })
}


/// What the user chose for one network adapter, by its Windows name.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NetChoice {
    pub name: String,
    pub use_it: bool,
    pub metered: bool,
    /// Allowance per day in GB for a metered adapter (0 = none set).
    pub cap_gb: f64,
}

/// One network adapter in the Networks section.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NetView {
    pub name: String,
    pub kind: String,
    pub ip: String,
    pub up: bool,
    pub gateway: bool,
    pub down_bps: f64,
    pub up_bps: f64,
    /// Bytes moved through this adapter by the app today.
    pub used: u64,
    pub conns: usize,
    /// Why the adapter is not in use although ticked; empty otherwise.
    pub note: String,
}

/// The part of the settings that is remembered per show.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Profile {
    pub shader: String,
    pub stack: Stack,
    pub brightness: i32,
    pub contrast: i32,
    pub saturation: i32,
    pub gamma: i32,
    pub sharpen: f64,
    pub normalise: bool,
    pub night_mode: bool,
    pub voice_boost: bool,
    pub bass: i32,
    pub treble: i32,
    pub eq: Vec<i32>,
    pub sub_scale: f64,
    pub sub_font_size: i32,
    pub sub_colour: String,
    pub sub_outline: f64,
    pub sub_pos: i32,
    pub sub_override: bool,
}

impl Profile {
    pub fn of(s: &Settings) -> Self {
        Self {
            shader: s.shader.clone(),
            stack: s.stack.clone(),
            brightness: s.brightness,
            contrast: s.contrast,
            saturation: s.saturation,
            gamma: s.gamma,
            sharpen: s.sharpen,
            normalise: s.normalise,
            night_mode: s.night_mode,
            voice_boost: s.voice_boost,
            bass: s.bass,
            treble: s.treble,
            eq: s.eq.clone(),
            sub_scale: s.sub_scale,
            sub_font_size: s.sub_font_size,
            sub_colour: s.sub_colour.clone(),
            sub_outline: s.sub_outline,
            sub_pos: s.sub_pos,
            sub_override: s.sub_override,
        }
    }

    pub fn apply(&self, s: &mut Settings) {
        s.shader = self.shader.clone();
        s.stack = self.stack.clone();
        s.brightness = self.brightness;
        s.contrast = self.contrast;
        s.saturation = self.saturation;
        s.gamma = self.gamma;
        s.sharpen = self.sharpen;
        s.normalise = self.normalise;
        s.night_mode = self.night_mode;
        s.voice_boost = self.voice_boost;
        s.bass = self.bass;
        s.treble = self.treble;
        s.eq = self.eq.clone();
        s.sub_scale = self.sub_scale;
        s.sub_font_size = self.sub_font_size;
        s.sub_colour = self.sub_colour.clone();
        s.sub_outline = self.sub_outline;
        s.sub_pos = self.sub_pos;
        s.sub_override = self.sub_override;
    }
}

/// Result of "Find filler episodes" for one torrent.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FillerResult {
    pub src: usize,
    pub url: String,
    /// The request is still running.
    pub busy: bool,
    pub ok: bool,
    /// Episode list ("26, 97, 101-106") or what went wrong.
    pub text: String,
    /// Said under the list: how its numbers were turned into season and episode.
    pub note: String,
}

/// "[Group] Naruto (2002) - Complete 480p Dual Audio" -> "Naruto": a first guess the user can correct.
pub fn clean_show_name(name: &str) -> String {
    let mut out = String::new();
    let mut depth = 0;
    for c in name.chars() {
        match c {
            '[' | '(' | '{' => depth += 1,
            ']' | ')' | '}' => depth = (depth - 1).max(0),
            '.' | '_' if depth == 0 => out.push(' '),
            c if depth == 0 => out.push(c),
            _ => {}
        }
    }
    const STOP: &[&str] = &["complete", "season", "seasons", "batch", "dub", "dubbed", "dual", "bd", "bluray", "dvd", "dvdrip", "eng", "english", "episodes", "episode", "series", "collection", "remastered", "uncut"];
    let mut words = Vec::new();
    for w in out.split_whitespace() {
        if w == "-" && !words.is_empty() {
            break;
        }
        if w.chars().any(|c| c.is_ascii_digit()) || STOP.contains(&w.to_lowercase().as_str()) {
            if words.is_empty() {
                continue;
            }
            break;
        }
        words.push(w);
    }
    words.join(" ")
}

/// Address of the filler page for a show name: the name goes in as lower-case words joined by hyphens.
pub fn filler_url(template: &str, show: &str) -> String {
    let mut slug = String::new();
    for c in show.trim().to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c);
        } else if !slug.ends_with('-') && !slug.is_empty() {
            slug.push('-');
        }
    }
    template.replace("%s", slug.trim_end_matches('-'))
}

/// Finds the filler episode list in a filler-list page: the element with class "filler".
/// Returns numbers and ranges such as "26, 97, 101-106". None when the page has no such list.
pub fn parse_filler(html: &str) -> Option<String> {
    let at = html.find("class=\"filler\"")?;
    let rest = &html[at..];
    let block = &rest[..rest.find("</div>").unwrap_or(rest.len())];
    let eps = &block[block.find("Episodes\"")?..];
    let mut text = String::new();
    let mut tag = true; // starts inside the opening tag
    for c in eps.chars() {
        match c {
            '<' => tag = true,
            '>' => tag = false,
            c if !tag => text.push(c),
            _ => {}
        }
    }
    let mut out: Vec<String> = Vec::new();
    for tok in text.split(',') {
        let tok = tok.trim();
        let valid = |n: &str| !n.is_empty() && n.len() <= 5 && n.chars().all(|c| c.is_ascii_digit());
        let ok = match tok.split_once('-') {
            Some((a, b)) => valid(a.trim()) && valid(b.trim()),
            None => valid(tok),
        };
        if !ok {
            return None;
        }
        out.push(tok.replace(' ', ""));
    }
    if out.is_empty() { None } else { Some(out.join(", ")) }
}

pub const AFTER_QUEUE: &[&str] = &["do nothing", "close the app"];
/// Centre frequency of each equaliser band in Hz.
pub const EQ_BANDS: [u32; 10] = [31, 62, 125, 250, 500, 1000, 2000, 4000, 8000, 16000];
/// Equaliser presets: name and gain per band in dB.
pub const EQ_PRESETS: &[(&str, [i32; 10])] = &[
    ("Flat", [0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
    ("Voice", [-4, -3, -2, 0, 2, 4, 4, 3, 1, 0]),
    ("Bass", [6, 5, 4, 2, 0, 0, 0, 0, 0, 0]),
    ("Night", [-6, -4, -2, 0, 1, 2, 2, 1, 0, -1]),
];

/// Subtitle text colours: name and mpv colour value.
pub const SUB_COLOURS: &[(&str, &str)] = &[("white", "#FFFFFF"), ("yellow", "#FFE14D"), ("light grey", "#D0D0D0"), ("cyan", "#7FE3FF"), ("green", "#9BE38A")];

pub fn sub_colour_value(name: &str) -> &'static str {
    SUB_COLOURS.iter().find(|c| c.0 == name).map(|c| c.1).unwrap_or("#FFFFFF")
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            prefetch: 4,
            autoplay: true,
            autodelete: true,
            watched_percent: 90.0,
            fullscreen: false,
            shader: "auto".into(),
            stack: Stack::default(),
            my_stacks: Vec::new(),
            scale: "ewa_lanczossharp".into(),
            deband: true,
            interpolation: false,
            hwdec: "auto-safe".into(),
            gpu: "NVIDIA".into(),
            brightness: 0,
            contrast: 0,
            saturation: 0,
            gamma: 0,
            sharpen: 0.0,
            deband_threshold: 48,
            deband_grain: 32,
            antiring: 0.6,
            volume: 100.0,
            mute: false,
            audio_delay: 0.0,
            normalise: false,
            night_mode: false,
            voice_boost: false,
            bass: 0,
            treble: 0,
            sub_visible: true,
            sub_delay: 0.0,
            sub_scale: 1.0,
            sub_pos: 100,
            speed: 1.0,
            download_dir: String::new(),
            show_fps: false,
            left_open: false,
            right_open: false,
            down_limit_kbps: 0,
            up_limit_kbps: 0,
            ask_files: true,
            audio_lang: "English".into(),
            sub_lang: "English".into(),
            audio_pick: None,
            sub_pick: None,
            on_start: "continue paused".into(),
            remember_speed: false,
            window: None,
            // options: only "Enhancement" starts open; playlist panel: only "Torrents" starts folded
            collapsed: FOLDED_AT_FIRST.iter().map(|t| t.to_string()).collect(),
            sections_seen: Vec::new(),
            upload: true,
            keep_seed: 1,
            screenshot_dir: String::new(),
            sub_font_size: 38,
            sub_colour: "white".into(),
            sub_outline: 1.65,
            sub_override: false,
            volume_max: 200,
            eq: vec![0; 10],
            min_free_gb: 5.0,
            hide_emptied: true,
            update_check_start: true,
            update_auto: false,
            sched_on: false,
            day_start: "07:00".to_string(),
            night_start: "23:00".to_string(),
            night_down_kbps: 0,
            night_up_kbps: 0,
            search_sites: Vec::new(),
            mini_size: (480.0, 270.0),
            mini_pos: None,
            clip_dir: String::new(),
            multi_net: false,
            net_adapters: Vec::new(),
            next_card_secs: 10,
            per_show: true,
            filler_url: FILLER_URL.into(),
            after_queue: "do nothing".into(),
        }
    }
}

/// UI -> backend commands.
#[derive(Clone, Debug)]
pub enum Cmd {
    /// One or more magnet links / .torrent URLs / .torrent paths / info hashes, one per line.
    Add(String),
    /// Play this episode, or the first in the queue when None.
    Play(Option<EpId>),
    /// Quit mpv, keep the episode (resume position saved).
    Stop,
    /// Finish current episode: mark watched, delete, play next.
    Next,
    /// Pull an episode into the download window right away, whatever its place in the queue.
    DownloadNow(EpId),
    /// Pause / resume downloading of one episode (paused ones are left out of the window).
    PauseEpisode(EpId, bool),
    /// Add the episode's number to its torrent's skip list (filler).
    SkipFiller(EpId),
    /// Delete what was downloaded of an episode but keep it in the queue (its download is paused).
    DeleteData(EpId),
    /// Pause / resume every torrent.
    PauseAll(bool),
    /// Pause / resume one torrent.
    PauseSource(usize, bool),
    /// A key press for mpv, by mpv key name.
    Key(String),
    /// Sets mpv's fullscreen property; the app window follows it.
    Fullscreen(bool),
    /// Put a watched episode back in the queue (it downloads again).
    Unwatch(EpId),
    /// Mark watched and delete without playing.
    Skip(EpId),
    /// Episode numbers to leave out of one torrent's queue, e.g. "26, 97, 101-106".
    /// Skipped episodes are never downloaded; clearing the text brings them back.
    SetSkip(usize, String),
    /// Intro and outro skipping for one source.
    SetSkips(usize, SkipCfg),
    /// Remove a torrent and delete its data.
    RemoveSource(usize),
    /// Open the file chooser for a torrent already in the queue.
    ChooseFiles(usize),
    /// File chooser result: only these file indexes download and queue up.
    ConfirmSource { id: usize, files: Vec<usize> },
    /// File chooser closed: a torrent that was just added is removed, otherwise nothing changes.
    CancelSource(usize),
    /// Videos, folders of videos or .torrent files from disk; `play` starts the first new video when idle.
    Open { paths: Vec<std::path::PathBuf>, play: bool },
    /// Previous episode in the playlist.
    Prev,
    /// Go to a time in the video that plays (seconds from the start).
    Seek(f64),
    /// Show a short text on the video.
    Note(String),
    /// Fetch the filler list page for this torrent and show name (one request, on the user's click).
    FillerFetch(usize, String),
    /// Forget the fetched filler list.
    FillerClear,
    /// Delete the watch history.
    ClearHistory,
    /// Ask GitHub for the latest release (the button).
    UpdateCheck,
    /// Download, check and install the release that was found.
    UpdateInstall,
    /// Hide the update note for this run.
    UpdateLater,
    /// "Download everything" of a torrent: on or off, and its hours ("01:00", "07:00"; empty = any time).
    SetEverything(usize, bool, String, String),
    /// Sleep timer: "off", "end", "eps 2", "min 30", "extend".
    Sleep(String),
    /// The current picture, sound and subtitle style becomes the one for all shows.
    ProfileDefault,
    /// Open the screenshots folder in Explorer.
    OpenScreenshots,
    /// Add the most recent file, folder or torrent that is not in the playlist now.
    ReopenLast,
    /// One action on many playlist rows; the playing episode is left alone by destructive ones.
    Bulk(BulkOp, Vec<EpId>),
    /// The video area changed size: a paused picture is drawn again.
    Redraw,
    /// Full new settings; backend persists and applies changes live to mpv.
    Settings(Settings),
    Quit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BulkOp {
    /// Take the files out of the queue (same as unticking them in the file chooser) and delete their data.
    Remove,
    /// Mark watched.
    Skip,
    DownloadNow,
    Pause,
    Resume,
    /// Delete the data, keep the rows (downloads paused).
    DeleteData,
}

/// Snapshot the backend publishes once per second.
#[derive(Clone, Debug, Default)]
pub struct View {
    /// Settings as the backend holds them; `settings_seq` grows when the backend changed them itself
    /// (a choice in the on-video menu), so the panels can follow.
    pub settings: Settings,
    pub settings_seq: u64,
    /// What the "auto" enhancement preset resolved to, e.g. "Auto: Soft for 480p source".
    pub shader_note: String,
    /// While an episode plays that is not downloaded yet: how long until it can play without pauses.
    pub play_estimate: String,
    /// Set when the preset chosen last dropped more than 1% of the frames in its first 10 s.
    pub drop_note: String,
    /// Live playback figures, one per line.
    pub perf: String,
    /// Display adapters mpv can render on.
    pub gpus: Vec<String>,
    /// Why downloads are stopped by the free-space limit; empty when they are not.
    pub guard: String,
    /// Bytes the torrents take on the disk now (holes in files are not counted).
    pub disk_used: u64,
    pub filler: Option<FillerResult>,
    /// "Sleep timer: pauses in 12:30"; empty when none is set.
    pub sleep_note: String,
    pub history: Vec<DayStat>,
    pub update: UpdateView,
    /// "Night limits" or "Day limits" while the speed limits follow the time of day; else empty.
    pub limit_set: String,
    /// What the app can tell about the port for incoming peers, one sentence per entry.
    pub port_note: Vec<String>,
    /// Result of the last clip export: "Clip saved: <path>" or what went wrong.
    pub clip_note: String,
    pub nets: Vec<NetView>,
    /// The several-networks proxy runs in this session.
    pub net_on: bool,
    /// Name on the "Next" card while it shows on the video; empty otherwise.
    pub next_title: String,
    /// Width and height of the video that plays, in pixels (0 until known).
    pub video_size: (i64, i64),
    /// Why "RTX Video" cannot be used now; empty when it can.
    pub rtx_note: String,
    /// Adapter the next episode renders on ("system default" for auto).
    pub gpu_active: String,
    pub mpv_found: bool,
    pub shaders_found: bool,
    /// Free bytes on the download drive.
    pub free: Option<u64>,
    /// Bytes per second.
    pub down_bps: f64,
    pub up_bps: f64,
    /// Bytes uploaded since the app started, all torrents.
    pub uploaded: u64,
    /// Port open for incoming peers, when listening.
    pub listen_port: Option<u16>,
    /// Files, folders and torrents opened lately, newest first: what to add again, and a name.
    pub recent: Vec<(String, String)>,
    pub playing: Option<EpId>,
    /// Position in the video that plays, in seconds.
    pub pos: f64,
    /// Preset that is set in mpv now ("off", "detail", ...).
    pub applied_shader: String,
    /// Length of the video that plays, in seconds (0 until known).
    pub duration: f64,
    pub paused: bool,
    /// mpv reported a duration: the first frames arrived.
    pub started: bool,
    /// mpv is waiting for data.
    pub buffering: bool,
    /// 0..=100 while buffering.
    pub buffer_percent: f64,
    /// Download progress of the playing file, 0.0..=1.0.
    pub playing_progress: f32,
    /// Every torrent is paused.
    pub all_paused: bool,
    pub peers: usize,
    /// Bytes of episodes currently on disk.
    pub on_disk: u64,
    pub sources: Vec<SrcView>,
    /// Torrents whose file chooser is open, oldest first.
    pub choosing: Vec<ChooseView>,
    /// Every episode of every torrent in play order, watched and skipped included.
    pub episodes: Vec<EpView>,
    /// Last status / error line, may be empty.
    pub message: String,
}

#[derive(Clone, Debug, Default)]
pub struct SrcView {
    pub id: usize,
    pub name: String,
    pub error: Option<String>,
    pub peers: usize,
    /// Metadata resolved.
    pub ready: bool,
    /// Unwatched episodes left in this torrent.
    pub remaining: usize,
    /// Current skip list text for this torrent.
    pub skip: String,
    /// How many episodes the skip list removed.
    pub skipped: usize,
    pub paused: bool,
    /// Download progress of the selected files, 0.0..=1.0.
    pub progress: f32,
    /// Magnet link / URL / path the torrent was added with.
    pub input: String,
    /// The "Local files" list: videos played from where they are on disk.
    pub local: bool,
    /// Bytes uploaded since the app started.
    pub uploaded: u64,
    pub up_bps: f64,
    /// Bytes of this torrent downloaded and still on disk.
    pub have: u64,
    /// Intro and outro skipping for this source.
    pub skips: SkipCfg,
    /// Bytes this torrent takes on the disk now.
    pub disk: u64,
    pub down_bps: f64,
    /// Folder the files are in.
    pub dir: String,
    /// Mean length in seconds of the episodes whose length is known (0 = none known yet).
    pub avg_dur: f64,
    /// "Download everything" is on, its hours, and whether it runs now.
    pub everything: bool,
    pub every_from: String,
    pub every_to: String,
    pub every_now: bool,
    /// No episode of this torrent is in the download window: it downloads nothing until the
    /// window reaches it.
    pub waiting: bool,
    /// Files in the download selection now.
    pub wanted: usize,
}

/// Intro and outro skipping for every episode of one source. Times in seconds.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct SkipCfg {
    pub intro_on: bool,
    /// Start and end of the intro, from the start of the episode.
    pub intro: Option<(f64, f64)>,
    pub outro_on: bool,
    /// Start of the outro: seconds before the end when `outro_from_end`, else from the start.
    pub outro: Option<f64>,
    pub outro_from_end: bool,
    /// Also skip chapters named "Preview".
    pub preview: bool,
}

/// Reads a JSON file. When it is missing or damaged, the backup copy beside it is read.
pub fn read_json<T: for<'a> Deserialize<'a> + Default>(path: &std::path::Path) -> T {
    let read = |p: &std::path::Path| std::fs::read(p).ok().and_then(|b| serde_json::from_slice::<T>(&b).ok());
    read(path).or_else(|| read(&backup_of(path))).unwrap_or_default()
}

pub fn backup_of(path: &std::path::Path) -> std::path::PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".bak");
    path.with_file_name(name)
}

/// Writes a file so that a crash or power cut cannot leave half of it: the bytes go to a
/// temporary file, the old file becomes the one backup (only while it is valid JSON, so a
/// damaged file never replaces a good backup), then the temporary file takes its name.
pub fn write_atomic(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    if std::fs::read(path).is_ok_and(|old| old == bytes) {
        return Ok(());
    }
    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(".tmp");
    let tmp = path.with_file_name(tmp_name);
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    drop(f);
    let old_ok = std::fs::read(path).is_ok_and(|old| serde_json::from_slice::<serde_json::Value>(&old).is_ok());
    if old_ok {
        let _ = std::fs::copy(path, backup_of(path));
    }
    std::fs::rename(&tmp, path)
}

/// Bundled components, for the About text: name, what it is, licence.
pub const COMPONENTS: &[(&str, &str, &str)] = &[
    ("mpv", "plays the video", "GPL-2.0-or-later"),
    ("uosc", "controls on the video", "LGPL-2.1"),
    ("Anime4K", "upscaling shaders", "MIT"),
    ("FSRCNNX", "upscaling shader (Detail)", "LGPL-3.0-or-later"),
    ("adaptive-sharpen", "sharpening shader (Detail)", "BSD 2-Clause"),
    ("FSR 1.0.2 for mpv", "upscaling shader (FSR)", "MIT"),
    ("NVIDIA Image Scaling 1.0.2 for mpv", "upscaling shader (NIS)", "MIT"),
    ("librqbit", "BitTorrent engine", "Apache-2.0"),
    ("egui", "the app window", "MIT or Apache-2.0"),
];

/// File types offered to Windows for "Open with".
pub const ASSOC_EXT: &[&str] = &["mkv", "mp4", "avi", "webm", "mov", "m4v", "ts", "wmv", "flv", "mpg", "mpeg", "torrent"];
pub const ASSOC_PROGID: &str = "TorrentQueuePlayer.Video";

/// reg.exe argument lists that add (or remove) the app in the "Open with" list of this Windows user.
/// HKEY_CURRENT_USER only. The default app of a file type is not changed.
pub fn assoc_commands(exe: &str, add: bool) -> Vec<Vec<String>> {
    let s = |x: &str| x.to_string();
    let base = format!("HKCU\\Software\\Classes\\{ASSOC_PROGID}");
    let mut out = Vec::new();
    if add {
        out.push(vec![s("add"), base.clone(), s("/ve"), s("/d"), s("Video (Torrent Queue Player)"), s("/f")]);
        out.push(vec![s("add"), format!("{base}\\shell\\open\\command"), s("/ve"), s("/d"), format!("\"{exe}\" \"%1\""), s("/f")]);
    } else {
        out.push(vec![s("delete"), base, s("/f")]);
    }
    for ext in ASSOC_EXT {
        let key = format!("HKCU\\Software\\Classes\\.{ext}\\OpenWithProgids");
        if add {
            out.push(vec![s("add"), key, s("/v"), s(ASSOC_PROGID), s("/t"), s("REG_NONE"), s("/f")]);
        } else {
            out.push(vec![s("delete"), key, s("/v"), s(ASSOC_PROGID), s("/f")]);
        }
    }
    out
}

/// Name of the pipe a second copy of the app uses to hand its files to the first one.
/// It depends on the app folder, so copies in different folders stay separate.
pub fn instance_pipe(app_dir: &std::path::Path) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in app_dir.to_string_lossy().to_lowercase().bytes() {
        h = (h ^ b as u64).wrapping_mul(0x100000001b3);
    }
    format!(r"\\.\pipe\tqp-instance-{h:016x}")
}

/// Keyboard shortcuts shown in the app: group, mpv key name, key as shown, what it does.
/// A unit test checks that every key here is bound in input.conf.
pub const SHORTCUTS: &[(&str, &str, &str, &str)] = &[
    ("Playback", "SPACE", "Space", "Play or pause"),
    ("Playback", "PGDWN", "Page Down", "Next episode"),
    ("Playback", "PGUP", "Page Up", "Previous episode"),
    ("Playback", "F4", "F4", "Stop"),
    ("Playback", "LEFT", "Left / Right", "Back or forward 5 s"),
    ("Playback", "Ctrl+LEFT", "Ctrl+Left / Right", "Back or forward 30 s"),
    ("Playback", "Shift+LEFT", "Shift+Left / Right", "Back or forward 60 s"),
    ("Playback", "Ctrl+Alt+LEFT", "Ctrl+Alt+Left / Right", "Back or forward 5 min"),
    ("Playback", "g", "G", "Go to a time"),
    ("Playback", "BS", "Backspace", "Back to the start, or undo a skip made in the last 15 s"),
    ("Playback", "Ctrl+BS", "Ctrl+Backspace", "Go to the middle"),
    ("Playback", "d", "D / F", "Previous or next frame"),
    ("Playback", "x", "X / C", "Speed down or up by 0.1"),
    ("Playback", "z", "Z", "Speed back to 1.0"),
    ("Playback", "Shift+PGUP", "Shift+Page Up / Down", "Previous or next chapter"),
    ("Playback", "p", "P", "Add a bookmark at this position"),
    ("Playback", "h", "H", "Bookmarks and chapters"),
    ("Playback", "Alt+z", "Alt+Z", "Sleep timer"),
    ("Playback", "Alt+x", "Alt+X", "Sleep timer: add 15 minutes or 1 episode"),
    ("Playback", "Ctrl+k", "Ctrl+K", "Save the part between the A and B marks as a clip"),
    ("Window", "Ctrl+m", "Ctrl+M", "Mini player, on or off"),
    ("Playback", "HOME", "Home / End", "Previous or next subtitle line"),
    ("Playback", "[", "[ / ]", "Set start or end of A-B repeat"),
    ("Playback", "\\", "\\", "A-B repeat off"),
    ("Playback", "'", "'", "Skip intro and outro: set up"),
    ("Playback", "\"", "Shift+'", "Skip intro and outro: on or off"),
    ("Sound", "UP", "Up / Down, mouse wheel", "Volume up or down by 5"),
    ("Sound", "m", "M", "Mute"),
    ("Sound", "a", "A", "Audio track list"),
    ("Sound", "Alt+a", "Alt+A", "Next audio track"),
    ("Sound", "<", "Shift+, / Shift+.", "Audio 0.05 s later or earlier"),
    ("Sound", "?", "Shift+/", "Audio delay back to 0"),
    ("Sound", "N", "Shift+N", "Normalise loudness on or off"),
    ("Subtitles", "l", "L", "Subtitle track list"),
    ("Subtitles", "Alt+l", "Alt+L", "Next subtitle track"),
    ("Subtitles", "Alt+h", "Alt+H, V", "Show or hide subtitles"),
    ("Subtitles", "Alt+o", "Alt+O", "Load a subtitle file"),
    ("Subtitles", ".", ". / ,", "Subtitles 0.5 s earlier or later"),
    ("Subtitles", "/", "/", "Subtitle delay back to 0"),
    ("Subtitles", "Alt+PGUP", "Alt+Page Up / Down", "Subtitles larger or smaller"),
    ("Subtitles", "Alt+UP", "Alt+Up / Down", "Subtitles higher or lower"),
    ("Picture", "w", "W / E", "Brightness down or up"),
    ("Picture", "r", "R / T", "Contrast down or up"),
    ("Picture", "y", "Y / U", "Saturation down or up"),
    ("Picture", "i", "I / O", "Hue down or up"),
    ("Picture", "q", "Q", "Brightness, contrast and saturation back to 0"),
    ("Picture", "Ctrl+z", "Ctrl+Z / Ctrl+P", "Flip left-right or top-bottom"),
    ("Picture", "Alt+k", "Alt+K", "Rotate by 90 degrees"),
    ("Picture", "Ctrl+i", "Ctrl+I", "Deinterlace on or off"),
    ("Picture", "Ctrl+F6", "Ctrl+F6", "Aspect ratio: 16:9, 4:3, 2.35:1, original"),
    ("Picture", "KP9", "Numpad 9 / 1", "Zoom in or out"),
    ("Picture", "KP5", "Numpad 5", "Zoom, stretch and position back to normal"),
    ("Picture", "s", "S", "Save a screenshot with subtitles"),
    ("Picture", "Ctrl+e", "Ctrl+E", "Save a screenshot without subtitles"),
    ("Picture", "Ctrl+c", "Ctrl+C", "Copy the frame to the clipboard"),
    ("Window", "ENTER", "Enter, Alt+Enter, F11, double-click", "Fullscreen on or off"),
    ("Window", "ESC", "Esc", "Leave fullscreen"),
    ("Window", "1", "1 / 2 / 3 / 4", "Window fits the video at 50, 100, 150 or 200 %"),
    ("Window", "Ctrl+t", "Ctrl+T", "Keep the window above other windows, on or off"),
    ("Window", "F3", "F3", "Open a file"),
    ("Window", "F2", "F2", "Open a folder"),
    ("Window", "Ctrl+v", "Ctrl+V", "Open the link or path in the clipboard"),
    ("Window", "Ctrl+y", "Ctrl+Y", "Open the most recent file, folder or torrent again"),
    ("Window", "F5", "F5", "Options panel"),
    ("Window", "F6", "F6", "Playlist panel"),
    ("Window", "TAB", "Tab", "Playback statistics"),
    ("Window", "MBTN_RIGHT", "Right-click", "Menu"),
];

/// "1:30" or "1:02:03" or "90" as seconds.
pub fn parse_clock(text: &str) -> Option<f64> {
    let parts: Vec<&str> = text.trim().split(':').collect();
    if parts.is_empty() || parts.len() > 3 || parts.iter().any(|p| p.trim().is_empty()) {
        return None;
    }
    let mut total = 0.0;
    for p in &parts {
        let n: f64 = p.trim().parse().ok()?;
        if !(0.0..100_000.0).contains(&n) {
            return None;
        }
        total = total * 60.0 + n;
    }
    Some(total)
}

/// Seconds as "1:30" or "1:02:03".
pub fn fmt_clock(secs: f64) -> String {
    let s = secs.max(0.0).round() as u64;
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

impl SkipCfg {
    /// The intro times as typed: "0:00-1:30".
    pub fn intro_text(&self) -> String {
        self.intro.map(|(a, b)| format!("{}-{}", fmt_clock(a), fmt_clock(b))).unwrap_or_default()
    }

    /// The outro time as typed: "last 1:45" (before the end) or "21:30" (from the start).
    pub fn outro_text(&self) -> String {
        match self.outro {
            Some(t) if self.outro_from_end => format!("last {}", fmt_clock(t)),
            Some(t) => fmt_clock(t),
            None => String::new(),
        }
    }

    /// "0:00-1:30": start and end, end after start. Empty text clears the times.
    pub fn parse_intro(text: &str) -> Result<Option<(f64, f64)>, ()> {
        let text = text.trim();
        if text.is_empty() {
            return Ok(None);
        }
        let (a, b) = text.split_once(['-', '\u{2013}']).ok_or(())?;
        let (a, b) = (parse_clock(a).ok_or(())?, parse_clock(b).ok_or(())?);
        if b > a { Ok(Some((a, b))) } else { Err(()) }
    }

    /// "last 1:45" or "21:30". Returns the time and whether it counts from the end.
    pub fn parse_outro(text: &str) -> Result<Option<(f64, bool)>, ()> {
        let text = text.trim().to_lowercase();
        if text.is_empty() {
            return Ok(None);
        }
        match text.strip_prefix("last") {
            Some(rest) => parse_clock(rest).filter(|t| *t > 0.0).map(|t| Some((t, true))).ok_or(()),
            None => parse_clock(&text).filter(|t| *t > 0.0).map(|t| Some((t, false))).ok_or(()),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EpState {
    Watched,
    /// On the torrent's skip list (filler).
    Skipped,
    Playing,
    /// Playing while it is still downloading.
    Streaming,
    /// Download paused by the user.
    Paused,
    /// Fully downloaded.
    Ready,
    /// Inside the download window.
    Downloading,
    #[default]
    Queued,
    /// Its torrent has no episode in the download window yet: nothing of it downloads.
    Waiting,
}

#[derive(Clone, Debug, Default)]
pub struct EpView {
    pub id: EpId,
    pub state: EpState,
    /// Episode number detected from the file name (what the skip list matches).
    pub number: Option<u32>,
    /// Season, when the file names of this torrent make the seasons clear.
    pub season: Option<u32>,
    /// Length in seconds, known once the episode was opened (0 = not known).
    pub dur: f64,
    pub name: String,
    pub size: u64,
    /// Bytes on disk.
    pub downloaded: u64,
    /// Full path of the file.
    pub path: String,
    /// 0.0..=1.0
    pub progress: f32,
    /// Saved resume position in seconds, 0 when none.
    pub resume: f64,
    /// A file opened from disk: never downloaded, never deleted.
    pub local: bool,
}

/// Where things live on disk.
#[derive(Clone, Debug)]
pub struct Paths {
    /// settings.json / state.json
    pub data_dir: std::path::PathBuf,
    /// Default download folder when settings.download_dir is empty.
    pub default_download_dir: std::path::PathBuf,
    /// Folder holding mpv/mpv.exe and shaders/*.glsl (next to the exe).
    pub resource_dir: std::path::PathBuf,
}

/// One torrent in the file chooser.
#[derive(Clone, Debug, Default)]
pub struct ChooseView {
    pub id: usize,
    pub name: String,
    /// Metadata resolved: `files` is filled.
    pub ready: bool,
    /// Just added (cancel removes it), as opposed to re-editing a queued torrent.
    pub fresh: bool,
    pub error: Option<String>,
    /// Every file in natural order.
    pub files: Vec<ChooseFile>,
}

#[derive(Clone, Debug, Default)]
pub struct ChooseFile {
    pub file_id: usize,
    /// Path inside the torrent.
    pub name: String,
    pub size: u64,
    pub number: Option<u32>,
    /// Some(n) in a torrent with two or more seasons, Some(0) for a special, else None.
    pub season: Option<u32>,
    pub special: bool,
    pub video: bool,
    /// Current choice (episodes by default, specials not).
    pub checked: bool,
}
