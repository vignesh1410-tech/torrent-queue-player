//! Torrent queue, download window, mpv process + IPC, watched-episode cleanup.
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui;
use librqbit::api::TorrentIdOrHash;
use librqbit::{AddTorrent, AddTorrentOptions, ManagedTorrent, Session, SessionOptions};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::net;
use crate::keys;
use crate::pad;
use crate::phone;
use crate::power;
use crate::update;
use crate::upnp;
use crate::stream::{self, Registry};
use crate::types::*;

type Handle = Arc<ManagedTorrent>;

/// TCP port for incoming peers.
const LISTEN_PORT: u16 = 42420;
/// One block: a lower speed limit makes librqbit drop the peer instead of slowing it.
const MIN_LIMIT_BPS: u32 = 16 * 1024;

const VIDEO_EXT: &[&str] = &["mkv", "mp4", "avi", "webm", "mov", "m4v", "ts", "wmv", "flv", "mpg", "mpeg"];

fn shader_files(preset: &str) -> &'static [&'static str] {
    match preset {
        "fast" => &["Anime4K_Clamp_Highlights", "Anime4K_Restore_CNN_S", "Anime4K_Upscale_CNN_x2_S"],
        "balanced" => &[
            "Anime4K_Clamp_Highlights", "Anime4K_Restore_CNN_M", "Anime4K_Upscale_CNN_x2_M",
            "Anime4K_AutoDownscalePre_x2", "Anime4K_AutoDownscalePre_x4", "Anime4K_Upscale_CNN_x2_S",
        ],
        "quality" => &[
            "Anime4K_Clamp_Highlights", "Anime4K_Restore_CNN_L", "Anime4K_Upscale_CNN_x2_L",
            "Anime4K_AutoDownscalePre_x2", "Anime4K_AutoDownscalePre_x4", "Anime4K_Upscale_CNN_x2_M",
        ],
        "ultra" => &[
            "Anime4K_Clamp_Highlights", "Anime4K_Restore_CNN_VL", "Anime4K_Upscale_CNN_x2_VL",
            "Anime4K_AutoDownscalePre_x2", "Anime4K_AutoDownscalePre_x4", "Anime4K_Upscale_CNN_x2_M",
        ],
        "soft" => &[
            "Anime4K_Clamp_Highlights", "Anime4K_Restore_CNN_Soft_M", "Anime4K_Upscale_CNN_x2_M",
            "Anime4K_AutoDownscalePre_x2", "Anime4K_AutoDownscalePre_x4", "Anime4K_Upscale_CNN_x2_S",
        ],
        "denoise" => &[
            "Anime4K_Clamp_Highlights", "Anime4K_Upscale_Denoise_CNN_x2_M",
            "Anime4K_AutoDownscalePre_x2", "Anime4K_AutoDownscalePre_x4", "Anime4K_Upscale_CNN_x2_S",
        ],
        // not Anime4K: keeps texture and grain, no denoise
        "detail" => &["FSRCNNX_x2_16-0-4-1", "adaptive-sharpen"],
        "detail8" => &["FSRCNNX_x2_8-0-4-1", "adaptive-sharpen"],
        // vendor upscalers as shaders: run on any GPU
        "fsr" => &["FSR"],
        "nis" => &["NVScaler"],
        _ => &[],
    }
}

/// RTX Video is in use for this preset name or custom stack key.
fn is_rtx(key: &str) -> bool {
    key == "rtx" || Stack::from_key(key).is_some_and(|s| s.upscale == "rtx")
}

/// Sleep timer: what ends playback.
#[derive(Clone, Copy, Debug, PartialEq)]
enum SleepMode {
    /// Playback pauses at this time.
    Until(Instant),
    /// Nothing starts after this many more episodes have ended.
    Episodes(u32),
}

pub struct Backend {
    pub view: Arc<Mutex<View>>,
    pub settings: Settings,
    /// HWND of the child window mpv renders into (0 = none, mpv opens its own window).
    pub video_hwnd: Arc<AtomicIsize>,
    /// mpv's `fullscreen` property; the app window follows it.
    pub fullscreen: Arc<AtomicBool>,
    /// Things the on-video menu or a key asked the window to do ("open-file", "toggle-playlist", ...).
    pub requests: Arc<Mutex<Vec<String>>>,
    tx: UnboundedSender<Msg>,
}

impl Backend {
    pub fn send(&self, c: Cmd) {
        let _ = self.tx.send(Msg::Cmd(c));
    }

    /// A sender for other threads (the Windows media panel).
    pub fn sender(&self) -> CmdSender {
        CmdSender(self.tx.clone())
    }
}

#[derive(Clone)]
pub struct CmdSender(UnboundedSender<Msg>);

impl CmdSender {
    pub fn send(&self, c: Cmd) {
        let _ = self.0.send(Msg::Cmd(c));
    }
}

enum Msg {
    Cmd(Cmd),
    Added { src: usize, res: Result<Handle, String> },
    Prop(String, Value),
    Eof,
    /// `script-message tqp <args>` from the on-video controls and menu.
    Remote(Vec<String>),
    MpvExit(u64),
    /// Debounced: draw a paused picture again.
    Redraw,
    /// A short text on the video.
    Note(String),
    /// A preset change that needs the episode opened again.
    Preset(String),
    /// mpv logged that the driver refused RTX Video.
    VsrFail(String),
    /// A clip was saved (or not): text for the note on the video.
    Clip(String),
    /// Answer of the release check; true = asked for with the button.
    UpdChecked(Result<Option<update::Release>, String>, bool),
    UpdProgress(String),
    /// The new version is unpacked in this folder, or why not.
    UpdFetched(Result<PathBuf, String>),
    Filler(FillerResult),
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct Saved {
    sources: Vec<SavedSource>,
    watched: Vec<String>,
    resume: HashMap<String, f64>,
    paused_eps: Vec<String>,
    pinned: Vec<String>,
    /// Videos opened from disk (full paths).
    local: Vec<String>,
    /// Episode that was open at last exit (key).
    last: Option<String>,
    /// Intro and outro skipping for the "Local files" list.
    local_skips: SkipCfg,
    /// Opened lately, newest first: what to add again, and a name.
    recent: Vec<(String, String)>,
    /// Bookmarks per episode (key), seconds from the start.
    bookmarks: HashMap<String, Vec<f64>>,
    /// Watch history, one entry per day, oldest first.
    history: Vec<DayStat>,
    /// Length of each episode that was opened, in seconds (by key).
    durations: HashMap<String, f64>,
    /// Bytes moved per network adapter on `net_day` (several networks).
    net_day: String,
    net_used: HashMap<String, u64>,
    /// Picture, sound and subtitle style per show (torrent hash, or "local").
    profiles: HashMap<String, Profile>,
    /// Style for a show that has none of its own yet.
    profile_default: Option<Profile>,
}

#[derive(Serialize, Deserialize, Clone)]
struct SavedSource {
    input: String,
    dir: String,
    #[serde(default)]
    paused: bool,
    #[serde(default)]
    skip: String,
    #[serde(default)]
    skips: SkipCfg,
    /// File indexes chosen when the torrent was added; None = every video file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    included: Option<Vec<usize>>,
    /// "Download everything" and its hours.
    #[serde(default)]
    everything: bool,
    #[serde(default)]
    every_from: String,
    #[serde(default)]
    every_to: String,
}

#[derive(Clone)]
struct EpFile {
    file_id: usize,
    video: bool,
    name: String,
    rel: PathBuf,
    len: u64,
    number: Option<u32>,
    /// Some(n) in a torrent with two or more seasons, Some(0) for a special, else None.
    season: Option<u32>,
    /// Sorted after the numbered seasons and not chosen unless the user ticks it.
    special: bool,
    /// Where the file starts inside the torrent's data.
    offset: u64,
}

struct Source {
    id: usize,
    input: String,
    dir: String,
    handle: Option<Handle>,
    hash: String,
    name: String,
    error: Option<String>,
    files: Vec<EpFile>,
    applied: Option<HashSet<usize>>,
    skip: String,
    /// File ids of the filler episodes, worked out from `skip`.
    skip_ids: HashSet<usize>,
    /// Filler episodes the user started by hand: they play like any other episode this session.
    forced: HashSet<usize>,
    /// Intro and outro skipping for every episode of this source.
    skips: SkipCfg,
    paused: bool,
    /// Every file of the torrent; `files` holds the chosen video files.
    all: Vec<EpFile>,
    /// Chosen file indexes; None = every video file.
    included: Option<HashSet<usize>>,
    /// Added but its files not confirmed yet: not in the queue, nothing downloads, not saved.
    fresh: bool,
    /// The file chooser is open for this torrent.
    choosing: bool,
    /// Torrent piece size in bytes (0 until the metadata is known).
    piece_len: u64,
    /// The "Local files" list: videos played from disk. No torrent, nothing is ever deleted.
    local: bool,
    /// Files were emptied while the torrent was busy: re-check it once nothing plays.
    stale: bool,
    /// The torrent lists web seeds (BEP 19), which librqbit cannot use.
    webseed: bool,
    /// "Download everything": every episode left is in the download selection, inside the hours.
    everything: bool,
    every_from: String,
    every_to: String,
    added: std::time::Instant,
}

impl Source {
    fn is_included(&self, f: &EpFile) -> bool {
        match &self.included {
            Some(set) => set.contains(&f.file_id),
            None => f.video && !f.special,
        }
    }

    /// Works out which files the filler text means. Called when the text or the file list changes.
    fn reskip(&mut self) {
        self.skip_ids = skip_ids(&self.skip, &self.all);
    }

    /// Rebuilds the episode list from the chosen files.
    fn select(&mut self) {
        self.files = self.all.iter().filter(|f| f.video && self.is_included(f)).cloned().collect();
        self.applied = None;
    }

    /// Chosen files that are not episodes (subtitles and the like): downloaded with the torrent.
    fn extras(&self) -> impl Iterator<Item = usize> + '_ {
        let chosen = self.included.is_some() && !self.fresh;
        self.all.iter().filter(move |f| chosen && !f.video && self.is_included(f)).map(|f| f.file_id)
    }

    /// A filler episode, unless the user started it by hand.
    fn skipped(&self, f: &EpFile) -> bool {
        self.skip_ids.contains(&f.file_id) && !self.forced.contains(&f.file_id)
    }

    fn key(&self, f: &EpFile) -> String {
        format!("{}|{}", self.hash, f.rel.to_string_lossy())
    }
}

#[derive(Default)]
struct Playback {
    pos: f64,
    dur: f64,
    percent: f64,
    paused: bool,
    eof: bool,
    buffering: bool,
    buffer_percent: f64,
    /// Timestamp up to which mpv has demuxed data.
    cache_time: f64,
    fps: f64,
    drops: i64,
    decoder_drops: i64,
    mistimed: i64,
    source_fps: f64,
    display_fps: f64,
    hwdec: String,
    size: String,
    /// Source height in pixels, 0 until known.
    height: i64,
    tracks: Vec<Track>,
    /// When the tracks of this file were first seen and the preferred ones chosen.
    tracks_at: Option<Instant>,
}

#[derive(Clone, Debug)]
struct Track {
    audio: bool,
    id: i64,
    lang: String,
    title: String,
    selected: bool,
}

/// The track a saved choice points at in this file: same language and title, else same
/// language, else same position.
fn resolve_pick(tracks: &[&Track], pick: &TrackPick) -> Option<i64> {
    let lang = |t: &&&Track| !pick.lang.is_empty() && t.lang.eq_ignore_ascii_case(&pick.lang);
    tracks
        .iter()
        .find(|t| lang(t) && t.title == pick.title)
        .or_else(|| tracks.iter().find(lang))
        .or_else(|| tracks.get(pick.ordinal))
        .map(|t| t.id)
}

/// First track in one of the wanted languages, in order of preference.
fn resolve_lang(tracks: &[&Track], codes: &[String]) -> Option<i64> {
    codes.iter().find_map(|c| tracks.iter().find(|t| t.lang.eq_ignore_ascii_case(c)).map(|t| t.id))
}

/// --alang / --slang value: the saved choice's language first, then the preferred language.
fn lang_arg(pick: &Option<TrackPick>, lang: &str) -> String {
    let mut codes: Vec<String> = pick.iter().filter(|p| !p.lang.is_empty()).map(|p| p.lang.to_lowercase()).collect();
    for c in lang_codes(lang) {
        if !codes.contains(&c) {
            codes.push(c);
        }
    }
    codes.join(",")
}

struct Core {
    paths: Paths,
    settings: Settings,
    session: Arc<Session>,
    registry: Registry,
    /// The phone page while it is on, the episode the phone took last, and why the page is off.
    phone_task: Option<tokio::task::JoinHandle<()>>,
    phone_mdns: Option<tokio::task::JoinHandle<()>>,
    phone_ep: Option<EpId>,
    /// Last position the phone sent, for the play time of the day, and when the state was saved.
    phone_last: Option<(EpId, f64, Instant)>,
    phone_saved: Instant,
    phone_url: String,
    phone_fixed: String,
    phone_note: String,
    port: u16,
    tx: UnboundedSender<Msg>,
    view: Arc<Mutex<View>>,
    ctx: egui::Context,
    sources: Vec<Source>,
    next_id: usize,
    watched: HashSet<String>,
    resume: HashMap<String, f64>,
    mpv_path: Option<PathBuf>,
    shader_dir: PathBuf,
    playing: Option<EpId>,
    playing_key: String,
    mpv_gen: u64,
    ipc: Option<UnboundedSender<String>>,
    pb: Playback,
    /// The picture for the Windows media panel: the episode it was taken from, when (it is
    /// published once mpv had time to write it), which of two files it went to, and the published one.
    thumb_ep: Option<EpId>,
    thumb_at: Option<Instant>,
    thumb_b: bool,
    now_thumb: Option<(EpId, PathBuf)>,
    stop_chain: bool,
    /// Downloads are stopped by the free-space limit.
    guard: bool,
    sleep: Option<SleepMode>,
    sleep_warned: bool,
    history: Vec<DayStat>,
    hist_at: Instant,
    durations: HashMap<String, f64>,
    /// A and B marks of mpv's A-B repeat, in seconds.
    ab: (Option<f64>, Option<f64>),
    /// File path or stream address of what plays (for clip export).
    play_src: String,
    /// Audio and subtitle track that play now (mpv ids).
    cur_tracks: (Option<i64>, Option<i64>),
    clip_note: String,
    /// Counts ticks between two passes over the Hidden attribute; 0 = pass now.
    hide_wait: u32,
    /// The night pair of speed limits is in use.
    night: bool,
    upd: UpdateView,
    upd_src: update::Source,
    upd_rel: Option<update::Release>,
    /// Unpacked new version, ready to be put in place.
    upd_new: Option<PathBuf>,
    /// The install was started with the Update button (it may stop playback).
    upd_clicked: bool,
    upd_swap_at: Option<Instant>,
    /// Most incoming connections from internet addresses counted in this run.
    incoming_seen: u32,
    net: Option<net::Proxy>,
    net_list: Vec<net::Adapter>,
    net_counters: HashMap<String, Arc<net::Counters>>,
    /// Counter values at the last tick, and the smoothed rates (down, up).
    net_prev: HashMap<String, (u64, u64)>,
    net_rate: HashMap<String, (f64, f64)>,
    net_day: String,
    net_used: HashMap<String, u64>,
    /// Bytes on disk per torrent, measured every 10 s.
    disk: HashMap<usize, u64>,
    profiles: HashMap<String, Profile>,
    profile_default: Option<Profile>,
    /// Show whose profile the settings hold now.
    profile_src: Option<String>,
    filler: Option<FillerResult>,
    /// "Next" card for the episode that plays: 0 not shown, 1 shown, 2 cancelled.
    next_card: u8,
    next_title: String,
    message: String,
    video_hwnd: Arc<AtomicIsize>,
    fullscreen: Arc<AtomicBool>,
    /// Picture-in-picture is on: mpv shows the short set of controls.
    pip: bool,
    /// Episodes whose download the user paused (keys).
    paused_eps: HashSet<String>,
    /// Episodes pulled into the download window by hand (keys).
    pinned: Vec<String>,
    /// Next was pressed: count the episode as watched whatever its position.
    force_finish: bool,
    /// Episode to start once its torrent finished (re)loading.
    pending_play: Option<EpId>,
    autoplay_test: bool,
    /// DXGI adapter name of the NVIDIA GPU, when mpv lists one.
    adapters: Vec<String>,
    settings_seq: u64,
    /// Last time the app itself set volume or mute (ignore mpv echoes shortly after).
    volume_set: std::cell::Cell<Instant>,
    test_bg: bool,
    /// Episode open now or at last exit (key); cleared when it is finished.
    last: Option<String>,
    /// Episode to bring back at start, once its torrent has loaded.
    resume_key: Option<String>,
    started_at: Instant,
    ticks: u64,
    /// The next play() opens paused (continue from last time).
    start_paused: bool,
    /// Track ids the app expects mpv to have selected (0 = none); another value means the user switched.
    expect_aid: std::cell::Cell<i64>,
    expect_sid: std::cell::Cell<i64>,
    requests: Arc<Mutex<Vec<String>>>,
    /// Episode to play once the current one has closed ("previous").
    after_exit: Option<EpId>,
    /// Intro and outro skipping of the "Local files" list while that list is empty.
    local_skips: SkipCfg,
    recent: Vec<(String, String)>,
    bookmarks: HashMap<String, Vec<f64>>,
    /// Skipping state of the file that plays.
    skip_run: SkipRun,
    /// Chapters of the file that plays (start time, title); None until mpv reports them.
    chapters: Option<Vec<(f64, String)>>,
    /// Last fullscreen change, and how many came from mpv and from the app window (test dump).
    fs_changed: Instant,
    fs_count: (u32, u32),
    /// A paused-picture redraw is already scheduled.
    redraw_pending: std::cell::Cell<bool>,
    /// Concrete preset whose shaders mpv has loaded now.
    applied_shader: std::cell::RefCell<String>,
    /// Dropped-frame count when the preset last changed, and when: judged 10 s later.
    drop_watch: std::cell::Cell<Option<(Instant, i64)>>,
    drop_note: String,
    play_estimate: String,
    /// Value of mpv's cache-pause-wait that is set now.
    cache_wait: f64,
    /// Scale factor of the RTX Video filter that is set in mpv now (0 = filter not set).
    vsr_scale: std::cell::Cell<f64>,
    /// The driver refused RTX Video in this run: what mpv logged.
    vsr_error: Option<String>,
    /// What "auto" resolved to last time (used until the next file's size is known).
    auto_last: String,
}

/// "auto" preset: gentle on SD (strong restore over-processes it), lighter as the source gets larger.
/// Scale factor for RTX Video: up to a 1080 px high picture, between 1x and 3x.
fn vsr_scale_for(height: i64) -> f64 {
    if height <= 0 {
        return 2.0;
    }
    ((1080.0 / height as f64).clamp(1.0, 3.0) * 100.0).round() / 100.0
}

fn auto_preset(height: i64) -> &'static str {
    if height <= 576 {
        // keeps painted backgrounds in wide shots; Soft flattens them
        "detail"
    } else if height <= 900 {
        "balanced"
    } else {
        "fast"
    }
}

fn norm_path(p: &str) -> String {
    p.replace('/', "\\").trim_end_matches('\\').to_string()
}

/// A path inside the app folder is stored relative to it, so the folder can be moved.
fn to_portable(base: &Path, p: &str) -> String {
    let (b, q) = (norm_path(&base.to_string_lossy()), norm_path(p));
    let (bl, ql) = (b.to_lowercase(), q.to_lowercase());
    if ql == bl {
        ".".into()
    } else if !bl.is_empty() && ql.starts_with(&(bl + "\\")) && q.is_char_boundary(b.len() + 1) {
        q[b.len() + 1..].to_string()
    } else {
        p.to_string()
    }
}

fn from_portable(base: &Path, p: &str) -> String {
    if p.is_empty() || Path::new(p).is_absolute() {
        p.to_string()
    } else if p == "." {
        base.to_string_lossy().into_owned()
    } else {
        base.join(p).to_string_lossy().into_owned()
    }
}

fn first_existing(cands: &[PathBuf]) -> Option<PathBuf> {
    cands.iter().find(|p| p.exists()).cloned()
}

fn is_video(p: &Path) -> bool {
    p.extension().and_then(|e| e.to_str()).is_some_and(|e| VIDEO_EXT.iter().any(|v| v.eq_ignore_ascii_case(e)))
}

fn collect_videos(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            if depth < 4 {
                collect_videos(&p, depth + 1, out);
            }
        } else if is_video(&p) {
            out.push(p);
        }
    }
}

struct Shared {
    requests: Arc<Mutex<Vec<String>>>,
    video_hwnd: Arc<AtomicIsize>,
    fullscreen: Arc<AtomicBool>,
}

pub fn start(ctx: egui::Context, paths: Paths) -> Backend {
    let _ = std::fs::create_dir_all(&paths.data_dir);
    let file = paths.data_dir.join("settings.json");
    let from_file = file.exists() || backup_of(&file).exists();
    let mut settings: Settings = read_json(&file);
    settings.fold_new_sections(from_file);
    if !settings.remember_speed {
        settings.speed = 1.0;
    }
    settings.download_dir = if settings.download_dir.is_empty() {
        paths.default_download_dir.to_string_lossy().into_owned()
    } else {
        from_portable(&paths.resource_dir, &settings.download_dir)
    };
    if settings.phone_token.len() < 32 {
        settings.phone_token = new_token();
    }
    let view = Arc::new(Mutex::new(View::default()));
    let (tx, rx) = unbounded_channel();
    let shared = Shared {
        requests: Default::default(),
        video_hwnd: Default::default(),
        fullscreen: Default::default(),
    };
    let backend = Backend {
        view: view.clone(),
        settings: settings.clone(),
        video_hwnd: shared.video_hwnd.clone(),
        fullscreen: shared.fullscreen.clone(),
        requests: shared.requests.clone(),
        tx: tx.clone(),
    };

    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime");
        rt.block_on(async move {
            // the updater has its own scripted test: the playback cases stay out of it
            if let (Some(dir), true, false) = (std::env::var_os("TQP_SELFTEST"), std::env::var_os("TQP_TEST_BG").is_some(), std::env::var_os("TQP_UPDATE_API").is_some() || std::env::var_os("TQP_UPDATE_AS").is_some()) {
                tokio::spawn(selftest(PathBuf::from(dir), paths.data_dir.clone(), tx.clone(), view.clone()));
            }
            tokio::spawn(instance_task(instance_pipe(&paths.resource_dir), tx.clone(), shared.requests.clone()));
            pad::GLOBAL_MEDIA.store(settings.media_global, AtomicOrdering::Relaxed);
            pad::CONTROLLER.store(settings.controller, AtomicOrdering::Relaxed);
            power::PAUSE_ON_LID.store(settings.pause_on_lid, AtomicOrdering::Relaxed);
            // background tests drive these with commands; real keys and controllers stay out of them
            if std::env::var_os("TQP_TEST_BG").is_none() {
                let to_core = tx.clone();
                pad::start(move |name| {
                    let _ = to_core.send(Msg::Cmd(Cmd::Pad(name.to_string())));
                });
                let to_core = tx.clone();
                power::start(move |name| {
                    let _ = to_core.send(Msg::Cmd(Cmd::Pad(name.to_string())));
                });
            }
            match Core::new(ctx, paths, settings, tx, view.clone(), shared).await {
                Ok(core) => core.run(rx).await,
                Err(e) => view.lock().unwrap().message = format!("The torrent engine did not start: {e:#}. Close other copies of the app, then start it again."),
            }
        });
    });
    backend
}

/// Removes the bookmark nearest to `at`, when one lies within half a second. A time that went
/// through a menu and back as text can differ in its last digits, so an exact match is not asked.
fn remove_bookmark(list: &mut Vec<f64>, at: f64) -> bool {
    let near = list.iter().enumerate().filter(|(_, t)| (**t - at).abs() <= 0.5).min_by(|a, b| (a.1 - at).abs().total_cmp(&(b.1 - at).abs())).map(|(i, _)| i);
    near.map(|i| list.remove(i)).is_some()
}

/// Positions in `ids` after `id` that are watched.
fn later_watched(ids: &[usize], id: usize, watched: impl Fn(usize) -> bool) -> Vec<usize> {
    match ids.iter().position(|x| *x == id) {
        Some(at) => (at + 1..ids.len()).filter(|i| watched(*i)).collect(),
        None => Vec::new(),
    }
}

/// The download window over the whole playlist in its order: the entry at `start` and the next
/// `prefetch` entries. `held(i)` leaves entry i out without using up a place. A torrent further
/// down the playlist gets nothing until the window reaches its first episode.
fn playlist_window<T: Clone>(order: &[T], start: usize, prefetch: usize, held: impl Fn(usize) -> bool) -> Vec<T> {
    order.iter().enumerate().skip(start).filter(|(i, _)| !held(*i)).take(prefetch + 1).map(|(_, e)| e.clone()).collect()
}

/// 32 hex digits from the system's random source, for the phone page address.
fn new_token() -> String {
    let mut b = [0u8; 16];
    if getrandom::fill(&mut b).is_err() {
        // never expected; the time still differs from run to run
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
        b.copy_from_slice(&t.to_le_bytes());
    }
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// uosc options in picture-in-picture: play/pause, next episode and the way back, nothing else.
const PIP_UOSC: [(&str, &str); 4] = [
    ("controls", "play-pause,command:skip_next:script-message tqp next?Next episode (this one counts as watched),space,command:open_in_full:script-message tqp mini?Back to the full window (Ctrl+M)"),
    ("controls_size", "30"),
    ("timeline_size", "24"),
    ("disable_elements", "volume"),
];

/// Value of a uosc option in the full window: the bundled uosc.conf, else uosc's default.
fn uosc_full(conf: &str, key: &str) -> String {
    conf.lines()
        .find_map(|l| l.trim().strip_prefix(key).and_then(|r| r.strip_prefix('=')))
        .map(str::to_string)
        .unwrap_or_else(|| uosc_default(key).to_string())
}

/// uosc's own default, for an option the bundled uosc.conf does not set.
fn uosc_default(key: &str) -> &'static str {
    match key {
        "controls_size" => "32",
        "timeline_size" => "40",
        _ => "",
    }
}

/// Self-test (TQP_SELFTEST=<folder>, only together with TQP_TEST_BG): drives the backend the way the
/// window and the on-video controls do, and writes one PASS or FAIL line per case to data/selftest.txt.
/// The folder holds `local/` (video files), `SelfTest.torrent`, and the torrent's data is expected
/// in the download folder already, so no network is needed.
async fn selftest(dir: PathBuf, data: PathBuf, tx: UnboundedSender<Msg>, view: Arc<Mutex<View>>) {
    let out = data.join("selftest.txt");
    let mut lines: Vec<String> = Vec::new();
    let mut failed = 0;
    let cmd = |c: Cmd| {
        let _ = tx.send(Msg::Cmd(c));
    };
    let remote = |args: &[&str]| {
        let _ = tx.send(Msg::Remote(args.iter().map(|a| a.to_string()).collect()));
    };
    let snap = || view.lock().unwrap().clone();
    // waits until `ok` holds for the published view, at most `secs`
    async fn until(view: &Arc<Mutex<View>>, secs: u64, ok: impl Fn(&View) -> bool) -> bool {
        let end = Instant::now() + Duration::from_secs(secs);
        loop {
            if ok(&view.lock().unwrap()) {
                return true;
            }
            if Instant::now() > end {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
    let state = || -> Value { std::fs::read(data.join("state.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default() };
    macro_rules! case {
        ($name:expr, $ok:expr) => {{
            let ok: bool = $ok;
            if !ok {
                failed += 1;
            }
            lines.push(format!("{} {}", if ok { "PASS" } else { "FAIL" }, $name));
            let _ = std::fs::write(&out, lines.join("\n") + "\n");
        }};
    }
    tokio::time::sleep(Duration::from_secs(3)).await;
    let before = snap().settings;
    let mut s = before.clone();
    s.ask_files = false;
    s.autoplay = true;
    s.autodelete = true;
    s.keep_seed = 0;
    s.shader = "off".into();
    s.after_queue = "close the app".into();
    s.prefetch = 1;
    s.min_free_gb = 0.0;
    s.next_card_secs = 10;
    s.per_show = true;
    cmd(Cmd::Settings(s.clone()));

    // ---- local files
    cmd(Cmd::Open { paths: vec![dir.join("local")], play: false });
    let local = |v: &View| v.episodes.iter().filter(|e| e.local && e.path.contains("selftest")).map(|e| e.id).collect::<Vec<_>>();
    case!("local folder: files join the playlist", until(&view, 10, |v| local(v).len() >= 2).await);
    let ids = local(&snap());
    let Some(&first) = ids.first() else {
        lines.push("FAIL self-test stopped: no local files".to_string());
        let _ = std::fs::write(&out, lines.join("\n") + "\n");
        return;
    };
    cmd(Cmd::Unwatch(first));
    tokio::time::sleep(Duration::from_secs(1)).await;
    cmd(Cmd::Play(Some(first)));
    case!("local file: playback starts", until(&view, 25, |v| v.playing == Some(first) && v.started && v.duration > 0.0).await);
    cmd(Cmd::Seek(8.0));
    case!("go to time: position follows", until(&view, 6, |v| v.pos >= 8.0 && v.pos < 14.0).await);
    remote(&["bookmark-add"]);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    case!("bookmark: stored in state.json", state()["bookmarks"].as_object().is_some_and(|m| m.values().any(|l| l.as_array().is_some_and(|l| !l.is_empty()))));
    remote(&["sleep", "min", "30"]);
    case!("sleep timer: set to 30 minutes", until(&view, 4, |v| v.sleep_note.starts_with("Sleep timer: pauses in 29:")).await);
    remote(&["sleep", "extend"]);
    case!("sleep timer: 15 minutes added", until(&view, 4, |v| v.sleep_note.starts_with("Sleep timer: pauses in 44:")).await);
    remote(&["sleep", "off"]);
    case!("sleep timer: off", until(&view, 4, |v| v.sleep_note.is_empty()).await);
    // one real minute: the timer has to pause playback by itself
    if snap().duration >= 90.0 {
        cmd(Cmd::Seek(2.0));
        remote(&["sleep", "min", "1"]);
        let set = Instant::now();
        let paused = until(&view, 80, |v| v.paused).await;
        case!("sleep timer: playback pauses after one real minute", paused && set.elapsed() >= Duration::from_secs(55) && snap().sleep_note.is_empty() && snap().playing == Some(first));
        cmd(Cmd::Pad("play-pause".into()));
        let _ = until(&view, 5, |v| !v.paused).await;
        cmd(Cmd::Seek(8.0));
        let _ = until(&view, 6, |v| v.pos >= 8.0).await;
    } else {
        lines.push(format!("INFO sleep timer over a real minute not run: the test file is {:.0} s long", snap().duration));
    }
    remote(&["save-clip", "2", "6"]);
    let saved = until(&view, 40, |v| v.clip_note.starts_with("Clip saved: ")).await;
    let clip = PathBuf::from(snap().clip_note.trim_start_matches("Clip saved: "));
    case!("clip: a file of 4 s is written", saved && std::fs::metadata(&clip).is_ok_and(|m| m.len() > 1000));
    if saved {
        let _ = std::fs::remove_file(&clip);
    }
    // the cases above took time: go back so that the file does not end during the next ones
    cmd(Cmd::Seek(8.0));
    remote(&["preset", "fsr"]);
    case!("preset from the menu: FSR is set", until(&view, 5, |v| v.applied_shader == "fsr" && v.settings.shader == "fsr").await);
    remote(&["preset", "detail"]);
    case!("preset from the menu: Detail is set", until(&view, 5, |v| v.applied_shader == "detail").await);
    remote(&["preset", "off"]);
    let b0 = snap().settings.brightness;
    remote(&["colour", "brightness", "1"]);
    case!("colour key: brightness changes by 1", until(&view, 4, |v| v.settings.brightness == b0 + 1).await);
    remote(&["colour", "reset"]);
    case!("colour reset: back to 0", until(&view, 4, |v| v.settings.brightness == 0 && v.settings.contrast == 0).await);
    cmd(Cmd::Key("SPACE".into()));
    case!("space: pauses", until(&view, 4, |v| v.paused).await);
    cmd(Cmd::Key("SPACE".into()));
    case!("space: plays again", until(&view, 4, |v| !v.paused).await);
    remote(&["window-size", "1"]);
    remote(&["hwdec", "no"]);
    case!("hardware decoding from the menu: saved", until(&view, 4, |v| v.settings.hwdec == "no").await);
    remote(&["hwdec", &before.hwdec]);
    cmd(Cmd::Seek(9.0));
    tokio::time::sleep(Duration::from_secs(2)).await;
    cmd(Cmd::Stop);
    case!("stop: nothing plays", until(&view, 8, |v| v.playing.is_none()).await);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    case!("stop: position is kept for next time", snap().episodes.iter().any(|e| e.id == first && e.resume > 5.0));

    // ---- torrent whose data is already in the download folder
    cmd(Cmd::Add(dir.join("SelfTest.torrent").to_string_lossy().into_owned()));
    let src = |v: &View| v.sources.iter().find(|s| !s.local && s.name == "SelfTest").map(|s| s.id);
    case!("torrent: added and its files are checked", until(&view, 40, |v| src(v).is_some_and(|id| v.episodes.iter().filter(|e| e.id.0 == id).count() >= 3)).await);
    if let Some(sid) = src(&snap()) {
        let eps = |v: &View| v.episodes.iter().filter(|e| e.id.0 == sid).map(|e| e.id).collect::<Vec<_>>();
        let t = eps(&snap());
        for id in &t {
            cmd(Cmd::Unwatch(*id));
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
        case!("torrent: first episode is complete on disk", until(&view, 40, |v| v.episodes.iter().any(|e| e.id == t[0] && e.progress >= 0.999)).await);
        // intro 2 s to 6 s is skipped when playback enters it
        let skips = SkipCfg { intro_on: true, intro: Some((2.0, 6.0)), ..Default::default() };
        // download everything: all 3 files join the download selection, and leave it outside the hours
        let wanted = |v: &View| v.sources.iter().find(|s| Some(s.id) == src(v)).map(|s| s.wanted).unwrap_or(0);
        tokio::time::sleep(Duration::from_secs(3)).await;
        let usual = wanted(&snap());
        cmd(Cmd::SetEverything(sid, true, String::new(), String::new()));
        case!("download everything: every episode left is selected", usual < 3 && until(&view, 10, |v| wanted(v) == 3 && v.sources.iter().find(|s| Some(s.id) == src(v)).is_some_and(|s| s.every_now)).await);
        let hm = |m: u16| format!("{:02}:{:02}", m % 1440 / 60, m % 60);
        let clock = local_minutes();
        cmd(Cmd::SetEverything(sid, true, hm(clock + 120), hm(clock + 180)));
        case!("download everything: waits outside its hours", until(&view, 10, |v| wanted(v) == usual && v.sources.iter().find(|s| Some(s.id) == src(v)).is_some_and(|s| s.everything && !s.every_now)).await);
        cmd(Cmd::SetEverything(sid, false, String::new(), String::new()));
        // speed limits by time of day
        let mut l = snap().settings;
        l.sched_on = true;
        l.night_start = hm(clock + 1439);
        l.day_start = hm(clock + 120);
        cmd(Cmd::Settings(l.clone()));
        case!("limits by time: the night pair is in use inside its hours", until(&view, 5, |v| v.limit_set == "Night limits").await);
        l.night_start = hm(clock + 120);
        l.day_start = hm(clock + 1439);
        cmd(Cmd::Settings(l.clone()));
        case!("limits by time: the day pair is in use outside them", until(&view, 5, |v| v.limit_set == "Day limits").await);
        l.sched_on = false;
        cmd(Cmd::Settings(l));
        case!("port check: the app says what it sees", until(&view, 5, |v| v.limit_set.is_empty() && !v.port_note.is_empty()).await);
        cmd(Cmd::SetSkips(sid, skips));
        cmd(Cmd::Play(Some(t[0])));
        case!("torrent: episode 1 streams and starts", until(&view, 30, |v| v.playing == Some(t[0]) && v.started).await);
        let started = Instant::now();
        let jumped = until(&view, 5, |v| v.pos >= 6.0).await;
        case!("skip intro: playback jumps past the intro", jumped && started.elapsed() < Duration::from_secs(5));
        remote(&["skip-undo"]);
        case!("undo skip: back before the intro end", until(&view, 4, |v| v.pos < 6.0).await);
        let dur = snap().duration;
        cmd(Cmd::Seek((dur - 9.0).max(0.0)));
        case!("next card: shows the name of episode 2 before the end", until(&view, 5, |v| v.next_title.contains("02")).await);
        remote(&["next-now"]);
        case!("autoplay: episode 2 starts after episode 1 ends", until(&view, 25, |v| v.playing == Some(t[1]) && v.started).await);
        case!("watched: episode 1 is marked", snap().episodes.iter().any(|e| e.id == t[0] && e.state == EpState::Watched));
        tokio::time::sleep(Duration::from_secs(3)).await;
        let file1 = snap().episodes.iter().find(|e| e.id == t[0]).map(|e| PathBuf::from(&e.path));
        case!(
            "delete after watching: episode 1 no longer takes its full size on disk",
            file1.as_ref().is_some_and(|p| !p.exists() || std::fs::metadata(p).is_ok_and(|m| allocated(p) < m.len()))
        );
        // per-show profile: the torrent gets its own preset, the local files keep theirs
        remote(&["preset", "nis"]);
        let _ = until(&view, 5, |v| v.settings.shader == "nis").await;
        // storage guard: a limit above the free space stops downloads, limit 0 lets them go on
        let mut g = snap().settings;
        g.min_free_gb = 1_000_000.0;
        cmd(Cmd::Settings(g.clone()));
        case!("free-space limit: downloads stop and the reason is shown", until(&view, 5, |v| v.guard.contains("limit is")).await);
        g.min_free_gb = 0.0;
        // from here on watched episodes stay on disk: "previous" needs the data, and the test has no peers
        g.autodelete = false;
        cmd(Cmd::Settings(g));
        case!("free-space limit off: the note goes away", until(&view, 5, |v| v.guard.is_empty()).await);
        remote(&["next"]);
        case!("next from the controls: episode 3 starts", until(&view, 25, |v| v.playing == Some(t[2]) && v.started).await);
        remote(&["prev"]);
        case!("previous: goes back one episode", until(&view, 40, |v| v.playing == Some(t[1]) && v.started).await);
        cmd(Cmd::Play(Some(t[2])));
        case!("play from the list while another episode plays: the player switches to it", until(&view, 40, |v| v.playing == Some(t[2]) && v.started).await);
        let was_watched = snap().episodes.iter().any(|e| e.id == t[1] && e.state == EpState::Watched);
        cmd(Cmd::Play(Some(t[1])));
        case!("play from the list while another episode plays: an earlier episode starts again", until(&view, 40, |v| v.playing == Some(t[1]) && v.started).await);
        lines.push(format!("INFO the earlier episode was {} before it started again", if was_watched { "watched" } else { "not watched" }));
        remote(&["next"]);
        let _ = until(&view, 25, |v| v.playing == Some(t[2]) && v.started).await;
        let _ = std::fs::remove_file(data.join("after-queue.txt"));
        let dur = snap().duration;
        cmd(Cmd::Seek((dur - 3.0).max(0.0)));
        case!("last episode ends: nothing plays", until(&view, 20, |v| v.playing.is_none()).await);
        let end = Instant::now() + Duration::from_secs(40);
        while Instant::now() < end && !data.join("after-queue.txt").exists() {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        case!("end of playlist: the countdown runs out and asks to close the app", std::fs::read_to_string(data.join("after-queue.txt")).is_ok_and(|t| t == "close the app"));
        // rewatch inside a torrent: episodes 2 and 3 are watched and their data is still on disk
        let both_watched = snap().episodes.iter().filter(|e| e.id == t[1] || e.id == t[2]).all(|e| e.state == EpState::Watched);
        cmd(Cmd::Play(Some(t[1])));
        case!("rewatch in a torrent: a watched episode starts again", both_watched && until(&view, 60, |v| v.playing == Some(t[1]) && v.started).await);
        case!("rewatch in a torrent: the watched episode after it is back in the playlist", snap().episodes.iter().any(|e| e.id == t[2] && e.state != EpState::Watched));
        let dur = snap().duration;
        cmd(Cmd::Seek((dur - 3.0).max(0.0)));
        case!("rewatch in a torrent: the next episode in order plays after it", until(&view, 40, |v| v.playing == Some(t[2]) && v.started).await);
        // a filler episode can still be played by hand
        cmd(Cmd::SkipFiller(t[1]));
        // episode 2 is watched here, so the row still says watched: the source's filler text tells
        let marked = until(&view, 5, |v| v.sources.iter().any(|s| s.id == t[1].0 && !s.skip.trim().is_empty())).await;
        cmd(Cmd::Play(Some(t[1])));
        case!("filler: a watched episode marked as filler plays when started by hand", marked && until(&view, 60, |v| v.playing == Some(t[1]) && v.started).await);
        let dur = snap().duration;
        cmd(Cmd::Seek((dur - 3.0).max(0.0)));
        case!("filler: the next episode in order plays after it", until(&view, 40, |v| v.playing == Some(t[2]) && v.started).await);
        cmd(Cmd::SetSkip(t[1].0, String::new()));
        // watch on phone: the page, the hand-off, the conversion, the position, the end, the name
        {
            async fn get_some(path: &str, want: usize) -> (u16, Vec<u8>) {
                let Ok(mut c) = tokio::net::TcpStream::connect(("127.0.0.1", phone::port())).await else { return (0, Vec::new()) };
                let _ = c.write_all(format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").as_bytes()).await;
                let (mut all, mut buf) = (Vec::new(), [0u8; 16384]);
                let deadline = tokio::time::Instant::now() + Duration::from_secs(40);
                while all.len() < want + 512 {
                    match tokio::time::timeout_at(deadline, c.read(&mut buf)).await {
                        Ok(Ok(n)) if n > 0 => all.extend_from_slice(&buf[..n]),
                        _ => break,
                    }
                }
                let at = all.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4).unwrap_or(all.len());
                let code = String::from_utf8_lossy(&all[..at]).split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
                (code, all[at..].to_vec())
            }
            async fn mdns_ask(name: &str) -> bool {
                let Ok(s) = tokio::net::UdpSocket::bind("0.0.0.0:0").await else { return false };
                let mut q = vec![0x77, 0x77, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
                for l in name.split('.') {
                    q.push(l.len() as u8);
                    q.extend_from_slice(l.as_bytes());
                }
                q.extend_from_slice(&[0, 0, 1, 0, 1]);
                let _ = s.set_multicast_loop_v4(true);
                for _ in 0..3 {
                    let _ = s.send_to(&q, "224.0.0.251:5353").await;
                    let mut buf = [0u8; 512];
                    if let Ok(Ok((n, _))) = tokio::time::timeout(Duration::from_secs(1), s.recv_from(&mut buf)).await {
                        if n >= 16 && buf[0..2] == [0x77, 0x77] && buf[n - 6..n - 4] == [0, 4] {
                            return true;
                        }
                    }
                }
                false
            }
            async fn get(path: &str, range: Option<&str>) -> (u16, Vec<u8>) {
                let Ok(mut c) = tokio::net::TcpStream::connect(("127.0.0.1", phone::port())).await else { return (0, Vec::new()) };
                let extra = range.map(|r| format!("Range: {r}\r\n")).unwrap_or_default();
                let _ = c.write_all(format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{extra}\r\n", phone::port()).as_bytes()).await;
                let mut all = Vec::new();
                let _ = tokio::time::timeout(Duration::from_secs(20), c.read_to_end(&mut all)).await;
                let at = all.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4).unwrap_or(all.len());
                let code = String::from_utf8_lossy(&all[..at]).split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
                (code, all[at..].to_vec())
            }
            let mut g = snap().settings;
            g.phone = true;
            cmd(Cmd::Settings(g.clone()));
            let tok = g.phone_token.clone();
            let _ = until(&view, 5, |v| !v.phone_url.is_empty() || !v.phone_note.is_empty()).await;
            lines.push(format!("INFO phone page: {}{}", if snap().phone_url.is_empty() { "no address" } else { "address known" }, snap().phone_note));
            let name = snap().episodes.iter().find(|e| e.id == t[2]).map(|e| e.name.clone()).unwrap_or_default();
            let (code, body) = get(&format!("/{tok}/"), None).await;
            case!("phone: the page lists the playlist", code == 200 && tok.len() == 32 && String::from_utf8_lossy(&body).contains(&name));
            let (code, _) = get("/not-the-token/", None).await;
            case!("phone: a wrong link gets nothing", code == 404);
            let (code, body) = get(&format!("/{tok}/v/{}/{}", t[2].0, t[2].1), Some("bytes=0-99")).await;
            case!("phone: an episode streams with ranges", code == 206 && body.len() == 100);
            let (code, body) = get(&format!("/{tok}/go/{}/{}", t[2].0, t[2].1), None).await;
            let go: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
            case!("phone: taking the episode gives the PC's position", code == 200 && go["pos"].as_f64().is_some_and(|p| p > 0.0));
            case!("phone: the PC stops when the phone takes over", until(&view, 15, |v| v.playing.is_none()).await);
            let (code, head) = get_some(&format!("/{tok}/t/{}/{}?start=2", t[2].0, t[2].1), 64 * 1024).await;
            lines.push(format!("INFO phone conversion: {} bytes", head.len()));
            case!("phone: the episode converts to MP4 for the browser", code == 200 && head.len() >= 1024 && head.windows(4).take(64).any(|w| w == b"ftyp"));
            let (code, _) = get(&format!("/{tok}/pos/{}/{}?t=7.5", t[2].0, t[2].1), None).await;
            case!("phone: the PC keeps the phone's position", code == 200 && until(&view, 5, |v| v.episodes.iter().any(|e| e.id == t[2] && (e.resume - 7.5).abs() < 0.01)).await);
            let next = snap().episodes.iter().skip_while(|e| e.id != t[2]).skip(1).find(|e| !matches!(e.state, EpState::Watched | EpState::Skipped)).map(|e| e.id);
            let (code, body) = get(&format!("/{tok}/end/{}/{}", t[2].0, t[2].1), None).await;
            let end: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
            let got = end["next"]["s"].as_u64().zip(end["next"]["f"].as_u64()).map(|(s, f)| (s as usize, f as usize));
            case!(
                "phone: an episode that ends on the phone is watched, and the next one follows",
                code == 200 && got == next && until(&view, 5, |v| v.episodes.iter().any(|e| e.id == t[2] && e.state == EpState::Watched)).await
            );
            let (code, _) = get(&format!("/{tok}/continue"), None).await;
            case!("phone: links of earlier versions still work", code == 302);
            if snap().phone_fixed.is_empty() {
                lines.push("INFO phone: the name is not announced on this computer".into());
            } else {
                case!("phone: the computer answers for its fixed name", mdns_ask(phone::name()).await);
            }
            g.phone = false;
            cmd(Cmd::Settings(g));
            let _ = until(&view, 5, |v| v.phone_url.is_empty()).await;
            tokio::time::sleep(Duration::from_millis(500)).await;
            let (code, _) = get(&format!("/{tok}/"), None).await;
            case!("phone: switched off, the page is gone", code == 0);
            cmd(Cmd::Play(Some(t[2])));
            let _ = until(&view, 40, |v| v.playing == Some(t[2]) && v.started).await;
        }
        cmd(Cmd::Stop);
        let _ = until(&view, 8, |v| v.playing.is_none()).await;
        let locals: Vec<EpId> = snap().episodes.iter().filter(|e| e.local).map(|e| e.id).collect();
        locals.iter().for_each(|id| cmd(Cmd::Skip(*id)));
        let all_watched = until(&view, 5, |v| v.episodes.iter().filter(|e| e.local).all(|e| e.state == EpState::Watched)).await;
        cmd(Cmd::Play(Some(first)));
        case!("per-show style: local files get their own preset back", until(&view, 25, |v| v.playing == Some(first) && v.started && v.settings.shader == "off").await);
        case!("rewatch: the watched episodes after it are back in the playlist", all_watched && locals.len() > 1 && locals[0] == first && snap().episodes.iter().filter(|e| e.local && e.id != first).all(|e| e.state != EpState::Watched));
        cmd(Cmd::Stop);
        let _ = until(&view, 8, |v| v.playing.is_none()).await;
        cmd(Cmd::Skip(locals[1]));
        let marked = until(&view, 5, |v| v.episodes.iter().any(|e| e.id == locals[1] && e.state == EpState::Watched)).await;
        cmd(Cmd::Play(Some(first)));
        let _ = until(&view, 25, |v| v.playing == Some(first) && v.started).await;
        case!("rewatch: starting an episode that is not watched brings the watched ones after it back too", marked && snap().episodes.iter().any(|e| e.id == locals[1] && e.state != EpState::Watched));
        cmd(Cmd::Stop);
        let _ = until(&view, 8, |v| v.playing.is_none()).await;
        case!("per-show style: stored for both shows", state()["profiles"].as_object().is_some_and(|m| m.len() >= 2 && m.values().any(|p| p["shader"] == "nis")));
        // custom stack reaches mpv as a chain
        let mut c = snap().settings;
        c.shader = "custom".into();
        c.stack = Stack { clean: "none".into(), upscale: "fsr".into(), sharpen: "adaptive".into(), strength: 0.5 };
        cmd(Cmd::Play(Some(first)));
        let _ = until(&view, 25, |v| v.playing == Some(first) && v.started).await;
        cmd(Cmd::Settings(c.clone()));
        case!("custom stages: the stack is applied", until(&view, 6, |v| v.applied_shader == "custom:none:fsr:adaptive:0.50").await);
        c.shader = "off".into();
        cmd(Cmd::Settings(c));
        cmd(Cmd::Stop);
        let _ = until(&view, 8, |v| v.playing.is_none()).await;
        // hidden attribute on emptied files
        let emptied = |v: &View| v.episodes.iter().find(|e| e.id.0 == sid && e.state == EpState::Watched && is_hidden(Path::new(&e.path))).map(|e| (e.id, PathBuf::from(&e.path)));
        case!("hide emptied files: a watched file is hidden", until(&view, 12, |v| emptied(v).is_some()).await);
        let local_shown = |v: &View| v.episodes.iter().filter(|e| e.local).all(|e| !is_hidden(Path::new(&e.path)));
        case!("hide emptied files: files opened from disk are not touched", local_shown(&snap()));
        let mut h = snap().settings;
        h.hide_emptied = false;
        cmd(Cmd::Settings(h.clone()));
        case!("hide emptied files off: every file shows again", until(&view, 12, |v| v.episodes.iter().filter(|e| e.id.0 == sid).all(|e| !is_hidden(Path::new(&e.path)))).await);
        h.hide_emptied = true;
        cmd(Cmd::Settings(h));
        let again = until(&view, 12, |v| emptied(v).is_some()).await;
        if let Some((id, path)) = emptied(&snap()) {
            // unwatched, the file shows once it is in the download window; Download now puts it there
            cmd(Cmd::Unwatch(id));
            cmd(Cmd::Bulk(BulkOp::DownloadNow, vec![id]));
            case!("hide emptied files: Unwatch with Download now shows the file again", again && until(&view, 15, |_| !is_hidden(&path)).await);
            cmd(Cmd::Bulk(BulkOp::Skip, vec![id]));
            tokio::time::sleep(Duration::from_secs(2)).await;
        } else {
            case!("hide emptied files: Unwatch with Download now shows the file again", false);
        }
        cmd(Cmd::RemoveSource(sid));
        case!("remove torrent: it leaves the list", until(&view, 15, |v| src(v).is_none()).await);
        cmd(Cmd::ReopenLast);
        case!("open the most recent again: the removed torrent comes back", until(&view, 40, |v| src(v).is_some()).await);
        if let Some(again) = src(&snap()) {
            tokio::time::sleep(Duration::from_secs(2)).await;
            cmd(Cmd::RemoveSource(again));
            let _ = until(&view, 15, |v| src(v).is_none()).await;
        }
    }
    // ---- a key changed by the user, and the commands of the media keys and the controller
    cmd(Cmd::SetKeys(vec![("F7".into(), "cycle pause".into())]));
    cmd(Cmd::Unwatch(first));
    tokio::time::sleep(Duration::from_secs(1)).await;
    cmd(Cmd::Play(Some(first)));
    let up = until(&view, 25, |v| v.playing == Some(first) && v.started && !v.paused).await;
    let merged = std::fs::read_to_string(data.join("input-merged.conf")).unwrap_or_default();
    cmd(Cmd::Key("F7".into()));
    case!("shortcut editor: a key added by the user works in mpv", up && merged.contains("F7 cycle pause") && until(&view, 5, |v| v.paused).await);
    cmd(Cmd::Pad("play-pause".into()));
    case!("media keys and controller: play/pause resumes", until(&view, 5, |v| !v.paused).await);
    cmd(Cmd::Pad("pause".into()));
    case!("lid closed or screen off: playback pauses", until(&view, 5, |v| v.paused).await);
    cmd(Cmd::Pad("pause".into()));
    tokio::time::sleep(Duration::from_millis(600)).await;
    case!("lid closed or screen off: a second notice leaves it paused", snap().paused);
    cmd(Cmd::Pad("play-pause".into()));
    case!("lid closed or screen off: play/pause resumes afterwards", until(&view, 5, |v| !v.paused).await);
    let pos = snap().pos;
    cmd(Cmd::Pad("seek-forward".into()));
    case!("media keys and controller: seek goes 5 s forward", until(&view, 5, |v| v.pos >= pos + 4.0).await);
    cmd(Cmd::SetKeys(Vec::new()));
    cmd(Cmd::Pad("stop".into()));
    case!("media keys and controller: stop ends playback", until(&view, 8, |v| v.playing.is_none()).await);
    case!("shortcut editor: without changes there is no data/input.conf", !data.join("input.conf").exists());
    tokio::time::sleep(Duration::from_secs(1)).await;
    // ---- two torrents without data: the second one waits until the window reaches it
    {
        let locals: Vec<EpId> = snap().episodes.iter().filter(|e| e.local && !matches!(e.state, EpState::Watched | EpState::Skipped)).map(|e| e.id).collect();
        cmd(Cmd::Bulk(BulkOp::Skip, locals.clone()));
        cmd(Cmd::Add(dir.join("WaitA.torrent").to_string_lossy().into_owned()));
        let by = |v: &View, name: &str| v.sources.iter().find(|s| !s.local && s.name == name).cloned();
        let eps_of = |v: &View, id: usize| v.episodes.iter().filter(|e| e.id.0 == id).cloned().collect::<Vec<_>>();
        let a_ok = until(&view, 30, |v| by(v, "WaitA").is_some_and(|s| eps_of(v, s.id).len() == 3)).await;
        cmd(Cmd::Add(dir.join("WaitB.torrent").to_string_lossy().into_owned()));
        let b_ok = until(&view, 30, |v| by(v, "WaitB").is_some_and(|s| eps_of(v, s.id).len() == 6)).await;
        tokio::time::sleep(Duration::from_secs(4)).await;
        let v = snap();
        if let (true, true, Some(a), Some(b)) = (a_ok, b_ok, by(&v, "WaitA"), by(&v, "WaitB")) {
            let on_disk = eps_of(&v, b.id).iter().filter(|e| Path::new(&e.path).exists()).count();
            lines.push(format!("INFO second torrent: {on_disk} of 6 files exist on disk while it waits, {} bytes used", b.disk));
            case!(
                "second torrent: no file is selected while the first has more episodes left than the window holds",
                a.wanted == 2 && !a.waiting && b.wanted == 0 && b.waiting && eps_of(&v, b.id).iter().all(|e| e.state == EpState::Waiting)
            );
            // two of the first torrent's three episodes are done: the window (2 places) reaches the second torrent
            let a_eps = eps_of(&v, a.id);
            cmd(Cmd::Bulk(BulkOp::Skip, vec![a_eps[0].id, a_eps[1].id]));
            case!(
                "second torrent: its first episode is selected when the window reaches it",
                until(&view, 10, |v| by(v, "WaitB").is_some_and(|s| s.wanted == 1 && !s.waiting) && by(v, "WaitA").is_some_and(|s| s.wanted == 1)).await
            );
            let b_eps = eps_of(&snap(), b.id);
            let had = by(&snap(), "WaitB").map(|s| s.wanted).unwrap_or(9);
            cmd(Cmd::Bulk(BulkOp::DownloadNow, vec![b_eps[4].id]));
            case!("second torrent: Download now on one episode adds only that episode", until(&view, 10, |v| by(v, "WaitB").is_some_and(|s| s.wanted == had + 1)).await);
            cmd(Cmd::RemoveSource(a.id));
            cmd(Cmd::RemoveSource(b.id));
            let _ = until(&view, 15, |v| by(v, "WaitA").is_none() && by(v, "WaitB").is_none()).await;
        } else {
            case!("second torrent: both test torrents were added", false);
        }
        cmd(Cmd::Add(dir.join("TwoS.torrent").to_string_lossy().into_owned()));
        if until(&view, 30, |v| by(v, "TwoS").is_some_and(|s| !eps_of(v, s.id).is_empty())).await {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let v = snap();
            let two = by(&v, "TwoS").unwrap();
            let got: Vec<(Option<u32>, Option<u32>)> = eps_of(&v, two.id).iter().map(|e| (e.season, e.number)).collect();
            case!("seasons: the order is season then episode, and the special is not in the playlist", got == vec![(Some(1), Some(2)), (Some(1), Some(10)), (Some(2), Some(1)), (Some(2), Some(2))]);
            cmd(Cmd::SetSkip(two.id, "S2:1, 1".into()));
            let filler = |v: &View| eps_of(v, two.id).iter().filter(|e| e.state == EpState::Skipped).map(|e| (e.season, e.number)).collect::<Vec<_>>();
            case!("seasons: filler \"S2:1, 1\" marks S2 E1 and the first episode of the list", until(&view, 6, |v| filler(v) == vec![(Some(1), Some(2)), (Some(2), Some(1))]).await);
            cmd(Cmd::RemoveSource(two.id));
            let _ = until(&view, 15, |v| by(v, "TwoS").is_none()).await;
        } else {
            case!("seasons: the test torrent was added", false);
        }
        // a long series in one torrent
        let big = dir.join("Big.torrent");
        if big.exists() {
            let added = Instant::now();
            cmd(Cmd::Add(big.to_string_lossy().into_owned()));
            let listed = until(&view, 90, |v| by(v, "Big").is_some_and(|s| eps_of(v, s.id).len() == 500)).await;
            let took = added.elapsed().as_secs_f64();
            case!("500 episodes in one torrent: all are listed", listed);
            tokio::time::sleep(Duration::from_secs(3)).await;
            let v = snap();
            if let Some(s) = by(&v, "Big") {
                let numbers: Vec<u32> = eps_of(&v, s.id).iter().filter_map(|e| e.number).collect();
                case!("500 episodes in one torrent: numbered 1 to 500 in order", numbers == (1..=500).collect::<Vec<u32>>());
                case!("500 episodes in one torrent: only the episodes kept ahead are selected", s.wanted <= v.settings.prefetch + 1);
                lines.push(format!("INFO 500 episodes: listed after {took:.1} s, {} selected, {} bytes on disk", s.wanted, s.disk));
                cmd(Cmd::RemoveSource(s.id));
                let _ = until(&view, 30, |v| by(v, "Big").is_none()).await;
            }
        }
        for id in locals {
            cmd(Cmd::Unwatch(id));
        }
    }
    cmd(Cmd::Settings(before));
    tokio::time::sleep(Duration::from_secs(2)).await;
    case!("history: today has play time and finished episodes", state()["history"].as_array().and_then(|h| h.last()).is_some_and(|d| d["secs"].as_f64().unwrap_or(0.0) > 5.0 && d["eps"].as_u64().unwrap_or(0) >= 2));
    lines.push(format!("DONE {} cases, {} failed", lines.len(), failed));
    let _ = std::fs::write(&out, lines.join("\n") + "\n");
}

/// Listens for a second copy of the app: it sends one path or link per line, then exits.
async fn instance_task(name: String, tx: UnboundedSender<Msg>, requests: Arc<Mutex<Vec<String>>>) {
    use tokio::net::windows::named_pipe::ServerOptions;
    let mut first = true;
    loop {
        let Ok(server) = ServerOptions::new().first_pipe_instance(first).create(&name) else {
            // another copy in this folder owns the pipe
            return;
        };
        first = false;
        if server.connect().await.is_err() {
            continue;
        }
        let mut text = String::new();
        let mut reader = BufReader::new(server);
        let _ = tokio::time::timeout(Duration::from_secs(5), reader.read_to_string(&mut text)).await;
        let (mut files, mut links) = (Vec::new(), Vec::new());
        for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
            let p = PathBuf::from(line);
            if p.is_absolute() && p.exists() {
                files.push(p);
            } else if line.starts_with("magnet:") || line.starts_with("http") {
                links.push(line.to_string());
            }
        }
        if !files.is_empty() {
            let _ = tx.send(Msg::Cmd(Cmd::Open { paths: files, play: true }));
        }
        if !links.is_empty() {
            let _ = tx.send(Msg::Cmd(Cmd::Add(links.join("\n"))));
        }
        requests.lock().unwrap().push("focus".to_string());
    }
}

/// DHT state lives in the app's data folder and the DHT port of the last run is
/// reused. When that port is taken (another program, or a second copy of this
/// app), start again on a free port without the stored state.
///
/// With upload on, a TCP port is opened for incoming peers and forwarded on the router by UPnP
/// where the router allows it; without it only peers this computer connects to can be served.
async fn new_session(dl: &Path, data: &Path, upload: bool, proxy: Option<u16>) -> anyhow::Result<Arc<Session>> {
    // several networks: every outgoing peer connection goes through the proxy inside this app
    let connect = || proxy.map(|p| librqbit::ConnectionOptions { proxy_url: Some(format!("socks5://127.0.0.1:{p}")), ..Default::default() });
    use librqbit::dht::DhtPersistenceConfig;
    use librqbit::{DhtSessionConfig, ListenerOptions};
    let listen = |port: u16| ListenerOptions {
        listen_addr: (std::net::Ipv6Addr::UNSPECIFIED, port).into(),
        enable_upnp_port_forwarding: true,
        ..Default::default()
    };
    if upload {
        // a fixed port first (router forwards stay valid between runs), then any free one
        for port in [LISTEN_PORT, 0] {
            let o = SessionOptions {
                dht: Some(DhtSessionConfig {
                    bootstrap_addrs: None,
                    port: None,
                    persistence: Some(DhtPersistenceConfig { dump_interval: None, config_filename: Some(data.join("dht.json")) }),
                }),
                listen: Some(listen(port)),
                connect: connect(),
                ..Default::default()
            };
            if let Ok(s) = Session::new_with_opts(dl.to_path_buf(), o).await {
                return Ok(s);
            }
        }
    }
    let opts = |persist: bool| SessionOptions {
        disable_upload: !upload,
        dht: Some(DhtSessionConfig {
            bootstrap_addrs: None,
            port: None,
            persistence: persist
                .then(|| DhtPersistenceConfig { dump_interval: None, config_filename: Some(data.join("dht.json")) }),
        }),
        connect: connect(),
        ..Default::default()
    };
    match Session::new_with_opts(dl.to_path_buf(), opts(true)).await {
        Ok(s) => Ok(s),
        Err(_) => Ok(Session::new_with_opts(dl.to_path_buf(), opts(false)).await?),
    }
}

impl Core {
    async fn new(
        ctx: egui::Context,
        paths: Paths,
        settings: Settings,
        tx: UnboundedSender<Msg>,
        view: Arc<Mutex<View>>,
        shared: Shared,
    ) -> anyhow::Result<Self> {
        let dl = PathBuf::from(&settings.download_dir);
        std::fs::create_dir_all(&dl)?;
        let proxy = if settings.multi_net { net::start().await.ok() } else { None };
        let session = new_session(&dl, &paths.data_dir, settings.upload, proxy.as_ref().map(|p| p.port)).await?;
        let registry: Registry = Default::default();
        let port = stream::serve(registry.clone()).await?;

        let cwd = std::env::current_dir().unwrap_or_default();
        let mut mpv_cands = vec![
            paths.resource_dir.join("mpv").join("mpv.exe"),
            cwd.join("dist").join("mpv").join("mpv.exe"),
        ];
        if let Some(p) = std::env::var_os("MPV_PATH") {
            mpv_cands.insert(0, p.into());
        }
        if let Some(path) = std::env::var_os("PATH") {
            mpv_cands.extend(std::env::split_paths(&path).map(|d| d.join("mpv.exe")));
        }
        let mpv_path = first_existing(&mpv_cands);
        let shader_dir = first_existing(&[paths.resource_dir.join("shaders"), cwd.join("dist").join("shaders")])
            .unwrap_or_else(|| paths.resource_dir.join("shaders"));

        let saved: Saved = read_json(&paths.data_dir.join("state.json"));
        let settings_on_start = settings.on_start.clone();
        let mut core = Self {
            paths,
            settings,
            session,
            registry,
            phone_task: None,
            phone_mdns: None,
            phone_ep: None,
            phone_last: None,
            phone_saved: Instant::now(),
            phone_url: String::new(),
            phone_fixed: String::new(),
            phone_note: String::new(),
            port,
            tx,
            view,
            ctx,
            sources: Vec::new(),
            next_id: 1,
            watched: saved.watched.into_iter().collect(),
            resume: saved.resume,
            mpv_path,
            shader_dir,
            playing: None,
            playing_key: String::new(),
            mpv_gen: 0,
            ipc: None,
            pb: Playback::default(),
            thumb_ep: None,
            thumb_at: None,
            thumb_b: false,
            now_thumb: None,
            stop_chain: false,
            guard: false,
            sleep: None,
            sleep_warned: false,
            history: saved.history.clone(),
            hist_at: Instant::now(),
            durations: saved.durations.clone(),
            ab: (None, None),
            play_src: String::new(),
            cur_tracks: (None, None),
            clip_note: String::new(),
            hide_wait: 0,
            night: false,
            upd: UpdateView::default(),
            upd_src: update::Source::from_env(),
            upd_rel: None,
            upd_new: None,
            upd_clicked: false,
            upd_swap_at: None,
            incoming_seen: 0,
            net: proxy,
            net_list: Vec::new(),
            net_counters: HashMap::new(),
            net_prev: HashMap::new(),
            net_rate: HashMap::new(),
            net_day: saved.net_day,
            net_used: saved.net_used,
            disk: HashMap::new(),
            profiles: saved.profiles,
            profile_default: saved.profile_default,
            profile_src: None,
            filler: None,
            next_card: 0,
            next_title: String::new(),
            message: String::new(),
            video_hwnd: shared.video_hwnd,
            fullscreen: shared.fullscreen,
            pip: false,
            paused_eps: saved.paused_eps.into_iter().collect(),
            pinned: saved.pinned,
            force_finish: false,
            pending_play: None,
            autoplay_test: std::env::var_os("TQP_AUTOPLAY").is_some(),
            adapters: Vec::new(),
            settings_seq: 0,
            volume_set: std::cell::Cell::new(Instant::now() - Duration::from_secs(5)),
            test_bg: std::env::var_os("TQP_TEST_BG").is_some(),
            resume_key: saved.last.clone().filter(|_| settings_on_start != "do nothing"),
            last: saved.last,
            local_skips: saved.local_skips,
            recent: saved.recent,
            bookmarks: saved.bookmarks,
            skip_run: SkipRun::default(),
            chapters: None,
            started_at: Instant::now(),
            ticks: 0,
            start_paused: false,
            expect_aid: Default::default(),
            expect_sid: Default::default(),
            requests: shared.requests,
            after_exit: None,
            fs_changed: Instant::now(),
            fs_count: (0, 0),
            redraw_pending: Default::default(),
            applied_shader: Default::default(),
            drop_watch: Default::default(),
            drop_note: String::new(),
            play_estimate: String::new(),
            cache_wait: 3.0,
            vsr_scale: Default::default(),
            vsr_error: None,
            auto_last: "balanced".into(),
        };
        if std::env::var_os("TQP_MPV_LOG").is_none() {
            // old builds wrote a verbose mpv log here on every episode
            let _ = std::fs::remove_file(core.paths.data_dir.join("mpv.log"));
        }
        core.apply_limits();
        // leftovers of an update, then one question to GitHub (not right after an update)
        update::clean(&core.paths.resource_dir, &core.paths.data_dir);
        if core.settings.update_check_start && !std::env::args().any(|a| a == "--updated") {
            core.update_check(false);
        }
        core.adapters = core.mpv_path.as_deref().map(list_adapters).unwrap_or_default();
        // putting the saved playlist back is not "opening" something
        let recent = core.recent.clone();
        for s in saved.sources {
            let dir = from_portable(&core.paths.resource_dir, &s.dir);
            let before = core.sources.len();
            core.add_source(s.input, Some(dir), s.skip, s.paused, s.included, false);
            if core.sources.len() > before {
                core.sources[before].skips = s.skips;
                core.sources[before].everything = s.everything;
                core.sources[before].every_from = s.every_from;
                core.sources[before].every_to = s.every_to;
            }
        }
        if !saved.local.is_empty() {
            core.add_local(saved.local.iter().map(PathBuf::from).collect(), false);
        }
        core.recent = recent;
        Ok(core)
    }

    async fn run(mut self, mut rx: UnboundedReceiver<Msg>) {
        let mut iv = tokio::time::interval(Duration::from_secs(1));
        iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        self.phone_apply().await;
        loop {
            tokio::select! {
                _ = iv.tick() => self.tick().await,
                m = rx.recv() => match m {
                    None => break,
                    Some(m) => if self.handle(m).await { break },
                },
            }
        }
    }

    /// Starts or stops the phone page to match the setting.
    async fn phone_apply(&mut self) {
        if !self.settings.phone {
            for t in [self.phone_task.take(), self.phone_mdns.take()].into_iter().flatten() {
                t.abort();
            }
            self.phone_url.clear();
            self.phone_fixed.clear();
            self.phone_note.clear();
            return;
        }
        if self.phone_task.is_some() {
            return;
        }
        let to_core = self.tx.clone();
        let ph = Arc::new(phone::Phone {
            view: self.view.clone(),
            reg: self.registry.clone(),
            token: self.settings.phone_token.clone(),
            send: Box::new(move |c| {
                let _ = to_core.send(Msg::Cmd(c));
            }),
            mpv: self.mpv_path.clone(),
            stream_port: self.port,
            durs: Mutex::new(HashMap::new()),
            conv: std::sync::atomic::AtomicU64::new(0),
        });
        match phone::serve(phone::port(), ph).await {
            Ok(t) => {
                self.phone_task = Some(t);
                self.phone_note.clear();
                self.phone_url = match phone::lan_ip() {
                    Some(ip) => format!("http://{ip}:{}/{}/", phone::port(), self.settings.phone_token),
                    None => String::new(),
                };
                if self.phone_url.is_empty() {
                    self.phone_note = "This computer is not on a network. Connect it to the same Wi-Fi as the phone.".into();
                }
                // the fixed name: phones in the network ask for it, this computer answers
                match phone::mdns(phone::name()) {
                    Ok(t) => {
                        self.phone_mdns = Some(t);
                        self.phone_fixed = format!("http://{}:{}/{}/", phone::name(), phone::port(), self.settings.phone_token);
                    }
                    // port 5353 is taken for good: the address with the IP still works
                    Err(_) => {}
                }
            }
            Err(e) => self.phone_note = format!("The phone page could not start on port {}: {e}. Another program may use that port.", phone::port()),
        }
    }

    /// The phone reports where it is: the position is kept like the PC's own, the time counts as
    /// play time, and an episode played past the watched mark (or to its end) is watched.
    async fn phone_pos(&mut self, id: EpId, pos: f64, dur: f64, ended: bool) {
        // the PC plays it again: the PC's position counts
        if self.playing == Some(id) {
            return;
        }
        let Some(key) = self.key_of(id) else { return };
        if dur > 0.0 {
            self.durations.entry(key.clone()).or_insert(dur);
        }
        if let Some((last_id, last_pos, at)) = self.phone_last {
            let step = pos - last_pos;
            if last_id == id && step > 0.0 && step <= at.elapsed().as_secs_f64() + 5.0 {
                self.today().secs += step;
            }
        }
        self.phone_last = Some((id, pos, Instant::now()));
        let len = self.durations.get(&key).copied().unwrap_or(dur);
        let watched = ended || (len > 0.0 && pos / len * 100.0 >= self.settings.watched_percent);
        if watched {
            if !self.watched.contains(&key) {
                self.today().eps += 1;
            }
            if self.last.as_deref() == Some(key.as_str()) {
                self.last = None;
            }
            self.phone_ep = None;
            self.phone_last = None;
            self.mark_watched(&key);
            self.phone_saved = Instant::now();
            self.tick().await;
            return;
        }
        if pos > 5.0 {
            self.resume.insert(key.clone(), pos);
            self.last = Some(key);
        }
        self.phone_ep = Some(id);
        if self.phone_saved.elapsed() >= Duration::from_secs(15) {
            self.phone_saved = Instant::now();
            self.persist();
        }
    }

    fn persist(&self) {
        let saved = Saved {
            sources: self
                .sources
                .iter()
                .filter(|s| !s.fresh && !s.local)
                .map(|s| SavedSource {
                    input: s.input.clone(),
                    dir: to_portable(&self.paths.resource_dir, &s.dir),
                    skip: s.skip.clone(),
                    skips: s.skips.clone(),
                    paused: s.paused,
                    everything: s.everything,
                    every_from: s.every_from.clone(),
                    every_to: s.every_to.clone(),
                    included: s.included.as_ref().map(|set| {
                        let mut v: Vec<usize> = set.iter().copied().collect();
                        v.sort_unstable();
                        v
                    }),
                })
                .collect(),
            watched: self.watched.iter().cloned().collect(),
            resume: self.resume.clone(),
            paused_eps: self.paused_eps.iter().cloned().collect(),
            pinned: self.pinned.clone(),
            last: self.last.clone(),
            recent: self.recent.clone(),
            bookmarks: self.bookmarks.clone(),
            profiles: self.profiles.clone(),
            profile_default: self.profile_default.clone(),
            net_day: self.net_day.clone(),
            net_used: self.net_used.clone(),
            history: self.history.clone(),
            durations: self.durations.clone(),
            local_skips: self.sources.iter().find(|s| s.local).map(|s| s.skips.clone()).unwrap_or_else(|| self.local_skips.clone()),
            local: self
                .sources
                .iter()
                .filter(|s| s.local)
                .flat_map(|s| s.all.iter().map(|f| f.rel.to_string_lossy().into_owned()))
                .collect(),
        };
        let d = &self.paths.data_dir;
        if let Ok(b) = serde_json::to_vec_pretty(&saved) {
            let _ = write_atomic(&d.join("state.json"), &b);
        }
        let mut settings = self.settings.clone();
        settings.download_dir = to_portable(&self.paths.resource_dir, &settings.download_dir);
        if let Ok(b) = serde_json::to_vec_pretty(&settings) {
            let _ = write_atomic(&d.join("settings.json"), &b);
        }
    }

    // ---------- sources ----------

    fn add_source(&mut self, input: String, dir: Option<String>, skip: String, paused: bool, included: Option<Vec<usize>>, ask: bool) {
        let mut input = input.trim().to_string();
        if input.len() == 40 && input.chars().all(|c| c.is_ascii_hexdigit()) {
            input = format!("magnet:?xt=urn:btih:{input}");
        }
        if input.is_empty() || self.sources.iter().any(|s| s.input == input) {
            return;
        }
        self.remember(&input, "", false);
        let dir = dir.unwrap_or_else(|| self.settings.download_dir.clone());
        let _ = std::fs::create_dir_all(&dir);
        let id = self.next_id;
        self.next_id += 1;
        self.sources.push(Source {
            id,
            input: input.clone(),
            dir: dir.clone(),
            handle: None,
            hash: String::new(),
            name: "Fetching metadata...".into(),
            error: None,
            files: Vec::new(),
            applied: None,
            skip_ids: HashSet::new(),
            forced: HashSet::new(),
            skip,
            skips: SkipCfg::default(),
            paused,
            all: Vec::new(),
            included: included.map(|v| v.into_iter().collect()),
            fresh: ask,
            choosing: ask,
            piece_len: 0,
            local: false,
            stale: false,
            webseed: input.contains("&ws=") || input.contains("?ws="),
            everything: false,
            every_from: String::new(),
            every_to: String::new(),
            added: std::time::Instant::now(),
        });
        self.spawn_add(id, input, dir, paused);
        self.persist();
    }

    /// Videos from disk join the "Local files" list. Folders are searched for videos; .torrent files are added as torrents.
    /// Keeps the list of things opened lately. `front` moves an entry that is already listed to the top.
    fn remember(&mut self, input: &str, name: &str, front: bool) {
        match self.recent.iter().position(|r| r.0 == input) {
            Some(i) => {
                if !name.is_empty() {
                    self.recent[i].1 = name.to_string();
                }
                if front {
                    let r = self.recent.remove(i);
                    self.recent.insert(0, r);
                }
            }
            None => {
                self.recent.insert(0, (input.to_string(), name.to_string()));
                self.recent.truncate(12);
            }
        }
    }

    /// Adds again the most recent entry that is not in the playlist.
    fn reopen_last(&mut self) {
        let listed = |input: &str| {
            self.sources.iter().any(|s| s.input == input || (s.local && s.files.iter().any(|f| f.rel.starts_with(input))))
        };
        match self.recent.iter().find(|r| !listed(&r.0)).cloned() {
            Some((input, _)) => {
                let _ = self.tx.send(Msg::Cmd(Cmd::Add(input)));
            }
            None => self.mpv_send(json!(["show-text", "Everything opened lately is already in the playlist", 3000])),
        }
    }

    fn add_local(&mut self, paths: Vec<PathBuf>, play: bool) {
        let mut vids: Vec<PathBuf> = Vec::new();
        for p in &paths {
            if p.is_dir() || is_video(p) {
                let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                self.remember(&norm_path(&p.to_string_lossy()), &name, true);
            }
        }
        for p in paths {
            if p.is_dir() {
                collect_videos(&p, 0, &mut vids);
            } else if is_video(&p) {
                vids.push(p);
            } else if p.extension().is_some_and(|e| e.eq_ignore_ascii_case("torrent")) {
                self.add_source(p.to_string_lossy().into_owned(), None, String::new(), false, None, self.settings.ask_files);
            }
        }
        if vids.is_empty() {
            return;
        }
        if !self.sources.iter().any(|s| s.local) {
            let id = self.next_id;
            self.next_id += 1;
            self.sources.push(Source {
                id,
                input: "local:".into(),
                dir: String::new(),
                handle: None,
                hash: "local".into(),
                name: "Local files".into(),
                error: None,
                files: Vec::new(),
                applied: None,
                skip: String::new(),
                skip_ids: HashSet::new(),
                forced: HashSet::new(),
                skips: self.local_skips.clone(),
                paused: false,
                all: Vec::new(),
                included: None,
                fresh: false,
                choosing: false,
                piece_len: 0,
                local: true,
                stale: false,
                webseed: false,
                everything: false,
                every_from: String::new(),
                every_to: String::new(),
                added: std::time::Instant::now(),
            });
        }
        let Some(s) = self.sources.iter_mut().find(|s| s.local) else { return };
        let mut next = s.all.iter().map(|f| f.file_id + 1).max().unwrap_or(0);
        let mut first: Option<PathBuf> = None;
        // one spelling per file, so the same video is never listed twice
        let mut vids: Vec<PathBuf> = vids.iter().map(|p| PathBuf::from(p.to_string_lossy().replace('/', "\\"))).collect();
        vids.sort_by(|a, b| natural_cmp(&a.to_string_lossy(), &b.to_string_lossy()));
        vids.dedup();
        for p in vids {
            if first.is_none() {
                first = Some(p.clone());
            }
            let text = p.to_string_lossy().to_lowercase();
            if s.all.iter().any(|f| f.rel.to_string_lossy().to_lowercase() == text) {
                continue;
            }
            let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            s.all.push(EpFile {
                file_id: next,
                video: true,
                number: episode_number(&name),
                season: None,
                special: false,
                name,
                offset: 0,
                len: std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0),
                rel: p,
            });
            next += 1;
        }
        s.all.sort_by(|a, b| natural_cmp(&a.rel.to_string_lossy(), &b.rel.to_string_lossy()));
        s.reskip();
        s.files = s.all.clone();
        let target = first.and_then(|p| s.files.iter().find(|f| f.rel == p).map(|f| ((s.id, f.file_id), s.key(f))));
        if let Some((id, key)) = target.filter(|_| play && self.playing.is_none()) {
            self.watched.remove(&key);
            self.persist();
            self.play(Some(id));
        } else {
            self.persist();
        }
    }

    /// Starting an episode by hand: every earlier episode of the same torrent or list counts as
    /// watched (its data goes with the usual clean-up; local files are never deleted).
    fn mark_earlier(&mut self, id: EpId) {
        let Some(s) = self.sources.iter().find(|s| s.id == id.0) else { return };
        let ids: Vec<usize> = s.files.iter().map(|f| f.file_id).collect();
        let keys: Vec<String> = s.files.iter().filter(|f| earlier(&ids, id.1).contains(&f.file_id)).map(|f| s.key(f)).collect();
        if keys.iter().all(|k| self.watched.contains(k)) {
            return;
        }
        for k in &keys {
            self.set_watched(k);
        }
        self.persist();
    }

    fn is_local(&self, src: usize) -> bool {
        self.sources.iter().any(|s| s.id == src && s.local)
    }

    /// Every episode that can play, in playlist order (watched ones included).
    fn order(&self) -> Vec<EpId> {
        self.sources
            .iter()
            .filter(|s| !s.fresh)
            .flat_map(|s| s.files.iter().filter(|f| !s.skipped(f)).map(|f| (s.id, f.file_id)))
            .collect()
    }

    fn prev(&mut self) {
        let order = self.order();
        let Some(i) = self.playing.and_then(|p| order.iter().position(|e| *e == p)) else { return };
        if i > 0 {
            self.after_exit = Some(order[i - 1]);
            self.stop_chain = true;
            self.mpv_send(json!(["quit"]));
        }
    }

    fn spawn_add(&self, id: usize, input: String, dir: String, paused: bool) {
        let session = self.session.clone();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let opts = AddTorrentOptions {
                paused,
                only_files: Some(Vec::new()), // nothing downloads until the window selects it
                overwrite: true,
                output_folder: Some(dir),
                ..Default::default()
            };
            let add = if Path::new(&input).is_file() {
                AddTorrent::from_local_filename(&input)
            } else {
                Ok(AddTorrent::from_url(input.as_str()))
            };
            let res = match add {
                Ok(add) => session
                    .add_torrent(add, Some(opts))
                    .await
                    .map_err(|e| format!("{e:#}"))
                    .and_then(|r| r.into_handle().ok_or_else(|| "torrent not added".to_string())),
                Err(e) => Err(format!("{e:#}")),
            };
            let _ = tx.send(Msg::Added { src: id, res });
        });
    }

    /// Drops the torrent from the session (files stay) and adds it again, so
    /// librqbit re-checks the data on disk. Needed after a watched (emptied)
    /// episode is put back in the queue.
    async fn reload_source(&mut self, id: usize) {
        let Some(s) = self.sources.iter_mut().find(|s| s.id == id) else { return };
        let Some(h) = s.handle.take() else { return };
        s.applied = None;
        let (input, dir, paused) = (s.input.clone(), s.dir.clone(), s.paused);
        self.registry.lock().unwrap().remove(&id);
        let _ = self.session.delete(TorrentIdOrHash::Id(h.id()), false).await;
        drop(h);
        self.spawn_add(id, input, dir, paused);
    }

    /// (bytes on disk, length) of one file.
    fn file_have(&self, id: EpId) -> (u64, u64) {
        let Some(s) = self.sources.iter().find(|s| s.id == id.0) else { return (0, 0) };
        let len = s.files.iter().find(|f| f.file_id == id.1).map(|f| f.len).unwrap_or(0);
        let have = s
            .handle
            .as_ref()
            .and_then(|h| h.stats().file_progress.get(id.1).copied())
            .unwrap_or(0);
        (have, len)
    }

    /// While the playing episode is still downloading and not comfortably ahead
    /// of the play position, later episodes wait so they do not take its bandwidth.
    fn hold_prefetch(&self) -> bool {
        let Some(p) = self.playing else { return false };
        if self.is_local(p.0) {
            return false;
        }
        let (have, len) = self.file_have(p);
        if len == 0 || have >= len {
            return false;
        }
        let have_frac = have as f64 / len as f64;
        let ahead = (self.pb.cache_time - self.pb.pos).max(0.0);
        !(have_frac >= self.pb.percent / 100.0 + 0.10 && ahead >= 60.0)
    }

    /// Speed limits by time of day: whether the night pair applies now.
    fn night_now(&self) -> bool {
        let s = &self.settings;
        s.sched_on && matches!((parse_hm(&s.night_start), parse_hm(&s.day_start)), (Some(n), Some(d)) if n != d && in_window(local_minutes(), n, d))
    }

    /// Switches between the day and the night limits when their start time passes.
    fn sched_tick(&mut self) {
        let night = self.night_now();
        if night != self.night {
            self.night = night;
            self.apply_limits();
        }
    }

    /// Counts incoming connections from internet addresses over all torrents (every 5 s).
    fn port_tick(&mut self) {
        if self.ticks % 5 != 2 {
            return;
        }
        let mut n = 0u32;
        for live in self.sources.iter().filter_map(|s| s.handle.as_ref()).filter_map(|h| h.live()) {
            let Ok(filter) = serde_json::from_value(json!({ "state": "all" })) else { return };
            for (addr, peer) in live.per_peer_stats_snapshot(filter).peers {
                if public_addr(&addr) {
                    n += peer.counters.incoming_connections;
                }
            }
        }
        self.incoming_seen = self.incoming_seen.max(n);
    }

    /// What the app itself can tell about the port for incoming peers. No test site is asked.
    fn port_note(&self) -> Vec<String> {
        let Some(port) = self.session.announce_port() else {
            return vec!["No port is open for incoming peers. Upload is off, or it was off when the app started.".to_string()];
        };
        let seen = if self.incoming_seen > 0 {
            format!("TCP port {port} can be reached: at least {} incoming connections from internet addresses in this run.", self.incoming_seen)
        } else {
            format!("TCP port {port}: no incoming connection from an internet address in this run so far. This does not show that the port is closed. A peer has to try to connect first.")
        };
        let router = match upnp::state() {
            upnp::Upnp::Forwarded => "Router (UPnP): the router accepted the port forward.".to_string(),
            upnp::Upnp::Failed(e) => format!("Router (UPnP): the port forward failed: {e}"),
            upnp::Upnp::NoRouter => "Router (UPnP): no router answered the search. The port can still be open when it is forwarded by hand or the PC has a public address.".to_string(),
            upnp::Upnp::Unknown => "Router (UPnP): no answer yet.".to_string(),
        };
        vec![seen, router]
    }

    fn apply_limits(&self) {
        use std::num::NonZeroU32;
        let bps = |kbps: u32| NonZeroU32::new(if kbps == 0 { 0 } else { kbps.saturating_mul(1024).max(MIN_LIMIT_BPS) });
        let (down, up) = if self.night_now() {
            (self.settings.night_down_kbps, self.settings.night_up_kbps)
        } else {
            (self.settings.down_limit_kbps, self.settings.up_limit_kbps)
        };
        self.session.ratelimits.set_download_bps(bps(down));
        // upload switched off while running: the lowest limit librqbit can hold (off fully from the next start)
        let up = if self.settings.upload { bps(up) } else { NonZeroU32::new(MIN_LIMIT_BPS) };
        self.session.ratelimits.set_upload_bps(up);
    }

    async fn pause_source(&mut self, id: usize, pause: bool) {
        let guard = self.guard;
        let Some(s) = self.sources.iter_mut().find(|s| s.id == id) else { return };
        s.paused = pause;
        if let Some(h) = s.handle.clone() {
            // errors here only mean "already in that state"
            let _ = if pause || guard { self.session.pause(&h).await } else { self.session.unpause(&h).await };
        }
    }

    /// Several networks, once a second: rates and daily use per adapter, and which adapters the
    /// proxy may use now. The adapter list is read again every 5 s, so a hotspot that connects
    /// or a cable that is pulled shows up without a restart.
    fn net_tick(&mut self) {
        if self.ticks % 5 == 1 || self.net_list.is_empty() {
            self.net_list = net::adapters();
        }
        let Some(proxy) = &self.net else { return };
        let today = local_date();
        if self.net_day != today {
            self.net_day = today;
            self.net_used.clear();
        }
        let mut links = Vec::new();
        let mut strict = false;
        for a in &self.net_list {
            let c = self.net_counters.entry(a.name.clone()).or_default().clone();
            let now = (c.down.load(AtomicOrdering::Relaxed), c.up.load(AtomicOrdering::Relaxed));
            let prev = self.net_prev.insert(a.name.clone(), now).unwrap_or(now);
            let (d, u) = (now.0.saturating_sub(prev.0), now.1.saturating_sub(prev.1));
            let rate = self.net_rate.entry(a.name.clone()).or_default();
            *rate = (rate.0 * 0.7 + d as f64 * 0.3, rate.1 * 0.7 + u as f64 * 0.3);
            *self.net_used.entry(a.name.clone()).or_default() += d + u;
            let choice = self.settings.net_adapters.iter().find(|n| n.name == a.name);
            let ticked = choice.is_some_and(|n| n.use_it);
            strict |= ticked;
            let capped = choice.is_some_and(|n| net::cap_reached(n.metered, n.cap_gb, self.net_used[&a.name]));
            let usable = ticked && a.up && !capped;
            c.stop.store(!usable, AtomicOrdering::Relaxed);
            if let (true, Some(ip)) = (usable, a.ip) {
                links.push(net::Link { ip, rate: rate.0, c });
            }
        }
        proxy.shared.strict.store(strict, AtomicOrdering::Relaxed);
        *proxy.shared.links.lock().unwrap() = links;
        if self.ticks % 60 == 0 {
            self.persist();
        }
    }

    fn net_view(&self) -> Vec<NetView> {
        self.net_list
            .iter()
            .map(|a| {
                let choice = self.settings.net_adapters.iter().find(|n| n.name == a.name);
                let used = self.net_used.get(&a.name).copied().unwrap_or(0);
                let rate = self.net_rate.get(&a.name).copied().unwrap_or_default();
                let note = if !choice.is_some_and(|n| n.use_it) {
                    ""
                } else if !a.up {
                    "The link is down. This adapter is not used."
                } else if choice.is_some_and(|n| net::cap_reached(n.metered, n.cap_gb, used)) {
                    "The allowance for today is used up. This adapter is not used until tomorrow."
                } else if !a.gateway {
                    "This adapter has no gateway. It may not reach the internet."
                } else {
                    ""
                };
                NetView {
                    name: a.name.clone(),
                    kind: a.kind.to_string(),
                    ip: a.ip.map(|i| i.to_string()).unwrap_or_default(),
                    up: a.up,
                    gateway: a.gateway,
                    down_bps: rate.0,
                    up_bps: rate.1,
                    used,
                    conns: self.net_counters.get(&a.name).map(|c| c.active.load(AtomicOrdering::Relaxed)).unwrap_or(0),
                    note: note.to_string(),
                }
            })
            .collect()
    }

    fn free_bytes(&self) -> Option<u64> {
        fs4::available_space(&self.settings.download_dir).or_else(|_| fs4::available_space(&self.paths.data_dir)).ok()
    }

    /// Stops every torrent while the download drive has less free space than the limit, and
    /// starts them again once there is room (the user's own pauses stay as they are).
    async fn storage_guard(&mut self) {
        let low = guard_state(self.guard, self.free_bytes(), self.settings.min_free_gb);
        if low == self.guard && !(low && self.ticks % 10 == 0) {
            return;
        }
        self.guard = low;
        let handles: Vec<Handle> = self.sources.iter().filter(|s| !s.paused).filter_map(|s| s.handle.clone()).collect();
        for h in handles {
            let _ = if low { self.session.pause(&h).await } else { self.session.unpause(&h).await };
        }
    }

    fn guard_text(&self) -> String {
        if !self.guard {
            return String::new();
        }
        let free = self.free_bytes().unwrap_or(0) as f64 / 1e9;
        format!(
            "Downloads are stopped. The download drive has {free:.1} GB free and the limit is {} GB. Free some space, or lower the limit in Options, Downloads.",
            self.settings.min_free_gb
        )
    }

    fn profile_key(&self, src: usize) -> Option<String> {
        self.sources.iter().find(|s| s.id == src).map(|s| if s.hash.is_empty() { s.input.clone() } else { s.hash.clone() })
    }

    /// Keeps the profile of the show that plays equal to the settings.
    fn remember_profile(&mut self) {
        if !self.settings.per_show {
            return;
        }
        if let Some(k) = &self.profile_src {
            let now = Profile::of(&self.settings);
            if self.profiles.get(k) != Some(&now) {
                self.profiles.insert(k.clone(), now);
                self.persist();
            }
        }
    }

    /// Another show starts: its own style comes back (or the one set for all shows).
    fn switch_profile(&mut self, src: usize) {
        if !self.settings.per_show {
            return;
        }
        let Some(k) = self.profile_key(src) else { return };
        if self.profile_src.as_deref() == Some(k.as_str()) {
            return;
        }
        self.remember_profile();
        if let Some(p) = self.profiles.get(&k).or(self.profile_default.as_ref()).cloned() {
            p.apply(&mut self.settings);
            self.settings_seq += 1;
        }
        self.profile_src = Some(k);
    }

    /// "Next: ..." on the video shortly before the episode ends, with Play now and Cancel.
    fn next_card_check(&mut self) {
        let n = self.settings.next_card_secs as f64;
        if self.next_card != 0 || n <= 0.0 || !self.settings.autoplay || self.stop_chain || self.pb.dur <= n * 2.0 || self.sleep == Some(SleepMode::Episodes(1)) {
            return;
        }
        let Some(was) = self.playing else { return };
        // the episode ends where an outro that runs to the end begins
        let end = self.skip_ranges_now().iter().filter(|r| r.end).map(|r| r.from).fold(self.pb.dur, f64::min);
        if self.pb.pos < end - n || self.pb.pos >= end {
            return;
        }
        let pending: HashSet<EpId> = self.pending().into_iter().map(|e| e.0).collect();
        let Some(next) = next_after(&self.order(), &pending, Some(was)) else { return };
        let title = self
            .sources
            .iter()
            .find(|s| s.id == next.0)
            .and_then(|s| s.files.iter().find(|f| f.file_id == next.1))
            .map(|f| match ep_tag(f.season, f.number) {
                Some(tag) => format!("{tag}  \u{00B7}  {}", f.name),
                None => f.name.clone(),
            })
            .unwrap_or_default();
        self.next_card = 1;
        self.next_title = title.clone();
        let menu = json!({ "type": "tqp-next", "title": format!("Next: {title}"), "items": [
            { "title": "Play now", "icon": "skip_next", "value": "script-message tqp next-now" },
            { "title": "Cancel", "hint": "this one plays to its end, then playback stops", "value": "script-message tqp next-cancel" },
        ] });
        self.mpv_send(json!(["script-message-to", "uosc", "open-menu", menu.to_string()]));
    }

    fn filler_fetch(&mut self, src: usize, show: String) {
        let url = filler_url(&self.settings.filler_url, &show);
        let mut res = FillerResult { src, url: url.clone(), busy: true, ..Default::default() };
        if !url.starts_with("https://") || show.trim().is_empty() {
            res.busy = false;
            res.text = "Nothing was fetched. Enter a show name, and an address that starts with https://.".into();
            self.filler = Some(res);
            return;
        }
        self.filler = Some(res.clone());
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let got = async {
                let client = reqwest::Client::builder()
                    .timeout(Duration::from_secs(15))
                    .user_agent(concat!("TorrentQueuePlayer/", env!("CARGO_PKG_VERSION")))
                    .build()
                    .map_err(|e| e.to_string())?;
                let r = client.get(&url).send().await.map_err(|e| format!("{e}"))?;
                if !r.status().is_success() {
                    return Err(format!("the site answered {}", r.status().as_u16()));
                }
                let body = r.bytes().await.map_err(|e| e.to_string())?;
                if body.len() > 4_000_000 {
                    return Err("the page is larger than 4 MB".to_string());
                }
                parse_filler(&String::from_utf8_lossy(&body)).ok_or_else(|| "the page has no filler list".to_string())
            }
            .await;
            res.busy = false;
            match got {
                Ok(list) => {
                    res.ok = true;
                    res.text = list;
                }
                Err(e) => res.text = format!("No filler list was found: {e}. Check the show name, or type the episode numbers by hand."),
            }
            let _ = tx.send(Msg::Filler(res));
        });
    }

    /// Frees the disk space of one torrent file. A torrent piece can span two files: the bytes
    /// at the start and end that share a piece with a neighbouring file which is still wanted
    /// stay on disk, or that neighbour would fail its check and need the piece again.
    /// Returns true when data was removed.
    fn free(&self, id: EpId) -> bool {
        let Some(s) = self.sources.iter().find(|s| s.id == id.0 && !s.local) else { return false };
        let Some(f) = s.all.iter().find(|f| f.file_id == id.1) else { return false };
        let wanted = |g: &EpFile| {
            let key = s.key(g);
            g.len > 0 && s.is_included(g) && (!g.video || !(s.skipped(g) || self.watched.contains(&key) && !self.kept(s).contains(&g.file_id)))
        };
        let before = s.all.iter().filter(|g| g.offset < f.offset && g.len > 0).max_by_key(|g| g.offset);
        let after = s.all.iter().filter(|g| g.offset > f.offset && g.len > 0).min_by_key(|g| g.offset);
        let (head, tail) = edges(f.offset, f.len, s.piece_len);
        let head = if before.is_some_and(wanted) { head } else { 0 };
        let tail = if after.is_some_and(wanted) { tail } else { 0 };
        let path = Path::new(&s.dir).join(&f.rel);
        let Ok(meta) = std::fs::metadata(&path) else { return false };
        // already freed: nothing but the kept edges takes space
        if meta.len() == 0 || (head + tail < f.len && allocated(&path) <= head + tail + 128 * 1024) {
            return false;
        }
        if self.test_bg {
            use std::io::Write;
            if let Ok(mut log) = std::fs::OpenOptions::new().create(true).append(true).open(self.paths.data_dir.join("free.log")) {
                let _ = writeln!(log, "{} offset={} len={} piece={} keep head={head} tail={tail}", f.name, f.offset, f.len, s.piece_len);
            }
        }
        let Ok(file) = std::fs::OpenOptions::new().write(true).open(&path) else { return false };
        if head == 0 && tail == 0 {
            return file.set_len(0).is_ok();
        }
        if head + tail >= f.len {
            return false; // smaller than the pieces it shares: nothing to free
        }
        let used = allocated(&path);
        let to = (f.len - tail).min(meta.len());
        if to <= head {
            return false;
        }
        if !punch(&file, head, to) {
            let err = std::io::Error::last_os_error();
            // no sparse files on this drive: the start can stay, a kept end means waiting
            let cut = tail == 0 && file.set_len(head).is_ok();
            if self.test_bg {
                use std::io::Write;
                if let Ok(mut log) = std::fs::OpenOptions::new().create(true).append(true).open(self.paths.data_dir.join("free.log")) {
                    let _ = writeln!(log, "punch failed: {err}; cut to head: {cut}");
                }
            }
            return cut;
        }
        used > head + tail + 256 * 1024
    }

    fn key_of(&self, id: EpId) -> Option<String> {
        let s = self.sources.iter().find(|s| s.id == id.0)?;
        s.files.iter().find(|f| f.file_id == id.1).map(|f| s.key(f))
    }

    /// Puts a watched episode back. Returns false when it was not watched.
    async fn unwatch(&mut self, id: EpId) -> bool {
        let Some(key) = self.key_of(id) else { return false };
        if self.is_local(id.0) {
            // nothing to download again: it can play right away
            if self.playing != Some(id) && self.watched.remove(&key) {
                self.persist();
            }
            return false;
        }
        if self.playing.is_some_and(|p| p.0 == id.0) || !self.watched.remove(&key) {
            return false;
        }
        self.persist();
        self.reload_source(id.0).await;
        true
    }

    /// The user starts `id` by hand: that episode and the watched ones after it in the same list
    /// go back into the playlist, so playback continues in order from there. Returns true when
    /// the torrent is loading again and play has to wait.
    async fn rewatch_from(&mut self, id: EpId) -> bool {
        let Some(s) = self.sources.iter().find(|s| s.id == id.0) else { return false };
        let local = s.local;
        let ids: Vec<usize> = s.files.iter().map(|f| f.file_id).collect();
        let keys: Vec<String> = s.files.iter().map(|f| s.key(f)).collect();
        let mut later = false;
        // filler after it stays out: only the one started by hand plays
        let filler = s.skip_ids.clone();
        for i in later_watched(&ids, id.1, |i| self.watched.contains(&keys[i]) && !filler.contains(&ids[i])) {
            later |= self.watched.remove(&keys[i]);
        }
        if self.unwatch(id).await {
            return true;
        }
        if later {
            self.persist();
            // the episode itself was not watched: the torrent still has to pick the later files up again
            if !local && self.playing.is_none() {
                self.reload_source(id.0).await;
                return true;
            }
        }
        false
    }

    async fn on_added(&mut self, src: usize, res: Result<Handle, String>) {
        if let (Ok(h), Some(s)) = (&res, self.sources.iter().find(|s| s.id == src)) {
            if let Some(name) = h.name() {
                let input = s.input.clone();
                if let Some(r) = self.recent.iter_mut().find(|r| r.0 == input) {
                    r.1 = name;
                }
            }
        }
        let Some(s) = self.sources.iter_mut().find(|s| s.id == src) else {
            // removed while metadata was resolving
            if let Ok(h) = res {
                let _ = self.session.delete(TorrentIdOrHash::Id(h.id()), true).await;
            }
            return;
        };
        match res {
            Err(e) => {
                s.error = Some(e);
                s.name = "Error".into();
            }
            Ok(h) => {
                s.hash = h.info_hash().as_string();
                s.name = h.name().unwrap_or_else(|| s.hash.clone());
                let mut files = h
                    .with_metadata(|m| {
                        m.file_infos
                            .iter()
                            .enumerate()
                            .filter(|(_, f)| !f.attrs.padding)
                            .map(|(i, f)| EpFile {
                                file_id: i,
                                video: f
                                    .relative_filename
                                    .extension()
                                    .and_then(|e| e.to_str())
                                    .is_some_and(|e| VIDEO_EXT.iter().any(|v| v.eq_ignore_ascii_case(e))),
                                name: f
                                    .relative_filename
                                    .file_name()
                                    .map(|n| n.to_string_lossy().into_owned())
                                    .unwrap_or_default(),
                                rel: f.relative_filename.clone(),
                                len: f.len,
                                number: None,
                                season: None,
                                special: false,
                                offset: f.offset_in_torrent,
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                number_files(&mut files);
                if !files.iter().any(|f| f.video) {
                    s.error = Some("This torrent has no video files. Remove it and add another one.".into());
                }
                s.webseed |= h.with_metadata(|m| m.torrent_bytes.windows(10).any(|w| w == b"8:url-list")).unwrap_or(false);
                s.piece_len = h.with_metadata(|m| m.lengths().default_piece_length() as u64).unwrap_or(0);
                s.all = files;
                s.reskip();
                s.select();
                self.registry.lock().unwrap().insert(s.id, h.clone());
                s.handle = Some(h);
            }
        }
        if self.pending_play.is_some_and(|p| p.0 == src) {
            let id = self.pending_play.take();
            self.play(id);
        } else if self.autoplay_test {
            self.autoplay_test = false;
            self.play(None);
        }
        self.tick().await;
    }

    /// Applies the file chooser's result: only these files download and queue up.
    async fn confirm_source(&mut self, id: usize, files: Vec<usize>) {
        let playing = self.playing;
        let Some(s) = self.sources.iter_mut().find(|s| s.id == id) else { return };
        if s.handle.is_none() {
            return;
        }
        let mut set: HashSet<usize> = files.into_iter().filter(|i| s.all.iter().any(|f| f.file_id == *i)).collect();
        let busy = playing.is_some_and(|p| p.0 == id);
        if let Some(p) = playing.filter(|p| p.0 == id) {
            set.insert(p.1); // the episode on screen stays
        }
        // data of files that are no longer wanted
        let dropped: Vec<EpId> = if s.fresh || busy {
            Vec::new()
        } else {
            s.all
                .iter()
                .filter(|f| s.is_included(f) && !set.contains(&f.file_id))
                .filter(|f| std::fs::metadata(Path::new(&s.dir).join(&f.rel)).map(|m| m.len() > 0).unwrap_or(false))
                .map(|f| (s.id, f.file_id))
                .collect()
        };
        s.included = Some(set);
        s.fresh = false;
        s.choosing = false;
        s.select();
        self.persist();
        if !dropped.is_empty() {
            self.tick().await; // deselects them
            for id in dropped {
                self.free(id);
            }
            self.reload_source(id).await; // librqbit re-checks what is left
        }
    }

    async fn remove_source(&mut self, id: usize, wipe: bool) {
        let Some(i) = self.sources.iter().position(|s| s.id == id) else { return };
        if self.playing.is_some_and(|p| p.0 == id) {
            self.stop_chain = true;
            self.mpv_send(json!(["quit"]));
        }
        let s = self.sources.remove(i);
        self.registry.lock().unwrap().remove(&id);
        if let Some(h) = &s.handle {
            if let Err(e) = self.session.delete(TorrentIdOrHash::Id(h.id()), wipe).await {
                self.message = format!("The torrent could not be removed: {e:#}. Try again.");
            }
            if wipe && !s.local {
                for f in &s.all {
                    let _ = std::fs::remove_file(Path::new(&s.dir).join(&f.rel));
                }
            }
        }
        if !s.hash.is_empty() {
            let prefix = format!("{}|", s.hash);
            self.watched.retain(|k| !k.starts_with(&prefix));
            self.resume.retain(|k, _| !k.starts_with(&prefix));
        }
        self.persist();
    }

    /// Unwatched episodes in play order: (id, key, source index, file index).
    fn pending(&self) -> Vec<(EpId, String, usize, usize)> {
        let mut out = Vec::new();
        for (si, s) in self.sources.iter().enumerate() {
            if (s.handle.is_none() && !s.local) || s.fresh {
                continue;
            }
            for (fi, f) in s.files.iter().enumerate() {
                let key = s.key(f);
                if !self.watched.contains(&key) && !s.skipped(f) {
                    out.push(((s.id, f.file_id), key, si, fi));
                }
            }
        }
        out
    }

    fn mark_watched(&mut self, key: &str) {
        self.set_watched(key);
        self.persist();
    }

    fn set_watched(&mut self, key: &str) {
        self.watched.insert(key.to_string());
        self.resume.remove(key);
        self.paused_eps.remove(key);
        self.pinned.retain(|k| k != key);
    }

    /// One action on many playlist rows: one save, one refresh.
    async fn bulk(&mut self, op: BulkOp, ids: Vec<EpId>) {
        let playing = self.playing;
        let destructive = matches!(op, BulkOp::Remove | BulkOp::Skip | BulkOp::DeleteData | BulkOp::Pause);
        let ids: Vec<EpId> = ids.into_iter().filter(|id| !(destructive && Some(*id) == playing)).collect();
        let keyed: Vec<(EpId, String)> = ids.iter().filter_map(|id| self.key_of(*id).map(|k| (*id, k))).collect();
        // files to empty, and the torrents they belong to
        let mut empty: Vec<EpId> = Vec::new();
        let mut touched: Vec<usize> = Vec::new();
        let mut gone: Vec<usize> = Vec::new();
        match op {
            BulkOp::Skip => {
                for (_, key) in &keyed {
                    self.set_watched(key);
                }
            }
            BulkOp::DownloadNow => {
                for (_, key) in &keyed {
                    self.paused_eps.remove(key);
                    if !self.pinned.contains(key) {
                        self.pinned.push(key.clone());
                    }
                }
            }
            BulkOp::Pause => {
                for (_, key) in &keyed {
                    self.pinned.retain(|k| k != key);
                    self.paused_eps.insert(key.clone());
                }
            }
            BulkOp::Resume => {
                for (_, key) in &keyed {
                    self.paused_eps.remove(key);
                }
            }
            BulkOp::DeleteData | BulkOp::Remove => {
                for (id, key) in &keyed {
                    self.pinned.retain(|k| k != key);
                    self.resume.remove(key);
                    if op == BulkOp::DeleteData {
                        self.paused_eps.insert(key.clone());
                    } else {
                        self.paused_eps.remove(key);
                    }
                    if !touched.contains(&id.0) {
                        touched.push(id.0);
                    }
                }
                for s in self.sources.iter_mut().filter(|s| touched.contains(&s.id)) {
                    let mine: HashSet<usize> = keyed.iter().filter(|(id, _)| id.0 == s.id).map(|(id, _)| id.1).collect();
                    if s.local {
                        // local videos: "remove" only takes them off the list, the files stay
                        if op == BulkOp::Remove {
                            s.all.retain(|f| !mine.contains(&f.file_id));
                            s.files = s.all.clone();
                            if s.all.is_empty() {
                                gone.push(s.id);
                            }
                        }
                        continue;
                    }
                    empty.extend(mine.iter().map(|i| (s.id, *i)));
                    if op == BulkOp::Remove {
                        let mut set: HashSet<usize> =
                            s.all.iter().filter(|f| s.is_included(f)).map(|f| f.file_id).filter(|i| !mine.contains(i)).collect();
                        if !s.all.iter().any(|f| f.video && set.contains(&f.file_id)) {
                            set.clear();
                            gone.push(s.id);
                        }
                        s.included = Some(set);
                        s.select();
                    }
                }
            }
        }
        self.persist();
        if !touched.is_empty() {
            self.tick().await; // deselects the files before their data goes
            for id in &empty {
                self.free(*id);
            }
            for id in touched {
                if gone.contains(&id) {
                    self.remove_source(id, true).await;
                } else if self.playing.is_some_and(|p| p.0 == id) {
                    if let Some(s) = self.sources.iter_mut().find(|s| s.id == id) {
                        s.stale = true;
                    }
                } else {
                    self.reload_source(id).await; // librqbit re-checks what is left
                }
            }
        }
        self.tick().await;
    }

    fn tracks(&self, audio: bool) -> Vec<&Track> {
        self.pb.tracks.iter().filter(|t| t.audio == audio).collect()
    }

    /// Selects the saved choice (or, with `by_lang`, the preferred language) among this file's tracks.
    fn choose_track(&self, audio: bool, by_lang: bool) {
        let (pick, lang, prop, expect) = if audio {
            (&self.settings.audio_pick, &self.settings.audio_lang, "aid", &self.expect_aid)
        } else {
            (&self.settings.sub_pick, &self.settings.sub_lang, "sid", &self.expect_sid)
        };
        let tracks = self.tracks(audio);
        let current = tracks.iter().find(|t| t.selected).map(|t| t.id).unwrap_or(0);
        let target = match pick {
            Some(p) => resolve_pick(&tracks, p),
            None if by_lang => resolve_lang(&tracks, &lang_codes(lang)),
            None => None,
        };
        match target {
            Some(id) if id != current => {
                self.mpv_send(json!(["set_property", prop, id]));
                expect.set(id);
            }
            _ => expect.set(current),
        }
    }

    /// mpv reports the selected audio or subtitle track. A change the app did not make is the
    /// user's choice: it is kept for the following videos.
    fn track_changed(&mut self, audio: bool, v: &Value) {
        let id = match v {
            Value::Bool(false) => 0,
            _ => match v.as_i64() {
                Some(id) => id,
                None => return,
            },
        };
        let expect = if audio { &self.expect_aid } else { &self.expect_sid };
        let settled = self.pb.tracks_at.is_some_and(|t| t.elapsed() > Duration::from_millis(1500));
        if !settled || expect.get() == id {
            // mpv's own selection at file start, or the app's
            expect.set(id);
            return;
        }
        expect.set(id);
        let tracks = self.tracks(audio);
        let pick = tracks.iter().position(|t| t.id == id).map(|i| TrackPick {
            lang: tracks[i].lang.clone(),
            title: tracks[i].title.clone(),
            ordinal: i,
        });
        match (audio, pick) {
            (true, Some(p)) => self.settings.audio_pick = Some(p),
            (false, Some(p)) => {
                self.settings.sub_pick = Some(p);
                if !self.settings.sub_visible {
                    self.settings.sub_visible = true;
                    self.mpv_send(json!(["set_property", "sub-visibility", true]));
                }
            }
            // subtitles switched off: stays off for the following videos
            (false, None) if id == 0 => self.settings.sub_visible = false,
            _ => return,
        }
        self.settings_seq += 1;
        self.persist();
        self.ctx.request_repaint();
    }

    /// Empty when "RTX Video" can run; else the reason, as shown in the options panel.
    fn rtx_note(&self) -> String {
        if let Some(e) = &self.vsr_error {
            return format!("The NVIDIA driver refused RTX Video ({e}). Update the driver, or choose another preset.");
        }
        match self.adapter() {
            Some(a) if a.to_uppercase().contains("RTX") => String::new(),
            Some(a) => format!("RTX Video needs an NVIDIA RTX graphics adapter. The video renders on: {a}."),
            None => "RTX Video needs an NVIDIA RTX graphics adapter. Choose it under Playback, Graphics adapter.".to_string(),
        }
    }

    fn resolved(&self, preset: &str) -> String {
        if preset == "custom" {
            self.settings.stack.clone().normalised(self.rtx_note().is_empty()).key()
        } else if preset == "rtx" && !self.rtx_note().is_empty() {
            "off".to_string()
        } else if preset != "auto" {
            preset.to_string()
        } else if self.playing.is_some() && self.pb.height > 0 {
            auto_preset(self.pb.height).to_string()
        } else {
            self.auto_last.clone()
        }
    }

    fn set_shaders(&self, preset: &str) {
        // mpv can exit when the RTX Video filter is added or removed in a run that also used shaders:
        // for a change to or from RTX Video the episode opens again at the same position
        let now = self.applied_shader.borrow().clone();
        if self.playing.is_some() && now != preset && is_rtx(&now) != is_rtx(preset) {
            let _ = self.tx.send(Msg::Preset(preset.to_string()));
            return;
        }
        let list = self.shader_arg(preset);
        if list.is_empty() {
            self.mpv_send(json!(["change-list", "glsl-shaders", "clr", ""]));
        } else {
            self.mpv_send(json!(["change-list", "glsl-shaders", "set", list]));
        }
        if self.playing.is_some() && now != preset {
            self.drop_watch.set(Some((Instant::now(), self.pb.drops)));
        }
        // RTX Video is a video filter on Direct3D 11 frames, not a shader
        if is_rtx(preset) {
            let scale = vsr_scale_for(self.pb.height);
            if self.vsr_scale.get() != scale {
                if self.settings.hwdec == "nvdec" {
                    // nvdec frames cannot enter the filter without a copy through memory
                    self.mpv_send(json!(["set_property", "hwdec", "d3d11va"]));
                }
                self.mpv_send(json!(["vf", "add", format!("@tqpvsr:d3d11vpp=scaling-mode=nvidia:scale={scale}")]));
                self.vsr_scale.set(scale);
            }
        } else if self.vsr_scale.get() != 0.0 {
            self.mpv_send(json!(["vf", "remove", "@tqpvsr"]));
            if self.settings.hwdec == "nvdec" {
                self.mpv_send(json!(["set_property", "hwdec", "nvdec"]));
            }
            self.vsr_scale.set(0.0);
        }
        *self.applied_shader.borrow_mut() = preset.to_string();
    }

    /// mpv keeps showing the old picture while paused: after a change, draw the frame again.
    fn request_redraw(&self) {
        if self.playing.is_none() || !self.pb.paused || self.redraw_pending.replace(true) {
            return;
        }
        let tx = self.tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            let _ = tx.send(Msg::Redraw);
        });
    }

    /// Watched files of a torrent that stay on disk for now so they can be uploaded: the last
    /// few watched ones in playlist order.
    fn kept(&self, s: &Source) -> HashSet<usize> {
        let keep = if self.settings.upload { self.settings.keep_seed } else { 0 };
        let watched: Vec<usize> = s.files.iter().filter(|f| self.watched.contains(&s.key(f))).map(|f| f.file_id).collect();
        watched[kept_from(watched.len(), keep)..].iter().copied().collect()
    }

    /// Frees disk space of watched files. librqbit keeps file handles open, so
    /// truncate to zero instead of deleting; the empty stub goes with the torrent.
    fn sweep(&mut self) {
        if !self.settings.autodelete {
            return;
        }
        let mut emptied: Vec<usize> = Vec::new();
        for s in self.sources.iter().filter(|s| !s.local && s.handle.is_some()) {
            let kept = self.kept(s);
            for f in &s.files {
                let watched = self.watched.contains(&s.key(f));
                if (!watched && !s.skipped(f)) || (watched && kept.contains(&f.file_id)) {
                    continue;
                }
                if self.free((s.id, f.file_id)) {
                    emptied.push(s.id);
                }
            }
        }
        // librqbit still lists the emptied pieces as available: it re-checks once nothing plays
        for s in self.sources.iter_mut().filter(|s| emptied.contains(&s.id)) {
            s.stale = true;
        }
    }

    /// Sets or clears the Windows Hidden attribute on the files of each torrent, so that the
    /// download folder lists only files with playable data. Files opened from disk are never touched.
    fn hide_pass(&mut self) {
        let wait = self.hide_wait;
        self.hide_wait = (wait + 1) % 5;
        if wait != 0 {
            return;
        }
        let on = self.settings.hide_emptied;
        for s in self.sources.iter().filter(|s| !s.local && !s.fresh && s.handle.is_some()) {
            // the download selection is not known yet: nothing is hidden on a guess
            if on && (s.applied.is_none() || s.piece_len == 0) {
                continue;
            }
            for f in &s.all {
                if f.rel.components().any(|c| !matches!(c, std::path::Component::Normal(_))) {
                    continue;
                }
                let path = Path::new(&s.dir).join(&f.rel);
                let on_disk = allocated(&path);
                if on_disk == u64::MAX {
                    continue;
                }
                let wanted = self.playing == Some((s.id, f.file_id)) || s.applied.as_ref().is_some_and(|w| w.contains(&f.file_id));
                let done = !s.is_included(f) || s.skipped(f) || self.watched.contains(&s.key(f));
                set_hidden(&path, hide_file(on, wanted, done, on_disk, f.len, s.piece_len));
            }
        }
    }

    async fn tick(&mut self) {
        if self.test_bg {
            self.test_commands();
        }
        self.ticks += 1;
        self.media_thumb();
        // the episode from last time comes back once its torrent has loaded and the window exists
        if let Some(key) = self.resume_key.clone() {
            let found = self
                .sources
                .iter()
                .filter(|s| s.handle.is_some() || s.local)
                .find_map(|s| s.files.iter().find(|f| s.key(f) == key).map(|f| (s.id, f.file_id)));
            if self.playing.is_some() || self.started_at.elapsed() > Duration::from_secs(90) {
                self.resume_key = None;
            } else if let Some(id) = found.filter(|_| self.video_hwnd.load(AtomicOrdering::Relaxed) != 0) {
                self.resume_key = None;
                if !self.watched.contains(&key) {
                    self.start_paused = self.settings.on_start != "continue playing";
                    self.play(Some(id));
                }
            }
        }
        // position saved every 5 s, so a crash or power cut loses little
        if self.ticks % 5 == 0 && self.playing.is_some() && self.pb.pos > 5.0 && self.pb.percent < self.settings.watched_percent {
            self.resume.insert(self.playing_key.clone(), self.pb.pos);
            self.persist();
        }
        if self.playing.is_none() {
            let stale: Vec<usize> = self.sources.iter().filter(|s| s.stale && s.handle.is_some()).map(|s| s.id).collect();
            for id in stale {
                if let Some(s) = self.sources.iter_mut().find(|s| s.id == id) {
                    s.stale = false;
                }
                self.reload_source(id).await;
            }
        }
        if self.settings.show_fps {
            self.fps_overlay(true);
        }
        self.remember_profile();
        self.history_tick();
        self.sleep_tick();
        self.drop_check();
        self.buffer_plan();
        self.storage_guard().await;
        self.net_tick();
        self.sched_tick();
        self.port_tick();
        self.update_tick();
        if self.ticks % 10 == 1 {
            self.disk = self
                .sources
                .iter()
                .filter(|s| !s.local)
                .map(|s| (s.id, s.all.iter().map(|f| allocated(&Path::new(&s.dir).join(&f.rel))).sum()))
                .collect();
        }
        let pending = self.pending();
        // the phone watches when nothing plays on the PC: the next episodes follow its episode
        let at = self.playing.or(self.phone_ep);
        let start = at.and_then(|p| pending.iter().position(|e| e.0 == p)).unwrap_or(0);
        let mut window: HashSet<EpId> = HashSet::new();
        if let Some(p) = self.playing {
            window.insert(p);
        }
        if let Some(p) = self.phone_ep {
            window.insert(p);
        }
        if !self.hold_prefetch() {
            let held = |i: usize| self.paused_eps.contains(&pending[i].1) && Some(pending[i].0) != self.playing;
            window.extend(playlist_window(&pending, start, self.settings.prefetch, held).iter().map(|e| e.0));
            for e in &pending {
                if self.pinned.contains(&e.1) && !self.paused_eps.contains(&e.1) {
                    window.insert(e.0);
                }
            }
        }

        // "Download everything": every episode left of that torrent, inside its hours
        let clock = local_minutes();
        for s in self.sources.iter().filter(|s| s.everything && !s.local && every_runs(clock, &s.every_from, &s.every_to)) {
            window.extend(pending.iter().filter(|e| e.0.0 == s.id && !self.paused_eps.contains(&e.1)).map(|e| e.0));
        }

        // apply download window
        for i in 0..self.sources.len() {
            let s = &self.sources[i];
            let Some(h) = s.handle.clone() else { continue };
            let mut want: HashSet<usize> = window.iter().filter(|e| e.0 == s.id).map(|e| e.1).collect();
            // subtitles and other extra files wait with their torrent: nothing of a torrent
            // downloads before the window reaches it
            if !want.is_empty() || self.disk.get(&s.id).copied().unwrap_or(0) > 0 {
                want.extend(s.extras());
            }
            if s.applied.as_ref() != Some(&want) {
                match self.session.update_only_files(&h, &want).await {
                    Ok(()) => self.sources[i].applied = Some(want),
                    Err(e) => {
                        // still hash-checking existing data: retried on the next tick
                        let e = format!("{e:#}");
                        if !e.contains("initializing") {
                            self.message = format!("The file selection could not be applied: {e}. Open Files and try again.");
                        }
                    }
                }
            }
        }

        self.sweep();
        self.hide_pass();

        // torrents with nothing left to watch: drop them and all their data
        if self.settings.autodelete {
            let done: Vec<usize> = self
                .sources
                .iter()
                .filter(|s| s.handle.is_some() && !s.files.is_empty() && !s.fresh)
                .filter(|s| s.files.iter().all(|f| self.watched.contains(&s.key(f)) || s.skipped(f)))
                .filter(|s| s.files.iter().any(|f| self.watched.contains(&s.key(f))))
                .filter(|s| self.playing.is_none_or(|p| p.0 != s.id))
                .map(|s| s.id)
                .collect();
            for id in done {
                self.remove_source(id, true).await;
            }
        }

        self.publish(&window);
    }

    fn publish(&self, window: &HashSet<EpId>) {
        let mut v = View {
            gpus: self.adapters.clone(),
            video_size: self.pb.size.split_once('x').map(|(w, h)| (w.parse().unwrap_or(0), h.parse().unwrap_or(0))).unwrap_or((0, 0)),
            rtx_note: self.rtx_note(),
            gpu_active: self.adapter().cloned().unwrap_or_else(|| "system default".into()),
            phone_url: self.phone_url.clone(),
            phone_fixed: self.phone_fixed.clone(),
            phone_note: self.phone_note.clone(),
            settings: self.settings.clone(),
            settings_seq: self.settings_seq,
            shader_note: self.shader_note(),
            drop_note: self.drop_note.clone(),
            play_estimate: self.play_estimate.clone(),
            perf: self.perf(),
            mpv_found: self.mpv_path.is_some(),
            shaders_found: self.shader_dir.join("Anime4K_Clamp_Highlights.glsl").exists(),
            free: fs4::available_space(&self.settings.download_dir)
                .or_else(|_| fs4::available_space(&self.paths.data_dir))
                .ok(),
            playing: self.playing,
            paused: self.pb.paused,
            duration: self.pb.dur,
            now_thumb: self.now_thumb.as_ref().filter(|(ep, _)| Some(*ep) == self.playing).map(|(_, p)| p.clone()),
            guard: self.guard_text(),
            disk_used: self.disk.values().sum(),
            filler: self.filler.clone(),
            sleep_note: self.sleep_note(),
            clip_note: self.clip_note.clone(),
            update: self.upd.clone(),
            limit_set: if !self.settings.sched_on { String::new() } else if self.night { "Night limits".to_string() } else { "Day limits".to_string() },
            port_note: self.port_note(),
            history: self.history.clone(),
            nets: self.net_view(),
            net_on: self.net.is_some(),
            next_title: if self.next_card == 1 { self.next_title.clone() } else { String::new() },
            pos: self.pb.pos,
            applied_shader: self.applied_shader.borrow().clone(),
            started: self.pb.dur > 0.0,
            buffering: self.pb.buffering,
            buffer_percent: self.pb.buffer_percent,
            all_paused: !self.sources.is_empty() && self.sources.iter().all(|s| s.paused),
            listen_port: self.session.announce_port(),
            recent: self.recent.clone(),
            message: self.message.clone(),
            ..Default::default()
        };
        for s in &self.sources {
            if s.choosing {
                v.choosing.push(ChooseView {
                    id: s.id,
                    name: s.name.clone(),
                    ready: s.handle.is_some(),
                    fresh: s.fresh,
                    error: s.error.clone(),
                    files: s
                        .all
                        .iter()
                        .map(|f| ChooseFile {
                            file_id: f.file_id,
                            name: f.rel.to_string_lossy().replace('\\', "/"),
                            size: f.len,
                            number: f.number,
                            season: f.season,
                            special: f.special,
                            video: f.video,
                            checked: s.is_included(f),
                        })
                        .collect(),
                });
            }
            if s.fresh {
                continue;
            }
            let stats = s.handle.as_ref().map(|h| h.stats());
            let mut peers = 0;
            if let Some(live) = stats.as_ref().and_then(|st| st.live.as_ref()) {
                v.down_bps += live.download_speed.mbps * 1024.0 * 1024.0;
                v.up_bps += live.upload_speed.mbps * 1024.0 * 1024.0;
                peers = live.snapshot.peer_stats.live as usize;
            }
            v.peers += peers;
            let mut remaining = 0;
            let mut skipped = 0;
            let waits = !s.local && s.handle.is_some() && !s.fresh && !s.paused && !window.iter().any(|e| e.0 == s.id);
            let kept = self.kept(s);
            let mut src_have = 0u64;
            let uploaded = stats.as_ref().map(|st| st.uploaded_bytes).unwrap_or(0);
            let up_bps = stats.as_ref().and_then(|st| st.live.as_ref()).map(|l| l.upload_speed.mbps * 1024.0 * 1024.0).unwrap_or(0.0);
            v.uploaded += uploaded;
            for f in &s.files {
                let key = s.key(f);
                let id = (s.id, f.file_id);
                let have = if s.local { f.len } else { stats.as_ref().and_then(|st| st.file_progress.get(f.file_id)).copied().unwrap_or(0) };
                let mut progress = if f.len > 0 { (have as f64 / f.len as f64) as f32 } else { 0.0 };
                let selected = window.contains(&id);
                let gone = self.watched.contains(&key) && !kept.contains(&f.file_id) || s.skipped(f);
                let on_disk = if !s.local && gone { 0 } else { have.min(f.len) };
                src_have += if s.local { 0 } else { on_disk };
                if !s.local {
                    v.on_disk += on_disk;
                }
                if self.playing == Some(id) {
                    v.playing_progress = progress;
                }
                let state = if self.watched.contains(&key) {
                    progress = 0.0;
                    EpState::Watched
                } else if s.skipped(f) {
                    skipped += 1;
                    progress = 0.0;
                    EpState::Skipped
                } else {
                    remaining += 1;
                    if self.playing == Some(id) {
                        if progress >= 1.0 { EpState::Playing } else { EpState::Streaming }
                    } else if progress >= 1.0 {
                        EpState::Ready
                    } else if self.paused_eps.contains(&key) {
                        EpState::Paused
                    } else if false {
                        EpState::Ready
                    } else if selected {
                        EpState::Downloading
                    } else if waits {
                        EpState::Waiting
                    } else {
                        EpState::Queued
                    }
                };
                v.episodes.push(EpView {
                    id,
                    state,
                    number: f.number,
                    name: f.name.clone(),
                    size: f.len,
                    downloaded: on_disk,
                    path: Path::new(&s.dir).join(&f.rel).to_string_lossy().into_owned(),
                    progress,
                    resume: self.resume.get(&key).copied().unwrap_or(0.0),
                    season: f.season,
                    dur: self.durations.get(&key).copied().unwrap_or(0.0),
                    local: s.local,
                });
            }
            v.sources.push(SrcView {
                id: s.id,
                name: s.name.clone(),
                error: s.error.clone().or_else(|| stats.as_ref().and_then(|st| st.error.clone())).or_else(|| {
                    let stalled = s.webseed && peers == 0 && remaining > 0 && s.added.elapsed() > Duration::from_secs(45);
                    let incomplete = stats.as_ref().is_some_and(|st| !st.finished);
                    (stalled && incomplete && !s.paused).then(|| "No peers. This torrent depends on web seeds, which the app does not support. Add a torrent that has seeders.".to_string())
                }),
                peers,
                ready: s.handle.is_some() || s.local,
                local: s.local,
                uploaded,
                up_bps,
                have: src_have,
                disk: self.disk.get(&s.id).copied().unwrap_or(0),
                down_bps: stats.as_ref().and_then(|st| st.live.as_ref()).map(|l| l.download_speed.mbps * 1024.0 * 1024.0).unwrap_or(0.0),
                dir: s.dir.clone(),
                everything: s.everything,
                every_from: s.every_from.clone(),
                every_to: s.every_to.clone(),
                every_now: s.everything && every_runs(local_minutes(), &s.every_from, &s.every_to),
                waiting: waits && remaining > 0,
                wanted: s.applied.as_ref().map(|w| w.len()).unwrap_or(0),
                avg_dur: {
                    let known: Vec<f64> = s.files.iter().filter_map(|f| self.durations.get(&s.key(f)).copied()).collect();
                    if known.is_empty() { 0.0 } else { known.iter().sum::<f64>() / known.len() as f64 }
                },
                remaining,
                skip: s.skip.clone(),
                skips: s.skips.clone(),
                skipped,
                paused: s.paused,
                progress: stats
                    .as_ref()
                    .filter(|st| st.total_bytes > 0)
                    .map(|st| (st.progress_bytes as f64 / st.total_bytes as f64) as f32)
                    .unwrap_or(0.0),
                input: s.input.clone(),
            });
        }
        *self.view.lock().unwrap() = v;
        self.ctx.request_repaint();
    }

    // ---------- mpv ----------

    fn shader_arg(&self, preset: &str) -> String {
        let stack = Stack::from_key(preset);
        let names: Vec<&str> = match &stack {
            Some(st) => st.files(),
            None => shader_files(preset).to_vec(),
        };
        names
            .iter()
            .filter_map(|n| {
                if let (Some(st), "adaptive-sharpen") = (&stack, *n) {
                    if let Some(p) = self.sharpen_file(st.strength) {
                        return Some(p);
                    }
                }
                let p = self.shader_dir.join(format!("{n}.glsl"));
                p.exists().then_some(p)
            })
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .collect::<Vec<_>>()
            .join(";")
    }

    /// The adaptive sharpener with another strength: a copy of the bundled shader with its one
    /// strength value changed, kept in the data folder. None at the bundled strength.
    fn sharpen_file(&self, strength: f64) -> Option<PathBuf> {
        const LINE: &str = "#define curve_height    0.5";
        if (strength - 0.5).abs() < 0.005 {
            return None;
        }
        let out = self.paths.data_dir.join(format!("adaptive-sharpen-{strength:.2}.glsl"));
        if !out.exists() {
            let src = std::fs::read_to_string(self.shader_dir.join("adaptive-sharpen.glsl")).ok()?;
            if !src.contains(LINE) {
                return None;
            }
            // one copy at a time
            if let Ok(dir) = std::fs::read_dir(&self.paths.data_dir) {
                for f in dir.flatten() {
                    let name = f.file_name().to_string_lossy().into_owned();
                    if name.starts_with("adaptive-sharpen-") && name.ends_with(".glsl") {
                        let _ = std::fs::remove_file(f.path());
                    }
                }
            }
            std::fs::write(&out, src.replace(LINE, &format!("#define curve_height    {strength:.2}"))).ok()?;
        }
        Some(out)
    }

    fn today(&mut self) -> &mut DayStat {
        let date = local_date();
        if self.history.last().is_none_or(|d| d.date != date) {
            self.history.push(DayStat { date, ..Default::default() });
            if self.history.len() > 400 {
                self.history.remove(0);
            }
        }
        self.history.last_mut().unwrap()
    }

    /// Watch history: time counts while the picture moves.
    fn history_tick(&mut self) {
        let dt = self.hist_at.elapsed().as_secs_f64().min(2.0);
        self.hist_at = Instant::now();
        if self.playing.is_some() && self.pb.pos > 0.0 && !self.pb.paused && !self.pb.buffering {
            self.today().secs += dt;
        }
    }

    /// "off", "end", "eps N", "min N", "extend".
    fn sleep_cmd(&mut self, arg: &str) {
        let n: u32 = arg.split_whitespace().nth(1).and_then(|x| x.parse().ok()).unwrap_or(1).clamp(1, 600);
        self.sleep = match (arg.split_whitespace().next().unwrap_or(""), self.sleep) {
            ("off", _) => None,
            ("end", _) => Some(SleepMode::Episodes(1)),
            ("eps", _) => Some(SleepMode::Episodes(n)),
            ("min", _) => Some(SleepMode::Until(Instant::now() + Duration::from_secs(n as u64 * 60))),
            ("extend", Some(SleepMode::Until(t))) => Some(SleepMode::Until(t.max(Instant::now()) + Duration::from_secs(15 * 60))),
            ("extend", Some(SleepMode::Episodes(k))) => Some(SleepMode::Episodes(k + 1)),
            (_, now) => now,
        };
        self.sleep_warned = false;
        let note = self.sleep_note();
        self.mpv_send(json!(["show-text", if note.is_empty() { "Sleep timer: off".to_string() } else { note }, 3000]));
    }

    fn sleep_note(&self) -> String {
        match self.sleep {
            None => String::new(),
            Some(SleepMode::Episodes(1)) => "Sleep timer: stops after this episode".to_string(), // the UI cuts the prefix
            Some(SleepMode::Episodes(n)) => format!("Sleep timer: stops after {n} episodes"),
            Some(SleepMode::Until(t)) => format!("Sleep timer: pauses in {}", fmt_clock(t.saturating_duration_since(Instant::now()).as_secs_f64())),
        }
    }

    /// Timer by minutes: pauses playback when the time is up. It never closes the app.
    fn sleep_tick(&mut self) {
        let Some(SleepMode::Until(t)) = self.sleep else { return };
        let left = t.saturating_duration_since(Instant::now()).as_secs_f64();
        if left <= 0.0 {
            self.sleep = None;
            if self.playing.is_some() && !self.pb.paused {
                self.mpv_send(json!(["set_property", "pause", true]));
                self.mpv_send(json!(["show-text", "Sleep timer: playback is paused. Space plays on.", 6000]));
            }
        } else if left <= 60.0 && !self.sleep_warned {
            self.sleep_warned = true;
            self.mpv_send(json!(["show-text", "Sleep timer: 1 minute left. Alt+X adds 15 minutes.", 5000]));
        }
    }

    fn sleep_menu(&self) {
        let item = |title: &str, arg: &str| json!({ "title": title, "value": format!("script-message tqp sleep {arg}") });
        let mut items = vec![item("Off", "off"), item("After this episode", "end"), item("After 2 episodes", "eps 2"), item("After 3 episodes", "eps 3")];
        for m in [15, 30, 45, 60, 90] {
            items.push(item(&format!("In {m} minutes"), &format!("min {m}")));
        }
        items.push(json!({ "title": "Add 15 minutes or 1 episode", "hint": "Alt+X", "value": "script-message tqp sleep extend" }));
        let note = self.sleep_note();
        let title = if note.is_empty() { "Sleep timer".to_string() } else { note };
        self.mpv_send(json!(["script-message-to", "uosc", "open-menu", json!({ "type": "tqp-sleep", "title": title, "items": items }).to_string()]));
    }

    fn clip_dir(&self) -> PathBuf {
        if self.settings.clip_dir.trim().is_empty() {
            self.paths.resource_dir.join("clips")
        } else {
            PathBuf::from(from_portable(&self.paths.resource_dir, self.settings.clip_dir.trim()))
        }
    }

    /// Saves the part between the A and B marks (or the given times) as a new file. A second mpv
    /// without a window encodes it (H.264 video, AAC audio), so the clip starts exactly at A.
    fn save_clip(&mut self, given: Option<(f64, f64)>) {
        let marks = match (given, self.ab) {
            (Some((a, b)), _) => (Some(a), Some(b)),
            (None, ab) => ab,
        };
        let (Some(a), Some(b)) = marks else {
            self.mpv_send(json!(["show-text", "Set the start with [ and the end with ] first. Then press Ctrl+K.", 5000]));
            return;
        };
        let (a, b) = if a <= b { (a, b) } else { (b, a) };
        let (Some(mpv), true) = (self.mpv_path.clone(), self.playing.is_some() && b - a >= 0.5) else {
            self.mpv_send(json!(["show-text", "The A and B marks are less than 0.5 s apart. Nothing was saved.", 5000]));
            return;
        };
        let dir = self.clip_dir();
        let _ = std::fs::create_dir_all(&dir);
        let title = self.playing_key.rsplit(['|', '/', '\\']).next().unwrap_or("clip");
        let out = dir.join(clip_name(title, a, b));
        let src = self.play_src.clone();
        let tx = self.tx.clone();
        self.mpv_send(json!(["show-text", format!("Saving a clip of {}", fmt_clock(b - a)), 3000]));
        let aid = self.cur_tracks.0.map(|i| i.to_string()).unwrap_or_else(|| "no".into());
        let sid = self.cur_tracks.1.map(|i| i.to_string()).unwrap_or_else(|| "no".into());
        tokio::task::spawn_blocking(move || {
            use std::os::windows::process::CommandExt;
            let status = std::process::Command::new(&mpv)
                .args(["--no-config", "--no-terminal", "--ovc=libx264", "--ovcopts=crf=18,preset=veryfast", "--oac=aac"])
                .args([format!("--aid={aid}"), format!("--sid={sid}"), format!("--start={a:.3}"), format!("--end={b:.3}")])
                .arg(format!("--o={}", out.to_string_lossy()))
                .arg("--")
                .arg(&src)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .creation_flags(0x0800_0000) // no console window
                .status();
            let ok = status.is_ok_and(|s| s.success()) && std::fs::metadata(&out).is_ok_and(|m| m.len() > 0);
            let text = if ok {
                format!("Clip saved: {}", out.to_string_lossy())
            } else {
                let _ = std::fs::remove_file(&out);
                "The clip could not be saved. Check that the part is downloaded and that the clips folder can be written.".to_string()
            };
            let _ = tx.send(Msg::Clip(text));
        });
    }

    /// While the episode that plays is still downloading: how much buffered video mpv waits for
    /// (more when the download is slower than playback), and the estimate shown in the header.
    fn buffer_plan(&mut self) {
        let Some(id) = self.playing.filter(|p| !self.is_local(p.0)) else {
            self.play_estimate.clear();
            return;
        };
        let (have, len) = self.file_have(id);
        if len == 0 || have >= len || self.pb.dur <= 0.0 {
            self.play_estimate.clear();
            return;
        }
        let rate = self
            .sources
            .iter()
            .find(|s| s.id == id.0)
            .and_then(|s| s.handle.as_ref())
            .and_then(|h| h.stats().live.map(|l| l.download_speed.mbps * 1024.0 * 1024.0))
            .unwrap_or(0.0);
        let wait = cache_wait(rate, len as f64 / self.pb.dur);
        if wait != self.cache_wait {
            self.cache_wait = wait;
            self.mpv_send(json!(["set_property", "cache-pause-wait", wait]));
        }
        self.play_estimate = match smooth_wait(len, have, self.pb.dur, self.pb.pos, rate) {
            None => "No estimate: nothing is downloading.".to_string(),
            Some(w) if w < 1.0 => "The download keeps ahead of playback (estimate).".to_string(),
            Some(w) => format!("Can play without pauses in about {} (estimate).", fmt_clock(w)),
        };
    }

    /// 10 s after a preset change: says so when more than 1% of the frames were dropped.
    /// One request to GitHub: is there a newer release?
    fn update_check(&mut self, manual: bool) {
        if !self.upd.busy.is_empty() || self.upd_new.is_some() {
            return;
        }
        if manual {
            self.upd.note = "Asking GitHub.".into();
            self.upd.error.clear();
        }
        let (src, tx) = (self.upd_src.clone(), self.tx.clone());
        tokio::spawn(async move {
            let res = update::check(&src, &update::current()).await;
            let _ = tx.send(Msg::UpdChecked(res, manual));
        });
    }

    /// Downloads, checks and unpacks the release that was found. `clicked`: started with the button.
    fn update_install(&mut self, clicked: bool) {
        let Some(rel) = self.upd_rel.clone().filter(|_| self.upd.installable) else { return };
        if !self.upd.busy.is_empty() || self.upd_new.is_some() {
            return;
        }
        self.upd.error.clear();
        if !update::writable(&self.paths.resource_dir) {
            self.upd.error = "The app folder cannot be written, so the update cannot be installed here. Get the new version from the Releases page.".into();
            if clicked {
                self.requests.lock().unwrap().push("open-releases".into());
            }
            return;
        }
        self.upd_clicked = clicked;
        self.upd.busy = "Starting the download".into();
        let (src, tx, dir) = (self.upd_src.clone(), self.tx.clone(), self.paths.data_dir.join("update"));
        tokio::spawn(async move {
            let progress = tx.clone();
            let res = update::fetch(&src, &rel, &dir, move |text| {
                let _ = progress.send(Msg::UpdProgress(text));
            })
            .await;
            let _ = tx.send(Msg::UpdFetched(res));
        });
    }

    /// Starts an install without a click when the setting allows it, and puts an unpacked
    /// version in place once nothing plays.
    fn update_tick(&mut self) {
        if self.upd_new.is_none() {
            let auto = self.settings.update_auto && self.upd.installable && !self.upd.later && self.upd.error.is_empty();
            if auto && self.playing.is_none() {
                self.update_install(false);
            }
            return;
        }
        if self.playing.is_some() {
            self.upd.busy = "The update is ready. It is installed when playback stops.".into();
            return;
        }
        if self.upd_swap_at.is_some_and(|at| Instant::now() < at) {
            return;
        }
        let Some(new) = self.upd_new.take() else { return };
        self.upd_swap_at = None;
        self.upd.busy = "Installing".into();
        self.persist();
        let (app, data) = (self.paths.resource_dir.clone(), self.paths.data_dir.clone());
        let running = std::env::current_exe().unwrap_or_else(|_| app.join("TorrentQueuePlayer.exe"));
        let before = self.upd_src.is_test().then(|| update::tree_hash(&data, &["update"]));
        let res = update::swap(&app, &new, &running);
        if let (Some(before), Some(dir)) = (before, std::env::var_os("TQP_SELFTEST")) {
            // self-test: data/ must be the same before and after the files were put in place
            let same = before == update::tree_hash(&data, &["update"]);
            let _ = std::fs::write(PathBuf::from(dir).join("update-test.txt"), format!("swap={} data-same={same}\n", res.is_ok()));
        }
        match res {
            Ok(()) => {
                self.upd.busy = "Starting the new version".into();
                self.requests.lock().unwrap().push("update-restart".into());
            }
            Err(e) => {
                let _ = std::fs::remove_dir_all(data.join("update"));
                self.upd.busy.clear();
                self.upd.error = format!("The update was not installed: {e}. The version in use stays.");
            }
        }
        self.ctx.request_repaint();
    }

    fn drop_check(&mut self) {
        let Some((at, before)) = self.drop_watch.get() else { return };
        if self.playing.is_none() || self.pb.paused {
            self.drop_watch.set(None);
            return;
        }
        if at.elapsed() < Duration::from_secs(10) {
            return;
        }
        self.drop_watch.set(None);
        let fps = if self.pb.source_fps > 0.0 { self.pb.source_fps } else { 24.0 };
        let frames = (fps * at.elapsed().as_secs_f64()).round();
        let dropped = (self.pb.drops - before).max(0) as f64;
        if dropped > frames * 0.01 {
            self.drop_note = format!("This combination drops frames on this GPU: {dropped:.0} of about {frames:.0} in the last 10 s. Choose a lighter one.");
            self.mpv_send(json!(["show-text", "This combination drops frames on this GPU", 5000]));
        } else {
            self.drop_note.clear();
        }
    }

    fn shader_note(&self) -> String {
        if self.settings.shader != "auto" {
            return String::new();
        }
        let r = self.resolved("auto");
        let name = r[..1].to_uppercase() + &r[1..];
        if self.playing.is_some() && self.pb.height > 0 {
            format!("Auto: {name} for {}p source", self.pb.height)
        } else {
            format!("Auto: picks by source size when an episode starts (last: {name})")
        }
    }

    /// uosc options for picture-in-picture (`on`) or the full window: a few large buttons and
    /// no volume bar in the small window; the bundled uosc.conf otherwise.
    fn pip_opts(&self, on: bool) -> Vec<(&'static str, String)> {
        if on {
            return PIP_UOSC.iter().map(|(k, v)| (*k, v.to_string())).collect();
        }
        let conf = std::fs::read_to_string(self.paths.resource_dir.join("mpv").join("portable_config").join("script-opts").join("uosc.conf")).unwrap_or_default();
        PIP_UOSC
            .iter()
            .map(|(k, _)| (*k, uosc_full(&conf, k)))
            .collect()
    }

    /// Takes one picture of the episode that plays for the Windows media panel (smtc.rs), a little
    /// way in so that it is not a black first frame or the title card, and publishes it once mpv
    /// wrote it. Two files take turns, so that the panel sees a new file for a new episode. Only the
    /// video, without subtitles; the files stay in the data folder and are written over.
    fn media_thumb(&mut self) {
        let Some(ep) = self.playing else { return };
        if !self.settings.media_panel {
            return;
        }
        if self.thumb_ep == Some(ep) {
            if self.thumb_at.is_some_and(|t| t.elapsed() > Duration::from_millis(1500)) {
                self.thumb_at = None;
                let path = self.thumb_path();
                if path.is_file() {
                    self.now_thumb = Some((ep, path));
                }
            }
            return;
        }
        let at = if self.pb.dur > 0.0 { (self.pb.dur * 0.08).clamp(5.0, 150.0) } else { f64::MAX };
        if self.pb.dur > 0.0 && !self.pb.paused && !self.pb.buffering && self.pb.pos >= at {
            self.thumb_b = !self.thumb_b;
            let path = self.thumb_path();
            self.mpv_send(json!(["screenshot-to-file", path.to_string_lossy(), "video"]));
            self.thumb_ep = Some(ep);
            self.thumb_at = Some(Instant::now());
        }
    }

    fn thumb_path(&self) -> PathBuf {
        self.paths.data_dir.join(if self.thumb_b { "now-playing-b.jpg" } else { "now-playing-a.jpg" })
    }

    fn mpv_send(&self, command: Value) {
        if let Some(tx) = &self.ipc {
            let _ = tx.send(json!({ "command": command }).to_string() + "\n");
        }
    }

    fn play(&mut self, id: Option<EpId>) {
        let Some(mpv) = self.mpv_path.clone() else {
            self.message = "mpv not found".into();
            return;
        };
        if self.playing.is_some() {
            return;
        }
        let pending = self.pending();
        let Some((ep, key, _, _)) = (match id {
            Some(id) => pending.iter().find(|e| e.0 == id),
            None => pending.first(),
        }) else {
            return;
        };
        let (ep, key) = (*ep, key.clone());
        self.switch_profile(ep.0);
        let title = self
            .sources
            .iter()
            .find(|s| s.id == ep.0)
            .and_then(|s| s.files.iter().find(|f| f.file_id == ep.1))
            .map(|f| f.name.clone())
            .unwrap_or_default();

        self.mpv_gen += 1;
        let generation = self.mpv_gen;
        let pipe = format!(r"\\.\pipe\tqp-{}-{}", std::process::id(), generation);
        let s = &self.settings;
        let yn = |b: bool| if b { "yes" } else { "no" };
        let uosc = self.mpv_path.as_deref().and_then(|p| p.parent()).is_some_and(|d| d.join("portable_config/scripts/uosc/main.lua").exists());
        let mut args = vec![
            format!("--input-ipc-server={pipe}"),
            "--vo=gpu".into(),
            format!("--hwdec={}", s.hwdec),
            format!("--scale={}", s.scale),
            format!("--cscale={}", s.scale),
            "--dscale=mitchell".into(),
            "--correct-downscaling=yes".into(),
            "--sigmoid-upscaling=yes".into(),
            "--dither-depth=auto".into(),
            format!("--deband={}", yn(s.deband)),
            "--video-sync=display-resample".into(),
            format!("--interpolation={}", yn(s.interpolation)),
            "--tscale=oversample".into(),
            format!("--brightness={}", s.brightness),
            format!("--contrast={}", s.contrast),
            format!("--saturation={}", s.saturation),
            format!("--gamma={}", s.gamma),
            format!("--sharpen={}", s.sharpen),
            format!("--deband-threshold={}", s.deband_threshold),
            format!("--deband-grain={}", s.deband_grain),
            format!("--scale-antiring={}", s.antiring),
            format!("--volume={}", s.volume),
            format!("--mute={}", yn(s.mute)),
            format!("--audio-delay={}", s.audio_delay),
            format!("--sub-visibility={}", yn(s.sub_visible)),
            format!("--sub-delay={}", s.sub_delay),
            format!("--sub-scale={}", s.sub_scale),
            format!("--sub-pos={}", s.sub_pos),
            format!("--sub-font-size={}", s.sub_font_size),
            format!("--sub-color={}", sub_colour_value(&s.sub_colour)),
            format!("--sub-outline-size={}", s.sub_outline),
            format!("--sub-ass-override={}", if s.sub_override { "force" } else { "scale" }),
            format!("--volume-max={}", s.volume_max.clamp(100, 300)),
            "--window-dragging=no".into(),
            format!("--speed={}", s.speed),
            "--cache=yes".into(),
            "--cache-pause=yes".into(),
            "--cache-pause-wait=3".into(),
            // playback starts once that much video is buffered
            "--cache-pause-initial=yes".into(),
            "--network-timeout=3600".into(),
            format!("--screenshot-directory={}", self.screenshot_dir().to_string_lossy()),
            "--demuxer-max-bytes=128MiB".into(),
            "--demuxer-readahead-secs=120".into(),
            format!("--alang={}", lang_arg(&s.audio_pick, &s.audio_lang)),
            format!("--slang={}", lang_arg(&s.sub_pick, &s.sub_lang)),
            // subtitles in the preferred language show whatever the audio language is
            "--subs-with-matching-audio=yes".into(),
            "--subs-fallback=default".into(),
            "--subs-match-os-language=no".into(),
            "--keep-open=no".into(),
            "--force-window=immediate".into(),
            "--input-vo-keyboard=yes".into(),
            "--input-cursor=yes".into(),
            "--input-default-bindings=yes".into(),
            // dropped files go to the app window, which adds them to the playlist
            "--drag-and-drop=no".into(),
            // uosc (portable_config) draws the controls; stock OSC only when it is missing
            format!("--osc={}", yn(!uosc)),
            format!("--script-opts=thumbfast-mpv_path={}", self.mpv_path.as_deref().map(|p| p.to_string_lossy().replace('\\', "/")).unwrap_or_default()),
            format!("--fullscreen={}", yn(s.fullscreen || self.fullscreen.load(AtomicOrdering::Relaxed))),
            "--cursor-autohide=1500".into(),
            format!("--force-media-title={title}"),
            // plain text for uosc's subtitle search box (the path is a local stream URL)
            format!("--title={}", title.rsplit_once('.').map_or(title.as_str(), |(stem, _)| stem).replace('$', "$$")),
        ];
        if self.pip {
            for (k, v) in self.pip_opts(true) {
                args.push(format!("--script-opts-append=uosc-{k}={v}"));
            }
        }
        if let Some(gpu) = self.adapter() {
            args.push("--gpu-api=d3d11".into());
            args.push(format!("--d3d11-adapter={gpu}"));
        }
        if std::env::var_os("TQP_TEST_BG").is_some() {
            args.push("--mute=yes".into());
        }
        // the log file is always verbose (several MB a minute): only on request
        if std::env::var_os("TQP_MPV_LOG").is_some() {
            args.push(format!("--log-file={}", self.paths.data_dir.join("mpv.log").to_string_lossy()));
        } else {
            args.push("--msg-level=all=warn".into());
        }
        // keys the user changed: mpv reads the bundled file and the user's lines as one file
        let keys = keys::Keys::load(&self.paths.resource_dir, &self.paths.data_dir);
        if !keys.user.is_empty() {
            let merged = self.paths.data_dir.join("input-merged.conf");
            if std::fs::write(&merged, keys.merged_text()).is_ok() {
                args.push(format!("--input-conf={}", merged.to_string_lossy()));
            }
        }
        let af = audio_filters(s);
        if !uosc {
            self.message = "The on-video controls (uosc) were not found in mpv/portable_config. mpv shows its basic bar.".into();
        }
        if !af.is_empty() {
            args.push(format!("--af={af}"));
        }
        let wid = self.video_hwnd.load(AtomicOrdering::Relaxed);
        if wid != 0 {
            args.push(format!("--wid={wid}"));
        }
        let preset = self.resolved(&s.shader);
        let shaders = self.shader_arg(&preset);
        if is_rtx(&preset) {
            // the filter itself is added when the first frame arrives and the height is known
            if s.hwdec == "nvdec" {
                args.push("--hwdec=d3d11va".into());
            }
        }
        self.vsr_scale.set(0.0);
        *self.applied_shader.borrow_mut() = preset;
        if !shaders.is_empty() {
            args.push(format!("--glsl-shaders={shaders}"));
        }
        let resume_at = self.resume.get(&key).copied().filter(|r| *r > 5.0).map(|r| (r - 3.0).floor());
        if let Some(r) = resume_at {
            args.push(format!("--start={r}"));
        }
        let start_paused = std::mem::take(&mut self.start_paused);
        if start_paused {
            args.push("--pause=yes".into());
        }
        let local = self
            .sources
            .iter()
            .find(|s| s.id == ep.0 && s.local)
            .and_then(|s| s.files.iter().find(|f| f.file_id == ep.1))
            .map(|f| f.rel.to_string_lossy().into_owned());
        match local {
            Some(path) => {
                args.push("--".into());
                args.push(path);
            }
            None => args.push(format!("http://127.0.0.1:{}/s/{}/{}", self.port, ep.0, ep.1)),
        }

        self.play_src = args.last().cloned().unwrap_or_default();
        self.ab = (None, None);
        let mut child = match std::process::Command::new(&mpv)
            .args(&args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            Ok(c) => c,
            Err(e) => {
                self.message = format!("mpv did not start: {e}. Check that mpv.exe is in the mpv folder next to the app.");
                return;
            }
        };
        self.playing = Some(ep);
        self.last = Some(key.clone());
        self.resume_key = None;
        self.playing_key = key;
        self.stop_chain = false;
        self.force_finish = false;
        self.next_card = 0;
        self.play_estimate.clear();
        self.cache_wait = 3.0;
        self.drop_note.clear();
        self.drop_watch.set(None);
        self.pb = Playback::default();
        self.skip_run = SkipRun::default();
        self.chapters = None;
        self.message.clear();

        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let _ = child.wait();
            let _ = tx.send(Msg::MpvExit(generation));
        });
        let (itx, irx) = unbounded_channel();
        self.ipc = Some(itx);
        if start_paused {
            let s = resume_at.unwrap_or(0.0) as u64;
            let at = format!("{}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60);
            self.mpv_send(json!(["show-text", format!("Continue at {at}: press Space"), 6000]));
        }
        tokio::spawn(ipc_task(pipe, self.tx.clone(), irx));
    }

    /// Live playback figures for the options panel, one per line.
    fn perf(&self) -> String {
        if self.playing.is_none() || self.pb.dur <= 0.0 {
            return String::new();
        }
        format!(
            "{:.2} fps (source {:.2}, display {:.0} Hz)\n{}, decode: {}\ndropped {}, mistimed {}",
            self.pb.fps,
            self.pb.source_fps,
            self.pb.display_fps,
            self.pb.size,
            if self.pb.hwdec.is_empty() { "software" } else { self.pb.hwdec.as_str() },
            self.pb.drops + self.pb.decoder_drops,
            self.pb.mistimed
        )
    }

    /// Ranges to skip in the file that plays. Empty until mpv has reported duration and chapters.
    fn skip_ranges_now(&self) -> Vec<SkipRange> {
        let (Some(id), Some(chapters)) = (self.playing, self.chapters.as_ref()) else { return Vec::new() };
        if self.pb.dur <= 0.0 {
            return Vec::new();
        }
        self.sources.iter().find(|s| s.id == id.0).map(|s| skip_ranges(&s.skips, self.pb.dur, chapters)).unwrap_or_default()
    }

    /// Called on every position report: jumps over the intro or outro when playback runs into it.
    fn auto_skip(&mut self) {
        if self.playing.is_none() || self.chapters.is_none() || self.pb.dur <= 0.0 {
            return;
        }
        let ranges = self.skip_ranges_now();
        let clock = self.started_at.elapsed().as_secs_f64();
        let Some(r) = self.skip_run.step(&ranges, self.pb.pos, clock) else { return };
        let what = if r.intro { "intro" } else { "outro" };
        if r.end && self.next_card == 2 {
            // "Cancel" on the Next card: this episode plays to its end
            return;
        }
        if r.end {
            if self.settings.autoplay {
                // same as "Next episode": this one counts as watched
                self.force_finish = true;
                self.mpv_send(json!(["quit"]));
            } else {
                self.mpv_send(json!(["show-text", format!("Skipped {what}. Backspace: undo"), 4000]));
                self.mpv_send(json!(["seek", 100, "absolute-percent+exact"]));
            }
        } else {
            self.mpv_send(json!(["seek", r.to, "absolute+exact"]));
            self.mpv_send(json!(["show-text", format!("Skipped {what}. Backspace: undo"), 4000]));
        }
    }

    fn screenshot_dir(&self) -> PathBuf {
        if self.settings.screenshot_dir.trim().is_empty() {
            self.paths.resource_dir.join("screenshots")
        } else {
            PathBuf::from(from_portable(&self.paths.resource_dir, self.settings.screenshot_dir.trim()))
        }
    }

    fn open_screenshots(&self) {
        let dir = self.screenshot_dir();
        let _ = std::fs::create_dir_all(&dir);
        if !self.test_bg {
            let _ = std::process::Command::new("explorer").arg(&dir).spawn();
        }
    }

    /// "Bookmarks and chapters": a list on the video. A click goes there.
    fn bookmark_menu(&self) {
        let marks = self.bookmarks.get(&self.playing_key).cloned().unwrap_or_default();
        let mut items = vec![json!({ "title": "Add a bookmark here", "hint": "P", "value": "script-message tqp bookmark-add" })];
        for t in &marks {
            items.push(json!({ "title": format!("Bookmark {}", fmt_clock(*t)), "icon": "bookmark", "value": format!("seek {t} absolute") }));
        }
        for (t, title) in self.chapters.as_deref().unwrap_or_default() {
            let title = if title.is_empty() { "Chapter".to_string() } else { title.clone() };
            items.push(json!({ "title": title, "hint": fmt_clock(*t), "value": format!("seek {t} absolute") }));
        }
        if !marks.is_empty() {
            let remove: Vec<Value> = marks
                .iter()
                .map(|t| json!({ "title": format!("Bookmark {}", fmt_clock(*t)), "value": format!("script-message tqp bookmark-del {t}") }))
                .collect();
            items.push(json!({ "title": "Remove a bookmark", "items": remove }));
        }
        let menu = json!({ "type": "tqp-bookmarks", "title": "Bookmarks and chapters", "items": items });
        self.mpv_send(json!(["script-message-to", "uosc", "open-menu", menu.to_string()]));
    }

    /// Saves the frame on screen (no subtitles) to a temporary PNG and puts it on the clipboard.
    fn copy_frame(&mut self) {
        if self.playing.is_none() {
            return;
        }
        let path = std::env::temp_dir().join(format!("tqp-frame-{}.png", std::process::id()));
        let _ = std::fs::remove_file(&path);
        self.mpv_send(json!(["screenshot-to-file", path.to_string_lossy(), "video"]));
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            // wait for mpv to finish writing the file
            let mut size = 0;
            let mut ready = false;
            for _ in 0..50 {
                std::thread::sleep(Duration::from_millis(100));
                let now = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                if now > 0 && now == size {
                    ready = true;
                    break;
                }
                size = now;
            }
            let ok = ready && image_to_clipboard(&path);
            let _ = std::fs::remove_file(&path);
            let text = if ok { "Frame copied to the clipboard" } else { "The frame could not be copied. Press S to save a screenshot instead." };
            let _ = tx.send(Msg::Note(text.to_string()));
        });
    }

    /// "Intro starts here", "Intro ends here", "Outro starts here": take the current position.
    fn skip_set(&mut self, what: &str) {
        let (pos, dur) = (self.pb.pos, self.pb.dur);
        let Some(s) = self.playing.and_then(|id| self.sources.iter_mut().find(|s| s.id == id.0)) else { return };
        let c = &mut s.skips;
        let note = match what {
            "intro-start" => {
                let end = c.intro.map(|(_, b)| b).filter(|b| *b > pos + 1.0).unwrap_or(pos + 90.0);
                c.intro = Some((pos, end));
                c.intro_on = true;
                format!("Intro: {}", c.intro_text())
            }
            "intro-end" => {
                let start = c.intro.map(|(a, _)| a).filter(|a| *a < pos - 1.0).unwrap_or(0.0);
                if pos - start < 1.0 {
                    return;
                }
                c.intro = Some((start, pos));
                c.intro_on = true;
                format!("Intro: {}", c.intro_text())
            }
            "outro-start" if dur > pos + 1.0 => {
                c.outro = Some(dur - pos);
                c.outro_from_end = true;
                c.outro_on = true;
                format!("Outro: {}", c.outro_text())
            }
            _ => return,
        };
        let scope = if s.local { "every local file" } else { "every episode of this torrent" };
        // the range was set by hand: do not jump out of it now
        self.skip_run.prev = Some(pos);
        self.mpv_send(json!(["show-text", format!("{note}. Used for {scope}."), 4000]));
        self.persist();
    }

    /// The backend changes a setting itself (on-video menu): apply, save, tell the panels.
    fn change_settings(&mut self, new: Settings, note: String) {
        let old = std::mem::replace(&mut self.settings, new);
        self.apply_live(&old, &self.settings);
        self.settings_seq += 1;
        self.persist();
        if !note.is_empty() {
            self.mpv_send(json!(["show-text", note]));
        }
        self.ctx.request_repaint();
    }

    /// `script-message tqp ...` from the on-video controls.
    fn remote(&mut self, args: &[String]) {
        let on = |b: bool| if b { "on" } else { "off" };
        let arg = args.get(1).map(String::as_str).unwrap_or("");
        let mut s = self.settings.clone();
        match args.first().map(String::as_str).unwrap_or("") {
            "next" => {
                self.force_finish = true;
                self.mpv_send(json!(["quit"]));
            }
            "stop" => {
                self.stop_chain = true;
                self.mpv_send(json!(["quit"]));
            }
            "next-now" => {
                self.force_finish = true;
                self.mpv_send(json!(["quit"]));
            }
            "next-cancel" => {
                self.next_card = 2;
                self.stop_chain = true;
                self.mpv_send(json!(["show-text", "Nothing plays after this episode.", 3000]));
            }
            "prev" => self.prev(),
            "skip-set" => self.skip_set(arg),
            "back" => {
                // Backspace: undo a skip made in the last 15 s, else go to the start
                let clock = self.started_at.elapsed().as_secs_f64();
                if self.skip_run.last.is_some_and(|(at, _)| clock - at <= 15.0) {
                    self.remote(&["skip-undo".to_string()]);
                } else {
                    self.mpv_send(json!(["seek", 0, "absolute"]));
                }
            }
            "copy-frame" => self.copy_frame(),
            "open-screenshots" => self.open_screenshots(),
            "reopen-last" => self.reopen_last(),
            "bookmarks" => self.bookmark_menu(),
            "sleep-menu" => self.sleep_menu(),
            "sleep" => self.sleep_cmd(&args[1..].join(" ")),
            "save-clip" => {
                let at = |i: usize| args.get(i).and_then(|x| x.parse::<f64>().ok());
                self.save_clip(at(1).zip(at(2)));
            }
            "bookmark-add" if self.playing.is_some() => {
                let pos = self.pb.pos;
                let list = self.bookmarks.entry(self.playing_key.clone()).or_default();
                if !list.iter().any(|t| (t - pos).abs() < 1.0) {
                    list.push(pos);
                    list.sort_by(|a, b| a.total_cmp(b));
                }
                self.mpv_send(json!(["show-text", format!("Bookmark added at {}. H shows the list.", fmt_clock(pos)), 3000]));
                self.persist();
            }
            "bookmark-del" => {
                let at: f64 = arg.parse().unwrap_or(-1.0);
                let mut removed = false;
                if let Some(list) = self.bookmarks.get_mut(&self.playing_key) {
                    removed = remove_bookmark(list, at);
                    if list.is_empty() {
                        self.bookmarks.remove(&self.playing_key);
                    }
                }
                let note = if removed { format!("Bookmark {} removed", fmt_clock(at)) } else { "That bookmark was not found. Open the list again (H).".to_string() };
                self.mpv_send(json!(["show-text", note, 3000]));
                self.persist();
            }
            "colour" => {
                let step: i32 = args.get(2).and_then(|x| x.parse().ok()).unwrap_or(0);
                let note = match arg {
                    "reset" => {
                        s.brightness = 0;
                        s.contrast = 0;
                        s.saturation = 0;
                        "Brightness, contrast, saturation: 0".to_string()
                    }
                    "brightness" => {
                        s.brightness = (s.brightness + step).clamp(-100, 100);
                        format!("Brightness: {:+}", s.brightness)
                    }
                    "contrast" => {
                        s.contrast = (s.contrast + step).clamp(-100, 100);
                        format!("Contrast: {:+}", s.contrast)
                    }
                    "saturation" => {
                        s.saturation = (s.saturation + step).clamp(-100, 100);
                        format!("Saturation: {:+}", s.saturation)
                    }
                    _ => return,
                };
                self.change_settings(s, note);
            }
            "skip-toggle" => {
                if let Some(s) = self.playing.and_then(|id| self.sources.iter_mut().find(|s| s.id == id.0)) {
                    let on = !(s.skips.intro_on || s.skips.outro_on);
                    s.skips.intro_on = on;
                    s.skips.outro_on = on;
                    self.mpv_send(json!(["show-text", format!("Skip intro and outro: {}", if on { "on" } else { "off" }), 3000]));
                    self.persist();
                }
            }
            "skip-undo" => {
                if let Some(at) = self.skip_run.undo() {
                    self.mpv_send(json!(["seek", at, "absolute+exact"]));
                    self.mpv_send(json!(["show-text", "Skip undone. Nothing more is skipped in this episode.", 4000]));
                }
            }
            // these need the window: it picks them up on its next frame
            name @ ("open-file" | "open-folder" | "paste-open" | "toggle-playlist" | "toggle-options" | "jump-to-time"
            | "shortcuts" | "skip-setup" | "on-top" | "mini") => {
                self.requests.lock().unwrap().push(name.to_string());
                self.ctx.request_repaint();
            }
            "window-size" => {
                self.requests.lock().unwrap().push(format!("window-size {arg}"));
                self.ctx.request_repaint();
            }
            "hwdec" if HWDECS.contains(&arg) => {
                s.hwdec = arg.to_string();
                self.change_settings(s, format!("Hardware decoding: {arg}"));
            }
            "toggle-fullscreen" => {
                // one press must change it once, also when a key reaches mpv by two routes
                if self.fs_changed.elapsed() >= Duration::from_millis(250) {
                    self.fs_changed = Instant::now();
                    self.fs_count.0 += 1;
                    self.fullscreen.fetch_xor(true, AtomicOrdering::Relaxed);
                }
                self.ctx.request_repaint();
            }
            "exit-fullscreen" => {
                self.fullscreen.store(false, AtomicOrdering::Relaxed);
                self.ctx.request_repaint();
            }
            "preset" if crate::types::SHADER_PRESETS.contains(&arg) => {
                s.shader = arg.to_string();
                self.change_settings(s, String::new());
            }
            "fps" => {
                s.show_fps = !s.show_fps;
                self.change_settings(s, String::new());
            }
            "audio" => {
                let note = match arg {
                    "mute" => {
                        s.mute = !s.mute;
                        format!("Mute: {}", on(s.mute))
                    }
                    "normalise" => {
                        s.normalise = !s.normalise;
                        format!("Normalise loudness: {}", on(s.normalise))
                    }
                    "night" => {
                        s.night_mode = !s.night_mode;
                        format!("Night mode: {}", on(s.night_mode))
                    }
                    "voice" => {
                        s.voice_boost = !s.voice_boost;
                        format!("Voice boost: {}", on(s.voice_boost))
                    }
                    "bass" => {
                        s.bass = if s.bass == 0 { 6 } else { 0 };
                        format!("Bass: {:+} dB", s.bass)
                    }
                    "treble" => {
                        s.treble = if s.treble == 0 { 4 } else { 0 };
                        format!("Treble: {:+} dB", s.treble)
                    }
                    _ => return,
                };
                self.change_settings(s, note);
            }
            _ => {}
        }
    }

    /// Test runs only (TQP_TEST_BG): commands from data/test-cmd.txt, one per line.
    fn test_commands(&mut self) {
        let path = self.paths.data_dir.join("test-cmd.txt");
        let Ok(text) = std::fs::read_to_string(&path) else { return };
        let _ = std::fs::remove_file(&path);
        for line in text.lines() {
            let mut it = line.split_whitespace();
            let name = it.next().unwrap_or("");
            let rest: Vec<&str> = it.collect();
            let n = |i: usize| rest.get(i).and_then(|x| x.parse::<usize>().ok()).unwrap_or(0);
            let id = (n(0), n(1));
            let cmd = match name {
                "play" if rest.is_empty() => Cmd::Play(None),
                "play" => Cmd::Play(Some(id)),
                "stop" => Cmd::Stop,
                "next" => Cmd::Next,
                "delete" => Cmd::DeleteData(id),
                "download" => Cmd::DownloadNow(id),
                "pauseep" => Cmd::PauseEpisode(id, n(2) == 1),
                "pauseall" => Cmd::PauseAll(n(0) == 1),
                "pausesrc" => Cmd::PauseSource(n(0), n(1) == 1),
                "skip" => Cmd::Skip(id),
                "filler" => Cmd::SkipFiller(id),
                "unwatch" => Cmd::Unwatch(id),
                "remove" => Cmd::RemoveSource(n(0)),
                "choose" => Cmd::ChooseFiles(n(0)),
                "cancel" => Cmd::CancelSource(n(0)),
                "confirm" => Cmd::ConfirmSource { id: n(0), files: rest.iter().skip(1).filter_map(|x| x.parse().ok()).collect() },
                "add" => Cmd::Add(rest.join(" ")),
                "fillerfetch" => Cmd::FillerFetch(n(0), rest.iter().skip(1).copied().collect::<Vec<_>>().join(" ")),
                "redraw" => Cmd::Redraw,
                "prev" => Cmd::Prev,
                "open" => Cmd::Open { paths: vec![PathBuf::from(rest.join(" "))], play: true },
                "remote" => {
                    self.remote(&rest.iter().map(|x| x.to_string()).collect::<Vec<_>>());
                    continue;
                }
                "bulk" => {
                    let op = match rest.first().copied().unwrap_or("") {
                        "remove" => BulkOp::Remove,
                        "skip" => BulkOp::Skip,
                        "download" => BulkOp::DownloadNow,
                        "pause" => BulkOp::Pause,
                        "resume" => BulkOp::Resume,
                        "delete" => BulkOp::DeleteData,
                        _ => continue,
                    };
                    let nums: Vec<usize> = rest.iter().skip(1).filter_map(|x| x.parse().ok()).collect();
                    Cmd::Bulk(op, nums.chunks_exact(2).map(|c| (c[0], c[1])).collect())
                }
                "shader" => {
                    let mut s = self.settings.clone();
                    s.shader = rest.first().copied().unwrap_or("auto").to_string();
                    self.change_settings(s, String::new());
                    continue;
                }
                "set" => {
                    // set <field> <json value>
                    let mut v = serde_json::to_value(&self.settings).unwrap_or_default();
                    if let (Some(k), Ok(val)) = (rest.first(), serde_json::from_str::<Value>(&rest[1.min(rest.len())..].join(" "))) {
                        v[*k] = val;
                        if let Ok(s) = serde_json::from_value::<Settings>(v) {
                            self.change_settings(s, String::new());
                        }
                    }
                    continue;
                }
                "mpv" => {
                    if let Ok(cmd) = serde_json::from_str::<Value>(&rest.join(" ")) {
                        self.mpv_send(cmd);
                    }
                    continue;
                }
                "limit" => {
                    let mut s = self.settings.clone();
                    s.down_limit_kbps = n(0) as u32;
                    s.up_limit_kbps = n(1) as u32;
                    self.change_settings(s, String::new());
                    self.apply_limits();
                    continue;
                }
                "dump" => {
                    let v = self.view.lock().unwrap();
                    let eps: Vec<String> = v
                        .episodes
                        .iter()
                        .map(|e| format!("{:?} {:?} {:.0}% {} / {} {}", e.id, e.state, e.progress * 100.0, e.downloaded, e.size, e.name))
                        .collect();
                    let choosing: Vec<String> = v
                        .choosing
                        .iter()
                        .map(|c| format!("choose {} ready={} fresh={} files={} checked={} {}", c.id, c.ready, c.fresh, c.files.len(), c.files.iter().filter(|f| f.checked).count(), c.name))
                        .collect();
                    let errors: Vec<String> = v.sources.iter().filter_map(|s| s.error.as_ref().map(|e| format!("error {} {e}", s.id))).collect();
                    let text = format!(
                        "fullscreen={} toggles_mpv={} toggles_app={} port={:?} uploaded={} playing={:?} paused={} shader={} applied={} height={} note={} started={} buffering={} down={:.0} peers={} on_disk={} all_paused={} msg={}\n{}\n{}\n{}\n",
                        self.fullscreen.load(AtomicOrdering::Relaxed), self.fs_count.0, self.fs_count.1, v.listen_port, v.uploaded, v.playing, v.paused, self.settings.shader, self.applied_shader.borrow(), self.pb.height, v.shader_note, v.started, v.buffering, v.down_bps, v.peers, v.on_disk, v.all_paused, v.message,
                        eps.join("\n"), choosing.join("\n"), errors.join("\n")
                    );
                    let text = format!("{text}net_on={} {:?}\n", v.net_on, v.nets);
                    drop(v);
                    let _ = std::fs::write(self.paths.data_dir.join("test-view.txt"), text);
                    continue;
                }
                _ => continue,
            };
            let _ = self.tx.send(Msg::Cmd(cmd));
        }
    }

    /// Adapter name for --d3d11-adapter, None for the system default.
    fn adapter(&self) -> Option<&String> {
        let want = self.settings.gpu.trim().to_lowercase();
        if want.is_empty() || want == "auto" {
            return None;
        }
        self.adapters.iter().find(|a| a.to_lowercase().contains(&want))
    }

    /// Corner readout: "FPS 23.98 / drops 0". Refreshed every tick while enabled.
    fn fps_overlay(&self, show: bool) {
        let data = if show {
            format!("{{\\an9\\fs13\\bord1.2\\shad0}}FPS {:.2} / drops {}", self.pb.fps, self.pb.drops + self.pb.decoder_drops)
        } else {
            String::new()
        };
        let format = if show { "ass-events" } else { "none" };
        self.mpv_send(json!({ "name": "osd-overlay", "id": 41, "format": format, "data": data, "res_x": 0, "res_y": 540 }));
    }

    fn apply_live(&self, old: &Settings, new: &Settings) {
        if old.show_fps != new.show_fps {
            self.fps_overlay(new.show_fps);
        }
        let yn = |b: bool| if b { "yes" } else { "no" };
        let set = |name: &str, v: Value| self.mpv_send(json!(["set_property", name, v]));
        if old.brightness != new.brightness { set("brightness", json!(new.brightness)); }
        if old.contrast != new.contrast { set("contrast", json!(new.contrast)); }
        if old.saturation != new.saturation { set("saturation", json!(new.saturation)); }
        if old.gamma != new.gamma { set("gamma", json!(new.gamma)); }
        if old.sharpen != new.sharpen { set("sharpen", json!(new.sharpen)); }
        if old.deband_threshold != new.deband_threshold { set("deband-threshold", json!(new.deband_threshold)); }
        if old.deband_grain != new.deband_grain { set("deband-grain", json!(new.deband_grain)); }
        if old.antiring != new.antiring { set("scale-antiring", json!(new.antiring)); }
        if old.volume != new.volume { set("volume", json!(new.volume)); }
        if old.mute != new.mute { set("mute", json!(new.mute)); }
        if old.volume != new.volume || old.mute != new.mute { self.volume_set.set(Instant::now()); }
        if old.audio_delay != new.audio_delay { set("audio-delay", json!(new.audio_delay)); }
        if old.sub_visible != new.sub_visible {
            set("sub-visibility", json!(new.sub_visible));
            if new.sub_visible && self.expect_sid.get() == 0 && self.playing.is_some() {
                self.choose_track(false, true);
            }
        }
        if self.playing.is_some() {
            if old.audio_lang != new.audio_lang || old.audio_pick != new.audio_pick {
                set("alang", json!(lang_arg(&new.audio_pick, &new.audio_lang)));
                self.choose_track(true, true);
            }
            if old.sub_lang != new.sub_lang || old.sub_pick != new.sub_pick {
                set("slang", json!(lang_arg(&new.sub_pick, &new.sub_lang)));
                self.choose_track(false, true);
            }
        }
        if old.sub_delay != new.sub_delay { set("sub-delay", json!(new.sub_delay)); }
        if old.sub_scale != new.sub_scale { set("sub-scale", json!(new.sub_scale)); }
        if old.sub_pos != new.sub_pos { set("sub-pos", json!(new.sub_pos)); }
        if old.sub_font_size != new.sub_font_size { set("sub-font-size", json!(new.sub_font_size)); }
        if old.sub_colour != new.sub_colour { set("sub-color", json!(sub_colour_value(&new.sub_colour))); }
        if old.sub_outline != new.sub_outline { set("sub-outline-size", json!(new.sub_outline)); }
        if old.sub_override != new.sub_override { set("sub-ass-override", json!(if new.sub_override { "force" } else { "scale" })); }
        if old.volume_max != new.volume_max { set("volume-max", json!(new.volume_max.clamp(100, 300))); }
        if old.screenshot_dir != new.screenshot_dir { set("screenshot-directory", json!(self.screenshot_dir().to_string_lossy())); }
        if audio_filters(old) != audio_filters(new) { set("af", json!(audio_filters(new))); }
        if old.speed != new.speed { set("speed", json!(new.speed)); }
        if old.scale != new.scale {
            set("scale", json!(new.scale));
            set("cscale", json!(new.scale));
        }
        if old.deband != new.deband { set("deband", json!(yn(new.deband))); }
        if old.interpolation != new.interpolation { set("interpolation", json!(yn(new.interpolation))); }
        if old.hwdec != new.hwdec { set("hwdec", json!(new.hwdec)); }
        if old.shader != new.shader || (new.shader == "custom" && old.stack != new.stack) {
            let preset = self.resolved(&new.shader);
            if preset != *self.applied_shader.borrow() {
                self.set_shaders(&preset);
            }
            let text = if new.shader == "auto" {
                format!("Enhance: auto ({preset})")
            } else if let Some(st) = Stack::from_key(&preset) {
                format!("Enhance: custom ({}, {}, {})", st.clean, st.upscale, st.sharpen)
            } else {
                format!("Enhance: {preset}")
            };
            self.mpv_send(json!(["show-text", text]));
        }
        let picture = |s: &Settings| {
            (
                (s.brightness, s.contrast, s.saturation, s.gamma, s.deband, s.deband_threshold, s.deband_grain, s.interpolation),
                (s.sharpen.to_bits(), s.antiring.to_bits(), s.sub_scale.to_bits(), s.sub_delay.to_bits(), s.sub_pos, s.sub_visible),
                (s.shader.clone(), s.scale.clone(), s.show_fps),
            )
        };
        if picture(old) != picture(new) {
            self.request_redraw();
        }
    }

    /// Returns true when the backend task should end.
    async fn handle(&mut self, m: Msg) -> bool {
        match m {
            Msg::Added { src, res } => self.on_added(src, res).await,
            Msg::Prop(name, v) => match name.as_str() {
                "time-pos" => if let Some(x) = v.as_f64() {
                    self.pb.pos = x;
                    self.auto_skip();
                    self.next_card_check();
                },
                "chapter-list" => {
                    let list = v.as_array().map(|a| {
                        a.iter().map(|c| (c["time"].as_f64().unwrap_or(0.0), c["title"].as_str().unwrap_or("").to_string())).collect()
                    });
                    self.chapters = Some(list.unwrap_or_default());
                },
                "duration" => if let Some(x) = v.as_f64() {
                    self.pb.dur = x;
                    if x > 0.0 && !self.playing_key.is_empty() {
                        self.durations.insert(self.playing_key.clone(), x);
                    }
                },
                "ab-loop-a" => self.ab.0 = v.as_f64(),
                "ab-loop-b" => self.ab.1 = v.as_f64(),
                "percent-pos" => if let Some(x) = v.as_f64() { self.pb.percent = x },
                "pause" => {
                    self.pb.paused = v.as_bool().unwrap_or(false);
                    if self.pb.paused && self.pb.pos > 5.0 && self.pb.percent < self.settings.watched_percent {
                        self.resume.insert(self.playing_key.clone(), self.pb.pos);
                        self.persist();
                    }
                }
                // wheel / on-video volume: mirror into the settings, never echo back to mpv
                "volume" => {
                    if let Some(x) = v.as_f64() {
                        if (x - self.settings.volume).abs() > 0.01 && self.volume_set.get().elapsed() > Duration::from_millis(600) {
                            self.settings.volume = x;
                            self.settings_seq += 1;
                            self.persist();
                            self.ctx.request_repaint();
                        }
                    }
                }
                "mute" => {
                    if let Some(x) = v.as_bool() {
                        if x != self.settings.mute && !self.test_bg && self.volume_set.get().elapsed() > Duration::from_millis(600) {
                            self.settings.mute = x;
                            self.settings_seq += 1;
                            self.persist();
                            self.ctx.request_repaint();
                        }
                    }
                }
                "paused-for-cache" => {
                    let now = v.as_bool().unwrap_or(false);
                    // say why the picture stands still, and when it moves again
                    if now != self.pb.buffering && self.pb.pos > 1.0 {
                        let text = if !now {
                            "Playing again"
                        } else if self.guard {
                            "Paused: waiting for data. Downloads are stopped by the free-space limit."
                        } else {
                            "Paused: waiting for data. The download is slower than playback."
                        };
                        self.mpv_send(json!(["show-text", text, 4000]));
                    }
                    self.pb.buffering = now;
                    self.ctx.request_repaint();
                }
                "cache-buffering-state" => if let Some(x) = v.as_f64() { self.pb.buffer_percent = x },
                "mistimed-frame-count" => if let Some(x) = v.as_i64() { self.pb.mistimed = x },
                "container-fps" => if let Some(x) = v.as_f64() { self.pb.source_fps = x },
                "display-fps" => if let Some(x) = v.as_f64() { self.pb.display_fps = x },
                "hwdec-current" => self.pb.hwdec = v.as_str().unwrap_or("no").to_string(),
                "video-params" => {
                    if let (Some(w), Some(h)) = (v["w"].as_i64(), v["h"].as_i64()) {
                        self.pb.size = format!("{w}x{h}");
                        self.pb.height = h;
                        // set here, after the connection exists, so that a refusal by the driver is seen in the log
                        let applied = self.applied_shader.borrow().clone();
                        if is_rtx(&applied) && self.vsr_scale.get() != vsr_scale_for(h) {
                            self.set_shaders(&applied);
                        }
                        if self.settings.shader == "auto" {
                            let preset = auto_preset(h);
                            self.auto_last = preset.to_string();
                            if preset != *self.applied_shader.borrow() {
                                self.set_shaders(preset);
                                self.request_redraw();
                            }
                        }
                    }
                }
                "track-list" => {
                    self.pb.tracks = v
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter(|t| t["type"] == "audio" || t["type"] == "sub")
                                .map(|t| Track {
                                    audio: t["type"] == "audio",
                                    id: t["id"].as_i64().unwrap_or(0),
                                    lang: t["lang"].as_str().unwrap_or("").to_string(),
                                    title: t["title"].as_str().unwrap_or("").to_string(),
                                    selected: t["selected"].as_bool().unwrap_or(false),
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    if self.pb.tracks_at.is_none() && !self.pb.tracks.is_empty() {
                        self.pb.tracks_at = Some(Instant::now());
                        self.choose_track(true, false);
                        self.choose_track(false, false);
                    }
                }
                "aid" => {
                    self.cur_tracks.0 = v.as_i64();
                    self.track_changed(true, &v);
                }
                "sid" => {
                    self.cur_tracks.1 = v.as_i64();
                    self.track_changed(false, &v);
                }
                "estimated-vf-fps" => if let Some(x) = v.as_f64() { self.pb.fps = x },
                "frame-drop-count" => if let Some(x) = v.as_i64() { self.pb.drops = x },
                "decoder-frame-drop-count" => if let Some(x) = v.as_i64() { self.pb.decoder_drops = x },
                "demuxer-cache-time" => if let Some(x) = v.as_f64() { self.pb.cache_time = x },
                _ => {}
            },
            Msg::Eof => self.pb.eof = true,
            Msg::Note(text) => self.mpv_send(json!(["show-text", text, 3000])),
            Msg::UpdChecked(res, manual) => {
                match res {
                    Ok(Some(rel)) => {
                        self.upd.available = rel.version.clone();
                        self.upd.installable = rel.sha_url.is_some() && !rel.zip_url.is_empty();
                        self.upd.note.clear();
                        if manual {
                            self.upd.later = false;
                        }
                        self.upd_rel = Some(rel);
                    }
                    Ok(None) if manual => self.upd.note = "This is the newest version.".into(),
                    Err(e) if manual => self.upd.note = format!("The check did not work: {e}. Try again later."),
                    // at start, no answer is normal (no network): nothing is shown
                    _ => {}
                }
                self.ctx.request_repaint();
            }
            Msg::UpdProgress(text) => {
                self.upd.busy = text;
                self.ctx.request_repaint();
            }
            Msg::UpdFetched(res) => match res {
                Ok(new) => {
                    self.upd_new = Some(new);
                    if self.upd_clicked {
                        // the click allows the update to end playback
                        if self.playing.is_some() {
                            self.stop_chain = true;
                            self.mpv_send(json!(["quit"]));
                        }
                        self.upd_swap_at = Some(Instant::now() + Duration::from_secs(2));
                    }
                }
                Err(e) => {
                    self.upd.busy.clear();
                    self.upd.error = format!("The update was not installed: {e}. The version in use stays.");
                }
            },
            Msg::Clip(text) => {
                self.mpv_send(json!(["show-text", text.clone(), 6000]));
                self.clip_note = text;
            }
            Msg::Filler(mut res) => {
                // the site counts episodes from the first one on: in a torrent with seasons the
                // numbers become season and episode by position
                if let Some((text, count)) = self.sources.iter().find(|s| s.id == res.src).filter(|_| res.ok).and_then(|s| abs_to_pairs(&res.text, &s.all)) {
                    res.note = format!(
                        "The page counts episodes from the first one on. Here each number was turned into season and episode by its place in this torrent's list of {count} episodes. Check the list before you use it."
                    );
                    res.text = text;
                }
                if self.test_bg {
                    let _ = std::fs::write(self.paths.data_dir.join("filler-test.txt"), format!("{} {} {}", res.ok, res.url, res.text));
                }
                if self.filler.as_ref().is_some_and(|f| f.busy && f.src == res.src && f.url == res.url) {
                    self.filler = Some(res);
                }
            }
            Msg::Preset(preset) => {
                if self.playing.is_some() && self.resolved(&self.settings.shader) == preset {
                    if self.pb.percent < self.settings.watched_percent {
                        self.after_exit = self.playing;
                        self.mpv_send(json!(["quit"]));
                    } else {
                        self.mpv_send(json!(["show-text", "This preset starts with the next episode", 4000]));
                    }
                }
            }
            Msg::VsrFail(text) => {
                self.vsr_error = Some(text);
                if is_rtx(&self.applied_shader.borrow().clone()) {
                    self.set_shaders("off");
                    self.mpv_send(json!(["show-text", "RTX Video did not start. The NVIDIA driver refused it. The preset is off for this run.", 6000]));
                }
            }
            Msg::Redraw => {
                self.redraw_pending.set(false);
                if self.playing.is_some() && self.pb.paused {
                    self.mpv_send(json!(["seek", 0, "relative+exact"]));
                }
            }
            Msg::Remote(args) => self.remote(&args),
            Msg::MpvExit(generation) => {
                if generation != self.mpv_gen {
                    return false;
                }
                self.ipc = None;
                let was = self.playing.take();
                let key = std::mem::take(&mut self.playing_key);
                // A stream that breaks early also ends with "eof", so only the
                // position (or an explicit Next) decides whether it was watched.
                let finished = self.force_finish || self.pb.percent >= self.settings.watched_percent;
                if finished {
                    self.today().eps += 1;
                    // sleep timer by episodes: nothing starts after the last one
                    if let Some(SleepMode::Episodes(n)) = self.sleep {
                        if n <= 1 {
                            self.sleep = None;
                            self.stop_chain = true;
                            self.message = "Sleep timer: playback stopped after the episode.".into();
                        } else {
                            self.sleep = Some(SleepMode::Episodes(n - 1));
                        }
                    }
                    self.last = None;
                    self.mark_watched(&key);
                } else {
                    if self.pb.eof {
                        self.message = "Playback stopped before the end. The episode stays in the playlist.".into();
                    }
                    if self.pb.pos > 5.0 {
                        self.resume.insert(key, self.pb.pos);
                    }
                    self.persist();
                }
                if let Some(id) = self.after_exit.take() {
                    if self.rewatch_from(id).await {
                        self.pending_play = Some(id);
                    } else {
                        self.play(Some(id));
                    }
                } else if finished && (self.pb.eof || self.force_finish) && self.settings.autoplay && !self.stop_chain {
                    // the episode after the one that ended; never back to an earlier one
                    let pending: HashSet<EpId> = self.pending().into_iter().map(|e| e.0).collect();
                    if let Some(next) = next_after(&self.order(), &pending, was) {
                        self.play(Some(next));
                    }
                }
                // the last episode ran to its end: the window starts the chosen action, with a countdown
                let pending: HashSet<EpId> = self.pending().into_iter().map(|e| e.0).collect();
                let last = next_after(&self.order(), &pending, was).is_none();
                if self.playing.is_none() && last && finished && self.pb.eof && !self.stop_chain && self.settings.after_queue == "close the app" {
                    self.requests.lock().unwrap().push(format!("queue-ended {}", self.settings.after_queue));
                    self.ctx.request_repaint();
                }
                if self.playing.is_none() {
                    self.fullscreen.store(false, AtomicOrdering::Relaxed);
                }
                self.tick().await;
            }
            Msg::Cmd(c) => match c {
                Cmd::Add(text) => {
                    for line in text.lines() {
                        let path = PathBuf::from(line.trim().trim_matches('"'));
                        if path.is_absolute() && (path.is_dir() || (path.is_file() && is_video(&path))) {
                            self.add_local(vec![path], false);
                        } else {
                            self.add_source(line.to_string(), None, String::new(), false, None, self.settings.ask_files);
                        }
                    }
                    self.tick().await;
                }
                Cmd::Play(id) => {
                    // a filler episode started by hand plays; the playlist goes on in order after it
                    if let Some(id) = id {
                        if let Some(s) = self.sources.iter_mut().find(|s| s.id == id.0) {
                            if s.skip_ids.contains(&id.1) {
                                s.forced.insert(id.1);
                            }
                        }
                    }
                    match id {
                        // another episode plays: close it and start this one, watched or not
                        Some(id) if self.playing.is_some() => {
                            if self.playing != Some(id) && self.order().contains(&id) {
                                self.after_exit = Some(id);
                                self.stop_chain = true;
                                self.mpv_send(json!(["quit"]));
                            }
                        }
                        // a watched episode has to be downloaded again first
                        Some(id) if self.playing.is_none() && self.rewatch_from(id).await => {
                            self.mark_earlier(id);
                            self.pending_play = Some(id);
                        }
                        Some(id) if self.playing.is_none() => {
                            self.mark_earlier(id);
                            self.play(Some(id));
                        }
                        _ => self.play(id),
                    }
                    self.tick().await;
                }
                Cmd::Unwatch(id) => {
                    self.unwatch(id).await;
                    self.tick().await;
                }
                Cmd::Note(text) => self.mpv_send(json!(["show-text", text, 3000])),
                Cmd::OpenScreenshots => self.open_screenshots(),
                Cmd::ReopenLast => self.reopen_last(),
                Cmd::FillerFetch(src, show) => self.filler_fetch(src, show),
                Cmd::FillerClear => self.filler = None,
                Cmd::SetKeys(user) => {
                    let mut k = keys::Keys::load(&self.paths.resource_dir, &self.paths.data_dir);
                    let old = std::mem::replace(&mut k.user, user);
                    if let Err(e) = k.save(&self.paths.data_dir) {
                        self.message = format!("The keys could not be saved to data/input.conf: {e}. Check that the data folder can be written.");
                    }
                    if self.playing.is_some() {
                        // the video that plays takes the change at once; its menu shows the new keys from the next episode
                        for (key, _) in old.iter().filter(|(key, _)| !k.user.iter().any(|(n, _)| n == key)) {
                            self.mpv_send(json!(["keybind", key, k.command(key).unwrap_or("ignore")]));
                        }
                        for (key, cmd) in &k.user {
                            self.mpv_send(json!(["keybind", key, cmd]));
                        }
                    }
                }
                Cmd::Pad(name) => {
                    let playing = self.playing.is_some();
                    match name.as_str() {
                        "play-pause" if playing => {
                            self.mpv_send(json!(["cycle", "pause"]));
                            self.mpv_send(json!(["script-binding", "uosc/flash-pause-indicator"]));
                        }
                        "play-pause" => self.play(None),
                        // the Windows media panel (smtc.rs) says play or pause, not toggle
                        "play" if playing => self.mpv_send(json!(["set_property", "pause", false])),
                        "play" => self.play(None),
                        // lid closed, screen off or Windows going to sleep
                        "pause" if playing => self.mpv_send(json!(["set_property", "pause", true])),
                        "next" if playing => self.remote(&["next".to_string()]),
                        "prev" if playing => self.prev(),
                        "stop" if playing => self.remote(&["stop".to_string()]),
                        "seek-back" if playing => self.mpv_send(json!(["seek", -5])),
                        "seek-forward" if playing => self.mpv_send(json!(["seek", 5])),
                        "volume-up" | "volume-down" if playing => {
                            self.mpv_send(json!(["add", "volume", if name == "volume-up" { 5 } else { -5 }]));
                            self.mpv_send(json!(["script-binding", "uosc/flash-volume"]));
                        }
                        _ => {}
                    }
                }
                Cmd::UpdateCheck => self.update_check(true),
                Cmd::UpdateInstall => self.update_install(true),
                Cmd::UpdateLater => {
                    self.upd.later = true;
                    self.upd.error.clear();
                }
                Cmd::ClearHistory => {
                    self.history.clear();
                    self.persist();
                }
                Cmd::Sleep(arg) => self.sleep_cmd(&arg),
                Cmd::ProfileDefault => {
                    self.profile_default = Some(Profile::of(&self.settings));
                    self.profiles.clear();
                    self.persist();
                }
                Cmd::Seek(t) => {
                    if self.playing.is_some() {
                        self.mpv_send(json!(["seek", t, "absolute"]));
                    }
                }
                Cmd::Stop => {
                    self.stop_chain = true;
                    self.mpv_send(json!(["quit"]));
                }
                Cmd::Next => {
                    self.force_finish = true;
                    self.mpv_send(json!(["quit"]));
                }
                Cmd::Fullscreen(on) => {
                    // mpv cannot go fullscreen while embedded: the app window does it
                    self.fs_changed = Instant::now();
                    self.fs_count.1 += 1;
                    self.fullscreen.store(on, AtomicOrdering::Relaxed);
                    self.ctx.request_repaint();
                }
                Cmd::Key(k) => self.mpv_send(json!(["keypress", k])),
                Cmd::Bulk(op, ids) => self.bulk(op, ids).await,
                Cmd::Open { paths, play } => {
                    self.add_local(paths, play);
                    self.tick().await;
                }
                Cmd::Prev => self.prev(),
                Cmd::Redraw => self.request_redraw(),
                Cmd::Pip(on) => {
                    if self.pip != on {
                        self.pip = on;
                        // uosc reads script-opts again when they change: its controls follow at once
                        for (k, v) in self.pip_opts(on) {
                            self.mpv_send(json!(["change-list", "script-opts", "append", format!("uosc-{k}={v}")]));
                        }
                    }
                }
                Cmd::DownloadNow(id) => {
                    if let Some(key) = self.key_of(id) {
                        self.paused_eps.remove(&key);
                        if !self.pinned.contains(&key) {
                            self.pinned.push(key);
                        }
                        self.persist();
                        self.tick().await;
                    }
                }
                Cmd::PauseEpisode(id, pause) => {
                    if let Some(key) = self.key_of(id) {
                        if pause {
                            self.pinned.retain(|k| k != &key);
                            self.paused_eps.insert(key);
                        } else {
                            self.paused_eps.remove(&key);
                        }
                        self.persist();
                        self.tick().await;
                    }
                }
                Cmd::SkipFiller(id) => {
                    if self.playing != Some(id) {
                        let key = self.key_of(id);
                        // "S2:5" in a torrent with seasons, the plain number elsewhere
                        let number = self.sources.iter().find(|s| s.id == id.0).and_then(|s| {
                            let f = s.files.iter().find(|f| f.file_id == id.1)?;
                            let multi = s.all.iter().any(|f| f.video && f.season.is_some_and(|n| n > 0));
                            match (f.season, f.number) {
                                (Some(se), Some(n)) if se > 0 => Some(format!("S{se}:{n}")),
                                (_, Some(n)) if !multi && !f.special => Some(n.to_string()),
                                _ => None,
                            }
                        });
                        match (number, key) {
                            (Some(n), _) => {
                                if let Some(s) = self.sources.iter_mut().find(|s| s.id == id.0) {
                                    s.skip = if s.skip.trim().is_empty() { n } else { format!("{}, {n}", s.skip.trim()) };
                                    s.reskip();
                                }
                                self.persist();
                            }
                            (None, Some(key)) => self.mark_watched(&key),
                            _ => {}
                        }
                        self.tick().await;
                    }
                }
                Cmd::DeleteData(id) => {
                    if self.is_local(id.0) {
                        // local videos are never deleted
                    } else if self.playing.is_some_and(|p| p.0 == id.0) {
                        self.message = "Stop playback before deleting data from this torrent.".into();
                    } else if let Some(key) = self.key_of(id) {
                        self.pinned.retain(|k| k != &key);
                        self.resume.remove(&key);
                        self.paused_eps.insert(key);
                        self.persist();
                        self.tick().await; // deselects the file
                        self.free(id);
                        self.reload_source(id.0).await; // librqbit re-checks what is left
                    }
                }
                Cmd::PauseAll(pause) => {
                    let ids: Vec<usize> = self.sources.iter().map(|s| s.id).collect();
                    for id in ids {
                        self.pause_source(id, pause).await;
                    }
                    self.persist();
                    self.tick().await;
                }
                Cmd::PauseSource(id, pause) => {
                    self.pause_source(id, pause).await;
                    self.persist();
                    self.tick().await;
                }
                Cmd::Skip(id) => {
                    if self.playing != Some(id) {
                        if let Some((_, key, _, _)) = self.pending().into_iter().find(|e| e.0 == id) {
                            self.mark_watched(&key);
                        }
                        self.tick().await;
                    }
                }
                Cmd::SetEverything(id, on, from, to) => {
                    if let Some(s) = self.sources.iter_mut().find(|s| s.id == id && !s.local) {
                        s.everything = on;
                        s.every_from = from.trim().to_string();
                        s.every_to = to.trim().to_string();
                    }
                    self.persist();
                    self.tick().await;
                }
                Cmd::SetSkips(id, cfg) => {
                    if let Some(s) = self.sources.iter_mut().find(|s| s.id == id) {
                        s.skips = cfg;
                    }
                    self.persist();
                    self.tick().await;
                }
                Cmd::SetSkip(id, text) => {
                    if let Some(s) = self.sources.iter_mut().find(|s| s.id == id) {
                        s.skip = text;
                        s.reskip();
                    }
                    self.persist();
                    self.tick().await;
                }
                Cmd::RemoveSource(id) => {
                    self.remove_source(id, true).await;
                    self.tick().await;
                }
                Cmd::ChooseFiles(id) => {
                    if let Some(s) = self.sources.iter_mut().find(|s| s.id == id) {
                        s.choosing = true;
                    }
                    self.tick().await;
                }
                Cmd::CancelSource(id) => {
                    match self.sources.iter_mut().find(|s| s.id == id) {
                        Some(s) if s.fresh => self.remove_source(id, true).await,
                        Some(s) => s.choosing = false,
                        None => {}
                    }
                    self.tick().await;
                }
                Cmd::ConfirmSource { id, files } => {
                    self.confirm_source(id, files).await;
                    self.tick().await;
                }
                Cmd::Settings(new) => {
                    let old = std::mem::replace(&mut self.settings, new);
                    pad::GLOBAL_MEDIA.store(self.settings.media_global, AtomicOrdering::Relaxed);
                    pad::CONTROLLER.store(self.settings.controller, AtomicOrdering::Relaxed);
                    power::PAUSE_ON_LID.store(self.settings.pause_on_lid, AtomicOrdering::Relaxed);
                    if old.phone != self.settings.phone {
                        self.phone_apply().await;
                    }
                    self.apply_live(&old, &self.settings);
                    self.apply_limits();
                    self.persist();
                    if old.prefetch != self.settings.prefetch
                        || old.autodelete != self.settings.autodelete
                        || old.keep_seed != self.settings.keep_seed
                        || old.upload != self.settings.upload
                    {
                        self.tick().await;
                    }
                }
                Cmd::Phone(id) => {
                    if self.playing.is_some() {
                        // the PC stops here and saves the position; the phone goes on from it
                        self.stop_chain = true;
                        self.mpv_send(json!(["quit"]));
                    } else {
                        let _ = self.rewatch_from(id).await;
                    }
                    self.phone_ep = Some(id);
                    self.tick().await;
                }
                Cmd::PhonePos(id, pos, dur, ended) => self.phone_pos(id, pos, dur, ended).await,
                Cmd::Quit => {
                    self.mpv_send(json!(["quit"]));
                    if self.playing.is_some() && self.pb.pos > 5.0 && self.pb.percent < self.settings.watched_percent {
                        self.resume.insert(self.playing_key.clone(), self.pb.pos);
                    }
                    self.persist();
                    return true;
                }
            },
        }
        false
    }
}

async fn ipc_task(pipe: String, tx: UnboundedSender<Msg>, mut rx: UnboundedReceiver<String>) {
    use tokio::net::windows::named_pipe::ClientOptions;
    let mut client = None;
    for _ in 0..60 {
        match ClientOptions::new().open(&pipe) {
            Ok(c) => {
                client = Some(c);
                break;
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(200)).await,
        }
    }
    let Some(client) = client else { return };
    let (r, mut w) = tokio::io::split(client);
    for (i, p) in ["time-pos", "duration", "percent-pos", "pause", "paused-for-cache", "cache-buffering-state", "demuxer-cache-time", "estimated-vf-fps", "frame-drop-count", "decoder-frame-drop-count", "mistimed-frame-count", "container-fps", "display-fps", "hwdec-current", "video-params", "volume", "mute", "track-list", "aid", "sid", "chapter-list", "ab-loop-a", "ab-loop-b"].iter().enumerate() {
        let line = json!({ "command": ["observe_property", i + 1, p] }).to_string() + "\n";
        if w.write_all(line.as_bytes()).await.is_err() {
            return;
        }
    }
    // warnings only: this is how a refused RTX Video filter is noticed
    let line = json!({ "command": ["request_log_messages", "warn"] }).to_string() + "\n";
    if w.write_all(line.as_bytes()).await.is_err() {
        return;
    }
    let mut lines = BufReader::new(r).lines();
    loop {
        tokio::select! {
            line = lines.next_line() => {
                let Ok(Some(line)) = line else { break };
                let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
                match v["event"].as_str() {
                    Some("property-change") => {
                        if let Some(name) = v["name"].as_str() {
                            let _ = tx.send(Msg::Prop(name.to_string(), v["data"].clone()));
                        }
                    }
                    Some("end-file") if v["reason"] == "eof" => { let _ = tx.send(Msg::Eof); }
                    Some("log-message") => {
                        let text = v["text"].as_str().unwrap_or("").trim();
                        if text.contains("RTX Super Resolution") && text.contains("Failed") {
                            let _ = tx.send(Msg::VsrFail(text.to_string()));
                        }
                    }
                    Some("client-message") if v["args"][0] == "tqp" => {
                        let args = v["args"].as_array().map(|a| a.iter().skip(1).filter_map(|x| x.as_str().map(String::from)).collect());
                        let _ = tx.send(Msg::Remote(args.unwrap_or_default()));
                    }
                    _ => {}
                }
            }
            out = rx.recv() => {
                let Some(out) = out else { break };
                if w.write_all(out.as_bytes()).await.is_err() { break }
            }
        }
    }
}

/// The episode to play after `was`: the first waiting one later in the list. None when nothing
/// follows (the list does not wrap around). With no `was`, the first waiting one.
/// Today's date on this computer's clock, as "2026-12-12".
/// Minutes since midnight on this PC's clock.
pub fn local_minutes() -> u16 {
    // SAFETY: GetLocalTime only fills the structure it is given.
    let t = unsafe {
        let mut t = std::mem::zeroed();
        windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut t);
        t
    };
    t.wHour * 60 + t.wMinute
}

/// Whether "1.2.3.4:5678" is an address on the internet (not this PC, not the local network).
fn public_addr(addr: &str) -> bool {
    match addr.parse::<std::net::SocketAddr>().map(|a| a.ip().to_canonical()) {
        Ok(std::net::IpAddr::V4(ip)) => !(ip.is_private() || ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() || ip.octets()[0] == 100 && ip.octets()[1] & 0xC0 == 64),
        Ok(std::net::IpAddr::V6(ip)) => !(ip.is_loopback() || ip.is_unspecified() || ip.segments()[0] & 0xFE00 == 0xFC00 || ip.segments()[0] & 0xFFC0 == 0xFE80),
        Err(_) => false,
    }
}

/// Today's date on this PC, "2026-12-12".
pub fn today() -> String {
    local_date()
}

fn local_date() -> String {
    // SAFETY: GetLocalTime only fills the structure it is given.
    let t = unsafe {
        let mut t = std::mem::zeroed();
        windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut t);
        t
    };
    format!("{:04}-{:02}-{:02}", t.wYear, t.wMonth, t.wDay)
}

/// "Show - 01.mkv", 83.2, 105 -> "Show - 01 0.01.23-0.01.45.mkv" (no characters Windows refuses).
fn clip_name(title: &str, a: f64, b: f64) -> String {
    let stem = title.rsplit_once('.').map(|x| x.0).unwrap_or(title);
    let stem: String = stem.chars().map(|c| if c.is_control() || "<>:\"/\\|?*".contains(c) { '_' } else { c }).take(80).collect();
    let t = |s: f64| {
        let s = s.max(0.0) as u64;
        format!("{}.{:02}.{:02}", s / 3600, s / 60 % 60, s % 60)
    };
    format!("{} {}-{}.mkv", stem.trim(), t(a), t(b))
}

/// Seconds of buffered video that mpv waits for before it starts or plays on after it ran dry:
/// little when the download is faster than the video's bitrate, more when it is slower.
fn cache_wait(rate: f64, bitrate: f64) -> f64 {
    if bitrate <= 0.0 {
        return 3.0;
    }
    match rate / bitrate {
        r if r >= 1.5 => 2.0,
        r if r >= 1.0 => 5.0,
        r if r >= 0.5 => 10.0,
        _ => 20.0,
    }
}

/// Seconds to wait before playing on, so that the rest of the file arrives before playback reaches
/// it at the current download rate (bytes per second). None when nothing is downloading.
fn smooth_wait(len: u64, have: u64, dur: f64, pos: f64, rate: f64) -> Option<f64> {
    let left = len.saturating_sub(have) as f64;
    if left <= 0.0 {
        return Some(0.0);
    }
    if rate < 1.0 || dur <= 0.0 {
        return None;
    }
    Some((left / rate - (dur - pos).max(0.0)).max(0.0))
}

/// Free-space limit: on below the limit, off again only 0.2 GB above it, so it does not flicker.
fn guard_state(on: bool, free: Option<u64>, limit_gb: f64) -> bool {
    let limit = (limit_gb.max(0.0) * 1e9) as u64;
    let Some(free) = free else { return false };
    limit > 0 && free < if on { limit + 200_000_000 } else { limit }
}

fn next_after(order: &[EpId], pending: &HashSet<EpId>, was: Option<EpId>) -> Option<EpId> {
    let from = match was {
        Some(w) => order.iter().position(|e| *e == w)? + 1,
        None => 0,
    };
    order[from..].iter().find(|e| pending.contains(e)).copied()
}

/// Bytes at the start and at the end of a file that lie in torrent pieces shared with the
/// neighbouring files. `(len, 0)` when the file does not reach past those pieces.
fn edges(offset: u64, len: u64, piece: u64) -> (u64, u64) {
    if piece == 0 {
        return (len, 0);
    }
    let head = (piece - offset % piece) % piece;
    let tail = (offset + len) % piece;
    if head + tail >= len { (len, 0) } else { (head, tail) }
}

/// Bytes the file really takes on disk (sparse holes not counted).
/// Whether a torrent file gets the Hidden attribute: it is not being downloaded and holds no
/// playable data. `done` = watched, filler or not chosen. A file that is done is hidden once it
/// takes less than its length on disk. One that waits for its turn is hidden while it holds no
/// more than the parts it shares with its neighbours (2 pieces).
fn hide_file(on: bool, wanted: bool, done: bool, on_disk: u64, len: u64, piece: u64) -> bool {
    if !on || wanted || len == 0 {
        false
    } else if done {
        on_disk < len
    } else {
        on_disk <= 2 * piece && on_disk < len
    }
}

const FILE_ATTRIBUTE_HIDDEN: u32 = 2;

fn attributes(path: &Path) -> Option<u32> {
    use std::os::windows::ffi::OsStrExt;
    unsafe extern "system" {
        fn GetFileAttributesW(name: *const u16) -> u32;
    }
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    // SAFETY: the name is a NUL-terminated UTF-16 string that lives through the call.
    let a = unsafe { GetFileAttributesW(wide.as_ptr()) };
    (a != u32::MAX).then_some(a)
}

pub fn is_hidden(path: &Path) -> bool {
    attributes(path).is_some_and(|a| a & FILE_ATTRIBUTE_HIDDEN != 0)
}

/// Changes only the Hidden bit, and only when it differs.
fn set_hidden(path: &Path, hide: bool) {
    use std::os::windows::ffi::OsStrExt;
    unsafe extern "system" {
        fn SetFileAttributesW(name: *const u16, attributes: u32) -> i32;
    }
    let Some(now) = attributes(path) else { return };
    if (now & FILE_ATTRIBUTE_HIDDEN != 0) == hide {
        return;
    }
    let new = if hide { now | FILE_ATTRIBUTE_HIDDEN } else { now & !FILE_ATTRIBUTE_HIDDEN };
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    // SAFETY: as above.
    unsafe { SetFileAttributesW(wide.as_ptr(), new) };
}

fn allocated(path: &Path) -> u64 {
    use std::os::windows::ffi::OsStrExt;
    unsafe extern "system" {
        fn GetCompressedFileSizeW(name: *const u16, high: *mut u32) -> u32;
    }
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let mut high = 0u32;
    let low = unsafe { GetCompressedFileSizeW(wide.as_ptr(), &mut high) };
    if low == u32::MAX && high == 0 { u64::MAX } else { ((high as u64) << 32) | low as u64 }
}

/// Turns `from..to` of the file into a sparse hole: reads as zeros, takes no disk space.
fn punch(file: &std::fs::File, from: u64, to: u64) -> bool {
    use std::os::windows::io::AsRawHandle;
    use std::ptr::{null, null_mut};
    #[repr(C)]
    struct ZeroData {
        offset: i64,
        beyond: i64,
    }
    unsafe extern "system" {
        fn DeviceIoControl(
            h: *mut std::ffi::c_void,
            code: u32,
            input: *const std::ffi::c_void,
            input_len: u32,
            output: *mut std::ffi::c_void,
            output_len: u32,
            returned: *mut u32,
            overlapped: *mut std::ffi::c_void,
        ) -> i32;
    }
    const FSCTL_SET_SPARSE: u32 = 0x0009_00C4;
    const FSCTL_SET_ZERO_DATA: u32 = 0x0009_80C8;
    let h = file.as_raw_handle() as *mut std::ffi::c_void;
    let zero = ZeroData { offset: from as i64, beyond: to as i64 };
    let mut ret = 0u32;
    unsafe {
        if DeviceIoControl(h, FSCTL_SET_SPARSE, null(), 0, null_mut(), 0, &mut ret, null_mut()) == 0 {
            return false;
        }
        DeviceIoControl(h, FSCTL_SET_ZERO_DATA, &zero as *const ZeroData as *const _, std::mem::size_of::<ZeroData>() as u32, null_mut(), 0, &mut ret, null_mut()) != 0
    }
}

/// Puts a PNG file on the Windows clipboard as a picture (through Windows PowerShell, no window).
fn image_to_clipboard(path: &Path) -> bool {
    use std::os::windows::process::CommandExt;
    // background tests load the picture and leave the user's clipboard alone
    let script = if std::env::var_os("TQP_TEST_BG").is_some() {
        "Add-Type -AssemblyName System.Drawing; $i=[System.Drawing.Image]::FromFile($env:TQP_FRAME); if ($i.Width -lt 1) { exit 1 }; $i.Dispose()"
    } else {
        "Add-Type -AssemblyName System.Windows.Forms,System.Drawing; $i=[System.Drawing.Image]::FromFile($env:TQP_FRAME); [System.Windows.Forms.Clipboard]::SetImage($i); $i.Dispose()"
    };
    std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-STA", "-Command", script])
        .env("TQP_FRAME", path)
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .status()
        .is_ok_and(|s| s.success())
}

/// One stretch of a file that is skipped.
#[derive(Clone, Copy, Debug, PartialEq)]
struct SkipRange {
    from: f64,
    to: f64,
    /// Intro (true) or outro and preview (false): only the on-video note differs.
    intro: bool,
    /// Runs to the end of the file: skipping it ends the episode.
    end: bool,
}

/// What a chapter title says about the chapter: Some(true) intro, Some(false) outro, None other.
fn chapter_kind(title: &str, preview: bool) -> Option<bool> {
    let lower = title.trim().to_lowercase();
    let word: String = lower.chars().take_while(|c| c.is_alphabetic()).collect();
    match word.as_str() {
        "op" | "opening" | "intro" => Some(true),
        "ed" | "ending" | "credits" | "outro" => Some(false),
        "preview" if preview => Some(false),
        _ => None,
    }
}

/// The ranges to skip in one file. Chapters named like OP, Intro, ED, Credits win: when a file
/// has any, the typed times are not used for it.
fn skip_ranges(cfg: &SkipCfg, dur: f64, chapters: &[(f64, String)]) -> Vec<SkipRange> {
    let mut out = Vec::new();
    let named = chapters.iter().any(|(_, t)| chapter_kind(t, false).is_some());
    if named {
        for (i, (from, title)) in chapters.iter().enumerate() {
            let Some(intro) = chapter_kind(title, cfg.preview) else { continue };
            let is_preview = chapter_kind(title, false).is_none();
            if !(is_preview || if intro { cfg.intro_on } else { cfg.outro_on }) {
                continue;
            }
            let to = chapters.get(i + 1).map(|c| c.0).unwrap_or(dur).min(dur);
            if to - from > 1.0 {
                out.push(SkipRange { from: *from, to, intro, end: to >= dur - 1.0 });
            }
        }
        // ED directly followed by a skipped preview: one jump
        let mut merged: Vec<SkipRange> = Vec::new();
        for r in out {
            match merged.last_mut() {
                Some(m) if (m.to - r.from).abs() < 0.5 => {
                    m.to = r.to;
                    m.end = r.end;
                }
                _ => merged.push(r),
            }
        }
        return merged;
    }
    if let (true, Some((from, to))) = (cfg.intro_on, cfg.intro) {
        let to = to.min(dur);
        if to - from > 1.0 {
            out.push(SkipRange { from, to, intro: true, end: to >= dur - 1.0 });
        }
    }
    if let (true, Some(t)) = (cfg.outro_on, cfg.outro) {
        let from = if cfg.outro_from_end { dur - t } else { t };
        // an outro that would start inside or before the intro is a wrong time for this file
        let after_intro = out.last().map(|r| r.to).unwrap_or(0.0);
        if from > after_intro && dur - from > 1.0 {
            out.push(SkipRange { from, to: dur, intro: false, end: true });
        }
    }
    out
}

/// Skipping state of one file.
#[derive(Default)]
struct SkipRun {
    /// Position at the previous report.
    prev: Option<f64>,
    /// Nothing more is skipped in this file (undo, or the user went back into a skipped part).
    off: bool,
    /// The last skip: when (seconds on the app clock) and which range.
    last: Option<(f64, SkipRange)>,
}

impl SkipRun {
    /// Feed every position report. Returns the range to jump over when playback ran into it.
    /// A seek into a range does not count: the user wants to see that part.
    fn step(&mut self, ranges: &[SkipRange], pos: f64, clock: f64) -> Option<SkipRange> {
        let prev = self.prev.replace(pos);
        if self.off {
            return None;
        }
        if let Some((at, r)) = self.last {
            // back inside the part that was just skipped: the user wants it
            if clock - at <= 10.0 && pos >= r.from && pos < r.to - 0.5 {
                self.off = true;
                return None;
            }
        }
        for r in ranges {
            if pos < r.from || pos >= r.to {
                continue;
            }
            let by_playback = match prev {
                None => pos - r.from < 2.0,
                Some(p) => p < r.from && pos >= p && pos - p <= 2.0,
            };
            if by_playback {
                self.last = Some((clock, *r));
                self.prev = Some(r.to);
                return Some(*r);
            }
        }
        None
    }

    /// Undo the last skip: returns where to seek back to. Skipping stops for this file.
    fn undo(&mut self) -> Option<f64> {
        let (_, r) = self.last.take()?;
        self.off = true;
        Some(r.from)
    }
}

/// Index from which watched files are kept, given how many are watched and how many to keep.
fn kept_from(watched: usize, keep: usize) -> usize {
    watched.saturating_sub(keep)
}

/// File ids before `id` in play order.
fn earlier(ids: &[usize], id: usize) -> &[usize] {
    &ids[..ids.iter().position(|i| *i == id).unwrap_or(0)]
}

/// "Episode 2" before "Episode 10".
fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (a, b) = (a.to_lowercase(), b.to_lowercase());
    let (mut ai, mut bi) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (ai.peek().copied(), bi.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (None, _) => return Ordering::Less,
            (_, None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let take = |it: &mut std::iter::Peekable<std::str::Chars>| {
                    let mut s = String::new();
                    while let Some(c) = it.peek().copied().filter(|c| c.is_ascii_digit()) {
                        s.push(c);
                        it.next();
                    }
                    s.trim_start_matches('0').to_string()
                };
                let (na, nb) = (take(&mut ai), take(&mut bi));
                let o = na.len().cmp(&nb.len()).then_with(|| na.cmp(&nb));
                if o != Ordering::Equal {
                    return o;
                }
            }
            (Some(x), Some(y)) => {
                if x != y {
                    return x.cmp(&y);
                }
                ai.next();
                bi.next();
            }
        }
    }
}

/// Asks mpv which DXGI adapters exist and returns the NVIDIA one's name.
fn list_adapters(mpv: &Path) -> Vec<String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let Ok(out) = std::process::Command::new(mpv)
        .arg("--d3d11-adapter=help")
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(std::process::Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    let mut names: Vec<String> = text
        .lines()
        .filter_map(|l| l.split_once("description: ").map(|x| x.1.trim().to_string()))
        .filter(|d| !d.contains("Microsoft Basic"))
        .collect();
    names.dedup();
    names
}

/// mpv --af value for the audio enhancers; empty when all are off.
fn audio_filters(s: &Settings) -> String {
    let mut f: Vec<String> = Vec::new();
    if s.voice_boost {
        f.push("highpass=f=90,equalizer=f=250:t=q:w=1:g=-2,equalizer=f=2800:t=q:w=0.9:g=5".into());
    }
    if s.bass != 0 {
        f.push(format!("bass=g={}:f=100:w=0.7", s.bass));
    }
    if s.treble != 0 {
        f.push(format!("treble=g={}:f=8000:w=0.7", s.treble));
    }
    if s.night_mode {
        f.push("acompressor=threshold=-24dB:ratio=4:attack=10:release=250:knee=4:makeup=6dB,alimiter=limit=0.95".into());
    }
    for (gain, hz) in s.eq.iter().zip(EQ_BANDS) {
        if *gain != 0 {
            f.push(format!("equalizer=f={hz}:t=o:w=1:g={}", (*gain).clamp(-12, 12)));
        }
    }
    if s.normalise {
        f.push("dynaudnorm=f=250:g=15:p=0.9:m=8".into());
    }
    if f.is_empty() { String::new() } else { format!("lavfi=[{}]", f.join(",")) }
}

/// One entry of the filler text: "26" -> (None, 26, 26), "101-106" -> (None, 101, 106),
/// "S2:5-7" -> (Some(2), 5, 7).
fn parse_skip(text: &str) -> Vec<(Option<u32>, u32, u32)> {
    let mut out = Vec::new();
    for tok in text.split(|c: char| c == ',' || c == ';' || c.is_whitespace()) {
        let tok = tok.trim().trim_start_matches('#').to_lowercase();
        let (season, rest) = match tok.strip_prefix('s').and_then(|t| t.split_once([':', 'e'])) {
            Some((s, rest)) => match s.parse::<u32>() {
                Ok(s) => (Some(s), rest.to_string()),
                Err(_) => continue,
            },
            None => (None, tok.clone()),
        };
        let range = match rest.split_once('-') {
            Some((a, b)) => a.trim().parse::<u32>().ok().zip(b.trim().parse::<u32>().ok()),
            None => rest.parse::<u32>().ok().map(|n| (n, n)),
        };
        if let Some((a, b)) = range.filter(|(a, b)| a <= b && b - a <= 5000) {
            out.push((season, a, b));
        }
    }
    out
}

/// File ids of the filler episodes. "S2:5-7" means season 2, episodes 5 to 7. A plain number
/// is the episode number; in a torrent with two or more seasons it is the place in the whole
/// list instead (the first episode of the first season is 1), as filler lists count.
fn skip_ids(text: &str, files: &[EpFile]) -> HashSet<usize> {
    let multi = files.iter().any(|f| f.video && f.season.is_some_and(|s| s > 0));
    let numbered: Vec<&EpFile> = files.iter().filter(|f| f.video && !f.special).collect();
    let mut out = HashSet::new();
    for (season, a, b) in parse_skip(text) {
        let inside = |f: &&EpFile| f.number.is_some_and(|n| n >= a && n <= b);
        match season {
            Some(s) => out.extend(numbered.iter().copied().filter(|f| f.season == Some(s)).filter(inside).map(|f| f.file_id)),
            None if multi => out.extend((a.max(1)..=b).filter_map(|n| numbered.get(n as usize - 1)).map(|f| f.file_id)),
            None => out.extend(files.iter().filter(inside).map(|f| f.file_id)),
        }
    }
    out
}

/// For a torrent with two or more seasons: the plain numbers of a filler list as "S1:26, S2:5-7",
/// each number taken as a place in the ordered episode list. Also returns how many episodes that
/// list has. None for a torrent without seasons.
fn abs_to_pairs(text: &str, files: &[EpFile]) -> Option<(String, usize)> {
    if !files.iter().any(|f| f.video && f.season.is_some_and(|s| s > 0)) {
        return None;
    }
    let numbered: Vec<&EpFile> = files.iter().filter(|f| f.video && !f.special).collect();
    let mut pairs: Vec<(u32, u32)> = Vec::new();
    for (season, a, b) in parse_skip(text) {
        match season {
            Some(s) => pairs.extend((a..=b).map(|n| (s, n))),
            None => pairs.extend((a.max(1)..=b).filter_map(|n| numbered.get(n as usize - 1)).filter_map(|f| f.season.zip(f.number))),
        }
    }
    pairs.sort_unstable();
    pairs.dedup();
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < pairs.len() {
        let mut j = i;
        while j + 1 < pairs.len() && pairs[j + 1] == (pairs[j].0, pairs[j].1 + 1) {
            j += 1;
        }
        out.push(if j > i { format!("S{}:{}-{}", pairs[i].0, pairs[i].1, pairs[j].1) } else { format!("S{}:{}", pairs[i].0, pairs[i].1) });
        i = j + 1;
    }
    Some((out.join(", "), numbered.len()))
}

/// Gives every file its season and episode and puts the list in playing order. With two or more
/// seasons the order is season, then episode, and a file without a season counts as a special.
/// Specials come last. A torrent that holds only specials is an ordinary list.
fn number_files(files: &mut [EpFile]) {
    for f in files.iter_mut() {
        let p = parse_episode(&f.rel.to_string_lossy());
        (f.number, f.season, f.special) = (p.episode, p.season, p.special);
    }
    let seasons: HashSet<u32> = files.iter().filter(|f| f.video && !f.special).filter_map(|f| f.season).collect();
    let multi = seasons.len() >= 2;
    let only_specials = files.iter().filter(|f| f.video).all(|f| f.special);
    for f in files.iter_mut() {
        if only_specials {
            (f.season, f.special) = (None, false);
        } else if multi && f.season.is_none() {
            (f.season, f.special) = (Some(0), true);
        } else if !multi && !f.special {
            f.season = None;
        }
    }
    files.sort_by(|a, b| {
        let key = |f: &EpFile| (f.special, if multi { f.season.unwrap_or(0) } else { 0 }, if multi && !f.special { f.number.unwrap_or(u32::MAX) } else { 0 });
        key(a).cmp(&key(b)).then_with(|| natural_cmp(&a.rel.to_string_lossy(), &b.rel.to_string_lossy()))
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pip_controls_go_back_to_the_bundled_ones() {
        let conf = "timeline_size=36\ncontrols=play-pause,gap,space\ncontrols_size=36\n";
        assert_eq!(uosc_full(conf, "controls"), "play-pause,gap,space");
        assert_eq!(uosc_full(conf, "controls_size"), "36");
        assert_eq!(uosc_full(conf, "timeline_size"), "36");
        // not in the file: uosc's default, and no element disabled
        assert_eq!(uosc_full(conf, "disable_elements"), "");
        // the small set never has the volume bar or the full set's extra buttons
        let pip: std::collections::HashMap<_, _> = PIP_UOSC.iter().cloned().collect();
        assert_eq!(pip["disable_elements"], "volume");
        assert!(pip["controls"].contains("tqp mini") && !pip["controls"].contains("speed"));
    }

    #[test]
    fn rewatch_puts_later_watched_back() {
        let ids = [10, 11, 12, 13, 14];
        let watched = |i: usize| i == 0 || i == 2 || i == 3;
        // start the first: the two watched ones after it come back, the unwatched ones are not touched
        assert_eq!(later_watched(&ids, 10, watched), vec![2, 3]);
        // the started episode does not have to be watched itself
        assert_eq!(later_watched(&ids, 11, watched), vec![2, 3]);
        assert!(later_watched(&ids, 13, watched).is_empty());
        assert!(later_watched(&ids, 99, watched).is_empty());
    }

    #[test]
    fn bookmark_removal_takes_the_nearest_one() {
        let mut list = vec![10.0, 11.2, 83.416999];
        assert!(remove_bookmark(&mut list, 83.417));
        assert_eq!(list, vec![10.0, 11.2]);
        assert!(remove_bookmark(&mut list, 10.4));
        assert_eq!(list, vec![11.2]);
        assert!(!remove_bookmark(&mut list, -1.0));
        assert_eq!(list, vec![11.2]);
    }

    #[test]
    fn numbers() {
        assert_eq!(episode_number("[Group] Naruto - 026 [1080p][x265].mkv"), Some(26));
        assert_eq!(episode_number("Naruto S01E101 720p.mkv"), Some(101));
        assert_eq!(episode_number("Naruto Shippuden Episode 12 - Title.mp4"), Some(12));
        assert_eq!(episode_number("Naruto 135 The Promise.mkv"), Some(135));
        assert_eq!(episode_number("Naruto.Ep.007.1080p.mkv"), Some(7));
        assert_eq!(episode_number("026. Special Report.mkv"), Some(26));
        assert_eq!(parse_skip("26, 97 101-103;#5"), vec![(None, 26, 26), (None, 97, 97), (None, 101, 103), (None, 5, 5)]);
        assert_eq!(parse_skip("S2:5-7, s3:1, S01E04, x, 9-3"), vec![(Some(2), 5, 7), (Some(3), 1, 1), (Some(1), 4, 4)]);
    }

    #[test]
    fn skip_logic() {
        let cfg = SkipCfg { intro_on: true, intro: Some((70.0, 160.0)), outro_on: true, outro: Some(105.0), outro_from_end: true, preview: false };
        // outro counts from the end: differing durations give differing starts
        let a = skip_ranges(&cfg, 1420.0, &[]);
        assert_eq!(a, vec![
            SkipRange { from: 70.0, to: 160.0, intro: true, end: false },
            SkipRange { from: 1315.0, to: 1420.0, intro: false, end: true },
        ]);
        assert_eq!(skip_ranges(&cfg, 1500.0, &[])[1].from, 1395.0);
        // absolute outro time
        let abs = SkipCfg { outro_from_end: false, outro: Some(1300.0), ..cfg.clone() };
        assert_eq!(skip_ranges(&abs, 1420.0, &[])[1].from, 1300.0);
        // file shorter than the outro time: no outro range
        assert_eq!(skip_ranges(&abs, 1200.0, &[]).len(), 1);
        // switched off
        assert!(skip_ranges(&SkipCfg { intro_on: false, outro_on: false, ..cfg.clone() }, 1420.0, &[]).is_empty());

        // playback runs into the intro: skip once
        let mut run = SkipRun::default();
        assert_eq!(run.step(&a, 0.0, 0.0), None);
        assert_eq!(run.step(&a, 69.9, 1.0), None);
        assert_eq!(run.step(&a, 70.1, 1.2).map(|r| r.to), Some(160.0));
        assert_eq!(run.step(&a, 160.0, 1.3), None);
        // the user seeks back into it within 10 s: no more skipping in this file
        assert_eq!(run.step(&a, 100.0, 5.0), None);
        assert!(run.off);
        assert_eq!(run.step(&a, 1314.9, 50.0), None);
        assert_eq!(run.step(&a, 1315.1, 50.2), None);

        // a seek into the range is not a skip; playing on from there is not either
        let mut run = SkipRun::default();
        assert_eq!(run.step(&a, 10.0, 0.0), None);
        assert_eq!(run.step(&a, 100.0, 0.2), None);
        assert_eq!(run.step(&a, 100.2, 0.4), None);
        // later the outro is reached by playback
        assert_eq!(run.step(&a, 1314.8, 60.0), None);
        assert!(run.step(&a, 1315.0, 60.2).is_some_and(|r| r.end));

        // undo: back to the range start, nothing more skipped
        let mut run = SkipRun::default();
        run.step(&a, 69.9, 0.0);
        assert!(run.step(&a, 70.0, 0.1).is_some());
        assert_eq!(run.undo(), Some(70.0));
        assert_eq!(run.step(&a, 70.0, 0.3), None);
        assert_eq!(run.step(&a, 70.2, 0.5), None);
        assert_eq!(run.undo(), None);

        // intro at 0:00: the first report is already inside
        let zero = skip_ranges(&SkipCfg { intro: Some((0.0, 90.0)), ..cfg.clone() }, 1420.0, &[]);
        assert_eq!(SkipRun::default().step(&zero, 0.3, 0.0).map(|r| r.to), Some(90.0));
        // resumed far inside the intro: left alone
        assert_eq!(SkipRun::default().step(&zero, 40.0, 0.0), None);

        // chapters win over typed times
        let ch = |t: f64, n: &str| (t, n.to_string());
        let chapters = [ch(0.0, "Prologue"), ch(30.0, "OP"), ch(120.0, "Part A"), ch(1300.0, "Ending Theme"), ch(1390.0, "Preview")];
        let c = skip_ranges(&cfg, 1420.0, &chapters);
        assert_eq!(c, vec![
            SkipRange { from: 30.0, to: 120.0, intro: true, end: false },
            SkipRange { from: 1300.0, to: 1390.0, intro: false, end: false },
        ]);
        let with_preview = skip_ranges(&SkipCfg { preview: true, ..cfg.clone() }, 1420.0, &chapters);
        assert_eq!(with_preview[1], SkipRange { from: 1300.0, to: 1420.0, intro: false, end: true });
        // chapters without such names: typed times apply
        assert_eq!(skip_ranges(&cfg, 1420.0, &[ch(0.0, "Chapter 1"), ch(600.0, "Chapter 2")]), a);
        assert_eq!(chapter_kind("op1", false), Some(true));
        assert_eq!(chapter_kind("Episode", false), None);
        assert_eq!(chapter_kind("Credits (creditless)", false), Some(false));

        assert_eq!(SkipCfg::parse_intro("1:10-2:40"), Ok(Some((70.0, 160.0))));
        assert_eq!(SkipCfg::parse_intro("2:40-1:10"), Err(()));
        assert_eq!(SkipCfg::parse_intro(""), Ok(None));
        assert_eq!(SkipCfg::parse_outro("last 1:45"), Ok(Some((105.0, true))));
        assert_eq!(SkipCfg::parse_outro("21:30"), Ok(Some((1290.0, false))));
        assert_eq!(cfg.intro_text(), "1:10-2:40");
        assert_eq!(cfg.outro_text(), "last 1:45");
    }

    fn ep_files(rels: &[&str]) -> Vec<EpFile> {
        let mut files: Vec<EpFile> = rels
            .iter()
            .enumerate()
            .map(|(i, rel)| EpFile { file_id: i, video: rel.ends_with(".mkv"), name: rel.rsplit('/').next().unwrap().to_string(), rel: PathBuf::from(rel), len: 1, number: None, season: None, special: false, offset: 0 })
            .collect();
        number_files(&mut files);
        files
    }

    #[test]
    fn seasons_order_filler_and_next() {
        // listed as a torrent may list them: by name, specials first, season 2 before the end of season 1
        let files = ep_files(&[
            "Specials/Show - OVA 1.mkv",
            "Season 2/Show - s02e02.mkv",
            "Season 2/Show - s02e01.mkv",
            "Season 1/Show - s01e32.mkv",
            "Season 1/Show - s01e02.mkv",
            "Season 1/Show - s01e10.mkv",
            "Season 2/Show - s02e01.srt",
            "Show - Trailer.mkv",
        ]);
        let got: Vec<(Option<u32>, Option<u32>, bool)> = files.iter().filter(|f| f.video).map(|f| (f.season, f.number, f.special)).collect();
        assert_eq!(got, vec![
            (Some(1), Some(2), false),
            (Some(1), Some(10), false),
            (Some(1), Some(32), false),
            (Some(2), Some(1), false),
            (Some(2), Some(2), false),
            (Some(0), None, true),
            (Some(0), Some(1), true),
        ]);
        // specials are not chosen unless ticked
        let chosen = |f: &EpFile| f.video && !f.special;
        assert_eq!(files.iter().filter(|f| chosen(f)).count(), 5);
        // a range across the season border, as the Add dialog selects: S1 E10 to S2 E1
        let pair = |f: &EpFile| if f.special { None } else { f.season.zip(f.number) };
        let range: Vec<(u32, u32)> = files.iter().filter(|f| f.video).filter_map(pair).filter(|p| *p >= (1, 10) && *p <= (2, 1)).collect();
        assert_eq!(range, vec![(1, 10), (1, 32), (2, 1)]);
        // next after the last episode of season 1 is S2 E1
        let order: Vec<EpId> = files.iter().filter(|f| chosen(f)).map(|f| (7, f.file_id)).collect();
        let pending: HashSet<EpId> = order.iter().copied().collect();
        let id_of = |s: u32, n: u32| files.iter().find(|f| f.video && f.season == Some(s) && f.number == Some(n)).map(|f| (7usize, f.file_id));
        assert_eq!(next_after(&order, &pending, id_of(1, 32)), id_of(2, 1));
        assert_eq!(next_after(&order, &pending, id_of(2, 2)), None);
        // filler: season pairs, and plain numbers as places in the whole list
        let names = |ids: HashSet<usize>| {
            let mut v: Vec<(u32, u32)> = files.iter().filter(|f| ids.contains(&f.file_id)).filter_map(|f| f.season.zip(f.number)).collect();
            v.sort_unstable();
            v
        };
        assert_eq!(names(skip_ids("S2:1-2, S1:10", &files)), vec![(1, 10), (2, 1), (2, 2)]);
        assert_eq!(names(skip_ids("2, 4-5, 99", &files)), vec![(1, 10), (2, 1), (2, 2)]);
        assert_eq!(abs_to_pairs("2, 3-5, 99", &files), Some(("S1:10, S1:32, S2:1-2".to_string(), 5)));
        // one season: plain numbers are episode numbers, as before
        let one = ep_files(&["Show - 01.mkv", "Show - 02.mkv", "Show - 10.mkv", "Show - OVA 1.mkv"]);
        assert_eq!(one.iter().map(|f| (f.season, f.number, f.special)).collect::<Vec<_>>(), vec![(None, Some(1), false), (None, Some(2), false), (None, Some(10), false), (Some(0), Some(1), true)]);
        assert_eq!(skip_ids("10", &one).len(), 1);
        assert_eq!(abs_to_pairs("10", &one), None);
        // a torrent of specials only is an ordinary list
        let movies = ep_files(&["Movies/Show the Movie 2.mkv", "Movies/Show the Movie 1.mkv"]);
        assert_eq!(movies.iter().map(|f| (f.season, f.number, f.special)).collect::<Vec<_>>(), vec![(None, Some(1), false), (None, Some(2), false)]);
    }

    #[test]
    fn one_window_over_two_torrents() {
        // torrent 0 has 3 episodes left, torrent 1 has 500; the window is the current one and the next 4
        let order = |a: usize| (0..a).map(|f| (0usize, f)).chain((0..500).map(|f| (1usize, f))).collect::<Vec<_>>();
        let of = |w: &[(usize, usize)], src: usize| w.iter().filter(|e| e.0 == src).map(|e| e.1).collect::<Vec<_>>();
        let w = playlist_window(&order(3), 0, 4, |_| false);
        assert_eq!((of(&w, 0), of(&w, 1)), (vec![0, 1, 2], vec![0, 1]));
        // playing the last episode of the first torrent: it and the next 4 of the second
        let w = playlist_window(&order(3), 2, 4, |_| false);
        assert_eq!((of(&w, 0), of(&w, 1)), (vec![2], vec![0, 1, 2, 3]));
        // more than 4 left after the current one: the second torrent gets nothing
        for left in [5, 6, 40] {
            assert!(of(&playlist_window(&order(left), 0, 4, |_| false), 1).is_empty(), "{left} left");
        }
        // exactly 5 left and the first one plays: still nothing; one episode later, the first of torrent 1
        assert_eq!(of(&playlist_window(&order(5), 1, 4, |_| false), 1), vec![0]);
        // a paused episode does not use up a place
        let w = playlist_window(&order(5), 0, 4, |i| i == 1);
        assert_eq!((of(&w, 0), of(&w, 1)), (vec![0, 2, 3, 4], vec![0]));
        // playing in the second torrent by hand: the window is there, the first torrent has nothing
        let w = playlist_window(&order(3), 3 + 10, 4, |_| false);
        assert_eq!((of(&w, 0), of(&w, 1)), (vec![], vec![10, 11, 12, 13, 14]));
        assert!(playlist_window(&order(0)[..0], 0, 4, |_| false).is_empty());
    }

    #[test]
    fn shortcuts_are_bound() {
        let conf = include_str!("../assets/portable_config/input.conf");
        let mut seen = HashSet::new();
        for line in conf.lines() {
            let key = line.split_whitespace().next().unwrap_or("");
            if key.is_empty() || key == "#" && !line.contains("#!") || line.starts_with("# ") && !line.contains("#!") {
                continue;
            }
            if key != "#" {
                assert!(seen.insert(key.to_string()), "key bound twice: {key}");
            }
        }
        for key in ["SPACE", "PGDWN", "PGUP", "F4", "F5", "F6", "F11", "ENTER", "ESC"] {
            assert!(seen.contains(key), "not bound: {key}");
        }
    }

    #[test]
    fn atomic_save_and_backup() {
        let dir = std::env::temp_dir().join(format!("tqp-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("settings.json");
        write_atomic(&file, br#"{"prefetch":3}"#).unwrap();
        assert!(!backup_of(&file).exists());
        write_atomic(&file, br#"{"prefetch":4}"#).unwrap();
        assert_eq!(read_json::<Settings>(&file).prefetch, 4);
        assert_eq!(read_json::<Settings>(&backup_of(&file)).prefetch, 3);
        // a damaged main file: the backup is read, and the next save keeps the good backup
        std::fs::write(&file, b"{\"prefetch\":").unwrap();
        assert_eq!(read_json::<Settings>(&file).prefetch, 3);
        write_atomic(&file, br#"{"prefetch":5}"#).unwrap();
        assert_eq!(read_json::<Settings>(&backup_of(&file)).prefetch, 3);
        assert_eq!(read_json::<Settings>(&file).prefetch, 5);
        // both gone: defaults
        std::fs::remove_file(&file).unwrap();
        std::fs::remove_file(backup_of(&file)).unwrap();
        assert_eq!(read_json::<Settings>(&file).prefetch, Settings::default().prefetch);
        assert!(!dir.join("settings.json.tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn new_sections_fold_once() {
        // saved by version 1.0: Audio unfolded by the user, no list of seen sections
        let mut s: Settings = serde_json::from_str(r#"{"collapsed":["Colour","Torrents"]}"#).unwrap();
        s.fold_new_sections(true);
        assert!(s.collapsed.contains(&"About".to_string()) && s.collapsed.contains(&"Windows".to_string()));
        assert!(!s.collapsed.contains(&"Audio".to_string()));
        // the user unfolds About: it stays unfolded on the next start
        s.collapsed.retain(|c| c != "About");
        let mut again: Settings = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        again.fold_new_sections(true);
        assert!(!again.collapsed.contains(&"About".to_string()));
        // first run: the defaults stay as they are
        let mut fresh = Settings::default();
        fresh.fold_new_sections(false);
        assert_eq!(fresh.collapsed, Settings::default().collapsed);
    }

    #[test]
    fn filler_page() {
        let page = r#"<div class="manga_canon"><span class="Label">Manga Canon Episodes:</span><span class="Episodes"><a href="x">1-25</a></span></div>
            <div class="filler"><span class="Label">Filler Episodes:</span><span class="Episodes"><a href="javascript://" onclick="jumpToNum(26);">26</a>, <a href="j">97</a>, <a href="j">101-106</a></span></div></div>"#;
        assert_eq!(parse_filler(page).as_deref(), Some("26, 97, 101-106"));
        assert_eq!(parse_filler("<html>no list</html>"), None);
        assert_eq!(parse_filler(r#"<div class="filler"><span class="Episodes">soon</span></div>"#), None);
        assert_eq!(filler_url(FILLER_URL, " Naruto: Shippuden "), "https://www.animefillerlist.com/shows/naruto-shippuden");
        assert_eq!(clean_show_name("[Group] Naruto (2002) - Complete 480p Dual Audio"), "Naruto");
        assert_eq!(clean_show_name("One.Piece.S01.1080p"), "One Piece");
        // the list goes into the skip field as it is
        assert!(parse_skip("26, 97, 101-106").contains(&(None, 101, 106)));
    }

    #[test]
    fn stack_chain_and_rtx_rule() {
        let st = |c: &str, u: &str, s: &str| Stack { clean: c.into(), upscale: u.into(), sharpen: s.into(), strength: 0.5 };
        // fixed order: clamp, clean-up, upscale, sharpen
        assert_eq!(st("restore", "a4k-m", "adaptive").files(), ["Anime4K_Clamp_Highlights", "Anime4K_Restore_CNN_M", "Anime4K_Upscale_CNN_x2_M", "adaptive-sharpen"]);
        // the clamp only comes with an Anime4K stage
        assert_eq!(st("none", "fsr", "adaptive").files(), ["FSR", "adaptive-sharpen"]);
        assert_eq!(st("denoise", "nis", "none").files(), ["Anime4K_Clamp_Highlights", "Anime4K_Denoise_Bilateral_Mode", "NVScaler"]);
        assert!(st("none", "none", "none").files().is_empty());
        // one upscaler at most, in every combination
        for c in STACK_CLEAN {
            for u in STACK_UPSCALE {
                for s in STACK_SHARPEN {
                    let files = st(c.0, u.0, s.0).normalised(true).files();
                    let ups = files.iter().filter(|f| f.contains("Upscale") || f.contains("FSR") || **f == "NVScaler").count();
                    assert!(ups <= 1, "{files:?}");
                }
            }
        }
        // RTX Video: no clean-up stage, a sharpener is allowed, and it is a filter (no upscale shader)
        let rtx = st("restore", "rtx", "adaptive").normalised(true);
        assert_eq!((rtx.clean.as_str(), rtx.files()), ("none", vec!["adaptive-sharpen"]));
        assert!(is_rtx(&rtx.key()) && is_rtx("rtx") && !is_rtx("fsr") && !is_rtx(&st("none", "fsr", "none").key()));
        // no usable RTX adapter: the scaler is used
        assert_eq!(st("restore", "rtx", "none").normalised(false).upscale, "none");
        // key round trip, unknown values, strength limits
        let odd = Stack { clean: "x".into(), upscale: "a4k-l".into(), sharpen: "adaptive".into(), strength: 9.0 }.normalised(true);
        assert_eq!(odd.key(), "custom:none:a4k-l:adaptive:1.50");
        assert_eq!(Stack::from_key(&odd.key()), Some(odd));
        assert_eq!(Stack::from_key("detail"), None);
        assert_eq!((st("none", "fsr", "none").load(), st("restore", "a4k-s", "adaptive").load(), st("restore", "a4k-l", "adaptive").load()), ("light", "medium", "heavy"));
        assert_eq!(Stack::of_preset("detail").files(), shader_files("detail"));
    }

    /// Writes every stack and its shader files to the file named in TQP_STACK_DUMP (for the mpv compile check).
    #[test]
    fn stack_matrix_dump() {
        let Some(out) = std::env::var_os("TQP_STACK_DUMP") else { return };
        let mut text = String::new();
        for c in STACK_CLEAN {
            for u in STACK_UPSCALE {
                for s in STACK_SHARPEN {
                    let st = Stack { clean: c.0.into(), upscale: u.0.into(), sharpen: s.0.into(), strength: 0.5 }.normalised(true);
                    if st.clean == c.0 {
                        text += &format!("{} {} {}\n", st.key(), st.load(), st.files().join(";"));
                    }
                }
            }
        }
        std::fs::write(out, text).unwrap();
    }

    #[test]
    fn buffering_plan() {
        // 100 MB, 1000 s: bitrate 100 kB/s
        let (len, dur) = (100_000_000u64, 1000.0);
        // faster than playback: no wait
        assert_eq!(smooth_wait(len, 0, dur, 0.0, 200_000.0), Some(0.0));
        // half the bitrate: the download needs 2000 s for 1000 s of video, so 1000 s head start
        assert_eq!(smooth_wait(len, 0, dur, 0.0, 50_000.0), Some(1000.0));
        // half of the file is there and playback is at the start: 1000 s download, 1000 s video
        assert_eq!(smooth_wait(len, 50_000_000, dur, 0.0, 50_000.0), Some(0.0));
        assert_eq!(smooth_wait(len, len, dur, 0.0, 0.0), Some(0.0));
        assert_eq!(smooth_wait(len, 0, dur, 0.0, 0.0), None);
        assert_eq!((cache_wait(200_000.0, 100_000.0), cache_wait(100_000.0, 100_000.0), cache_wait(60_000.0, 100_000.0), cache_wait(0.0, 100_000.0)), (2.0, 5.0, 10.0, 20.0));
        assert_eq!(cache_wait(5.0, 0.0), 3.0);
    }

    #[test]
    fn seasons_and_clip_names() {
        let pe = |p: &str| {
            let e = parse_episode(p);
            (e.season, e.episode, e.special)
        };
        assert_eq!(pe("Show/Season 2/Show - 05.mkv"), (Some(2), Some(5), false));
        assert_eq!(pe("Show.S01E02.1080p.mkv"), (Some(1), Some(2), false));
        assert_eq!(pe("show s03e10.mkv"), (Some(3), Some(10), false));
        assert_eq!(pe("Season 1/Show - s01e32.mkv"), (Some(1), Some(32), false));
        assert_eq!(pe("Season 2\\Show - s02e01.mkv"), (Some(2), Some(1), false));
        assert_eq!(pe("[Group] Show S2 - 05 [1080p].mkv"), (Some(2), Some(5), false));
        assert_eq!(pe("Show 2nd Season - 07.mkv"), (Some(2), Some(7), false));
        assert_eq!(pe("Show/S3/12.mkv"), (Some(3), Some(12), false));
        assert_eq!(pe("Show Season 4 Episode 9.mkv"), (Some(4), Some(9), false));
        assert_eq!(pe("Naruto - 012 - Battle on the Bridge.mkv"), (None, Some(12), false));
        assert_eq!(pe("Samurai Seven - 05.mkv"), (None, Some(5), false));
        assert_eq!(pe("026. Special Report.mkv"), (None, Some(26), false));
        // specials
        assert_eq!(pe("Show/Season 0/Show - 01.mkv"), (Some(0), Some(1), true));
        assert_eq!(pe("Show S00E03.mkv"), (Some(0), Some(3), true));
        assert_eq!(pe("Specials/Show - Recap.mkv"), (Some(0), None, true));
        assert_eq!(pe("Show/OVA/Show - 02.mkv"), (Some(0), Some(2), true));
        assert_eq!(pe("Movies/Show the Movie 1.mkv"), (Some(0), Some(1), true));
        assert_eq!(pe("Show - OVA 2.mkv"), (Some(0), Some(2), true));
        assert_eq!(pe("Season 1/Show S01E05 Nova.mkv"), (Some(1), Some(5), false));
        assert_eq!((ep_tag(Some(2), Some(1)).as_deref(), ep_tag(Some(0), Some(1)), ep_tag(None, Some(4))), (Some("S2 E1"), None, None));
        assert_eq!(clip_name("Show - 01.mkv", 83.2, 105.0), "Show - 01 0.01.23-0.01.45.mkv");
        assert_eq!(clip_name("a:b?.mkv", 0.0, 3700.0), "a_b_ 0.00.00-1.01.40.mkv");
    }

    #[test]
    fn hours_search_and_port_rules() {
        assert_eq!((parse_hm("07:30"), parse_hm("7:05"), parse_hm("24:00"), parse_hm("7"), parse_hm("07:5x"), parse_hm("07:5")), (Some(450), Some(425), None, None, None, None));
        // 23:00 to 07:00 passes midnight
        assert!(in_window(23 * 60 + 30, 23 * 60, 7 * 60) && in_window(60, 23 * 60, 7 * 60) && !in_window(12 * 60, 23 * 60, 7 * 60));
        assert!(in_window(120, 60, 420) && !in_window(420, 60, 420) && in_window(5, 60, 60));
        assert!(every_valid("", "") && every_valid("01:00", "07:00") && !every_valid("01:00", "") && !every_valid("1", "7"));
        assert!(every_runs(120, "", "") && every_runs(120, "01:00", "07:00") && !every_runs(600, "01:00", "07:00") && !every_runs(120, "01:00", ""));
        assert_eq!(search_url("https://example.org/find?q=%s", "one piece 1080p & more").as_deref(), Some("https://example.org/find?q=one+piece+1080p+%26+more"));
        assert_eq!(search_url("example.org/find?q=%s", "x"), None);
        assert_eq!(search_url("https://example.org/find", "x"), None);
        assert_eq!(search_url("file:///c:/x?%s", "x"), None);
        assert_eq!(search_url("https://example.org/?q=%s", "  "), None);
        assert!(public_addr("8.8.8.8:6881") && !public_addr("192.168.1.20:6881") && !public_addr("127.0.0.1:1") && !public_addr("[fe80::1]:6881"));
        assert!(public_addr("[2001:4860::1]:6881") && !public_addr("[::ffff:10.0.0.2]:1") && !public_addr("x"));
        use upnp::{Upnp, read};
        assert_eq!(read("successfully port forwarded", &Upnp::Unknown), Some(Upnp::Forwarded));
        assert_eq!(read("failed to forward port: refused", &Upnp::Forwarded), Some(Upnp::Failed("refused".into())));
        assert_eq!(read("discovered 0 endpoints", &Upnp::Unknown), Some(Upnp::NoRouter));
        assert_eq!(read("discovered 0 endpoints", &Upnp::Forwarded), None);
        assert_eq!(read("discovered 1 endpoints", &Upnp::Unknown), None);
    }

    #[test]
    fn hidden_files_rule() {
        let (len, piece) = (100_000_000u64, 1_048_576u64);
        // watched and emptied: hidden; watched and still whole (kept for upload): shown
        assert!(hide_file(true, false, true, 2_000_000, len, piece));
        assert!(!hide_file(true, false, true, len, len, piece));
        // waits for its turn: hidden with nothing or only the shared edges, shown with real data
        assert!(hide_file(true, false, false, 0, len, piece));
        assert!(hide_file(true, false, false, 2 * piece, len, piece));
        assert!(!hide_file(true, false, false, 30_000_000, len, piece));
        // being downloaded or played: always shown
        assert!(!hide_file(true, true, false, 0, len, piece));
        assert!(!hide_file(true, true, true, 0, len, piece));
        // setting off: nothing is hidden
        assert!(!hide_file(false, false, true, 0, len, piece));
        // a file smaller than two pieces that is complete stays shown
        assert!(!hide_file(true, false, false, 500_000, 500_000, piece));
        assert!(!hide_file(true, false, false, 0, 0, piece));
    }

    #[test]
    fn free_space_limit() {
        let gb = 1_000_000_000u64;
        assert!(guard_state(false, Some(4 * gb), 5.0));
        assert!(!guard_state(false, Some(5 * gb), 5.0));
        assert!(guard_state(true, Some(5 * gb + 100_000_000), 5.0)); // stays on until 0.2 GB above
        assert!(!guard_state(true, Some(5 * gb + 300_000_000), 5.0));
        assert!(!guard_state(true, Some(0), 0.0)); // 0 = no check
        assert!(!guard_state(false, None, 5.0));
    }

    #[test]
    fn show_profile_round_trip() {
        let mut a = Settings::default();
        a.shader = "detail".into();
        a.brightness = 3;
        a.eq = vec![1; 10];
        let p = Profile::of(&a);
        let mut b = Settings::default();
        b.prefetch = 7;
        p.apply(&mut b);
        assert_eq!((b.shader.as_str(), b.brightness, b.prefetch), ("detail", 3, 7));
        assert_eq!(Profile::of(&b), p);
    }

    #[test]
    fn open_with_commands() {
        let add = assoc_commands(r"C:\App\TorrentQueuePlayer.exe", true);
        let del = assoc_commands(r"C:\App\TorrentQueuePlayer.exe", false);
        assert_eq!(add.len(), 2 + ASSOC_EXT.len());
        assert_eq!(del.len(), 1 + ASSOC_EXT.len());
        // this Windows user only, and never the default app of a file type
        for c in add.iter().chain(&del) {
            assert!(c[1].starts_with(r"HKCU\Software\Classes\"), "{c:?}");
            assert!(c[1].contains(ASSOC_PROGID) || c[1].ends_with("OpenWithProgids"), "{c:?}");
        }
        assert!(add[1][4].contains("\"%1\""));
        assert_ne!(instance_pipe(Path::new(r"C:\A")), instance_pipe(Path::new(r"C:\B")));
        assert_eq!(instance_pipe(Path::new(r"C:\A")), instance_pipe(Path::new(r"c:\a")));
    }

    #[test]
    fn next_episode() {
        let order: Vec<EpId> = (1..=20).map(|i| (1, i)).collect();
        let mut pending: HashSet<EpId> = order.iter().copied().collect();
        // started at 10 with 1-9 unwatched: 11 follows, never 1
        assert_eq!(next_after(&order, &pending, Some((1, 10))), Some((1, 11)));
        // skipped or watched ones are jumped
        pending.remove(&(1, 11));
        pending.remove(&(1, 12));
        assert_eq!(next_after(&order, &pending, Some((1, 10))), Some((1, 13)));
        // the last one: stop, no wrap
        assert_eq!(next_after(&order, &pending, Some((1, 20))), None);
        assert_eq!(next_after(&order, &pending, None), Some((1, 1)));
        assert_eq!(earlier(&[4, 7, 9, 12], 9), &[4, 7]);
        assert_eq!(earlier(&[4, 7, 9, 12], 4), &[] as &[usize]);
        // piece 1000: a file at 2500..6200 shares 500 bytes at its start and 200 at its end
        assert_eq!(edges(2500, 3700, 1000), (500, 200));
        // first file of the torrent, ends on a piece border: nothing shared
        assert_eq!(edges(0, 3000, 1000), (0, 0));
        // first file, ends inside a piece
        assert_eq!(edges(0, 3300, 1000), (0, 300));
        // last file starting inside a piece (its end is the torrent's end, counted as shared: harmless)
        assert_eq!(edges(3300, 1700, 1000), (700, 0));
        // smaller than a piece, or only made of shared pieces: keep all of it
        assert_eq!(edges(2500, 300, 1000), (300, 0));
        assert_eq!(edges(2500, 700, 1000), (700, 0));
        assert_eq!(edges(2500, 3700, 0), (3700, 0));
        // 9 watched, keep 1 for seeding: only the 9th stays
        assert_eq!(kept_from(9, 1), 8);
        assert_eq!(kept_from(2, 5), 0);
        assert_eq!(kept_from(3, 0), 3);
    }

    #[test]
    fn track_choice() {
        let t = |audio, id, lang: &str, title: &str| Track { audio, id, lang: lang.into(), title: title.into(), selected: false };
        let all = [t(true, 1, "jpn", "Stereo"), t(true, 2, "eng", "Dub"), t(true, 3, "eng", "Commentary")];
        let tracks: Vec<&Track> = all.iter().collect();
        let pick = |lang: &str, title: &str, ordinal| TrackPick { lang: lang.into(), title: title.into(), ordinal };
        assert_eq!(resolve_pick(&tracks, &pick("eng", "Commentary", 2)), Some(3));
        assert_eq!(resolve_pick(&tracks, &pick("eng", "Other", 0)), Some(2));
        assert_eq!(resolve_pick(&tracks, &pick("fra", "", 0)), Some(1));
        assert_eq!(resolve_pick(&tracks, &pick("fra", "", 9)), None);
        assert_eq!(resolve_lang(&tracks, &lang_codes("English")), Some(2));
        assert_eq!(lang_arg(&Some(pick("jpn", "", 0)), "English"), "jpn,eng,en,english");
        assert_eq!(lang_arg(&None, "English"), "eng,en,english");
    }

    #[test]
    fn portable_paths() {
        let base = Path::new(r"C:\Apps\Player");
        assert_eq!(to_portable(base, r"C:\Apps\Player\downloads"), "downloads");
        assert_eq!(to_portable(base, r"c:\apps\player\Downloads\x/"), r"Downloads\x");
        assert_eq!(to_portable(base, r"C:\Apps\Player"), ".");
        assert_eq!(to_portable(base, r"C:\Apps\PlayerTwo\d"), r"C:\Apps\PlayerTwo\d");
        assert_eq!(to_portable(base, r"D:\Video"), r"D:\Video");
        assert_eq!(from_portable(base, "downloads"), r"C:\Apps\Player\downloads");
        assert_eq!(from_portable(base, "."), r"C:\Apps\Player");
        assert_eq!(from_portable(base, r"D:\Video"), r"D:\Video");
        assert_eq!(from_portable(base, ""), "");
        assert_eq!(auto_preset(480), "detail");
        assert_eq!(auto_preset(720), "balanced");
        assert_eq!(auto_preset(1080), "fast");
    }
}
