#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod backend;
mod keys;
mod pad;
mod smtc;
mod phone;
mod power;
mod theme;
mod net;
mod update;
mod upnp;
mod stream;
mod types;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use eframe::egui;
use egui::{Align, Color32, CornerRadius, FontFamily, FontId, Layout, Margin, RichText, Stroke, TextStyle, vec2};
use types::{BulkOp, ChooseFile, ChooseView, Cmd, DayStat, EpId, EpState, EpView, Paths, Settings, View};

const APP_NAME: &str = "Torrent Queue Player";
const ROW_H: f32 = 56.0;
const LEFT_W: f32 = 304.0;
const RIGHT_W: f32 = 344.0;

// palette: the colours of the mode and accent in use (Options > Appearance)
macro_rules! palette_fns {
    ($($name:ident $field:ident),* $(,)?) => {
        $(#[allow(non_snake_case)]
        fn $name() -> Color32 {
            theme::pal().$field
        })*
    };
}
palette_fns!(BG bg, CARD card, CARD_HI card_hi, BORDER border, WIDGET widget, WIDGET_HOVER widget_hover, WELL well, ACCENT accent, ON_ACCENT on_accent, FILL fill, TEXT text, MUTED muted, HELP help, TERT tert, BLUE blue, FAINT faint, HOVER hover, ACCENT_TINT accent_tint, RED red, GREEN green);

const SEMIBOLD: &str = "semibold";
/// Height of the help strip at the bottom of each side panel.
const HINT_H: f32 = 66.0;

thread_local! {
    /// Help text of the control under the pointer this frame.
    static HINT: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

/// Help text goes to a fixed strip inside the panel: a floating tooltip could reach over the
/// video, which is a separate native window that egui cannot draw on.
trait Tip {
    fn tip(self, text: impl Into<String>) -> Self;
}

impl Tip for egui::Response {
    fn tip(self, text: impl Into<String>) -> Self {
        if self.contains_pointer() {
            let text = text.into();
            if !text.is_empty() {
                HINT.with(|h| *h.borrow_mut() = text);
            }
        }
        self
    }
}

fn take_hint() -> String {
    HINT.with(|h| std::mem::take(&mut *h.borrow_mut()))
}

/// The help strip: text of the hovered control, or a prompt.
/// A text link: neutral colour, underlined while the pointer is on it.
struct Link<'a>(&'a str);

impl egui::Widget for Link<'_> {
    fn ui(self, ui: &mut egui::Ui) -> egui::Response {
        let galley = ui.painter().layout_no_wrap(self.0.to_string(), TextStyle::Small.resolve(ui.style()), TEXT());
        let (rect, resp) = ui.allocate_exact_size(galley.size(), egui::Sense::click());
        ui.painter().galley(rect.min, galley, TEXT());
        if resp.hovered() {
            ui.painter().hline(rect.x_range(), rect.bottom() - 1.0, Stroke::new(1.0, TEXT()));
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        resp
    }
}

fn hint_strip(ui: &mut egui::Ui, rect: egui::Rect) {
    let mut text = take_hint();
    if text.is_empty() {
        // test runs: show a long text without a mouse
        text = std::env::var("TQP_TEST_HINT").unwrap_or_default();
    }
    ui.painter().hline(rect.x_range(), rect.top(), Stroke::new(1.0, BORDER()));
    let inner = rect.shrink2(vec2(0.0, 6.0));
    ui.scope_builder(egui::UiBuilder::new().max_rect(inner).layout(Layout::top_down(Align::LEFT)), |ui| {
        ui.set_clip_rect(rect);
        if text.is_empty() {
            ui.label(RichText::new("Point at a control to see what it does.").small().color(TERT()));
        } else {
            ui.add(egui::Label::new(RichText::new(text).small().color(HELP())).wrap());
        }
    });
}

fn main() -> eframe::Result {
    upnp::install();
    // Portable: everything lives beside the exe.
    let resource_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."));
    // Started by the updater: the old version is still closing. Wait until it is gone.
    if std::env::args().any(|a| a == "--updated") {
        for _ in 0..75 {
            if std::fs::OpenOptions::new().write(true).open(types::instance_pipe(&resource_dir)).is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    // A copy of the app in this folder already runs: hand it the files and links, then leave.
    {
        use std::io::Write;
        if let Ok(mut pipe) = std::fs::OpenOptions::new().write(true).open(types::instance_pipe(&resource_dir)) {
            let cwd = std::env::current_dir().unwrap_or_default();
            let mut text = String::new();
            for a in std::env::args_os().skip(1) {
                if a.to_str().is_some_and(|t| t.starts_with("--")) {
                    continue;
                }
                let p = PathBuf::from(&a);
                if p.exists() {
                    text += &cwd.join(p).to_string_lossy();
                } else if let Some(t) = a.to_str() {
                    text += t;
                }
                text.push('\n');
            }
            let _ = pipe.write_all(text.as_bytes());
            return Ok(());
        }
    }
    let data_dir = resource_dir.join("data");
    let default_download_dir = resource_dir.join("downloads");
    let paths = Paths { data_dir, default_download_dir, resource_dir };

    let mut viewport = egui::ViewportBuilder::default()
        .with_title(APP_NAME)
        .with_inner_size([1280.0, 800.0])
        .with_min_inner_size([900.0, 560.0]);
    // window size and place from last time
    let saved: Settings = types::read_json(&paths.data_dir.join("settings.json"));
    if let Some([x, y, w, h]) = saved.window {
        if w >= 900.0 && h >= 560.0 && w <= 8000.0 && h <= 5000.0 {
            viewport = viewport.with_inner_size([w, h]);
            if x > -16.0 && y >= 0.0 && x < 6000.0 && y < 3000.0 {
                viewport = viewport.with_position([x, y]);
            }
        }
    }
    // Test runs: off-screen, never takes focus (the backend also mutes mpv).
    if std::env::var("TQP_TEST_BG").is_ok_and(|v| v == "1") {
        viewport = viewport.with_position([-3000.0, 100.0]).with_active(false);
    }
    let options = eframe::NativeOptions { viewport, ..Default::default() };
    eframe::run_native(
        APP_NAME,
        options,
        Box::new(move |cc| {
            apply_theme(&cc.egui_ctx);
            let keys = keys::Keys::load(&paths.resource_dir, &paths.data_dir);
            let backend = backend::start(cc.egui_ctx.clone(), paths);
            // "Open with" and drag onto the exe: paths and links arrive as arguments
            let (mut files, mut links) = (Vec::new(), Vec::new());
            for a in std::env::args_os().skip(1) {
                let p = PathBuf::from(&a);
                if p.exists() {
                    files.push(p);
                } else if let Some(t) = a.to_str().filter(|t| t.starts_with("magnet:") || t.starts_with("http")) {
                    links.push(t.to_string());
                }
            }
            if !files.is_empty() {
                backend.send(Cmd::Open { paths: files, play: true });
            }
            if !links.is_empty() {
                backend.send(Cmd::Add(links.join("\n")));
            }
            let settings = backend.settings.clone();
            Ok(Box::new(App {
                backend,
                sent: settings.clone(),
                settings,
                input: String::new(),
                skip_edit: HashMap::new(),
                skips_edit: HashMap::new(),
                open_skips: false,
                every_edit: HashMap::new(),
                updated_note: std::env::args().any(|a| a == "--updated"),
                keys,
                key_capture: None,
                key_captured: None,
                key_conflict: None,
                key_filter: String::new(),
                key_profile: keys::PROFILES[0].to_string(),
                key_undo: None,
                look: None,
                search_words: String::new(),
                search_site: 0,
                site_new: (String::new(), String::new()),
                paste_open: false,
                assoc_note: String::new(),
                filler_open: None,
                card_open: Default::default(),
                confirm_remove: None,
                stack_name: String::new(),
                countdown: None,
                countdown_idle: false,
                on_top: false,
                mini: None,
                pip_click: false,
                more_open: std::env::var_os("TQP_TEST_MORE").is_some(),
                pip_drag: None,
                folded_shows: HashSet::new(),
                confirm_history: false,
                video_area: egui::Vec2::ZERO,
                jump: None,
                fullscreen: false,
                seen_seq: 0,
                choose: HashMap::new(),
                paste_request: false,
                scroll_target: None,
                video: None,
                video_tried: false,
                panel: None,
                panel_shown: smtc::NowPlaying::default(),
                sel: Default::default(),
                sel_anchor: None,
                win_seen: None,
                fs_at: None,
                fs_before: None,
                fs_restore: None,
                fs_toggles: 0,
                fs_nudged: false,
            }))
        }),
    )
}

/// Fonts, colours, spacing. Runs once.
fn apply_theme(ctx: &egui::Context) {
    ctx.set_theme(egui::Theme::Dark);

    // Segoe UI when present (Windows); egui's bundled fonts stay as fallback for icons.
    let mut fonts = egui::FontDefinitions::default();
    let base: Vec<String> = fonts.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
    let mut semibold = base.clone();
    if let Ok(bytes) = std::fs::read(r"C:\Windows\Fonts\SegUIVar.ttf").or_else(|_| std::fs::read(r"C:\Windows\Fonts\segoeui.ttf")) {
        fonts.font_data.insert("segoe".into(), Arc::new(egui::FontData::from_owned(bytes)));
        fonts.families.entry(FontFamily::Proportional).or_default().insert(0, "segoe".into());
        semibold.insert(0, "segoe".into());
    }
    if let Ok(bytes) = std::fs::read(r"C:\Windows\Fonts\seguisb.ttf") {
        fonts.font_data.insert("segoe_sb".into(), Arc::new(egui::FontData::from_owned(bytes)));
        semibold.insert(0, "segoe_sb".into());
    }
    fonts.families.insert(FontFamily::Name(SEMIBOLD.into()), semibold);
    ctx.set_fonts(fonts);

    ctx.all_styles_mut(|st| {
        st.text_styles = [
            (TextStyle::Heading, FontId::new(20.0, FontFamily::Name(SEMIBOLD.into()))),
            (TextStyle::Body, FontId::new(13.5, FontFamily::Proportional)),
            (TextStyle::Button, FontId::new(13.5, FontFamily::Proportional)),
            (TextStyle::Small, FontId::new(12.0, FontFamily::Proportional)),
            (TextStyle::Monospace, FontId::new(13.0, FontFamily::Monospace)),
        ]
        .into();

        let sp = &mut st.spacing;
        sp.item_spacing = vec2(8.0, 8.0);
        sp.button_padding = vec2(12.0, 6.0);
        sp.interact_size = vec2(40.0, 30.0);
        sp.slider_rail_height = 3.0;
        sp.scroll = egui::style::ScrollStyle::floating();
        sp.scroll.bar_width = 6.0;
        // keep the bar off the slider values
        sp.scroll.floating_allocated_width = 8.0;
        sp.icon_width = 18.0;
        sp.combo_width = 150.0;
        // hover and press transitions: 150 ms
        st.animation_time = 0.15;

    });
    apply_colours(ctx, false, "");
}

/// Colours of every control, for the mode and the accent chosen in Options > Appearance.
fn apply_colours(ctx: &egui::Context, light: bool, accent: &str) {
    theme::set(theme::palette(light, theme::parse_hex(accent)));
    ctx.set_theme(if light { egui::Theme::Light } else { egui::Theme::Dark });
    ctx.all_styles_mut(|st| {
        let v = &mut st.visuals;
        v.dark_mode = !light;
        v.panel_fill = BG();
        v.window_fill = CARD();
        v.window_stroke = Stroke::new(1.0, BORDER());
        v.window_corner_radius = CornerRadius::same(10);
        v.menu_corner_radius = CornerRadius::same(10);
        v.extreme_bg_color = WELL();
        v.faint_bg_color = CARD_HI();
        v.override_text_color = None;
        v.weak_text_color = Some(MUTED());
        v.hyperlink_color = ACCENT();
        v.error_fg_color = RED();
        v.warn_fg_color = ACCENT();
        v.slider_trailing_fill = true;
        v.selection.bg_fill = FILL();
        v.selection.stroke = Stroke::new(1.0, ON_ACCENT());

        let r = CornerRadius::same(8);
        let w = &mut v.widgets;
        w.noninteractive.bg_fill = CARD();
        w.noninteractive.weak_bg_fill = CARD();
        w.noninteractive.bg_stroke = Stroke::new(1.0, BORDER());
        w.noninteractive.fg_stroke = Stroke::new(1.0, TEXT());
        w.noninteractive.corner_radius = r;

        w.inactive.bg_fill = WIDGET();
        w.inactive.weak_bg_fill = WIDGET();
        w.inactive.bg_stroke = Stroke::NONE;
        w.inactive.fg_stroke = Stroke::new(1.0, TEXT());
        w.inactive.corner_radius = r;
        w.inactive.expansion = 0.0;

        w.hovered.bg_fill = WIDGET_HOVER();
        w.hovered.weak_bg_fill = WIDGET_HOVER();
        w.hovered.bg_stroke = Stroke::new(1.0, theme::pal().hover_line);
        w.hovered.fg_stroke = Stroke::new(1.5, theme::pal().strong);
        w.hovered.corner_radius = r;
        w.hovered.expansion = 0.0;

        w.active.bg_fill = ACCENT();
        w.active.weak_bg_fill = theme::pal().pressed;
        w.active.bg_stroke = Stroke::new(1.0, ACCENT());
        w.active.fg_stroke = Stroke::new(1.5, theme::pal().strong);
        w.active.corner_radius = r;
        // pressed: the control sinks by a pixel
        w.active.expansion = -1.0;

        w.open.bg_fill = WIDGET_HOVER();
        w.open.weak_bg_fill = WIDGET_HOVER();
        w.open.bg_stroke = Stroke::new(1.0, BORDER());
        w.open.fg_stroke = Stroke::new(1.0, TEXT());
        w.open.corner_radius = r;
    });
}

/// Height of the strip above the picture in picture-in-picture: the window is moved and sized with it.
const PIP_STRIP: f32 = 22.0;

/// Where a new picture-in-picture window goes: the bottom right corner of the screen, clear of the taskbar.
fn pip_corner(monitor: egui::Vec2, size: egui::Vec2) -> egui::Pos2 {
    egui::pos2((monitor.x - size.x - 24.0).max(0.0), (monitor.y - size.y - 72.0).max(0.0))
}

/// New picture-in-picture rectangle (physical pixels) for a drag on one end of its strip.
/// `left`: the left end was taken. The bottom corner on the other side stays put and the
/// picture keeps its shape; the width follows the mouse.
fn pip_resize(start: [i32; 4], dx: i32, left: bool, strip: i32, min_w: i32, max_w: i32) -> [i32; 4] {
    let [x, y, w, h] = start;
    let ratio = (h - strip).max(1) as f32 / w.max(1) as f32;
    let nw = (if left { w - dx } else { w + dx }).clamp(min_w, max_w.max(min_w));
    let nh = (nw as f32 * ratio).round() as i32 + strip;
    let nx = if left { x + w - nw } else { x };
    [nx, y + h - nh, nw, nh]
}

/// What the window was like before picture-in-picture.
struct Mini {
    /// Outer rectangle in physical pixels and maximised state, for fullscreen from picture-in-picture.
    app: Option<([i32; 4], bool)>,
    size: Option<egui::Vec2>,
    pos: Option<egui::Pos2>,
    maximized: bool,
    on_top: bool,
}

/// One row of the playlist.
#[derive(Clone, Copy)]
enum Row {
    /// Heading of a list: (source id).
    Show(usize),
    Season(usize, u32),
    /// Index into the episodes.
    Ep(usize),
}

/// Fold key of a whole list.
const WHOLE: u32 = u32::MAX;

/// The playlist as rows. A heading per list when it adds something: more than one list, a torrent
/// (progress and time left), or seasons that the file names make clear.
fn series_rows(v: &View, folded: &HashSet<(usize, u32)>) -> Vec<Row> {
    let mut lists: Vec<usize> = v.episodes.iter().map(|e| e.id.0).collect();
    lists.dedup();
    let grouped = lists.len() > 1 || v.episodes.iter().any(|e| !e.local);
    let mut rows = Vec::with_capacity(v.episodes.len() + 8);
    let mut last: Option<(usize, Option<u32>)> = None;
    for (i, e) in v.episodes.iter().enumerate() {
        let hidden = folded.contains(&(e.id.0, WHOLE));
        if grouped {
            if last.map(|l| l.0) != Some(e.id.0) {
                rows.push(Row::Show(e.id.0));
            }
            if let Some(n) = e.season {
                if last != Some((e.id.0, e.season)) && !hidden {
                    rows.push(Row::Season(e.id.0, n));
                }
            }
        }
        last = Some((e.id.0, e.season));
        if grouped && (hidden || e.season.is_some_and(|n| folded.contains(&(e.id.0, n)))) {
            continue;
        }
        rows.push(Row::Ep(i));
    }
    rows
}

/// Day number of "2026-12-12" (days since 1970-01-01), to tell how many days lie between two dates.
fn day_no(date: &str) -> Option<i64> {
    let mut it = date.split('-').map(|x| x.parse::<i64>().ok());
    let (y, m, d) = (it.next()??, it.next()??, it.next()??);
    let y = if m <= 2 { y - 1 } else { y };
    let (era, yoe) = (y.div_euclid(400), y.rem_euclid(400));
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    Some(era * 146097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719468)
}

fn day_sum<'a>(days: impl Iterator<Item = &'a DayStat>) -> (f64, u32) {
    days.fold((0.0, 0), |a, d| (a.0 + d.secs, a.1 + d.eps))
}

/// "3 h 20 min", "45 min".
fn fmt_dur(secs: f64) -> String {
    if secs > 0.0 && secs < 60.0 {
        return "less than 1 min".to_string();
    }
    let m = (secs.max(0.0) / 60.0).round() as u64;
    match (m / 60, m % 60) {
        (0, m) => format!("{m} min"),
        (h, 0) => format!("{h} h"),
        (h, m) if h < 10 => format!("{h} h {m} min"),
        (h, _) => format!("{h} h"),
    }
}

/// Heading row of a list or a season: name, watched count, time left, progress line. True on a click.
fn group_row(ui: &mut egui::Ui, v: &View, src: usize, season: Option<u32>, folded: bool) -> bool {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_H), egui::Sense::click());
    if !ui.is_rect_visible(rect) {
        return false;
    }
    let source = v.sources.iter().find(|s| s.id == src);
    let avg = source.map(|s| s.avg_dur).unwrap_or(0.0);
    let (mut total, mut watched, mut left, mut known) = (0usize, 0usize, 0.0f64, true);
    for e in v.episodes.iter().filter(|e| e.id.0 == src && (season.is_none() || e.season == season)) {
        match e.state {
            EpState::Skipped => continue,
            EpState::Watched => watched += 1,
            _ => {
                // files opened from disk are not one show: no mean length for them
                let d = if e.dur > 0.0 { e.dur } else if e.local { 0.0 } else { avg };
                known &= d > 0.0;
                left += (d - e.resume).max(0.0);
            }
        }
        total += 1;
    }
    let mut info = format!("{watched} of {total} watched");
    if watched < total && known {
        info += &format!("  \u{00B7}  about {} left", fmt_dur(left));
    }
    let name = match season {
        Some(0) => "Specials".to_string(),
        Some(n) => format!("Season {n}"),
        None => source.map(|s| s.name.clone()).unwrap_or_default(),
    };
    let p = ui.painter();
    if resp.hovered() {
        p.rect_filled(rect, CornerRadius::same(8), HOVER());
    }
    let indent = if season.is_some() { 14.0 } else { 0.0 };
    let x = rect.left() + 8.0 + indent;
    // chevron
    let c = egui::pos2(x + 4.0, rect.top() + 19.0);
    let pts = if folded {
        vec![c + vec2(-2.0, -4.0), c + vec2(2.0, 0.0), c + vec2(-2.0, 4.0)]
    } else {
        vec![c + vec2(-4.0, -2.0), c + vec2(0.0, 2.0), c + vec2(4.0, -2.0)]
    };
    p.add(egui::Shape::line(pts, Stroke::new(1.5, MUTED())));
    let width = rect.right() - x - 26.0;
    let size = if season.is_some() { 12.5 } else { 13.5 };
    let title = p.layout_no_wrap(name, FontId::new(size, FontFamily::Name(SEMIBOLD.into())), TEXT());
    p.with_clip_rect(egui::Rect::from_min_size(egui::pos2(x + 16.0, rect.top()), vec2(width, ROW_H))).galley(egui::pos2(x + 16.0, rect.top() + 10.0), title, TEXT());
    p.text(egui::pos2(x + 16.0, rect.top() + 31.0), egui::Align2::LEFT_TOP, info, FontId::new(11.5, FontFamily::Proportional), MUTED());
    // progress line
    let track = egui::Rect::from_min_size(egui::pos2(x + 16.0, rect.bottom() - 6.0), vec2(width, 2.0));
    p.rect_filled(track, CornerRadius::same(1), BORDER());
    if total > 0 && watched > 0 {
        let mut done = track;
        done.set_width(width * watched as f32 / total as f32);
        p.rect_filled(done, CornerRadius::same(1), TERT());
    }
    resp.on_hover_text("Click folds or unfolds these episodes. Time left counts the episodes not watched yet. An episode that was never opened counts with the mean length of the opened ones.")
        .clicked()
}

struct App {
    backend: backend::Backend,
    mini: Option<Mini>,
    /// A picture-in-picture button was clicked this frame.
    pip_click: bool,
    /// "More settings" is unfolded in the options panel (folded at every start).
    more_open: bool,
    /// Picture-in-picture resize in progress: left end taken, mouse and window rectangle at the start.
    pip_drag: Option<(bool, [i32; 2], [i32; 4])>,
    /// Lists and seasons folded in the playlist: (source id, season or WHOLE).
    folded_shows: HashSet<(usize, u32)>,
    confirm_history: bool,
    /// Edited live by the widgets.
    settings: Settings,
    /// Last copy sent to the backend.
    sent: Settings,
    input: String,
    /// Per-torrent skip list text being edited (source id -> text).
    skip_edit: HashMap<usize, String>,
    /// Intro and outro skipping being edited, per source.
    skips_edit: HashMap<usize, SkipsEdit>,
    /// The on-video menu asked for the intro and outro settings: unfold them once.
    open_skips: bool,
    /// Hours of "Download everything" as typed, per torrent.
    every_edit: HashMap<usize, (String, String)>,
    /// This run was started by the updater: say so once.
    updated_note: bool,
    /// Bundled key bindings and the user's changes (Options > Keyboard shortcuts).
    keys: keys::Keys,
    /// The command that waits for a key press in the shortcut editor.
    key_capture: Option<String>,
    key_captured: Option<String>,
    /// Key, command it was pressed for, label of the action that has the key now.
    key_conflict: Option<(String, String, String)>,
    key_filter: String,
    key_profile: String,
    /// The user's lines from before the last layout change.
    key_undo: Option<Vec<(String, String)>>,
    /// Light mode and accent the colours were last set for.
    look: Option<(bool, String)>,
    search_words: String,
    search_site: usize,
    /// Name and address of the search site that is being added.
    site_new: (String, String),
    /// The playlist ended: the action that runs when the time is up.
    countdown: Option<(std::time::Instant, String)>,
    /// The view showed "nothing plays" since the countdown started.
    countdown_idle: bool,
    /// The window stays above other windows.
    on_top: bool,
    /// Size of the area the video is drawn in, in points.
    video_area: egui::Vec2,
    /// Result of the last "Open with" button, shown under the buttons.
    assoc_note: String,
    /// "Find filler episodes" is open for this torrent, with the show name being typed.
    filler_open: Option<(usize, String)>,
    /// Torrent cards that are unfolded.
    card_open: std::collections::HashSet<usize>,
    /// Torrent whose Remove waits for a yes, because it deletes data.
    confirm_remove: Option<usize>,
    /// Name being typed for "Save as my preset".
    stack_name: String,
    /// The clipboard was asked for: what arrives is opened, not typed.
    paste_open: bool,
    /// "Go to time" is open: the text typed so far.
    jump: Option<String>,
    /// App-level fullscreen: panels hidden, video fills the window.
    fullscreen: bool,
    /// Last backend-made settings change taken over.
    seen_seq: u64,
    /// Focus the add box and paste the clipboard into it.
    paste_request: bool,
    /// Episode the playlist last scrolled to.
    scroll_target: Option<EpId>,
    /// Child window mpv renders into.
    video: Option<video::VideoWindow>,
    video_tried: bool,
    /// The Windows media panel (smtc.rs) and what was last sent to it.
    panel: Option<std::sync::mpsc::Sender<smtc::NowPlaying>>,
    panel_shown: smtc::NowPlaying,
    /// File chooser state per torrent being chosen.
    choose: HashMap<usize, ChooseUi>,
    /// Playlist rows ticked for a bulk action.
    sel: std::collections::HashSet<EpId>,
    /// Row clicked last, for shift-click ranges.
    sel_anchor: Option<EpId>,
    /// Window rectangle seen last and since when (saved once it stops changing).
    win_seen: Option<([f32; 4], std::time::Instant)>,
    /// When fullscreen last changed: the video is re-anchored every frame for a moment after.
    fs_at: Option<std::time::Instant>,
    /// Window rectangle and maximised state from before fullscreen.
    fs_before: Option<([i32; 4], bool)>,
    /// Rectangle to put back once fullscreen has ended.
    fs_restore: Option<([i32; 4], bool)>,
    /// Fullscreen changes applied (test dump).
    fs_toggles: u32,
    /// The taskbar was made to look at the window again after this fullscreen change.
    fs_nudged: bool,
}

/// What the user ticked in one torrent's file chooser.
#[derive(Default)]
struct ChooseUi {
    init: bool,
    checked: std::collections::HashSet<usize>,
    filter: String,
    from: u32,
    to: u32,
    /// Seasons of the range, for a torrent with two or more seasons.
    from_s: u32,
    to_s: u32,
    /// Season headings that are folded (u32::MAX = the list without a season).
    folded: HashSet<u32>,
    /// Row clicked last, for shift-click ranges.
    last: Option<usize>,
}

/// What the Windows media panel shows for this snapshot (smtc.rs): the episode that plays, or
/// nothing when nothing plays or the panel is switched off.
fn now_playing(v: &View, on: bool) -> smtc::NowPlaying {
    let Some(e) = v.playing.and_then(|id| v.episodes.iter().find(|e| e.id == id)).filter(|_| on) else {
        return smtc::NowPlaying::default();
    };
    let name = without_video_ext(&e.name);
    let title = match (types::ep_tag(e.season, e.number), e.number) {
        (Some(tag), _) => format!("{tag} \u{00B7} {name}"),
        (None, Some(n)) => format!("Episode {n} \u{00B7} {name}"),
        _ => name.to_string(),
    };
    let show = v.sources.iter().find(|s| s.id == e.id.0).map(|s| s.name.clone()).unwrap_or_default();
    let state = if !v.started || v.buffering {
        smtc::State::Starting
    } else if v.paused {
        smtc::State::Paused
    } else {
        smtc::State::Playing
    };
    smtc::NowPlaying { title, show, state, pos: v.pos.floor(), dur: v.duration.floor(), thumb: v.now_thumb.clone() }
}

/// A file name without its video extension ("Show - 01.mkv" -> "Show - 01"); other names stay.
fn without_video_ext(name: &str) -> &str {
    const EXT: [&str; 10] = ["mkv", "mp4", "avi", "webm", "m4v", "mov", "ts", "wmv", "flv", "mpg"];
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && EXT.iter().any(|x| x.eq_ignore_ascii_case(ext)) => stem,
        _ => name,
    }
}

/// Native pieces: the child window mpv renders into, and popup menus
/// (native so they show above the video, which egui cannot draw over).
mod video {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use std::ffi::c_void;
    use windows_sys::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx};
    use windows_sys::core::GUID;
    use windows_sys::Win32::Graphics::Gdi::{BLACK_BRUSH, ClientToScreen, GetMonitorInfoW, GetStockObject, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, IsWindowEnabled, SetFocus};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CS_DBLCLKS, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, GW_CHILD, GWL_STYLE,
        GetCursorPos, GetWindow, GetWindowRect, GetWindowLongPtrW, HMENU, IsZoomed, SW_MAXIMIZE, SWP_NOZORDER, HWND_TOP, MF_CHECKED, MF_GRAYED, MF_SEPARATOR,
        MF_STRING, RegisterClassW, SW_HIDE, SWP_NOACTIVATE, SWP_SHOWWINDOW, SetForegroundWindow, SetWindowLongPtrW,
        SetWindowPos, ShowWindow, SW_RESTORE, SWP_FRAMECHANGED, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu, WNDCLASSW, WindowFromPoint, WS_CHILD, WS_CLIPCHILDREN, WS_CLIPSIBLINGS,
        GWL_EXSTYLE, GetForegroundWindow, HWND_NOTOPMOST, HWND_TOPMOST, SWP_NOMOVE, SWP_NOSIZE, WS_EX_TOPMOST,
        SW_SHOWNA, WS_EX_TOOLWINDOW, WS_POPUP,
    };

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    unsafe extern "system" fn host_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
    }

    pub struct VideoWindow {
        parent: HWND,
        hwnd: HWND,
        rect: [i32; 4],
        visible: bool,
    }

    impl VideoWindow {
        pub fn new(parent: isize) -> Option<Self> {
            unsafe {
                let parent = parent as HWND;
                // keep the UI renderer from painting over the video
                let style = GetWindowLongPtrW(parent, GWL_STYLE);
                SetWindowLongPtrW(parent, GWL_STYLE, style | WS_CLIPCHILDREN as isize);
                let class = wide("TqpVideoHost");
                let wc = WNDCLASSW {
                    style: CS_DBLCLKS,
                    lpfnWndProc: Some(host_proc),
                    cbClsExtra: 0,
                    cbWndExtra: 0,
                    hInstance: null_mut(),
                    hIcon: null_mut(),
                    hCursor: null_mut(),
                    hbrBackground: GetStockObject(BLACK_BRUSH) as _,
                    lpszMenuName: null(),
                    lpszClassName: class.as_ptr(),
                };
                RegisterClassW(&wc);
                let hwnd = CreateWindowExW(
                    0,
                    class.as_ptr(),
                    null(),
                    WS_CHILD | WS_CLIPSIBLINGS | WS_CLIPCHILDREN,
                    0,
                    0,
                    16,
                    16,
                    parent,
                    null_mut(),
                    null_mut(),
                    null(),
                );
                if hwnd.is_null() { None } else { Some(Self { parent, hwnd, rect: [0; 4], visible: false }) }
            }
        }

        pub fn id(&self) -> isize {
            self.hwnd as isize
        }

        /// `Some([x, y, w, h])` in physical pixels shows the window there; `None` hides it.
        /// Returns true when the picture area changed size.
        pub fn place(&mut self, rect: Option<[i32; 4]>) -> bool {
            let mut resized = false;
            unsafe {
                match rect {
                    None => {
                        if self.visible {
                            ShowWindow(self.hwnd, SW_HIDE);
                            self.visible = false;
                        }
                    }
                    Some(r) => {
                        if r != self.rect || !self.visible {
                            resized = r[2] != self.rect[2] || r[3] != self.rect[3] || !self.visible;
                            SetWindowPos(
                                self.hwnd,
                                HWND_TOP,
                                r[0],
                                r[1],
                                r[2].max(1),
                                r[3].max(1),
                                SWP_NOACTIVATE | SWP_SHOWWINDOW,
                            );
                            self.rect = r;
                            self.visible = true;
                        }
                        // mpv disables its embedded window, which sends every click to the
                        // host instead of mpv's own controls. Turn its input back on.
                        let child = GetWindow(self.hwnd, GW_CHILD);
                        if !child.is_null() {
                            if IsWindowEnabled(child) == 0 {
                                EnableWindow(child, 1);
                            }
                            // keep the picture anchored to the host, whatever moved it
                            let mut cr = RECT { left: 0, top: 0, right: 0, bottom: 0 };
                            let mut origin = POINT { x: 0, y: 0 };
                            GetWindowRect(child, &mut cr);
                            ClientToScreen(self.hwnd, &mut origin);
                            let (w, h) = (r[2].max(1), r[3].max(1));
                            if cr.left != origin.x || cr.top != origin.y || cr.right - cr.left != w || cr.bottom - cr.top != h {
                                SetWindowPos(child, HWND_TOP, 0, 0, w, h, SWP_NOACTIVATE);
                                resized = true;
                            }
                        }
                    }
                }
            }
            resized
        }

        /// True while the mouse is over the video.
        pub fn hovered(&self) -> bool {
            unsafe {
                let mut pt = POINT { x: 0, y: 0 };
                GetCursorPos(&mut pt);
                let w = WindowFromPoint(pt);
                self.visible && !w.is_null() && (w == self.hwnd || w == GetWindow(self.hwnd, GW_CHILD))
            }
        }

        /// Keyboard focus back to the app window (after a click on the panels).
        /// Outer rectangle of the app window (x, y, width, height) and whether it is maximised.
        pub fn app_rect(&self) -> ([i32; 4], bool) {
            unsafe {
                let mut r = RECT { left: 0, top: 0, right: 0, bottom: 0 };
                GetWindowRect(self.parent, &mut r);
                ([r.left, r.top, r.right - r.left, r.bottom - r.top], IsZoomed(self.parent) != 0)
            }
        }

        /// Puts the app window back to a rectangle taken with `app_rect`.
        pub fn restore_app(&self, rect: [i32; 4], zoomed: bool) {
            unsafe {
                if zoomed {
                    if IsZoomed(self.parent) == 0 {
                        ShowWindow(self.parent, SW_MAXIMIZE);
                    }
                } else if self.app_rect().0 != rect {
                    SetWindowPos(self.parent, null_mut(), rect[0], rect[1], rect[2], rect[3], SWP_NOACTIVATE | SWP_NOZORDER);
                }
            }
        }

        /// Fullscreen by hand: the app window covers its screen, one pixel taller than the screen.
        /// A window exactly the size of the screen lets Windows and the graphics driver show the
        /// app's own surface directly and skip the video window inside it: black picture, sound on.
        /// Returns true when the window had to move.
        pub fn fill_monitor(&self) -> bool {
            unsafe {
                if IsZoomed(self.parent) != 0 {
                    ShowWindow(self.parent, SW_RESTORE);
                }
                let mut mi: MONITORINFO = std::mem::zeroed();
                mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
                if GetMonitorInfoW(MonitorFromWindow(self.parent, MONITOR_DEFAULTTONEAREST), &mut mi) == 0 {
                    return false;
                }
                let m = mi.rcMonitor;
                let want = fullscreen_rect([m.left, m.top, m.right - m.left, m.bottom - m.top]);
                if self.app_rect().0 == want {
                    return false;
                }
                SetWindowPos(self.parent, HWND_TOP, want[0], want[1], want[2], want[3], SWP_FRAMECHANGED);
                true
            }
        }

        /// Tells the taskbar that the app window is (or no longer is) fullscreen, through
        /// ITaskbarList2::MarkFullscreenWindow, so that it goes behind the window while the window
        /// is active. The shell does not see it by itself: the window is one pixel taller than the
        /// screen (see fullscreen_rect). Changes nothing else in Windows; the mark ends with the window.
        pub fn mark_fullscreen(&self, on: bool) {
            #[repr(C)]
            struct TaskbarList2Vtbl {
                _query_interface: usize,
                _add_ref: usize,
                _release: usize,
                hr_init: unsafe extern "system" fn(*mut c_void) -> i32,
                _add_tab: usize,
                _delete_tab: usize,
                _activate_tab: usize,
                _set_active_alt: usize,
                mark_fullscreen_window: unsafe extern "system" fn(*mut c_void, HWND, i32) -> i32,
            }
            const CLSID_TASKBAR_LIST: GUID = GUID::from_u128(0x56FDF344_FD6D_11D0_958A_006097C9A090);
            const IID_TASKBAR_LIST2: GUID = GUID::from_u128(0x602D4995_B13A_429B_A66E_1935E44F4317);
            thread_local! {
                // one object for the life of the app (created on the UI thread)
                static LIST: std::cell::Cell<*mut c_void> = const { std::cell::Cell::new(null_mut()) };
            }
            unsafe {
                let mut list = LIST.get();
                if list.is_null() {
                    // already initialised by the window library: S_FALSE or a mode error, both fine
                    CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
                    let mut out: *mut c_void = null_mut();
                    if CoCreateInstance(&CLSID_TASKBAR_LIST, null_mut(), CLSCTX_INPROC_SERVER, &IID_TASKBAR_LIST2, &mut out) < 0 || out.is_null() {
                        return;
                    }
                    let vt = *(out as *const *const TaskbarList2Vtbl);
                    if ((*vt).hr_init)(out) < 0 {
                        return;
                    }
                    LIST.set(out);
                    list = out;
                }
                let vt = *(list as *const *const TaskbarList2Vtbl);
                ((*vt).mark_fullscreen_window)(list, self.parent, on as i32);
            }
        }

        /// Makes the taskbar look at the app window again. The taskbar decides whether to step
        /// back for a fullscreen window only when a window is activated, not when the active
        /// window grows to fill the screen: that is why minimising and restoring the app hid it.
        /// This activates a hidden 1x1 window far off screen and then the app window again, so
        /// the taskbar sees the app window activated while it is fullscreen. Only when the app
        /// is already in front; nothing shows on screen.
        pub fn reactivate(&self) {
            thread_local! {
                static NUDGE: std::cell::Cell<HWND> = const { std::cell::Cell::new(null_mut()) };
            }
            unsafe {
                if GetForegroundWindow() != self.parent {
                    return;
                }
                let mut w = NUDGE.get();
                if w.is_null() {
                    // the video host class is registered in VideoWindow::new
                    let class = wide("TqpVideoHost");
                    w = CreateWindowExW(WS_EX_TOOLWINDOW, class.as_ptr(), null(), WS_POPUP, -32000, -32000, 1, 1, null_mut(), null_mut(), null_mut(), null());
                    if w.is_null() {
                        return;
                    }
                    NUDGE.set(w);
                }
                ShowWindow(w, SW_SHOWNA);
                SetForegroundWindow(w);
                SetForegroundWindow(self.parent);
                ShowWindow(w, SW_HIDE);
                SetFocus(self.parent);
            }
        }

        /// True when the app window is the one the user is working in.
        pub fn is_foreground(&self) -> bool {
            unsafe { GetForegroundWindow() == self.parent }
        }

        /// Keeps the app window above (or no longer above) the taskbar and other always-on-top
        /// windows. Used in fullscreen while the app is in front, because the taskbar does not
        /// always step back by itself. Dropping it puts the window just under the window now in
        /// front, so that the other app stays on top. Changes only the window's stacking.
        pub fn set_topmost(&self, on: bool) {
            unsafe {
                let now = GetWindowLongPtrW(self.parent, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST != 0;
                if now == on {
                    return;
                }
                let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
                if on {
                    SetWindowPos(self.parent, HWND_TOPMOST, 0, 0, 0, 0, flags);
                } else {
                    SetWindowPos(self.parent, HWND_NOTOPMOST, 0, 0, 0, 0, flags);
                    let fg = GetForegroundWindow();
                    if !fg.is_null() && fg != self.parent {
                        SetWindowPos(self.parent, fg, 0, 0, 0, 0, flags);
                    }
                }
            }
        }

        /// Moves and sizes the app window (physical pixels), without activating it.
        pub fn set_app_rect(&self, r: [i32; 4]) {
            unsafe {
                SetWindowPos(self.parent, null_mut(), r[0], r[1], r[2], r[3], SWP_NOACTIVATE | SWP_NOZORDER);
            }
        }

        pub fn focus_app(&self) {
            unsafe {
                SetFocus(self.parent);
            }
        }

        /// Shows a native popup menu at the mouse cursor; returns the chosen id.
        pub fn popup(&self, items: &[MenuItem]) -> Option<u32> {
            unsafe {
                let menu = build(items);
                let mut pt = POINT { x: 0, y: 0 };
                GetCursorPos(&mut pt);
                SetForegroundWindow(self.parent);
                let id = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, pt.x, pt.y, 0, self.parent, null());
                DestroyMenu(menu);
                if id > 0 { Some(id as u32) } else { None }
            }
        }
    }

    /// The window rectangle for fullscreen on a screen (x, y, w, h): one pixel taller, the extra
    /// row below the screen.
    pub fn fullscreen_rect(monitor: [i32; 4]) -> [i32; 4] {
        [monitor[0], monitor[1], monitor[2], monitor[3] + 1]
    }

    /// Mouse position on the screen in physical pixels.
    pub fn cursor() -> [i32; 2] {
        unsafe {
            let mut pt = POINT { x: 0, y: 0 };
            GetCursorPos(&mut pt);
            [pt.x, pt.y]
        }
    }

    pub enum MenuItem {
        /// id, label, checked, enabled
        Item(u32, String, bool, bool),
        Separator,
    }

    unsafe fn build(items: &[MenuItem]) -> HMENU {
        unsafe {
            let menu = CreatePopupMenu();
            for it in items {
                match it {
                    MenuItem::Item(id, label, checked, enabled) => {
                        let mut flags = MF_STRING;
                        if *checked {
                            flags |= MF_CHECKED;
                        }
                        if !*enabled {
                            flags |= MF_GRAYED;
                        }
                        AppendMenuW(menu, flags, *id as usize, wide(label).as_ptr());
                    }
                    MenuItem::Separator => {
                        AppendMenuW(menu, MF_SEPARATOR, 0, null());
                    }
                }
            }
            menu
        }
    }
}

/// True for "F5", "Ctrl+F6": function keys act in text fields too and once per press.
fn is_fkey(name: &str) -> bool {
    name.rsplit('+').next().is_some_and(|b| b.len() >= 2 && b.starts_with('F') && b[1..].parse::<u8>().is_ok())
}

/// egui key events as mpv key names (for the `keypress` command and for the shortcut editor).
fn mpv_keys(events: &[egui::Event]) -> Vec<String> {
    use egui::Key;
    let mut out = Vec::new();
    // a held key repeats: the fullscreen keys must act once per press
    let held = |k: Key| events.iter().any(|e| matches!(e, egui::Event::Key { key, pressed: true, repeat: true, .. } if *key == k));
    let (held_f, held_enter) = (held(Key::F), held(Key::Enter));
    for e in events {
        match e {
            egui::Event::Copy => out.push("Ctrl+c".to_string()),
            egui::Event::Text(t) => {
                for c in t.chars().filter(|c| !(held_f && matches!(c, 'f' | 'F'))) {
                    match c {
                        ' ' => out.push("SPACE".to_string()),
                        '#' => out.push("SHARP".to_string()),
                        c if !c.is_control() => out.push(c.to_string()),
                        _ => {}
                    }
                }
            }
            egui::Event::Key { key, pressed: true, modifiers, repeat, .. } => {
                let fkey = is_fkey(key.name());
                // letters, digits and signs with Ctrl or Alt arrive as keys, not as text
                let typed: Option<String> = match key {
                    Key::Minus => Some("-".into()),
                    Key::Plus => Some("+".into()),
                    Key::Equals => Some("=".into()),
                    Key::Comma => Some(",".into()),
                    Key::Period => Some(".".into()),
                    Key::Slash => Some("/".into()),
                    Key::Backslash => Some("\\".into()),
                    Key::Semicolon => Some(";".into()),
                    Key::OpenBracket => Some("[".into()),
                    Key::CloseBracket => Some("]".into()),
                    Key::Backtick => Some("`".into()),
                    Key::Quote => Some("'".into()),
                    k if k.name().len() == 1 && k.name().as_bytes()[0].is_ascii_alphabetic() => Some(if modifiers.shift { k.name().to_uppercase() } else { k.name().to_lowercase() }),
                    k if k.name().len() == 1 && k.name().as_bytes()[0].is_ascii_digit() => Some(k.name().to_string()),
                    _ => None,
                };
                let name: &str = match key {
                    Key::ArrowLeft => "LEFT",
                    Key::ArrowRight => "RIGHT",
                    Key::ArrowUp => "UP",
                    Key::ArrowDown => "DOWN",
                    Key::Enter if held_enter => continue,
                    Key::Enter => "ENTER",
                    Key::Escape => "ESC",
                    Key::Delete => "DEL",
                    Key::Insert => "INS",
                    Key::Tab => "TAB",
                    Key::Backspace => "BS",
                    Key::PageUp => "PGUP",
                    Key::PageDown => "PGDWN",
                    Key::Home => "HOME",
                    Key::End => "END",
                    _ if fkey && *repeat => continue,
                    k if fkey => k.name(),
                    _ => {
                        if let Some(c) = typed.filter(|_| modifiers.ctrl || modifiers.alt) {
                            out.push(format!("{}{}{c}", if modifiers.ctrl { "Ctrl+" } else { "" }, if modifiers.alt { "Alt+" } else { "" }));
                        }
                        continue;
                    }
                };
                let mut k = String::new();
                if modifiers.ctrl {
                    k += "Ctrl+";
                }
                if modifiers.alt {
                    k += "Alt+";
                }
                if modifiers.shift {
                    k += "Shift+";
                }
                out.push(k + name);
            }
            _ => {}
        }
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
        numpad_names(&mut out, |vk| unsafe { GetAsyncKeyState(vk) } as u16 & 0x8000 != 0);
    }
    out
}

/// The window reports a numpad digit as the plain digit. Where the numpad key of that digit is
/// held and the key of the digit row is not, the name becomes mpv's "KP1" ... "KP9", "KP0".
/// `down` tells whether a virtual key is held (VK_NUMPAD0 = 0x60, digit row "0" = 0x30).
fn numpad_names(names: &mut [String], down: impl Fn(i32) -> bool) {
    for name in names {
        let Some(d) = name.rsplit('+').next().filter(|b| b.len() == 1).and_then(|b| b.chars().next()).and_then(|c| c.to_digit(10)) else { continue };
        if down(0x60 + d as i32) && !down(0x30 + d as i32) {
            let at = name.len() - 1;
            name.replace_range(at.., &format!("KP{d}"));
        }
    }
}

/// Intro and outro skipping of one source while it is edited in its card.
struct SkipsEdit {
    /// What the backend last reported: a change there (set from the video) replaces the edit.
    seen: types::SkipCfg,
    cfg: types::SkipCfg,
    intro: String,
    outro: String,
}

impl SkipsEdit {
    fn new(cfg: &types::SkipCfg) -> Self {
        Self { seen: cfg.clone(), cfg: cfg.clone(), intro: cfg.intro_text(), outro: cfg.outro_text() }
    }
}

/// A label and a short text field for a time. Red text while the field cannot be read.
fn time_row(ui: &mut egui::Ui, label: &str, hint: &str, example: &str, text: &mut String, valid: bool) -> egui::Response {
    ui.horizontal(|ui| {
        ui.label(muted(label)).tip(hint);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let mut edit = egui::TextEdit::singleline(text).hint_text(example).desired_width(110.0);
            if !valid {
                edit = edit.text_color(RED());
            }
            ui.add(edit).tip(hint)
        })
        .inner
    })
    .inner
}

/// Runs the action chosen for the end of the playlist. Background tests only write down what would run.
fn run_after_queue(ctx: &egui::Context, action: &str) {
    if test_bg() {
        let _ = std::fs::write("data/after-queue.txt", action);
        return;
    }
    // the only action there is: the app closes. It never touches the power state of the computer.
    if action == "close the app" {
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }
}

/// Adds or removes the app in the "Open with" list (HKEY_CURRENT_USER only). Returns a line for the panel.
/// Background tests write the commands to a file and change nothing.
fn run_assoc(add: bool) -> String {
    use std::os::windows::process::CommandExt;
    let Ok(exe) = std::env::current_exe() else { return "The app could not find its own file. Nothing was changed.".to_string() };
    let commands = types::assoc_commands(&exe.to_string_lossy(), add);
    if test_bg() {
        let text: Vec<String> = commands.iter().map(|c| format!("reg {}", c.join(" "))).collect();
        let _ = std::fs::write("data/assoc-test.txt", text.join("\n"));
        return "Test run: nothing was changed.".to_string();
    }
    let mut failed = 0;
    for c in &commands {
        let ok = std::process::Command::new("reg.exe").args(c).creation_flags(0x0800_0000).output().is_ok_and(|o| o.status.success());
        // removing an entry that is not there is not an error
        if !ok && add {
            failed += 1;
        }
    }
    match (add, failed) {
        (true, 0) => "Added. Right-click a video file, then Open with.".to_string(),
        (true, n) => format!("{n} of {} entries could not be written. Click Remove to undo the rest.", commands.len()),
        (false, _) => "Removed.".to_string(),
    }
}

fn test_bg() -> bool {
    std::env::var_os("TQP_TEST_BG").is_some()
}

fn fmt_time(secs: f64) -> String {
    let s = if secs.is_finite() && secs > 0.0 { secs as u64 } else { 0 };
    format!("{}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
}

fn fmt_size(bytes: u64) -> String {
    let b = bytes as f64;
    if b >= 1e9 {
        format!("{:.2} GB", b / 1e9)
    } else {
        format!("{:.0} MB", b / 1e6)
    }
}

/// Hands a web address to the default browser. Background tests open nothing.
fn open_in_browser(url: &str) {
    if test_bg() || !(url.starts_with("https://") || url.starts_with("http://")) {
        return;
    }
    let _ = std::process::Command::new("rundll32").args(["url.dll,FileProtocolHandler", url]).spawn();
}

fn limit_drag(value: &mut u32) -> egui::DragValue<'_> {
    egui::DragValue::new(value)
        .range(0..=100_000)
        .speed(10)
        .custom_formatter(|n, _| if n < 1.0 { "no limit".to_string() } else { format!("{n:.0} KB/s") })
}

fn fmt_eta(secs: f64) -> String {
    let s = if secs.is_finite() && secs > 0.0 { secs as u64 } else { 0 };
    if s >= 3600 {
        format!("{}h {:02}m", s / 3600, (s / 60) % 60)
    } else if s >= 60 {
        format!("{}m", s / 60)
    } else {
        format!("{s}s")
    }
}

fn fmt_speed(bps: f64) -> String {
    if bps >= 1e6 {
        format!("{:.1} MB/s", bps / 1e6)
    } else {
        format!("{:.0} KB/s", bps / 1e3)
    }
}

// ---------- small building blocks ----------

fn semibold(text: impl Into<String>, size: f32) -> RichText {
    RichText::new(text).font(FontId::new(size, FontFamily::Name(SEMIBOLD.into()))).color(TEXT())
}

fn muted(text: impl Into<String>) -> RichText {
    RichText::new(text).small().color(MUTED())
}

fn card_title(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text.to_uppercase()).size(12.0).color(TERT()).extra_letter_spacing(1.0));
}

#[derive(Clone, Copy)]
enum Icon {
    Play,
    Dots,
    Sliders,
    List,
    Check,
    Paste,
    Down,
    Up,
    Pause,
    ChevronDown,
    ChevronRight,
    Pip,
}

/// Painted icon (1.5 px strokes), so it never depends on a font having the glyph.
fn paint_icon(p: &egui::Painter, c: egui::Pos2, icon: Icon, color: Color32) {
    let s = Stroke::new(1.5, color);
    let at = |x: f32, y: f32| egui::pos2(c.x + x, c.y + y);
    match icon {
        Icon::Play => {
            p.add(egui::Shape::convex_polygon(vec![at(-4.0, -6.0), at(-4.0, 6.0), at(6.5, 0.0)], color, Stroke::NONE));
        }
        Icon::Dots => {
            for dx in [-5.0, 0.0, 5.0] {
                p.circle_filled(at(dx, 0.0), 1.5, color);
            }
        }
        Icon::Sliders => {
            for (dy, knob) in [(-5.0, 3.0), (0.0, -3.0), (5.0, 1.0)] {
                p.line_segment([at(-7.0, dy), at(7.0, dy)], s);
                p.circle_filled(at(knob, dy), 2.4, color);
            }
        }
        Icon::List => {
            for dy in [-5.0, 0.0, 5.0] {
                p.circle_filled(at(-6.5, dy), 1.2, color);
                p.line_segment([at(-3.0, dy), at(7.0, dy)], s);
            }
        }
        Icon::Check => {
            p.line_segment([at(-5.5, 0.5), at(-1.5, 4.5)], s);
            p.line_segment([at(-1.5, 4.5), at(6.0, -4.0)], s);
        }
        Icon::Paste => {
            let body = egui::Rect::from_min_max(at(-5.5, -5.0), at(5.5, 7.5));
            p.rect_stroke(body, CornerRadius::same(2), s, egui::StrokeKind::Middle);
            p.rect_filled(egui::Rect::from_min_max(at(-2.5, -7.5), at(2.5, -4.0)), CornerRadius::same(1), color);
            p.line_segment([at(-2.5, 0.0), at(2.5, 0.0)], s);
            p.line_segment([at(-2.5, 3.5), at(2.5, 3.5)], s);
        }
        Icon::Pause => {
            p.rect_filled(egui::Rect::from_min_max(at(-4.5, -5.0), at(-1.5, 5.0)), CornerRadius::same(1), color);
            p.rect_filled(egui::Rect::from_min_max(at(1.5, -5.0), at(4.5, 5.0)), CornerRadius::same(1), color);
        }
        Icon::ChevronDown => {
            p.line_segment([at(-4.0, -2.0), at(0.0, 2.0)], s);
            p.line_segment([at(0.0, 2.0), at(4.0, -2.0)], s);
        }
        Icon::ChevronRight => {
            p.line_segment([at(-2.0, -4.0), at(2.0, 0.0)], s);
            p.line_segment([at(2.0, 0.0), at(-2.0, 4.0)], s);
        }
        Icon::Pip => {
            p.rect_stroke(egui::Rect::from_min_max(at(-7.5, -5.5), at(7.5, 5.5)), CornerRadius::same(2), s, egui::StrokeKind::Middle);
            p.rect_filled(egui::Rect::from_min_max(at(0.0, 0.0), at(5.5, 3.5)), CornerRadius::same(1), color);
        }
        Icon::Down | Icon::Up => {
            let d = if matches!(icon, Icon::Down) { 1.0 } else { -1.0 };
            p.line_segment([at(0.0, -4.5 * d), at(0.0, 4.5 * d)], s);
            p.line_segment([at(-3.5, 1.0 * d), at(0.0, 4.5 * d)], s);
            p.line_segment([at(3.5, 1.0 * d), at(0.0, 4.5 * d)], s);
        }
    }
}

/// Flat icon button: no fill until hovered; `active` tints the icon with the accent.
fn icon_button(ui: &mut egui::Ui, icon: Icon, size: egui::Vec2, active: bool, enabled: bool) -> egui::Response {
    let sense = if enabled { egui::Sense::click() } else { egui::Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(size, sense);
    if ui.is_rect_visible(rect) {
        let hot = enabled && resp.hovered();
        if hot || active {
            ui.painter().rect_filled(rect, CornerRadius::same(8), if hot { WIDGET_HOVER() } else { WIDGET() });
        }
        let fg = if active { ACCENT() } else if hot { TEXT() } else { MUTED() };
        paint_icon(ui.painter(), rect.center(), icon, fg.gamma_multiply(if enabled { 1.0 } else { 0.35 }));
    }
    resp
}

/// One file line in the chooser: tick box, episode number, name, size. Returns true when clicked.
/// Heading of one season in the file chooser: a tick box for the whole season, and a click on the
/// rest of the row folds it. `state`: every file ticked, none, or (None) some. Returns (tick clicked, fold clicked).
fn season_row(ui: &mut egui::Ui, label: &str, state: Option<bool>, folded: bool) -> (bool, bool) {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 28.0), egui::Sense::click());
    let b = egui::Rect::from_center_size(egui::pos2(rect.left() + 14.0, rect.center().y), vec2(16.0, 16.0));
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        p.rect_filled(rect, CornerRadius::same(6), if resp.hovered() { WIDGET_HOVER() } else { CARD_HI() });
        match state {
            Some(false) => {
                p.rect_stroke(b, CornerRadius::same(4), Stroke::new(1.5, TERT()), egui::StrokeKind::Inside);
            }
            _ => {
                p.rect_filled(b, CornerRadius::same(4), FILL());
                let tick = Stroke::new(2.0, ON_ACCENT());
                let c = b.center();
                if state == Some(true) {
                    p.line_segment([egui::pos2(c.x - 4.0, c.y), egui::pos2(c.x - 1.0, c.y + 3.0)], tick);
                    p.line_segment([egui::pos2(c.x - 1.0, c.y + 3.0), egui::pos2(c.x + 4.5, c.y - 3.5)], tick);
                } else {
                    p.line_segment([egui::pos2(c.x - 4.0, c.y), egui::pos2(c.x + 4.0, c.y)], tick);
                }
            }
        }
        p.text(egui::pos2(rect.left() + 32.0, rect.center().y), egui::Align2::LEFT_CENTER, label, TextStyle::Body.resolve(ui.style()), TEXT());
        let c = egui::pos2(rect.right() - 14.0, rect.center().y);
        let arrow = if folded {
            vec![egui::pos2(c.x - 2.0, c.y - 4.5), egui::pos2(c.x + 3.0, c.y), egui::pos2(c.x - 2.0, c.y + 4.5)]
        } else {
            vec![egui::pos2(c.x - 4.5, c.y - 2.0), egui::pos2(c.x, c.y + 3.0), egui::pos2(c.x + 4.5, c.y - 2.0)]
        };
        p.add(egui::Shape::line(arrow, Stroke::new(1.5, MUTED())));
    }
    let on_box = resp.interact_pointer_pos().is_some_and(|pos| pos.x < rect.left() + 30.0);
    let clicked = resp.clicked();
    resp.on_hover_text("The box ticks or unticks the whole group. A click on the rest of the line folds or unfolds it.");
    (clicked && on_box, clicked && !on_box)
}

fn choose_row(ui: &mut egui::Ui, f: &ChooseFile, on: bool) -> bool {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 26.0), egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        if resp.hovered() {
            p.rect_filled(rect, CornerRadius::same(6), HOVER());
        }
        let b = egui::Rect::from_center_size(egui::pos2(rect.left() + 14.0, rect.center().y), vec2(16.0, 16.0));
        if on {
            p.rect_filled(b, CornerRadius::same(4), FILL());
            let c = b.center();
            let tick = Stroke::new(2.0, ON_ACCENT());
            p.line_segment([egui::pos2(c.x - 4.0, c.y), egui::pos2(c.x - 1.0, c.y + 3.0)], tick);
            p.line_segment([egui::pos2(c.x - 1.0, c.y + 3.0), egui::pos2(c.x + 4.5, c.y - 3.5)], tick);
        } else {
            p.rect_stroke(b, CornerRadius::same(4), Stroke::new(1.5, TERT()), egui::StrokeKind::Inside);
        }
        let small = TextStyle::Small.resolve(ui.style());
        let body = TextStyle::Body.resolve(ui.style());
        let mut x = rect.left() + 32.0;
        if f.video {
            let n = types::ep_tag(f.season, f.number).or_else(|| f.number.map(|n| format!("E{n}"))).unwrap_or_else(|| "\u{2013}".into());
            p.text(egui::pos2(x, rect.center().y), egui::Align2::LEFT_CENTER, n, small.clone(), MUTED());
            x += if f.season.is_some() { 64.0 } else { 44.0 };
        }
        let size_w = 76.0;
        let clip = egui::Rect::from_min_max(egui::pos2(x, rect.top()), egui::pos2(rect.right() - size_w, rect.bottom()));
        p.with_clip_rect(clip).text(egui::pos2(x, rect.center().y), egui::Align2::LEFT_CENTER, &f.name, body, if on { TEXT() } else { MUTED() });
        p.text(egui::pos2(rect.right() - 6.0, rect.center().y), egui::Align2::RIGHT_CENTER, fmt_size(f.size), small, MUTED());
    }
    resp.on_hover_text(&f.name).clicked()
}

/// Main action button: solid accent when it can be used, a grey outline when it cannot.
/// The main button of a place: accent fill. It answers the pointer: on hover the fill moves a
/// step toward the text colour (150 ms), and while pressed it sinks a pixel.
fn primary(text: impl Into<String>, enabled: bool) -> Primary {
    Primary { text: text.into(), enabled, min: egui::Vec2::ZERO, big: false }
}

struct Primary {
    text: String,
    enabled: bool,
    min: egui::Vec2,
    big: bool,
}

impl Primary {
    fn min_size(mut self, min: egui::Vec2) -> Self {
        self.min = min;
        self
    }

    /// Larger semibold label, for the one action of an empty screen.
    fn big(mut self) -> Self {
        self.big = true;
        self
    }
}

/// `a` moved toward `b` by `t` (0 to 1).
fn mix_colour(a: Color32, b: Color32, t: f32) -> Color32 {
    let m = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgb(m(a.r(), b.r()), m(a.g(), b.g()), m(a.b(), b.b()))
}

impl egui::Widget for Primary {
    fn ui(self, ui: &mut egui::Ui) -> egui::Response {
        let label = |c: Color32| if self.big { semibold(self.text.clone(), 15.0).color(c) } else { RichText::new(self.text.clone()).color(c) };
        if !self.enabled {
            return ui.add(egui::Button::new(label(TERT())).fill(Color32::TRANSPARENT).stroke(Stroke::new(1.0, FAINT())).min_size(self.min));
        }
        // interaction is known from the last frame, so the fill can follow it
        let id = ui.next_auto_id();
        let last = ui.ctx().read_response(id);
        let hot = last.as_ref().is_some_and(|r| r.hovered() && ui.is_enabled());
        let down = last.as_ref().is_some_and(|r| r.is_pointer_button_down_on());
        let t = ui.ctx().animate_bool_with_time(id.with("hover"), hot, 0.15);
        let fill = if down { mix_colour(FILL(), theme::pal().well, 0.18) } else { mix_colour(FILL(), TEXT(), 0.14 * t) };
        let resp = ui.add(egui::Button::new(label(ON_ACCENT())).fill(fill).min_size(self.min));
        if resp.hovered() || down {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        resp
    }
}

thread_local! {
    /// Titles of the options sections that are folded (kept in the settings).
    static COLLAPSED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Foldable options section: a header with a chevron, then the content and a hairline.
fn section(ui: &mut egui::Ui, title: &str, add: impl FnOnce(&mut egui::Ui)) {
    section_with(ui, title, |_| {}, add);
}

/// Sections of the options panel and of the playlist panel, in display order.
const LEFT_SECTIONS: &[&str] = &[
    "Enhancement", "Colour", "Audio", "Subtitles", "Playback", "Watching", "Speed limits", "Search", "Uploading", "Downloads", "Networks", "History", "Appearance",
    "Keyboard shortcuts", "Windows", "About",
];
const RIGHT_SECTIONS: &[&str] = &["Add", "Torrents", "Up next"];

/// Section header with a chevron. A click folds or unfolds the section. Returns true when open.
fn section_header(ui: &mut egui::Ui, title: &str, extra: impl FnOnce(&mut egui::Ui)) -> bool {
    let mut open = COLLAPSED.with(|c| !c.borrow().iter().any(|t| t == title));
    let (rect, resp) = header_row(ui, title, open, if open { "Click to fold this section." } else { "Click to unfold this section." });
    if resp.clicked() {
        open = !open;
        COLLAPSED.with(|c| {
            let mut c = c.borrow_mut();
            c.retain(|t| t != title);
            if !open {
                c.push(title.to_string());
            }
        });
    }
    // counts and buttons at the right end, on top of the header
    // a child that does not move the parent's cursor back up into the header
    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(rect.shrink2(vec2(6.0, 0.0))).layout(Layout::right_to_left(Align::Center)));
    extra(&mut child);
    open
}

/// The clickable line of a foldable header: chevron and title in sentence case, a soft fill under
/// the pointer (fades in 150 ms, out 120 ms) and a darker one while pressed.
fn header_row(ui: &mut egui::Ui, title: &str, open: bool, tip: &str) -> (egui::Rect, egui::Response) {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 32.0), egui::Sense::click());
    let resp = resp.tip(tip);
    let hot = resp.hovered();
    let t = ui.ctx().animate_bool_with_time(resp.id.with("hover"), hot, if hot { 0.15 } else { 0.12 });
    let p = ui.painter();
    if resp.is_pointer_button_down_on() {
        p.rect_filled(rect, CornerRadius::same(8), CARD_HI());
    } else if t > 0.0 {
        p.rect_filled(rect, CornerRadius::same(8), HOVER().gamma_multiply(t));
    }
    let color = if hot { TEXT() } else if open { theme::pal().strong.gamma_multiply(0.92) } else { MUTED() };
    paint_icon(p, egui::pos2(rect.left() + 10.0, rect.center().y), if open { Icon::ChevronDown } else { Icon::ChevronRight }, if hot { TEXT() } else { TERT() });
    p.text(egui::pos2(rect.left() + 24.0, rect.center().y), egui::Align2::LEFT_CENTER, title, FontId::new(13.5, FontFamily::Name(SEMIBOLD.into())), color);
    (rect, resp)
}

/// Arrow of the small fold-outs inside a section: the same thin chevron, turning as it opens.
fn fold_chevron(ui: &mut egui::Ui, openness: f32, resp: &egui::Response) {
    let c = resp.rect.center();
    let color = ui.style().interact(resp).fg_stroke.color;
    let s = Stroke::new(1.5, color);
    let rot = egui::emath::Rot2::from_angle(openness * std::f32::consts::FRAC_PI_2);
    let at = |x: f32, y: f32| c + rot * vec2(x, y);
    ui.painter().line_segment([at(-2.0, -4.0), at(2.0, 0.0)], s);
    ui.painter().line_segment([at(2.0, 0.0), at(-2.0, 4.0)], s);
}

/// Combo box arrow: the same thin chevron as the headers, in place of egui's filled triangle.
fn combo_chevron(ui: &egui::Ui, rect: egui::Rect, visuals: &egui::style::WidgetVisuals, open: bool) {
    let c = rect.center();
    let s = Stroke::new(1.5, visuals.fg_stroke.color);
    let (a, b) = if open { (2.0, -2.0) } else { (-2.0, 2.0) };
    let p = ui.painter();
    p.line_segment([egui::pos2(c.x - 4.0, c.y + a), egui::pos2(c.x, c.y + b)], s);
    p.line_segment([egui::pos2(c.x, c.y + b), egui::pos2(c.x + 4.0, c.y + a)], s);
}

/// Same, with extra controls at the right end of the header.
fn section_with(ui: &mut egui::Ui, title: &str, extra: impl FnOnce(&mut egui::Ui), add: impl FnOnce(&mut egui::Ui)) {
    let mut extra = Some(extra);
    let was_open = COLLAPSED.with(|c| !c.borrow().iter().any(|t| t == title));
    let open = section_header(ui, title, |ui| {
        if was_open {
            if let Some(extra) = extra.take() {
                extra(ui);
            }
        }
    });
    if open {
        ui.scope(|ui| {
            ui.set_width(ui.available_width());
            add(ui);
        });
    }
    divider(ui);
}

/// "Expand all" and "Collapse all" for one panel's sections.
fn fold_all_button(ui: &mut egui::Ui, names: &[&str]) {
    let any_open = COLLAPSED.with(|c| names.iter().any(|n| !c.borrow().iter().any(|t| t == n)));
    let (text, tip) = if any_open { ("Fold all", "Folds every section of this panel.") } else { ("Open all", "Unfolds every section of this panel.") };
    if ui.add(egui::Button::new(RichText::new(text).small().color(MUTED())).fill(Color32::TRANSPARENT).min_size(vec2(0.0, 24.0))).tip(tip).clicked() {
        COLLAPSED.with(|c| {
            let mut c = c.borrow_mut();
            c.retain(|t| !names.contains(&t.as_str()));
            if any_open {
                c.extend(names.iter().map(|n| n.to_string()));
            }
        });
    }
}

/// One address in a well: what it is, the address in one line (cut with an ellipsis), and a Copy
/// button that says "Copied" for a moment.
fn link_card(ui: &mut egui::Ui, what: &str, link: &str, tip: &str) {
    let copied_at = ui.scope_id().with(("copied", link));
    egui::Frame::new().fill(WELL()).corner_radius(CornerRadius::same(8)).inner_margin(egui::Margin::symmetric(10, 7)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            let copy_w = 58.0;
            ui.vertical(|ui| {
                ui.set_width((ui.available_width() - copy_w).max(60.0));
                ui.label(RichText::new(what).small().color(MUTED()));
                ui.add(egui::Label::new(RichText::new(link).monospace().size(11.5).color(TEXT())).truncate()).on_hover_text(link);
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let now = ui.input(|i| i.time);
                let at: Option<f64> = ui.data(|d| d.get_temp(copied_at));
                let fresh = at.is_some_and(|t| now - t < 1.5);
                let text = if fresh { "Copied" } else { "Copy" };
                if ui.add(egui::Button::new(RichText::new(text).small()).min_size(vec2(52.0, 26.0))).tip(tip).clicked() {
                    ui.ctx().copy_text(link.to_string());
                    ui.data_mut(|d| d.insert_temp(copied_at, now));
                }
                if fresh {
                    ui.ctx().request_repaint_after(std::time::Duration::from_millis(300));
                }
            });
        });
    });
    ui.add_space(4.0);
}

/// A QR code for `text`, `side` points wide, dark modules on white (phone cameras need the contrast).
fn qr_code(ui: &mut egui::Ui, text: &str, side: f32) {
    let Ok(code) = qrcode::QrCode::new(text.as_bytes()) else { return };
    let n = code.width();
    let colors = code.to_colors();
    let quiet = 2;
    let cell = (side / (n + 2 * quiet) as f32).floor().max(1.0);
    let full = cell * (n + 2 * quiet) as f32;
    let (rect, _) = ui.allocate_exact_size(vec2(full, full), egui::Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same(6), Color32::WHITE);
    for (i, c) in colors.iter().enumerate() {
        if *c == qrcode::Color::Dark {
            let (x, y) = ((i % n + quiet) as f32, (i / n + quiet) as f32);
            p.rect_filled(egui::Rect::from_min_size(rect.min + vec2(x * cell, y * cell), vec2(cell, cell)), CornerRadius::ZERO, Color32::BLACK);
        }
    }
}

/// One choice out of several, as a grid of equal chips. Exactly one is lit.
/// `blocked` is one choice that cannot be used now, and why.
fn chips(ui: &mut egui::Ui, salt: &str, columns: usize, options: &[(&str, &str)], value: &mut String, blocked: Option<(&str, &str)>) {
    let gap = 6.0;
    let w = ((ui.available_width() - gap * (columns as f32 - 1.0)) / columns as f32).floor();
    let rows = options.len().div_ceil(columns);
    let (area, _) = ui.allocate_exact_size(vec2(ui.available_width(), rows as f32 * 28.0 + (rows as f32 - 1.0) * gap), egui::Sense::hover());
    for (i, (val, label)) in options.iter().enumerate() {
        let (col, row) = ((i % columns) as f32, (i / columns) as f32);
        let r = egui::Rect::from_min_size(egui::pos2(area.left() + col * (w + gap), area.top() + row * (28.0 + gap)), vec2(w, 28.0));
        let why = blocked.filter(|b| b.0 == *val).map(|b| b.1);
        let resp = ui.interact(r, ui.scope_id().with(("chip", salt, i)), egui::Sense::click()).tip(why.unwrap_or(preset_tip(val)));
        if resp.clicked() && why.is_none() {
            *value = val.to_string();
        }
        let on = value.as_str() == *val;
        let (fill, color) = if why.is_some() && !on {
            (WIDGET(), FAINT())
        } else if on {
            (FILL(), ON_ACCENT())
        } else if resp.hovered() {
            (WIDGET_HOVER(), TEXT())
        } else {
            (WIDGET(), MUTED())
        };
        ui.painter().rect_filled(r, CornerRadius::same(7), fill);
        let font = if on { FontId::new(12.5, FontFamily::Name(SEMIBOLD.into())) } else { FontId::new(12.5, FontFamily::Proportional) };
        ui.painter().text(r.center(), egui::Align2::CENTER_CENTER, *label, font, color);
    }
}

fn divider(ui: &mut egui::Ui) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), egui::Sense::hover());
    ui.painter().rect_filled(rect, CornerRadius::ZERO, BORDER());
}

const LABEL_W: f32 = 112.0;

fn label_cell(ui: &mut egui::Ui, label: &str) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(LABEL_W, 26.0), egui::Sense::hover());
    let color = if ui.is_enabled() { TEXT() } else { TERT() };
    ui.painter().text(rect.left_center(), egui::Align2::LEFT_CENTER, label, TextStyle::Body.resolve(ui.style()), color);
    resp
}

/// Label, thin track with a round handle, plain right-aligned value.
#[allow(clippy::too_many_arguments)]
fn slider_row<N: egui::emath::Numeric>(
    ui: &mut egui::Ui,
    label: &str,
    hint: &str,
    value: &mut N,
    default: N,
    range: std::ops::RangeInclusive<N>,
    step: f64,
    decimals: usize,
    suffix: &str,
) {
    let (lo, hi) = (range.start().to_f64(), range.end().to_f64());
    let enabled = ui.is_enabled();
    let (rect, row) = ui.allocate_exact_size(vec2(ui.available_width(), 26.0), egui::Sense::hover());
    if !hint.is_empty() {
        row.tip(hint);
    }
    let cy = rect.center().y;
    let track = egui::Rect::from_min_max(egui::pos2(rect.left() + LABEL_W, cy - 1.5), egui::pos2(rect.right() - 52.0, cy + 1.5));
    let sense = if enabled { egui::Sense::click_and_drag() } else { egui::Sense::hover() };
    let resp = ui.interact(track.expand2(vec2(7.0, 11.0)), ui.scope_id().with(("slider", label)), sense);
    let mut v = value.to_f64();
    if enabled && resp.double_clicked() {
        v = default.to_f64();
        *value = default;
    } else if enabled && (resp.dragged() || resp.clicked()) {
        if let Some(p) = resp.interact_pointer_pos() {
            let t = ((p.x - track.left()) / track.width()).clamp(0.0, 1.0) as f64;
            v = (((lo + t * (hi - lo)) / step).round() * step).clamp(lo, hi);
            *value = N::from_f64(v);
        }
    }
    let p = ui.painter();
    let fade = if enabled { 1.0 } else { 0.4 };
    p.text(rect.left_center(), egui::Align2::LEFT_CENTER, label, TextStyle::Body.resolve(ui.style()), if enabled { TEXT() } else { TERT() });
    p.rect_filled(track, CornerRadius::same(2), WIDGET_HOVER());
    let t = (((v - lo) / (hi - lo)) as f32).clamp(0.0, 1.0);
    let x = track.left() + track.width() * t;
    // a range around zero fills from the zero mark, so 0 shows no fill
    let from = if lo < 0.0 && hi > 0.0 {
        let zero = track.left() + track.width() * ((0.0 - lo) / (hi - lo)) as f32;
        p.rect_filled(egui::Rect::from_center_size(egui::pos2(zero, cy), vec2(1.5, 9.0)), CornerRadius::ZERO, FAINT());
        zero
    } else {
        track.left()
    };
    p.rect_filled(
        egui::Rect::from_min_max(egui::pos2(from.min(x), track.min.y), egui::pos2(from.max(x), track.max.y)),
        CornerRadius::same(2),
        ACCENT().gamma_multiply(fade),
    );
    let hot = enabled && (resp.hovered() || resp.dragged());
    p.circle_filled(egui::pos2(x, cy), if hot { 6.5 } else { 5.5 }, theme::pal().knob.gamma_multiply(if enabled { 1.0 } else { 0.45 }));
    p.text(
        rect.right_center(),
        egui::Align2::RIGHT_CENTER,
        format!("{v:.decimals$}{suffix}"),
        TextStyle::Small.resolve(ui.style()),
        if enabled { MUTED() } else { TERT() },
    );
}

/// Label on the left, painted switch on the right; the whole row toggles.
fn toggle_row(ui: &mut egui::Ui, on: &mut bool, label: &str, hint: &str) {
    let enabled = ui.is_enabled();
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 26.0), egui::Sense::click());
    if resp.clicked() {
        *on = !*on;
    }
    let t = ui.ctx().animate_bool_with_time(ui.scope_id().with(("switch", label)), *on, 0.12);
    let p = ui.painter();
    p.text(rect.left_center(), egui::Align2::LEFT_CENTER, label, TextStyle::Body.resolve(ui.style()), if enabled { TEXT() } else { TERT() });
    let sw = egui::Rect::from_min_size(egui::pos2(rect.right() - 34.0, rect.center().y - 9.0), vec2(34.0, 18.0));
    let off = if resp.hovered() { theme::pal().switch_off_hover } else { theme::pal().switch_off };
    let mix = |a: u8, b: u8| egui::lerp(a as f32..=b as f32, t) as u8;
    let fill = Color32::from_rgb(mix(off.r(), FILL().r()), mix(off.g(), FILL().g()), mix(off.b(), FILL().b()));
    p.rect_filled(sw, CornerRadius::same(9), fill.gamma_multiply(if enabled { 1.0 } else { 0.4 }));
    p.circle_filled(egui::pos2(egui::lerp(sw.left() + 9.0..=sw.right() - 9.0, t), sw.center().y), 6.5, Color32::WHITE);
    if !hint.is_empty() {
        resp.tip(hint);
    }
}

fn combo_row(ui: &mut egui::Ui, label: &str, hint: &str, value: &mut String, options: &[&str]) {
    ui.horizontal(|ui| {
        label_cell(ui, label).tip(hint);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            egui::ComboBox::from_id_salt(label).icon(combo_chevron)
                .selected_text(value.as_str())
                .width(ui.available_width().min(170.0))
                .show_ui(ui, |ui| {
                    for o in options {
                        ui.selectable_value(value, o.to_string(), *o);
                    }
                })
                .response
                .tip(hint);
        });
    });
}

/// Like `combo_row`, with a readable name per value: (value, name shown).
fn combo_named(ui: &mut egui::Ui, label: &str, hint: &str, value: &mut String, options: &[(&str, &str)]) {
    let shown = options.iter().find(|o| o.0 == value.as_str()).map(|o| o.1).unwrap_or(value.as_str()).to_string();
    ui.horizontal(|ui| {
        label_cell(ui, label).tip(hint);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            egui::ComboBox::from_id_salt(label).icon(combo_chevron)
                .selected_text(shown)
                .width(ui.available_width().min(170.0))
                .show_ui(ui, |ui| {
                    for o in options {
                        ui.selectable_value(value, o.0.to_string(), o.1);
                    }
                })
                .response
                .tip(hint);
        });
    });
}

fn text_row(ui: &mut egui::Ui, label: &str, hint: &str, value: &mut String) {
    ui.horizontal(|ui| {
        label_cell(ui, label).tip(hint);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.add(egui::TextEdit::singleline(value).desired_width(ui.available_width().min(170.0))).tip(hint);
        });
    });
}

/// The track chosen by hand that is reused for following videos, with a reset link. Returns true on reset.
fn pick_row(ui: &mut egui::Ui, kind: &str, p: &types::TrackPick) -> bool {
    let mut reset = false;
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            reset = ui
                .add(Link("Reset to English"))
                .tip(format!("Forgets the {kind} track chosen by hand. English is used again."))
                .clicked();
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                let lang = if p.lang.is_empty() { format!("track {}", p.ordinal + 1) } else { p.lang.clone() };
                let text = if p.title.is_empty() { format!("Your choice: {lang}") } else { format!("Your choice: {lang}, {}", p.title) };
                ui.add(egui::Label::new(muted(text)).truncate())
                    .tip(format!("You switched the {kind} track in a video. The same track is used for the following videos."));
            });
        });
    });
    reset
}

fn preset_tip(preset: &str) -> &'static str {
    match preset {
        "auto" => "Picks the preset from the video height when an episode starts. Detail up to 576p, Balanced up to 900p, Fast above.",
        "off" => "No enhancement shader. The scaler and the filters below still apply.",
        "fast" => "Cleans and sharpens drawn lines with the lowest GPU load of this group. Use on battery or for 1080p video. (Anime4K, small networks)",
        "balanced" => "Cleans and sharpens drawn lines and upscales 2x. Use for 720p video. (Anime4K, medium networks)",
        "quality" => "Sharper lines than Balanced, with more GPU load. (Anime4K, large networks)",
        "ultra" => "Sharpest lines of this group, with the most GPU load. Turn on the FPS counter and check that dropped frames stay at 0. (Anime4K, largest networks)",
        "soft" => "Clean, dark lines with less sharpening. Painted backgrounds lose texture. (Anime4K, soft restore, medium networks)",
        "denoise" => "Upscales 2x and removes noise in one step. Use for noisy or blocky video. Fine texture is lost. (Anime4K, denoise upscale)",
        "detail" => "Keeps painted backgrounds, fine texture and grain. Lines get slightly sharper. Removes no noise. Use for 480p video. (FSRCNNX 2x, 16 layers, and adaptive sharpen)",
        "rtx" => "NVIDIA RTX Video Super Resolution, the video upscaler in the NVIDIA driver. DLSS is for games and cannot run on video. Needs an NVIDIA RTX GPU and the switch RTX Video Enhancement, Super Resolution in the NVIDIA app. With that switch off the picture equals plain scaling.",
        "fsr" => "Upscales up to 2x and sharpens. Keeps background texture. Runs on any GPU. 0 dropped frames in a 12 s test at 480p on an RTX 3050 Ti. (AMD FSR 1 as a shader)",
        "nis" => "Upscales and sharpens. Keeps background texture. Runs on any GPU. 0 dropped frames in a 12 s test at 480p on an RTX 3050 Ti. (NVIDIA Image Scaling as a shader)",
        _ => "",
    }
}

impl App {
    fn send(&self, c: Cmd) {
        self.backend.send(c);
    }

    /// Picture-in-picture: a small window without a frame, with only the video, above other
    /// windows. The second call brings the window back as it was.
    fn toggle_mini(&mut self, ctx: &egui::Context) {
        if self.fullscreen {
            self.backend.send(Cmd::Note("Leave fullscreen first. Then Ctrl+M opens picture-in-picture.".to_string()));
            return;
        }
        let vp = ctx.input(|i| i.viewport().clone());
        let send = |c| ctx.send_viewport_cmd(c);
        match self.mini.take() {
            None => {
                self.mini = Some(Mini {
                    app: self.video.as_ref().map(|vw| vw.app_rect()),
                    size: vp.inner_rect.map(|r| r.size()),
                    pos: vp.outer_rect.map(|r| r.min),
                    maximized: vp.maximized.unwrap_or(false),
                    on_top: self.on_top,
                });
                send(egui::ViewportCommand::Maximized(false));
                send(egui::ViewportCommand::Decorations(false));
                send(egui::ViewportCommand::MinInnerSize(vec2(240.0, 135.0 + PIP_STRIP)));
                let (w, h) = self.settings.mini_size;
                let size = vec2(w.clamp(240.0, 1600.0), h.clamp(135.0 + PIP_STRIP, 900.0));
                send(egui::ViewportCommand::InnerSize(size));
                // the first time: the corner of the screen the window is on (only known for the main screen)
                let on_main = |m: egui::Vec2| vp.outer_rect.is_some_and(|r| r.min.x >= -16.0 && r.min.y >= -16.0 && r.min.x < m.x && r.min.y < m.y);
                match (self.settings.mini_pos, vp.monitor_size) {
                    (Some((x, y)), _) => send(egui::ViewportCommand::OuterPosition(egui::pos2(x, y))),
                    (None, Some(m)) if on_main(m) => send(egui::ViewportCommand::OuterPosition(pip_corner(m, size))),
                    _ => {}
                }
                send(egui::ViewportCommand::WindowLevel(egui::WindowLevel::AlwaysOnTop));
                self.backend.send(Cmd::Pip(true));
                self.backend.send(Cmd::Note("Picture-in-picture. Ctrl+M brings the window back.".to_string()));
            }
            Some(m) => {
                if let Some(r) = vp.inner_rect {
                    self.settings.mini_size = (r.width(), r.height());
                }
                if let Some(r) = vp.outer_rect {
                    self.settings.mini_pos = Some((r.min.x, r.min.y));
                }
                self.backend.send(Cmd::Pip(false));
                send(egui::ViewportCommand::Decorations(true));
                send(egui::ViewportCommand::MinInnerSize(vec2(900.0, 560.0)));
                if let Some(size) = m.size {
                    send(egui::ViewportCommand::InnerSize(size));
                }
                if let Some(pos) = m.pos {
                    send(egui::ViewportCommand::OuterPosition(pos));
                }
                if m.maximized {
                    send(egui::ViewportCommand::Maximized(true));
                }
                self.on_top = m.on_top;
                send(egui::ViewportCommand::WindowLevel(if m.on_top { egui::WindowLevel::AlwaysOnTop } else { egui::WindowLevel::Normal }));
            }
        }
    }

    /// The strip above the picture in picture-in-picture: a drag moves the window, a drag on
    /// either end or the mouse wheel sizes it, a double-click or the button brings the full
    /// window back.
    fn pip_strip(&mut self, ui: &mut egui::Ui, v: &View) {
        let bar = ui.max_rect();
        let ctx = ui.ctx().clone();
        let body = ui.interact(bar, egui::Id::unique("pip_move"), egui::Sense::click_and_drag());
        if body.drag_started() {
            ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
        }
        if body.double_clicked() {
            self.pip_click = true;
        }
        // the window has no frame (Windows sizes only framed windows): the app sizes it itself
        let grip = 26.0;
        let ppp = ctx.pixels_per_point();
        let strip = (PIP_STRIP * ppp).round() as i32;
        let max_w = ctx.input(|i| i.viewport().monitor_size).map(|m| (m.x * ppp) as i32).unwrap_or(3840);
        for (left, rect, cursor) in [
            (true, egui::Rect::from_min_max(bar.min, egui::pos2(bar.left() + grip, bar.bottom())), egui::CursorIcon::ResizeNwSe),
            (false, egui::Rect::from_min_max(egui::pos2(bar.right() - grip, bar.top()), bar.max), egui::CursorIcon::ResizeNeSw),
        ] {
            let r = ui.interact(rect, egui::Id::unique(if left { "pip_nw" } else { "pip_ne" }), egui::Sense::drag()).on_hover_cursor(cursor);
            if r.drag_started() {
                if let Some(vw) = &self.video {
                    self.pip_drag = Some((left, video::cursor(), vw.app_rect().0));
                }
            }
            if r.dragged() {
                if let (Some((l, c0, start)), Some(vw)) = (self.pip_drag, &self.video) {
                    if l == left {
                        let dx = video::cursor()[0] - c0[0];
                        let want = pip_resize(start, dx, left, strip, (240.0 * ppp) as i32, max_w);
                        if vw.app_rect().0 != want {
                            vw.set_app_rect(want);
                        }
                        ctx.request_repaint();
                    }
                }
            }
            if r.drag_stopped() {
                self.pip_drag = None;
            }
            // a corner mark: two short diagonal lines
            let c = rect.center();
            let col = if r.hovered() || r.dragged() { TEXT() } else { TERT() };
            let d = if left { -1.0 } else { 1.0 };
            for k in [3.0, 6.0] {
                ui.painter().line_segment([egui::pos2(c.x + d * (k - 4.0), c.y - 4.0), egui::pos2(c.x + d * 4.0, c.y + 4.0 - k)], Stroke::new(1.2, col));
            }
            r.on_hover_text("Drag to make the window bigger or smaller.");
        }
        // the mouse wheel over the strip sizes the window too
        let wheel = if body.hovered() { ctx.input(|i| i.smooth_scroll_delta.y) } else { 0.0 };
        if wheel != 0.0 && self.pip_drag.is_none() {
            if let Some(vw) = &self.video {
                let start = vw.app_rect().0;
                let dx = (start[2] as f32 * wheel / 400.0).round() as i32;
                vw.set_app_rect(pip_resize(start, dx, false, strip, (240.0 * ppp) as i32, max_w));
            }
        }
        let back = egui::Rect::from_min_max(egui::pos2(bar.right() - grip - 26.0, bar.top()), egui::pos2(bar.right() - grip, bar.bottom()));
        if ui.put(back, |ui: &mut egui::Ui| icon_button(ui, Icon::Pip, back.size(), true, true)).tip("Brings the full window back. Key: Ctrl+M.").clicked() {
            self.pip_click = true;
        }
        let name = v.playing.and_then(|id| v.episodes.iter().find(|e| e.id == id)).map(|e| match types::ep_tag(e.season, e.number) {
            Some(tag) => format!("{tag}  \u{00B7}  {}", e.name),
            None => e.name.clone(),
        });
        let text = egui::Rect::from_min_max(egui::pos2(bar.left() + grip + 4.0, bar.top()), egui::pos2(back.left() - 4.0, bar.bottom()));
        ui.scope_builder(egui::UiBuilder::new().max_rect(text).layout(Layout::left_to_right(Align::Center)), |ui| {
            ui.add(egui::Label::new(RichText::new(name.unwrap_or_else(|| APP_NAME.to_string())).small().color(MUTED())).truncate().selectable(false));
        });
    }

    fn toggle_on_top(&mut self, ctx: &egui::Context) {
        self.on_top = !self.on_top;
        let level = if self.on_top { egui::WindowLevel::AlwaysOnTop } else { egui::WindowLevel::Normal };
        ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(level));
        self.backend.send(Cmd::Note(if self.on_top { "Always on top: on" } else { "Always on top: off" }.to_string()));
    }

    /// The playlist ended and an action is set: 30 s to cancel it.
    fn countdown_card(&mut self, ui: &mut egui::Ui) {
        let Some((at, action)) = self.countdown.clone() else { return };
        let left = at.saturating_duration_since(std::time::Instant::now());
        let what = "The app closes";
        let mut cancel = ui.input(|i| i.key_pressed(egui::Key::Escape));
        ui.vertical_centered(|ui| {
            ui.add_space((ui.available_height() - 120.0).max(0.0) / 2.0);
            ui.label(RichText::new("The playlist has ended").size(18.0).color(TEXT()));
            ui.add_space(6.0);
            ui.label(muted(format!("{what} in {} s.", left.as_secs() + 1)));
            ui.add_space(14.0);
            if ui.add(primary("Cancel", true)).tip("Stops the countdown. Nothing happens. Key: Esc.").clicked() {
                cancel = true;
            }
        });
        ui.ctx().request_repaint_after(Duration::from_millis(250));
        if cancel {
            self.countdown = None;
        } else if left.is_zero() {
            self.countdown = None;
            run_after_queue(ui.ctx(), &action);
        }
    }

    /// "Go to time": a small field. Enter goes there, Esc closes it.
    fn jump_field(&mut self, ui: &mut egui::Ui, v: &View) {
        let Some(text) = self.jump.as_mut() else { return };
        ui.label(RichText::new("Go to time").color(TEXT()));
        let id = egui::Id::unique("jump_input");
        let r = ui.add(egui::TextEdit::singleline(text).id(id).hint_text("mm:ss or h:mm:ss").desired_width(120.0));
        if !r.has_focus() && !r.lost_focus() {
            r.request_focus();
        }
        let target = types::parse_clock(text);
        let (enter, esc) = ui.input(|i| (i.key_pressed(egui::Key::Enter), i.key_pressed(egui::Key::Escape)));
        let mut close = esc || (r.lost_focus() && !enter);
        if enter {
            match target.filter(|t| v.duration <= 0.0 || *t < v.duration) {
                Some(t) => {
                    self.backend.send(Cmd::Seek(t));
                    close = true;
                }
                None => r.request_focus(),
            }
        }
        if !text.trim().is_empty() && target.is_none() {
            ui.label(RichText::new("not a time").small().color(RED()));
        } else if v.duration > 0.0 {
            ui.label(muted(format!("of {}", types::fmt_clock(v.duration))));
        }
        if close {
            self.jump = None;
        }
    }

    fn header(&mut self, ui: &mut egui::Ui, v: &View) {
        let bar = ui.max_rect();
        // the room between the app name and the figures on the right: the centre text stays inside it
        let mut mid = bar;
        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            if icon_button(ui, Icon::Sliders, vec2(30.0, 30.0), self.settings.left_open, true)
                .tip("Shows or hides the options panel. Key: F5.")
                .clicked()
            {
                self.settings.left_open = !self.settings.left_open;
            }
            mid.min.x = ui.label(semibold(APP_NAME, 13.5)).tip(format!("Torrent Queue Player {}, built {}.", env!("CARGO_PKG_VERSION"), env!("TQP_BUILD_TIME"))).rect.right() + 16.0;
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                if icon_button(ui, Icon::List, vec2(30.0, 30.0), self.settings.right_open, true)
                    .tip("Shows or hides the playlist panel. Key: F6.")
                    .clicked()
                {
                    self.settings.right_open = !self.settings.right_open;
                }
                if icon_button(ui, Icon::Pip, vec2(30.0, 30.0), false, true)
                    .tip("Picture-in-picture: a small video window above other windows. Key: Ctrl+M.")
                    .clicked()
                {
                    self.pip_click = true;
                }
                ui.add_space(6.0);
                let stat = |ui: &mut egui::Ui, icon: Icon, text: String, color: Color32| {
                    ui.label(RichText::new(text).small().color(color));
                    let (r, _) = ui.allocate_exact_size(vec2(12.0, 16.0), egui::Sense::hover());
                    paint_icon(ui.painter(), r.center(), icon, color);
                    ui.add_space(8.0);
                };
                let up = if v.uploaded > 0 { format!("{} ({})", fmt_speed(v.up_bps), fmt_size(v.uploaded)) } else { fmt_speed(v.up_bps) };
                stat(ui, Icon::Up, up, TERT());
                stat(ui, Icon::Down, fmt_speed(v.down_bps), if v.down_bps > 1.0 { GREEN() } else { TERT() });
                if !v.limit_set.is_empty() {
                    ui.label(RichText::new(v.limit_set.as_str()).small().color(TERT())).tip("Speed limits follow the time of day. Change them in Options, More settings, Speed limits.");
                    ui.add_space(8.0);
                }
                if let Some(free) = v.free {
                    let gb = free as f64 / 1e9;
                    ui.label(RichText::new(format!("{gb:.1} GB free")).small().color(if gb < 5.0 { RED() } else { TERT() }));
                }
                if v.disk_used > 0 && bar.width() >= 1000.0 {
                    ui.label(RichText::new(format!("{} used  \u{00B7}", fmt_size(v.disk_used))).small().color(TERT()))
                        .tip("Disk space that all torrents take now. Parts of files that are not downloaded do not count.");
                }
                mid.max.x = ui.min_rect().left() - 16.0;
            });
        });
        // centred in the window while that fits, else centred in the room that is left
        let centre = |want: f32| {
            let w = want.min(mid.width()).max(0.0);
            let x = (bar.center().x - w / 2.0).clamp(mid.min.x, (mid.max.x - w).max(mid.min.x));
            egui::Rect::from_min_size(egui::pos2(x, bar.center().y - 10.0), vec2(w, 20.0))
        };
        let hint = take_hint();
        if self.jump.is_some() {
            let rect = egui::Rect::from_center_size(bar.center(), vec2(300.0, 28.0));
            ui.scope_builder(egui::UiBuilder::new().max_rect(rect).layout(Layout::left_to_right(Align::Center)), |ui| self.jump_field(ui, v));
        } else if !hint.is_empty() {
            let rect = centre((bar.width() - 640.0).max(160.0));
            ui.scope_builder(egui::UiBuilder::new().max_rect(rect).layout(Layout::top_down(Align::Center)), |ui| {
                ui.add(egui::Label::new(RichText::new(hint).color(HELP())).truncate());
            });
        } else if let Some(e) = v.playing.and_then(|id| v.episodes.iter().find(|e| e.id == id)) {
            let status = if !v.started {
                format!("Starting {:.0}%", v.playing_progress * 100.0)
            } else if v.buffering {
                format!("Buffering {:.0}%", v.buffer_percent)
            } else if v.paused {
                "Paused".to_string()
            } else if e.state == EpState::Streaming {
                format!("Streaming {:.0}%", v.playing_progress * 100.0)
            } else {
                String::new()
            };
            let name = match (types::ep_tag(e.season, e.number), e.number) {
                (Some(tag), _) => format!("{tag}  \u{00B7}  {}", e.name),
                (None, Some(n)) => format!("Episode {n}  \u{00B7}  {}", e.name),
                _ => e.name.clone(),
            };
            let mut job = egui::text::LayoutJob::default();
            let fmt = |color: Color32| egui::TextFormat { font_id: FontId::new(13.5, FontFamily::Proportional), color, ..Default::default() };
            if !status.is_empty() {
                // accent only for the active state; "Paused" is neutral
                job.append(&format!("{status}   "), 0.0, fmt(if status == "Paused" { MUTED() } else { ACCENT() }));
            }
            job.append(&name, 0.0, fmt(TEXT()));
            if !v.play_estimate.is_empty() {
                job.append(&format!("   {}", v.play_estimate), 0.0, fmt(MUTED()));
            }
            if !v.sleep_note.is_empty() {
                job.append(&format!("   {}", v.sleep_note), 0.0, fmt(MUTED()));
            }
            let rect = centre((bar.width() - 640.0).max(160.0));
            ui.scope_builder(egui::UiBuilder::new().max_rect(rect).layout(Layout::top_down(Align::Center)), |ui| {
                ui.add(egui::Label::new(job).truncate());
            });
        }
        ui.painter().hline(bar.x_range(), bar.bottom(), Stroke::new(1.0, BORDER()));
    }

    /// One line under the header: a newer version, the progress of an update, or its result.
    fn update_bar(&mut self, ui: &mut egui::Ui, v: &View) {
        let u = &v.update;
        egui::Frame::new().fill(CARD_HI()).corner_radius(CornerRadius::same(10)).inner_margin(Margin::symmetric(12, 6)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let text;
                    if !u.busy.is_empty() {
                        text = format!("Update to version {}: {}", u.available, u.busy);
                    } else if !u.error.is_empty() {
                        text = u.error.clone();
                        if ui.button("Close").clicked() {
                            self.send(Cmd::UpdateLater);
                        }
                        if ui.button("Releases page").tip(format!("Opens {} in the browser.", update::RELEASES_PAGE)).clicked() {
                            open_in_browser(update::RELEASES_PAGE);
                        }
                    } else if !u.available.is_empty() && !u.later {
                        text = format!("Version {} is available.", u.available);
                        if ui.button("Later").tip("Hides this note until the app starts again.").clicked() {
                            self.send(Cmd::UpdateLater);
                        }
                        if u.installable {
                            if ui.add(primary("Update", true)).tip("Downloads the new version from GitHub, checks it against its SHA-256 and installs it. Playback stops and the app starts again. Settings and downloads stay as they are.").clicked() {
                                self.send(Cmd::UpdateInstall);
                            }
                        } else if ui.button("Releases page").tip(format!("This release cannot be installed from inside the app. Opens {} in the browser.", update::RELEASES_PAGE)).clicked() {
                            open_in_browser(update::RELEASES_PAGE);
                        }
                    } else {
                        text = format!("Updated to version {}.", env!("CARGO_PKG_VERSION"));
                        if ui.button("Close").clicked() {
                            self.updated_note = false;
                        }
                        if ui.button("Changes").tip("Opens CHANGELOG.txt from the app folder.").clicked() && !test_bg() {
                            if let Some(dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(|p| p.to_path_buf())) {
                                let _ = std::process::Command::new("notepad.exe").arg(dir.join("CHANGELOG.txt")).spawn();
                            }
                        }
                    }
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        ui.add(egui::Label::new(RichText::new(text).color(TEXT())).truncate());
                    });
                });
            });
        });
    }

    fn banners(&self, ui: &mut egui::Ui, v: &View) {
        let mut lines: Vec<&str> = Vec::new();
        if !v.mpv_found {
            lines.push("mpv.exe was not found. Put mpv.exe in the mpv folder next to the app, then start the app again.");
        }
        if !v.shaders_found {
            lines.push("The shader files were not found in the shaders folder next to the app. Enhancement presets have no effect until they are there.");
        }
        if !v.message.is_empty() {
            lines.push(v.message.as_str());
        }
        if !v.guard.is_empty() {
            lines.push(v.guard.as_str());
        }
        if lines.is_empty() {
            return;
        }
        egui::Frame::new()
            .fill(theme::pal().err_bg)
            .stroke(Stroke::new(1.0, theme::pal().err_line))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(Margin::symmetric(12, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                for l in lines {
                    ui.label(RichText::new(l).color(theme::pal().err_text));
                }
            });
    }

    fn center_column(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
        ui.vertical_centered(|ui| {
            ui.add_space((ui.available_height() * 0.5 - 130.0).max(12.0));
            ui.spacing_mut().item_spacing.y = 8.0;
            let w = 460.0f32.min(ui.available_width() - 32.0).max(200.0);
            ui.allocate_ui_with_layout(vec2(w, 0.0), Layout::top_down(Align::Center), add);
        });
    }

    /// Centre of the window while nothing plays.
    fn idle_card(&mut self, ui: &mut egui::Ui, v: &View) {
        let next = v.episodes.iter().find(|e| {
            matches!(e.state, EpState::Ready | EpState::Downloading | EpState::Queued | EpState::Waiting | EpState::Paused)
        });
        let can = next.is_some() && v.mpv_found;
        let mut play = false;
        let mut paste = false;
        let mut open_file = false;
        Self::center_column(ui, |ui| {
            let (r, _) = ui.allocate_exact_size(vec2(72.0, 72.0), egui::Sense::hover());
            let tint = if can { ACCENT() } else { TERT() };
            ui.painter().circle_stroke(r.center(), 34.0, Stroke::new(1.5, tint));
            let c = r.center();
            ui.painter().add(egui::Shape::convex_polygon(
                vec![egui::pos2(c.x - 8.0, c.y - 13.0), egui::pos2(c.x - 8.0, c.y + 13.0), egui::pos2(c.x + 14.0, c.y)],
                tint,
                Stroke::NONE,
            ));
            ui.add_space(8.0);
            match next {
                Some(e) => {
                    card_title(ui, "Up next");
                    let title = match (types::ep_tag(e.season, e.number), e.number) {
                        (Some(tag), _) => tag,
                        (None, Some(n)) => format!("Episode {n}"),
                        _ => "Next episode".to_string(),
                    };
                    ui.label(semibold(title, 20.0));
                    ui.add(egui::Label::new(RichText::new(e.name.as_str()).color(MUTED())).truncate());
                    let mut info = match e.state {
                        EpState::Ready => "Downloaded".to_string(),
                        EpState::Downloading => format!("{:.0}% downloaded. Plays while the rest downloads.", e.progress * 100.0),
                        _ => "Plays while it downloads.".to_string(),
                    };
                    if e.resume > 0.0 {
                        info += &format!("  \u{00B7}  resumes at {}", fmt_time(e.resume));
                    }
                    ui.label(muted(info));
                    ui.add_space(8.0);
                    play = ui.add_enabled(can, primary("Play", can).big().min_size(vec2(200.0, 40.0))).clicked();
                }
                None => {
                    ui.label(semibold("Nothing in the playlist yet", 20.0));
                    ui.label(muted("Copy a magnet link, then press the button. One episode plays and the next ones download."));
                    ui.add_space(8.0);
                    paste = ui.add(primary("Paste from clipboard", true).big().min_size(vec2(200.0, 40.0))).clicked();
                    ui.add_space(6.0);
                    open_file = ui.add(Link("Open a video file\u{2026}")).tip("Plays videos that are already on this computer. They are never deleted. Key: F3.").clicked();
                    ui.label(muted("Or drop video files or .torrent files on the window."));
                }
            }
        });
        if play {
            self.send(Cmd::Play(None));
        }
        if paste {
            self.settings.right_open = true;
            self.paste_request = true;
        }
        if open_file {
            self.open_dialog(false);
        }
    }

    /// Centre of the window between pressing Play and the first frame.
    fn buffering_card(&mut self, ui: &mut egui::Ui, v: &View, id: EpId) {
        let ep = v.episodes.iter().find(|e| e.id == id);
        let mut stop = false;
        Self::center_column(ui, |ui| {
            ui.add(egui::Spinner::new().size(36.0).color(ACCENT()));
            ui.add_space(8.0);
            card_title(ui, "Starting stream");
            ui.label(semibold("Buffering", 20.0));
            if let Some(e) = ep {
                ui.add(egui::Label::new(RichText::new(e.name.as_str()).color(MUTED())).truncate());
                ui.add_space(4.0);
                let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width().min(320.0), 3.0), egui::Sense::hover());
                ui.painter().rect_filled(rect, CornerRadius::same(2), WIDGET_HOVER());
                let mut fill = rect;
                fill.set_width((rect.width() * e.progress.clamp(0.0, 1.0)).max(3.0));
                ui.painter().rect_filled(fill, CornerRadius::same(2), ACCENT());
                let mut info = format!(
                    "{} of {} ({:.0}%)  \u{00B7}  {} peers  \u{00B7}  {}",
                    fmt_size(e.downloaded),
                    fmt_size(e.size),
                    if e.progress < 1.0 { (e.progress * 100.0).floor().min(99.0) } else { 100.0 },
                    v.peers,
                    fmt_speed(v.down_bps)
                );
                if v.down_bps > 1.0 && e.size > e.downloaded {
                    info += &format!("  \u{00B7}  full file in {}", fmt_eta((e.size - e.downloaded) as f64 / v.down_bps));
                }
                ui.label(muted(info));
                if e.progress >= 0.97 && e.progress < 1.0 {
                    ui.label(muted("A small part of this episode is missing. It is shared with the episode before it and downloads again when a peer that has it connects."));
                } else {
                    ui.label(muted("Playback starts when the first part arrives."));
                }
            }
            ui.add_space(8.0);
            stop = ui.add(egui::Button::new("Cancel").min_size(vec2(120.0, 32.0))).clicked();
        });
        if stop {
            self.send(Cmd::Stop);
        }
    }

    /// Centre of the window while the files of a torrent are chosen
    /// (the video is hidden meanwhile: egui cannot draw over it).
    fn choose_dialog(&mut self, ui: &mut egui::Ui, v: &View, c: &ChooseView) {
        let st = self.choose.entry(c.id).or_default();
        if !st.init && c.ready {
            st.init = true;
            st.checked = c.files.iter().filter(|f| f.checked).map(|f| f.file_id).collect();
            let pairs = c.files.iter().filter(|f| f.video && !f.special).filter_map(|f| f.number.map(|n| (f.season.unwrap_or(0), n)));
            (st.from_s, st.from) = pairs.clone().min().unwrap_or((0, 1));
            (st.to_s, st.to) = pairs.max().unwrap_or((0, 1));
        }
        let outer = ui.max_rect();
        // never wider than the space between the panels: a dialog that sticks out loses its buttons
        let size = vec2((outer.width() - 32.0).min(680.0).max(240.0f32.min(outer.width() - 8.0)), (outer.height() - 32.0).clamp(200.0, 660.0));
        let frame = egui::Rect::from_center_size(outer.center(), size);
        ui.painter().rect_filled(frame, CornerRadius::same(12), CARD());
        ui.painter().rect_stroke(frame, CornerRadius::same(12), Stroke::new(1.0, BORDER()), egui::StrokeKind::Inside);
        let mut done: Option<Cmd> = None;
        let builder = egui::UiBuilder::new().max_rect(frame.shrink(16.0)).layout(Layout::top_down(Align::LEFT));
        ui.scope_builder(builder, |ui| {
            ui.spacing_mut().item_spacing.y = 8.0;
            let waiting = v.choosing.len() - 1;
            let title = if c.fresh { "Add torrent" } else { "Choose files" };
            card_title(ui, &if waiting > 0 { format!("{title}  \u{00B7}  {waiting} more waiting") } else { title.to_string() });
            ui.add(egui::Label::new(semibold(c.name.as_str(), 17.0)).truncate());
            if !c.ready {
                match &c.error {
                    Some(err) => {
                        ui.label(RichText::new(err.as_str()).color(RED()));
                    }
                    None => {
                        ui.horizontal(|ui| {
                            ui.add(egui::Spinner::new().size(18.0).color(ACCENT()));
                            ui.label(RichText::new("Fetching torrent info\u{2026}").color(MUTED()));
                        });
                        ui.label(muted("Nothing downloads until you choose the files."));
                    }
                }
                ui.add_space(4.0);
                if ui.add(egui::Button::new("Cancel").min_size(vec2(120.0, 32.0))).clicked() {
                    done = Some(Cmd::CancelSource(c.id));
                }
                return;
            }

            let total: u64 = c.files.iter().map(|f| f.size).sum();
            let chosen: u64 = c.files.iter().filter(|f| st.checked.contains(&f.file_id)).map(|f| f.size).sum();
            let mut info = format!("{} of {} files  \u{00B7}  {} of {}", st.checked.len(), c.files.len(), fmt_size(chosen), fmt_size(total));
            if let Some(free) = v.free {
                info += &format!("  \u{00B7}  {} free", fmt_size(free));
            }
            ui.label(RichText::new(info).small().color(MUTED()));
            // what is on disk at one time: the episode that plays and the next ones, largest case
            let kept = self.settings.prefetch + 1;
            let sizes: Vec<u64> = c.files.iter().filter(|f| f.video && st.checked.contains(&f.file_id)).map(|f| f.size).collect();
            let at_once = sizes.windows(kept.min(sizes.len()).max(1)).map(|w| w.iter().sum::<u64>()).max().unwrap_or(0);
            let limit = (self.settings.min_free_gb * 1e9) as u64;
            let room = v.free.map(|free| free.saturating_sub(limit));
            if sizes.len() > kept {
                let note = if self.settings.autodelete {
                    format!("{} in total. Only {kept} episodes are on disk at a time (about {}). Watched episodes are deleted.", fmt_size(chosen), fmt_size(at_once))
                } else {
                    format!("{} in total. {kept} episodes download ahead (about {}). Watched episodes stay on disk, because \"Delete after watching\" is off.", fmt_size(chosen), fmt_size(at_once))
                };
                ui.add(egui::Label::new(RichText::new(note).small().color(MUTED())).wrap());
            }
            if let Some(room) = room.filter(|room| at_once > *room) {
                let text = format!(
                    "The episodes that download first need about {}. The drive has {} free above the limit of {} GB. The torrent can be added, and its downloads wait until there is room.",
                    fmt_size(at_once),
                    fmt_size(room),
                    self.settings.min_free_gb
                );
                ui.add(egui::Label::new(RichText::new(text).small().color(RED())).wrap());
            }

            let needle = st.filter.trim().to_lowercase();
            let shown = |f: &&ChooseFile| needle.is_empty() || f.name.to_lowercase().contains(&needle);
            let videos: Vec<&ChooseFile> = c.files.iter().filter(|f| f.video).filter(shown).collect();
            let others: Vec<&ChooseFile> = c.files.iter().filter(|f| !f.video).filter(shown).collect();

            ui.horizontal_wrapped(|ui| {
                let filter_w = 200.0f32.min(ui.available_width() - 8.0).max(80.0);
                ui.add(egui::TextEdit::singleline(&mut st.filter).hint_text("Filter by name").desired_width(filter_w));
                if ui.button("Select all").on_hover_text("Ticks every episode shown.").clicked() {
                    st.checked.extend(videos.iter().map(|f| f.file_id));
                }
                if ui.button("None").on_hover_text("Unticks every file shown.").clicked() {
                    for f in videos.iter().chain(others.iter()) {
                        st.checked.remove(&f.file_id);
                    }
                }
            });
            // with two or more seasons the range is from one (season, episode) to another
            let multi = c.files.iter().any(|f| f.video && f.season.is_some_and(|s| s > 0));
            ui.horizontal_wrapped(|ui| {
                if multi {
                    ui.label(muted("From S"));
                    ui.add(egui::DragValue::new(&mut st.from_s).range(1..=99).speed(0.05));
                    ui.label(muted("E"));
                    ui.add(egui::DragValue::new(&mut st.from).range(0..=99999).speed(0.2));
                    ui.label(muted("to S"));
                    ui.add(egui::DragValue::new(&mut st.to_s).range(1..=99).speed(0.05));
                    ui.label(muted("E"));
                    ui.add(egui::DragValue::new(&mut st.to).range(0..=99999).speed(0.2));
                } else {
                    (st.from_s, st.to_s) = (0, 0);
                    ui.label(muted("Episodes"));
                    ui.add(egui::DragValue::new(&mut st.from).range(0..=99999).speed(0.2));
                    ui.label(muted("to"));
                    ui.add(egui::DragValue::new(&mut st.to).range(0..=99999).speed(0.2));
                }
                // specials have no place in a range
                let pair = |f: &ChooseFile| if f.special { None } else { f.number.map(|n| (f.season.unwrap_or(0), n)) };
                let (a, b) = ((st.from_s, st.from), (st.to_s, st.to));
                let (lo, hi) = (a.min(b), a.max(b));
                let range_tip = if multi { "Ticks the episodes from the first season and episode to the second one, and unticks the others." } else { "Ticks the episodes in this range and unticks the others." };
                if ui.button("Only this range").on_hover_text(range_tip).clicked() {
                    for f in c.files.iter().filter(|f| f.video) {
                        if pair(f).is_some_and(|p| p >= lo && p <= hi) {
                            st.checked.insert(f.file_id);
                        } else {
                            st.checked.remove(&f.file_id);
                        }
                    }
                }
                let start_tip = if multi { "Unticks every episode before the first season and episode, and ticks the rest. Specials stay as they are." } else { "Unticks every episode before this number and ticks the rest." };
                if ui.button("Start from").on_hover_text(start_tip).clicked() {
                    for f in c.files.iter().filter(|f| f.video) {
                        match pair(f) {
                            Some(p) if p >= a => {
                                st.checked.insert(f.file_id);
                            }
                            Some(_) => {
                                st.checked.remove(&f.file_id);
                            }
                            None => {}
                        }
                    }
                }
            });
            divider(ui);

            let list_h = (ui.available_height() - 52.0).max(60.0);
            egui::ScrollArea::vertical().id_salt(("choose_scroll", c.id)).max_height(list_h).auto_shrink([false, false]).show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                let shift = ui.input(|i| i.modifiers.shift);
                // one heading per season (and one for the specials) where the torrent has them
                let grouped = videos.iter().any(|f| f.season.is_some());
                let mut headed: Option<Option<u32>> = None;
                for (i, f) in videos.iter().enumerate() {
                    let fold_key = f.season.unwrap_or(u32::MAX);
                    if grouped && headed != Some(f.season) {
                        headed = Some(f.season);
                        let group: Vec<usize> = videos.iter().filter(|g| g.season == f.season).map(|g| g.file_id).collect();
                        let size: u64 = videos.iter().filter(|g| g.season == f.season).map(|g| g.size).sum();
                        let ticked = group.iter().filter(|id| st.checked.contains(id)).count();
                        let state = if ticked == group.len() { Some(true) } else if ticked == 0 { Some(false) } else { None };
                        let title = match f.season {
                            Some(0) => "Specials".to_string(),
                            Some(n) => format!("Season {n}"),
                            None => "Episodes".to_string(),
                        };
                        let unit = match (f.season, group.len()) {
                            (Some(0), 1) => "file",
                            (Some(0), _) => "files",
                            (_, 1) => "episode",
                            _ => "episodes",
                        };
                        let label = format!("{title}  \u{00B7}  {} {unit}  \u{00B7}  {}", group.len(), fmt_size(size));
                        let (tick, fold) = season_row(ui, &label, state, st.folded.contains(&fold_key));
                        if tick {
                            for id in group {
                                if state == Some(true) {
                                    st.checked.remove(&id);
                                } else {
                                    st.checked.insert(id);
                                }
                            }
                        }
                        if fold && !st.folded.remove(&fold_key) {
                            st.folded.insert(fold_key);
                        }
                    }
                    if grouped && st.folded.contains(&fold_key) {
                        continue;
                    }
                    let on = st.checked.contains(&f.file_id);
                    if choose_row(ui, f, on) {
                        let span = match st.last.filter(|_| shift) {
                            Some(j) if j < videos.len() => j.min(i)..=j.max(i),
                            _ => i..=i,
                        };
                        for g in &videos[span] {
                            if on {
                                st.checked.remove(&g.file_id);
                            } else {
                                st.checked.insert(g.file_id);
                            }
                        }
                        st.last = Some(i);
                    }
                }
                if videos.is_empty() {
                    ui.label(muted(if needle.is_empty() { "No video files in this torrent." } else { "No episode matches the filter." }));
                }
                if !others.is_empty() {
                    ui.add_space(6.0);
                    egui::CollapsingHeader::new(muted(format!("Other files ({})", others.len()))).icon(fold_chevron).id_salt(("choose_other", c.id)).show(ui, |ui| {
                        for f in &others {
                            let on = st.checked.contains(&f.file_id);
                            if choose_row(ui, f, on) {
                                if on {
                                    st.checked.remove(&f.file_id);
                                } else {
                                    st.checked.insert(f.file_id);
                                }
                            }
                        }
                    });
                }
            });

            divider(ui);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let any = c.files.iter().any(|f| f.video && st.checked.contains(&f.file_id));
                let label = if c.fresh { "Add to playlist" } else { "Save" };
                // both buttons stay whole in a narrow dialog; the hint gives way first
                let narrow = ui.available_width() < 400.0;
                let (main_w, cancel_w) = if ui.available_width() < 260.0 { (112.0, 64.0) } else { (140.0, 96.0) };
                if ui.add_enabled(any, primary(label, any).min_size(vec2(main_w, 34.0))).clicked() {
                    let mut files: Vec<usize> = st.checked.iter().copied().collect();
                    files.sort_unstable();
                    done = Some(Cmd::ConfirmSource { id: c.id, files });
                }
                let hint = if c.fresh { "Removes this torrent." } else { "Keeps the file selection as it was." };
                if ui.add(egui::Button::new("Cancel").min_size(vec2(cancel_w, 34.0))).on_hover_text(hint).clicked() {
                    done = Some(Cmd::CancelSource(c.id));
                }
                if !any && !narrow {
                    ui.label(muted("Tick at least one episode."));
                }
            });
        });
        if let Some(cmd) = done {
            self.choose.remove(&c.id);
            self.send(cmd);
        }
    }

    fn set_fullscreen(&mut self, ctx: &egui::Context, on: bool) {
        if self.fullscreen != on {
            self.fullscreen = on;
            self.fs_at = Some(std::time::Instant::now());
            self.fs_toggles += 1;
            self.fs_nudged = false;
            if test_bg() {
                return; // background tests never cover the user's screen
            }
            if on {
                // a snapped window has a different "normal" rectangle: remember the real one
                self.fs_before = self.video.as_ref().map(|vw| vw.app_rect());
                self.fs_restore = None;
                // from picture-in-picture: leave it, so that leaving fullscreen brings the full window back
                if let Some(m) = self.mini.take() {
                    let vp = ctx.input(|i| i.viewport().clone());
                    if let Some(r) = vp.inner_rect {
                        self.settings.mini_size = (r.width(), r.height());
                    }
                    if let Some(r) = vp.outer_rect {
                        self.settings.mini_pos = Some((r.min.x, r.min.y));
                    }
                    self.backend.send(Cmd::Pip(false));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Decorations(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::MinInnerSize(vec2(900.0, 560.0)));
                    self.on_top = m.on_top;
                    ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(if m.on_top { egui::WindowLevel::AlwaysOnTop } else { egui::WindowLevel::Normal }));
                    if m.app.is_some() {
                        self.fs_before = m.app;
                    }
                }
            } else {
                self.fs_restore = self.fs_before.take();
            }
            // borderless window over the whole screen, sized by hand (see VideoWindow::fill_monitor)
            ctx.send_viewport_cmd(egui::ViewportCommand::Decorations(!on));
            if let Some(vw) = &self.video {
                if on {
                    vw.fill_monitor();
                }
                // the taskbar goes behind the picture (also when it is on the side of the screen)
                vw.mark_fullscreen(on);
            }
        }
    }

    fn add_box(&mut self, ui: &mut egui::Ui) {
        let id = egui::Id::unique("add_input");
        let focused = ui.memory(|m| m.has_focus(id));
        let mut add: Option<String> = None;
        let mut paste = std::mem::take(&mut self.paste_request);
        let input = &mut self.input;
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let has_text = !input.trim().is_empty();
            let w = ui.available_width() - 30.0 - 52.0 - 12.0;
            ui.add(
                egui::TextEdit::multiline(input)
                    .id(id)
                    .hint_text("Paste magnet links or .torrent URLs")
                    .desired_rows(if focused { 3 } else { 1 })
                    .desired_width(w)
                    .margin(Margin::symmetric(8, 6)),
            );
            paste |= icon_button(ui, Icon::Paste, vec2(30.0, 30.0), false, true).tip("Paste from clipboard").clicked();
            if ui.add_enabled(has_text, primary("Add", has_text).min_size(vec2(52.0, 30.0))).clicked() {
                add = Some(std::mem::take(input));
            }
        });
        if paste {
            ui.memory_mut(|m| m.request_focus(id));
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::RequestPaste);
        }
        if let Some(text) = add {
            self.send(Cmd::Add(text));
        }
        let mut open: Option<bool> = None;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 12.0;
            let link = |ui: &mut egui::Ui, text: &str| ui.add(Link(text));
            if link(ui, "Open file\u{2026}").tip("Plays videos that are already on this computer. They join the playlist as local files and are never deleted. Key: F3.").clicked() {
                open = Some(false);
            }
            if link(ui, "Open folder\u{2026}").tip("Adds every video in a folder to the playlist, in name order. The files are never deleted. Key: F2.").clicked() {
                open = Some(true);
            }
            ui.label(muted("or drop files on the window"));
        });
        if let Some(folder) = open {
            self.open_dialog(folder);
        }
    }

    /// File or folder picker; what is chosen joins the playlist and starts playing when idle.
    fn open_dialog(&mut self, folder: bool) {
        let dlg = rfd::FileDialog::new();
        let paths = if folder {
            dlg.pick_folder().map(|p| vec![p])
        } else {
            dlg.add_filter("Video and torrent files", &["mkv", "mp4", "avi", "webm", "mov", "m4v", "ts", "wmv", "flv", "mpg", "mpeg", "torrent"])
                .add_filter("All files", &["*"])
                .pick_files()
        };
        if let Some(paths) = paths.filter(|p| !p.is_empty()) {
            self.settings.right_open = true;
            self.send(Cmd::Open { paths, play: true });
        }
    }

    /// Pause all, speed limits, totals.
    /// Search on a web site the user entered. The app builds the address and hands it to the
    /// default browser. It fetches nothing itself and knows no site of its own.
    fn search_box(&mut self, ui: &mut egui::Ui) {
        let sites = &mut self.settings.search_sites;
        if sites.is_empty() {
            ui.add(egui::Label::new(muted("No search site yet. Add the search page of a site you use: a name, and its address with %s where the search words go.")).wrap());
        } else {
            self.search_site = self.search_site.min(sites.len() - 1);
            let mut go = false;
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    go |= ui.add(primary("Search", true)).tip("Opens the search page of the chosen site in the default browser. The app fetches nothing itself.").clicked();
                    let r = ui.add(egui::TextEdit::singleline(&mut self.search_words).hint_text("Search words").desired_width(f32::INFINITY));
                    go |= r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                });
            });
            if sites.len() > 1 {
                egui::ComboBox::from_id_salt("search_site").icon(combo_chevron).width(ui.available_width()).selected_text(sites[self.search_site].name.clone()).show_ui(ui, |ui| {
                    for (i, site) in sites.iter().enumerate() {
                        ui.selectable_value(&mut self.search_site, i, site.name.as_str());
                    }
                });
            }
            let site = &sites[self.search_site];
            let host = site.url.split("://").nth(1).unwrap_or("").split('/').next().unwrap_or("").to_string();
            ui.label(muted(format!("Opens {host} in the browser.")));
            if go {
                if let Some(url) = types::search_url(&site.url, &self.search_words) {
                    open_in_browser(&url);
                }
            }
        }
        let new = &mut self.site_new;
        egui::CollapsingHeader::new(muted(format!("Sites: {}", sites.len()))).icon(fold_chevron).id_salt("search_sites").show(ui, |ui| {
            let mut remove = None;
            for (i, site) in sites.iter().enumerate() {
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.add(Link("Remove")).clicked() {
                            remove = Some(i);
                        }
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            ui.add(egui::Label::new(format!("{}  {}", site.name, site.url)).truncate());
                        });
                    });
                });
            }
            if let Some(i) = remove {
                sites.remove(i);
            }
            ui.add(egui::TextEdit::singleline(&mut new.0).hint_text("Name").desired_width(f32::INFINITY));
            ui.add(egui::TextEdit::singleline(&mut new.1).hint_text("https://site.example/search?q=%s").desired_width(f32::INFINITY))
                .tip("The address of the site's search page, with %s in the place of the search words. Search on the site once, copy the address from the browser and put %s where your words are.");
            let ok = !new.0.trim().is_empty() && types::search_url(&new.1, "x").is_some();
            ui.horizontal(|ui| {
                if ui.add_enabled(ok, egui::Button::new("Add site")).clicked() {
                    sites.push(types::SearchSite { name: new.0.trim().to_string(), url: new.1.trim().to_string() });
                    *new = (String::new(), String::new());
                }
                if !ok && !new.1.trim().is_empty() {
                    ui.label(RichText::new("The address must start with https:// or http:// and hold %s.").small().color(RED()));
                }
            });
        });
    }

    fn downloads_bar(&mut self, ui: &mut egui::Ui, v: &View) {
        let limit = limit_drag;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let label = if v.all_paused { "Resume all" } else { "Pause all" };
            if ui
                .add_enabled(!v.sources.is_empty(), egui::Button::new(RichText::new(label).small()))
                .tip("Pauses or resumes every torrent.")
                .clicked()
            {
                self.send(Cmd::PauseAll(!v.all_paused));
            }
            let (r, _) = ui.allocate_exact_size(vec2(10.0, 16.0), egui::Sense::hover());
            paint_icon(ui.painter(), r.center(), Icon::Down, MUTED());
            ui.add(limit(&mut self.settings.down_limit_kbps)).tip("Download speed limit in KB/s. Drag or type. 0 means no limit. A limit below 16 KB/s is raised to 16 KB/s.");
            let (r, _) = ui.allocate_exact_size(vec2(10.0, 16.0), egui::Sense::hover());
            paint_icon(ui.painter(), r.center(), Icon::Up, MUTED());
            ui.add(limit(&mut self.settings.up_limit_kbps)).tip("Upload speed limit in KB/s. Drag or type. 0 means no limit. A limit below 16 KB/s is raised to 16 KB/s.");
        });
        let s = &mut self.settings;
        toggle_row(ui, &mut s.sched_on, "Other limits at night", "Uses a second pair of speed limits between two times of day. The limits above apply for the rest of the day. The header shows which pair is in use. Only this app's own limits change. Windows network settings stay as they are.");
        if s.sched_on {
            let ok = types::parse_hm(&s.night_start).is_some() && types::parse_hm(&s.day_start).is_some() && types::parse_hm(&s.night_start) != types::parse_hm(&s.day_start);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                let field = |ui: &mut egui::Ui, text: &mut String, example: &str, tip: &str| {
                    let mut edit = egui::TextEdit::singleline(text).hint_text(example).desired_width(40.0).margin(Margin::symmetric(4, 2));
                    if !ok {
                        edit = edit.text_color(RED());
                    }
                    ui.add(edit).tip(tip);
                };
                ui.label(muted("From"));
                field(ui, &mut s.night_start, "23:00", "Time at which the night limits start, for example 23:00.");
                ui.label(muted("to"));
                field(ui, &mut s.day_start, "07:00", "Time at which the limits above apply again, for example 07:00.");
                let (r, _) = ui.allocate_exact_size(vec2(10.0, 16.0), egui::Sense::hover());
                paint_icon(ui.painter(), r.center(), Icon::Down, MUTED());
                ui.add(limit(&mut s.night_down_kbps)).tip("Download speed limit at night in KB/s. 0 means no limit.");
                let (r, _) = ui.allocate_exact_size(vec2(10.0, 16.0), egui::Sense::hover());
                paint_icon(ui.painter(), r.center(), Icon::Up, MUTED());
                ui.add(limit(&mut s.night_up_kbps)).tip("Upload speed limit at night in KB/s. 0 means no limit.");
            });
            if !ok {
                ui.label(RichText::new("Write two different times like 23:00 and 07:00. Until then the limits above apply.").small().color(RED()));
            } else if !v.limit_set.is_empty() {
                ui.label(muted(format!("In use now: {}.", v.limit_set.to_lowercase())));
            }
        }
        ui.horizontal(|ui| {
            ui.label(muted(format!("{} on disk  \u{00B7}  {} {}", fmt_size(v.on_disk), v.peers, if v.peers == 1 { "peer" } else { "peers" })));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .add(Link("Open folder"))
                    .clicked()
                {
                    let _ = std::process::Command::new("explorer").arg(&self.settings.download_dir).spawn();
                }
            });
        });
    }

    /// Every episode in order: watched, current, upcoming, skipped.
    fn playlist(&mut self, ui: &mut egui::Ui, v: &View) {
        let watched = v.episodes.iter().filter(|e| e.state == EpState::Watched).count();
        let skipped = v.episodes.iter().filter(|e| e.state == EpState::Skipped).count();
        let left = v.episodes.len() - watched - skipped;
        let open = section_header(ui, "Up next", |ui| {
            let mut info = format!("{left} to watch  \u{00B7}  {watched} watched");
            if skipped > 0 {
                info += &format!("  \u{00B7}  {skipped} filler");
            }
            ui.label(muted(info));
        });
        if !open {
            return;
        }
        if v.episodes.is_empty() {
            ui.label(muted("The playlist is empty. Paste a magnet link above."));
            return;
        }

        let upcoming = |e: &&EpView| {
            matches!(e.state, EpState::Ready | EpState::Downloading | EpState::Queued | EpState::Waiting | EpState::Paused)
        };
        // keep the current (or next) episode in view when it changes
        let target = v.playing.or_else(|| v.episodes.iter().find(upcoming).map(|e| e.id));
        let rows = series_rows(v, &self.folded_shows);
        ui.spacing_mut().item_spacing.y = 3.0;
        let mut area = egui::ScrollArea::vertical().id_salt("playlist").auto_shrink([false, false]);
        if target != self.scroll_target {
            self.scroll_target = target;
            if let Some(idx) = target.and_then(|t| rows.iter().position(|r| matches!(r, Row::Ep(i) if v.episodes[*i].id == t))) {
                area = area.vertical_scroll_offset((idx as f32 - 2.0).max(0.0) * (ROW_H + 2.0));
            }
        }
        // time left for the episode the bandwidth is going to
        let eta = v
            .episodes
            .iter()
            .find(|e| matches!(e.state, EpState::Streaming | EpState::Downloading))
            .filter(|_| v.down_bps > 1.0)
            .map(|e| (e.id, e.size.saturating_sub(e.downloaded) as f64 / v.down_bps));
        // an episode can start while another one plays: the player switches to it
        let can_play = v.mpv_found;
        let mut action: Option<Cmd> = None;
        let mut menu: Option<EpId> = None;

        // selection: tick boxes, Ctrl+click, Shift+click, Ctrl+A, Esc
        self.sel.retain(|id| v.episodes.iter().any(|e| e.id == *id));
        let typing = ui.ctx().egui_wants_keyboard_input();
        let over = ui.rect_contains_pointer(ui.max_rect());
        let (ctrl, shift, key_a, esc) =
            ui.input(|i| (i.modifiers.command, i.modifiers.shift, i.key_pressed(egui::Key::A), i.key_pressed(egui::Key::Escape)));
        if over && !typing && ctrl && key_a {
            self.sel = v.episodes.iter().map(|e| e.id).collect();
        }
        if esc && !typing {
            self.sel.clear();
        }
        if !self.sel.is_empty() {
            let ids = || {
                let mut ids: Vec<EpId> = v.episodes.iter().map(|e| e.id).filter(|id| self.sel.contains(id)).collect();
                ids.sort_unstable();
                ids
            };
            let mut op: Option<BulkOp> = None;
            let mut clear = false;
            egui::Frame::new().fill(CARD_HI()).corner_radius(CornerRadius::same(8)).inner_margin(Margin::symmetric(8, 6)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(10.0, 2.0);
                    ui.label(semibold(format!("{} selected", self.sel.len()), 12.5));
                    let link = |ui: &mut egui::Ui, text: &str, color: Color32, tip: &str| {
                        ui.add(egui::Button::new(RichText::new(text).small().color(color)).frame(false)).tip(tip).clicked()
                    };
                    if link(ui, "Remove", RED(), "Takes these episodes off the playlist and deletes their data. Add them back with Files.") {
                        op = Some(BulkOp::Remove);
                    }
                    if link(ui, "Mark watched", TEXT(), "Marks these episodes as watched without playing them. With Delete after watching on, their data is deleted.") {
                        op = Some(BulkOp::Skip);
                    }
                    if link(ui, "Download now", TEXT(), "Starts downloading these episodes now, ahead of their place in the playlist.") {
                        op = Some(BulkOp::DownloadNow);
                    }
                    if link(ui, "Pause", MUTED(), "Pauses the download of these episodes.") {
                        op = Some(BulkOp::Pause);
                    }
                    if link(ui, "Resume", MUTED(), "Resumes the download of these episodes.") {
                        op = Some(BulkOp::Resume);
                    }
                    if link(ui, "Delete data", MUTED(), "Deletes what was downloaded. The episodes stay in the playlist.") {
                        op = Some(BulkOp::DeleteData);
                    }
                    clear = link(ui, "Clear", TERT(), "Clears the selection. Esc does the same.");
                });
            });
            if let Some(op) = op {
                action = Some(Cmd::Bulk(op, ids()));
                if matches!(op, BulkOp::Remove | BulkOp::Skip) {
                    clear = true;
                }
            }
            if clear {
                self.sel.clear();
            }
        }
        let any = !self.sel.is_empty();
        let mut pick: Option<(EpId, bool)> = None;
        let mut fold: Option<(usize, u32)> = None;
        area.show_rows(ui, ROW_H, rows.len(), |ui, range| {
            for row in &rows[range] {
                match *row {
                    Row::Ep(i) => {
                        let e = &v.episodes[i];
                        let mark = if self.sel.contains(&e.id) { Some(true) } else if any { Some(false) } else { None };
                        ui.push_id(e.id, |ui| Self::ep_row(ui, e, can_play, eta, mark, &mut action, &mut menu, &mut pick));
                    }
                    Row::Show(src) => {
                        if group_row(ui, v, src, None, self.folded_shows.contains(&(src, WHOLE))) {
                            fold = Some((src, WHOLE));
                        }
                    }
                    Row::Season(src, n) => {
                        if group_row(ui, v, src, Some(n), self.folded_shows.contains(&(src, n))) {
                            fold = Some((src, n));
                        }
                    }
                }
            }
        });
        if let Some(key) = fold {
            if !self.folded_shows.remove(&key) {
                self.folded_shows.insert(key);
            }
        }
        if let Some((id, on_box)) = pick {
            let index = |id: EpId| v.episodes.iter().position(|e| e.id == id);
            match (shift, self.sel_anchor.and_then(index), index(id)) {
                (true, Some(a), Some(b)) => self.sel.extend(v.episodes[a.min(b)..=a.max(b)].iter().map(|e| e.id)),
                _ if on_box || ctrl => {
                    if !self.sel.remove(&id) {
                        self.sel.insert(id);
                    }
                    self.sel_anchor = Some(id);
                }
                _ => {
                    self.sel.clear();
                    self.sel_anchor = Some(id);
                }
            }
        }
        if let Some(e) = menu.and_then(|id| v.episodes.iter().find(|e| e.id == id)) {
            action = self.row_menu(ui.ctx(), e, can_play);
        }
        if let Some(c) = action {
            self.send(c);
        }
    }

    /// Right-click / "..." menu of a playlist row.
    fn row_menu(&mut self, ctx: &egui::Context, e: &EpView, can_play: bool) -> Option<Cmd> {
        use video::MenuItem;
        let vw = self.video.as_ref()?;
        let id = e.id;
        let gone = matches!(e.state, EpState::Watched | EpState::Skipped);
        let active = matches!(e.state, EpState::Playing | EpState::Streaming);
        let complete = e.progress >= 1.0;
        let it = |id: u32, label: &str, enabled: bool| MenuItem::Item(id, label.to_string(), false, enabled);
        let items = if e.local {
            vec![
                it(1, "Play", can_play && !active),
                MenuItem::Separator,
                it(5, "Mark watched (the file stays)", !gone && !active),
                it(6, "Mark unwatched", e.state == EpState::Watched),
                it(10, "Remove from list (the file stays)", !active),
                MenuItem::Separator,
                it(8, "Open file location", true),
                it(9, "Copy file name", true),
            ]
        } else {
            vec![
            it(1, if e.state == EpState::Watched { "Play again (downloads it again)" } else if e.state == EpState::Skipped { "Play anyway (filler)" } else if complete || gone { "Play" } else { "Play now (while it downloads)" }, can_play && !active),
            MenuItem::Separator,
            it(2, "Download now", !gone && !complete && e.state != EpState::Downloading && !active),
            if e.state == EpState::Paused {
                it(3, "Resume download", true)
            } else {
                it(3, "Pause download", !gone && !complete && !active)
            },
            it(7, "Delete data (stays in the playlist)", !gone && !active && e.downloaded > 0),
            MenuItem::Separator,
            it(4, "Mark as filler", !gone && !active && e.number.is_some()),
            it(5, "Mark watched (deletes its data)", !gone && !active),
            it(6, "Rewatch (back in the playlist)", e.state == EpState::Watched),
            MenuItem::Separator,
            it(8, "Open file location", true),
            it(9, "Copy file name", true),
            ]
        };
        // only what can be done now: greyed entries are left out, and so are empty separators
        let mut items: Vec<MenuItem> = items.into_iter().filter(|i| !matches!(i, MenuItem::Item(_, _, _, false))).collect();
        items.dedup_by(|a, b| matches!((a, b), (MenuItem::Separator, MenuItem::Separator)));
        while matches!(items.last(), Some(MenuItem::Separator)) {
            items.pop();
        }
        while matches!(items.first(), Some(MenuItem::Separator)) {
            items.remove(0);
        }
        match vw.popup(&items)? {
            10 => Some(Cmd::Bulk(BulkOp::Remove, vec![id])),
            1 => Some(Cmd::Play(Some(id))),
            2 => Some(Cmd::DownloadNow(id)),
            3 => Some(Cmd::PauseEpisode(id, e.state != EpState::Paused)),
            4 => Some(Cmd::SkipFiller(id)),
            5 => Some(Cmd::Skip(id)),
            6 => Some(Cmd::Unwatch(id)),
            7 => Some(Cmd::DeleteData(id)),
            8 => {
                let _ = std::process::Command::new("explorer").arg(format!("/select,{}", e.path)).spawn();
                None
            }
            9 => {
                ctx.copy_text(e.name.clone());
                None
            }
            _ => None,
        }
    }

    fn ep_row(
        ui: &mut egui::Ui,
        e: &EpView,
        can_play: bool,
        eta: Option<(EpId, f64)>,
        // Some(ticked) while a selection exists
        mark: Option<bool>,
        action: &mut Option<Cmd>,
        menu: &mut Option<EpId>,
        pick: &mut Option<(EpId, bool)>,
    ) {
        let id = e.id;
        let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_H), egui::Sense::click());
        if !ui.is_rect_visible(rect) {
            return;
        }
        if resp.secondary_clicked() {
            *menu = Some(id);
        }
        let hot = ui.rect_contains_pointer(rect);
        let tick = egui::Rect::from_center_size(egui::pos2(rect.left() + 26.0, rect.center().y), vec2(16.0, 16.0));
        if resp.clicked() {
            let on_box = resp.interact_pointer_pos().is_some_and(|p| tick.expand(8.0).contains(p));
            *pick = Some((id, on_box));
        }
        let p = ui.painter_at(rect);
        let playing = matches!(e.state, EpState::Playing | EpState::Streaming);
        let dim = matches!(e.state, EpState::Watched | EpState::Skipped);
        if resp.double_clicked() && can_play && !playing {
            *action = Some(Cmd::Play(Some(id)));
        }
        if mark == Some(true) {
            p.rect_filled(rect, CornerRadius::same(8), CARD_HI());
        }
        // hover fades in 150 ms and out 120 ms; pressed rows go a step darker
        let t = ui.ctx().animate_bool_with_time(resp.id.with("hover"), hot, if hot { 0.15 } else { 0.12 });
        if playing {
            p.rect_filled(rect, CornerRadius::same(8), ACCENT_TINT());
            let bar = egui::Rect::from_min_max(egui::pos2(rect.left(), rect.top() + 12.0), egui::pos2(rect.left() + 3.0, rect.bottom() - 12.0));
            p.rect_filled(bar, CornerRadius::same(2), ACCENT());
        } else if mark != Some(true) {
            if resp.is_pointer_button_down_on() {
                p.rect_filled(rect, CornerRadius::same(8), CARD_HI());
            } else if t > 0.0 {
                p.rect_filled(rect, CornerRadius::same(8), HOVER().gamma_multiply(t));
            }
        }

        // tick box while selecting or pointing; else the episode number, or a small check once watched
        let nc = egui::pos2(rect.left() + 26.0, rect.center().y);
        if mark == Some(true) {
            p.rect_filled(tick, CornerRadius::same(4), FILL());
            let s = Stroke::new(2.0, ON_ACCENT());
            p.line_segment([egui::pos2(nc.x - 4.0, nc.y), egui::pos2(nc.x - 1.0, nc.y + 3.0)], s);
            p.line_segment([egui::pos2(nc.x - 1.0, nc.y + 3.0), egui::pos2(nc.x + 4.5, nc.y - 3.5)], s);
        } else if mark.is_some() || hot {
            p.rect_stroke(tick, CornerRadius::same(4), Stroke::new(1.5, TERT()), egui::StrokeKind::Inside);
        } else if e.state == EpState::Watched {
            paint_icon(&p, nc, Icon::Check, TERT());
        } else {
            p.text(
                nc,
                egui::Align2::CENTER_CENTER,
                types::ep_tag(e.season, e.number).or_else(|| e.number.map(|n| n.to_string())).unwrap_or_else(|| "\u{2022}".into()),
                // "S2 E1" has to fit where one number stands
                FontId::new(if e.season.is_some_and(|s| s > 0) { 9.5 } else { 12.5 }, FontFamily::Monospace),
                if playing { ACCENT() } else { TERT() },
            );
        }

        // along the bottom edge: download progress in the colour of its state, else how far it was watched
        let line_at = |share: f32, color: Color32| {
            let mut line = egui::Rect::from_min_max(
                egui::pos2(rect.left() + 50.0, rect.bottom() - 3.0),
                egui::pos2(rect.right() - 10.0, rect.bottom() - 1.0),
            );
            p.rect_filled(line, CornerRadius::same(1), WIDGET_HOVER());
            line.set_width(line.width() * share.clamp(0.0, 1.0));
            p.rect_filled(line, CornerRadius::same(1), color);
        };
        if matches!(e.state, EpState::Downloading | EpState::Streaming | EpState::Paused) && e.progress > 0.0 {
            let color = match e.state {
                EpState::Paused => TERT(),
                EpState::Downloading => BLUE(),
                _ => ACCENT(),
            };
            line_at(e.progress, color);
        } else if !playing && !dim && e.resume > 0.0 && e.dur > 0.0 {
            line_at((e.resume / e.dur) as f32, ACCENT().gamma_multiply(0.85));
        }

        let inner = egui::Rect::from_min_max(
            egui::pos2(rect.left() + 50.0, rect.top() + 9.0),
            egui::pos2(rect.right() - 6.0, rect.bottom() - 9.0),
        );
        let builder = egui::UiBuilder::new().max_rect(inner).layout(Layout::right_to_left(Align::Center));
        ui.scope_builder(builder, |ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            if hot {
                if icon_button(ui, Icon::Dots, vec2(28.0, 28.0), false, true).tip("More actions").clicked() {
                    *menu = Some(id);
                }
                if !playing
                    && icon_button(ui, Icon::Play, vec2(28.0, 28.0), false, can_play)
                        .tip(if e.state == EpState::Skipped {
                            "Play this filler episode anyway. The playlist goes on in order after it"
                        } else if e.state == EpState::Watched && !e.local {
                            "Play this episode again. Its data was deleted, so it downloads again"
                        } else if e.progress >= 1.0 || e.local {
                            "Play this episode"
                        } else {
                            "Play this episode now, while it downloads"
                        })
                        .clicked()
                {
                    *action = Some(Cmd::Play(Some(id)));
                }
            }
            ui.with_layout(Layout::top_down(Align::LEFT), |ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                let mut name = RichText::new(e.name.as_str()).color(if dim { TERT() } else { TEXT() });
                if e.state == EpState::Skipped {
                    name = name.strikethrough();
                }
                ui.add(egui::Label::new(name).truncate());
                let part = format!("{} / {}", fmt_size(e.downloaded), fmt_size(e.size));
                // never "100%" while a piece is missing
                let pct = if e.progress < 1.0 { (e.progress * 100.0).floor().min(99.0) } else { 100.0 };
                let (size, state, color) = match e.state {
                    EpState::Watched => (fmt_size(e.size), "watched".to_string(), TERT()),
                    EpState::Skipped => (fmt_size(e.size), "filler".to_string(), TERT()),
                    EpState::Playing => (fmt_size(e.size), "playing".to_string(), ACCENT()),
                    EpState::Streaming => (part, format!("streaming {pct:.0}%"), ACCENT()),
                    EpState::Ready if e.local => (fmt_size(e.size), "local".to_string(), MUTED()),
                    EpState::Downloading => (part, format!("downloading {pct:.0}%"), BLUE()),
                    EpState::Ready => (fmt_size(e.size), "ready".to_string(), GREEN()),
                    EpState::Paused => (part, "paused".to_string(), TERT()),
                    EpState::Queued => (fmt_size(e.size), "queued".to_string(), TERT()),
                    EpState::Waiting => (fmt_size(e.size), "waiting for its turn".to_string(), TERT()),
                };
                let mut line = state;
                if let Some((_, secs)) = eta.filter(|x| x.0 == id) {
                    line += &format!("  \u{00B7}  {} left", fmt_eta(secs));
                }
                if e.resume > 0.0 && !dim {
                    line += &format!("  \u{00B7}  at {}", fmt_time(e.resume));
                }
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    ui.label(RichText::new(size).small().color(TERT()));
                    let (dot, _) = ui.allocate_exact_size(vec2(8.0, 12.0), egui::Sense::hover());
                    ui.painter().circle_filled(dot.center(), 3.0, color);
                    ui.add(egui::Label::new(RichText::new(line).small().color(color)).truncate());
                });
            });
        });
    }

    fn torrents(&mut self, ui: &mut egui::Ui, v: &View) {
        if v.sources.is_empty() {
            return;
        }
        let mut remove = None;
        let mut choose = None;
        let mut pause: Option<(usize, bool)> = None;
        let mut apply: Option<(usize, String)> = None;
        self.skip_edit.retain(|id, _| v.sources.iter().any(|s| s.id == *id));
        self.skips_edit.retain(|id, _| v.sources.iter().any(|s| s.id == *id));
        let skip_edit = &mut self.skip_edit;
        let skips_edit = &mut self.skips_edit;
        self.every_edit.retain(|id, _| v.sources.iter().any(|s| s.id == *id));
        let every_edit = &mut self.every_edit;
        let mut set_every: Option<(usize, bool, String, String)> = None;
        let open_skips = std::mem::take(&mut self.open_skips);
        if open_skips {
            // "Set up skipping" from the video menu: the cards open so the settings are in view
            self.card_open.extend(v.sources.iter().map(|s| s.id));
        }
        self.card_open.retain(|id| v.sources.iter().any(|s| s.id == *id));
        let card_open = &mut self.card_open;
        let confirm_remove = &mut self.confirm_remove;
        let filler_open = &mut self.filler_open;
        let filler_tpl = self.settings.filler_url.clone();
        let mut filler_fetch: Option<(usize, String)> = None;
        let mut filler_clear = false;
        let mut set_skips: Option<(usize, types::SkipCfg)> = None;
        ui.scope(|ui| {
            let count = v.sources.len();
            for (i, s) in v.sources.iter().enumerate() {
                ui.push_id(("src", s.id), |ui| {
                    ui.spacing_mut().item_spacing.y = 4.0;
                    let name = if s.name.is_empty() { "(unnamed)" } else { s.name.as_str() };
                    let open = card_open.contains(&s.id);
                    // one line: state dot, name (a click unfolds), percent and speed, pause, menu
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.menu_button(RichText::new("...").color(MUTED()), |ui| {
                                if !s.local && s.ready && ui.button("Files").tip("Choose which files of this torrent are in the playlist.").clicked() {
                                    choose = Some(s.id);
                                    ui.close();
                                }
                                if !s.local && ui.button("Copy link").tip("Copies the magnet link or address this torrent was added with.").clicked() {
                                    ui.ctx().copy_text(s.input.clone());
                                    ui.close();
                                }
                                if !s.dir.is_empty() && ui.button("Open folder").tip("Shows the folder of these files in Explorer.").clicked() {
                                    if std::env::var_os("TQP_TEST_BG").is_none() {
                                        let _ = std::process::Command::new("explorer").arg(s.dir.replace('/', "\\")).spawn();
                                    }
                                    ui.close();
                                }
                                ui.separator();
                                let tip = if s.local {
                                    "Takes the local files off the playlist. The files stay on disk."
                                } else {
                                    "Removes this torrent from the playlist and deletes its downloaded data. Asks first when there is data to delete."
                                };
                                if ui.button(RichText::new("Remove").color(RED())).tip(tip).clicked() {
                                    if !s.local && s.disk > 0 {
                                        *confirm_remove = Some(s.id);
                                    } else {
                                        remove = Some(s.id);
                                    }
                                    ui.close();
                                }
                            })
                            .response
                            .tip("More actions for this torrent: Files, Copy link, Open folder, Remove.");
                            if !s.local {
                                let (icon, tip) = if s.paused { (Icon::Play, "Resumes downloading and uploading for this torrent.") } else { (Icon::Pause, "Pauses downloading and uploading for this torrent.") };
                                if icon_button(ui, icon, vec2(26.0, 24.0), false, true).tip(tip).clicked() {
                                    pause = Some((s.id, !s.paused));
                                }
                                let stat = if !s.ready {
                                    String::new()
                                } else if s.waiting {
                                    "Waiting for its turn".to_string()
                                } else if s.down_bps > 1.0 {
                                    format!("{:.0}%  {}", s.progress * 100.0, fmt_speed(s.down_bps))
                                } else {
                                    format!("{:.0}%", s.progress * 100.0)
                                };
                                let r = ui.label(RichText::new(stat).small().color(TERT()));
                                if s.waiting {
                                    r.tip("Nothing of this torrent downloads yet. It starts when playback comes within the episodes kept ahead (Options, Downloads). \"Download now\" on an episode, or \"Download everything\", starts it earlier.");
                                }
                            }
                            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                let color = if s.error.is_some() {
                                    RED()
                                } else if s.local || s.paused || s.waiting {
                                    TERT()
                                } else if s.down_bps > 1.0 {
                                    GREEN()
                                } else {
                                    MUTED()
                                };
                                let (dot, _) = ui.allocate_exact_size(vec2(8.0, 12.0), egui::Sense::hover());
                                ui.painter().circle_filled(dot.center(), 3.0, color);
                                let r = ui
                                    .add(egui::Label::new(RichText::new(name).color(TEXT())).truncate().sense(egui::Sense::click()))
                                    .tip("Click to show or hide the details of this torrent: filler episodes, intro and outro skipping.");
                                if r.clicked() {
                                    if open {
                                        card_open.remove(&s.id);
                                    } else {
                                        card_open.insert(s.id);
                                    }
                                }
                            });
                        });
                    });
                    if *confirm_remove == Some(s.id) {
                        ui.add(egui::Label::new(RichText::new(format!("Remove this torrent and delete {:.2} GB of downloaded data? The data cannot be brought back.", s.disk as f64 / 1e9)).small().color(TEXT())).wrap());
                        ui.horizontal(|ui| {
                            if ui.button(RichText::new("Delete").color(RED())).clicked() {
                                remove = Some(s.id);
                                *confirm_remove = None;
                            }
                            if ui.button("Cancel").clicked() {
                                *confirm_remove = None;
                            }
                        });
                    }
                    if open {
                    let mut info = if s.local {
                        format!("played from disk and never deleted  \u{00B7}  {} left", s.remaining)
                    } else if s.waiting {
                        format!("waiting for its turn  \u{00B7}  {} left", s.remaining)
                    } else if s.ready {
                        format!(
                            "{}{} peers  \u{00B7}  {:.0}%  \u{00B7}  {} left",
                            if s.paused { "paused  \u{00B7}  " } else { "" },
                            s.peers,
                            s.progress * 100.0,
                            s.remaining
                        )
                    } else if s.error.is_none() {
                        "fetching metadata".to_string()
                    } else {
                        String::new()
                    };
                    if s.skipped > 0 {
                        info += &format!("  \u{00B7}  {} filler", s.skipped);
                    }
                    if s.disk > 0 {
                        info += &format!("  \u{00B7}  {} on disk", fmt_size(s.disk));
                    }
                    if s.uploaded > 0 {
                        info += &format!("  \u{00B7}  uploaded {} at {}", fmt_size(s.uploaded), fmt_speed(s.up_bps));
                        if s.have > 0 {
                            info += &format!(" (ratio {:.2})", s.uploaded as f64 / s.have as f64);
                        }
                    }
                    if !info.is_empty() {
                        ui.add(egui::Label::new(muted(info)).truncate());
                    }
                    if let Some(err) = &s.error {
                        ui.label(RichText::new(err.as_str()).small().color(RED()));
                    }
                    let hint = "Episode numbers or ranges that are filler, for example 26, 97, 101-106. They are not downloaded and not played. In a torrent with seasons write S2:5-7, S3:1. A plain number there counts from the first episode of the first season.";
                    let buf = skip_edit.entry(s.id).or_insert_with(|| s.skip.clone());
                    ui.horizontal(|ui| {
                        ui.label(muted("Filler episodes")).tip(hint);
                        let was_changed = buf.trim() != s.skip.trim();
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let clicked = ui.add_enabled(was_changed, primary("Apply", was_changed)).clicked();
                            let r = ui
                                .add(
                                    egui::TextEdit::singleline(buf)
                                        .hint_text("e.g. 26, 97, 101-106")
                                        .desired_width(f32::INFINITY),
                                )
                                .tip(hint);
                            let changed = buf.trim() != s.skip.trim();
                            if (clicked || r.lost_focus()) && changed {
                                apply = Some((s.id, buf.clone()));
                            }
                        });
                    });
                    // filler list from a web page: fetched on a click, applied on a second click
                    let open_here = filler_open.as_ref().is_some_and(|f| f.0 == s.id);
                    if !open_here {
                        let find = ui.add(egui::Button::new(RichText::new("Find filler episodes").small().color(TEXT())).frame(false)).tip(
                            "Looks the filler episodes up on a web page. Nothing is fetched until you press Fetch, and nothing changes until you press Use this list.",
                        );
                        if find.clicked() {
                            *filler_open = Some((s.id, types::clean_show_name(&s.name)));
                            filler_clear = true;
                        }
                    } else if let Some((_, show)) = filler_open.as_mut() {
                        let mut close = false;
                        ui.horizontal(|ui| {
                            ui.label(muted("Show name"));
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui.add(egui::Button::new(RichText::new("Close").small().color(TEXT())).frame(false)).clicked() {
                                    close = true;
                                }
                                let busy = v.filler.as_ref().is_some_and(|f| f.busy);
                                if ui.add_enabled(!busy && !show.trim().is_empty(), primary("Fetch", true)).clicked() {
                                    filler_fetch = Some((s.id, show.clone()));
                                }
                                ui.add(egui::TextEdit::singleline(show).hint_text("e.g. Naruto").desired_width(f32::INFINITY))
                                    .tip("The name as the filler list site writes it. It becomes the last part of the address below.");
                            });
                        });
                        let url = types::filler_url(&filler_tpl, show);
                        let host = url.strip_prefix("https://").unwrap_or(&url).split('/').next().unwrap_or("").to_string();
                        ui.add(egui::Label::new(muted(format!("Fetch sends one request to {host}: {url}"))).wrap())
                            .tip("Only this address is requested. No other data is sent. The address can be changed in Options, Downloads.");
                        if let Some(f) = v.filler.as_ref().filter(|f| f.src == s.id) {
                            if f.busy {
                                ui.label(muted("Fetching the page."));
                            } else if f.ok {
                                ui.add(egui::Label::new(RichText::new(format!("Filler episodes on that page: {}", f.text)).small().color(TEXT())).wrap());
                                if !f.note.is_empty() {
                                    ui.add(egui::Label::new(RichText::new(f.note.as_str()).small().color(MUTED())).wrap());
                                }
                                if ui.add(primary("Use this list", true)).tip("Puts these numbers in the filler field. They are not downloaded and not played. The field stays editable.").clicked() {
                                    skip_edit.insert(s.id, f.text.clone());
                                    apply = Some((s.id, f.text.clone()));
                                    close = true;
                                }
                            } else {
                                ui.add(egui::Label::new(RichText::new(f.text.as_str()).small().color(RED())).wrap());
                            }
                        }
                        if close {
                            *filler_open = None;
                            filler_clear = true;
                        }
                    }
                    // whole season
                    if !s.local {
                        let e = every_edit.entry(s.id).or_insert_with(|| (s.every_from.clone(), s.every_to.clone()));
                        let mut on = s.everything;
                        toggle_row(ui, &mut on, "Download everything", "Downloads every episode of this torrent that is not watched yet, not only the next few. Filler episodes stay out. The free-space limit still stops downloads. Delete after watching works as set. The drive needs room for all those episodes.");
                        let ok = types::every_valid(&e.0, &e.1);
                        if on {
                            ui.horizontal(|ui| {
                                let hint = "Hours in which everything downloads, for example 01:00 and 07:00. Outside them only the next few episodes download. Both fields empty means any time.";
                                ui.label(muted("Only between")).tip(hint);
                                let field = |ui: &mut egui::Ui, text: &mut String, example: &str| {
                                    let mut edit = egui::TextEdit::singleline(text).hint_text(example).desired_width(40.0).margin(Margin::symmetric(4, 2));
                                    if !ok {
                                        edit = edit.text_color(RED());
                                    }
                                    ui.add(edit).tip(hint);
                                };
                                field(ui, &mut e.0, "01:00");
                                ui.label(muted("and"));
                                field(ui, &mut e.1, "07:00");
                                let state = if !ok { "Write both times like 01:00." } else if s.every_now { "Runs now." } else { "Waits for its hours." };
                                ui.label(RichText::new(state).small().color(if ok { MUTED() } else { RED() }));
                            });
                        }
                        if on != s.everything || (ok && (e.0.trim() != s.every_from || e.1.trim() != s.every_to)) {
                            let (from, to) = if ok { (e.0.clone(), e.1.clone()) } else { (s.every_from.clone(), s.every_to.clone()) };
                            set_every = Some((s.id, on, from, to));
                        }
                    }
                    // intro and outro
                    let e = skips_edit.entry(s.id).or_insert_with(|| SkipsEdit::new(&s.skips));
                    if e.seen != s.skips {
                        *e = SkipsEdit::new(&s.skips);
                    }
                    let scope = if s.local { "every local file" } else { "every episode of this torrent" };
                    let before = e.cfg.clone();
                    let state = match (e.cfg.intro_on, e.cfg.outro_on) {
                        (true, true) => "intro and outro",
                        (true, false) => "intro",
                        (false, true) => "outro",
                        (false, false) => "off",
                    };
                    egui::CollapsingHeader::new(muted(format!("Skip intro and outro: {state}"))).icon(fold_chevron)
                        .id_salt("skips")
                        .open(open_skips.then_some(true))
                        .show(ui, |ui| {
                        toggle_row(
                            ui,
                            &mut e.cfg.intro_on,
                            "Skip intro",
                            &format!("Jumps over the intro in {scope}. Chapters named OP, Opening or Intro are used when a file has them. Otherwise the intro time below is used."),
                        );
                        let intro = types::SkipCfg::parse_intro(&e.intro);
                        let r = time_row(
                            ui,
                            "Intro time",
                            &format!("Start and end of the intro, for example 1:10-2:40. The times are the same for {scope}. If an episode differs, press Backspace after the skip to undo it."),
                            "0:00-1:30",
                            &mut e.intro,
                            intro.is_ok(),
                        );
                        if let (true, Ok(v)) = (r.lost_focus(), intro) {
                            e.cfg.intro = v;
                        }
                        toggle_row(
                            ui,
                            &mut e.cfg.outro_on,
                            "Skip outro",
                            "Goes to the next episode when the outro starts. With autoplay off, playback goes to the end of the episode. Chapters named ED, Ending, Credits or Outro are used when a file has them.",
                        );
                        let outro = types::SkipCfg::parse_outro(&e.outro);
                        let r = time_row(
                            ui,
                            "Outro time",
                            "Start of the outro. \"last 1:45\" counts from the end of each episode. \"21:30\" counts from the start.",
                            "last 1:45",
                            &mut e.outro,
                            outro.is_ok(),
                        );
                        if let (true, Ok(v)) = (r.lost_focus(), outro) {
                            e.cfg.outro = v.map(|(t, _)| t);
                            e.cfg.outro_from_end = v.is_none_or(|(_, end)| end);
                        }
                        toggle_row(ui, &mut e.cfg.preview, "Skip preview chapters", "Also skips chapters named Preview. Works only in files that have chapters.");
                        });
                    if e.cfg != before {
                        set_skips = Some((s.id, e.cfg.clone()));
                    }
                    }
                });
                if i + 1 < count {
                    divider(ui);
                }
            }
        });
        if let Some((id, text)) = apply {
            self.send(Cmd::SetSkip(id, text));
        }
        if filler_clear {
            self.send(Cmd::FillerClear);
        }
        if let Some((id, show)) = filler_fetch {
            self.send(Cmd::FillerFetch(id, show));
        }
        if let Some((id, on, from, to)) = set_every {
            self.send(Cmd::SetEverything(id, on, from, to));
        }
        if let Some((id, cfg)) = set_skips {
            self.send(Cmd::SetSkips(id, cfg));
        }
        if let Some((id, p)) = pause {
            self.send(Cmd::PauseSource(id, p));
        }
        if let Some(id) = choose {
            self.send(Cmd::ChooseFiles(id));
        }
        if let Some(id) = remove {
            self.skip_edit.remove(&id);
            self.send(Cmd::RemoveSource(id));
        }
    }

    /// The few settings that change often. Everything else is under "More settings" and keeps
    /// working with the values it has.
    fn quick(&mut self, ui: &mut egui::Ui, v: &View) {
        let s = &mut self.settings;
        ui.add_space(4.0);
        ui.label(RichText::new("Picture").small().color(TERT()));
        let custom = !matches!(s.shader.as_str(), "auto" | "off");
        let mut pick = if custom { "custom".to_string() } else { s.shader.clone() };
        chips(ui, "q-pic", 3, &[("auto", "Auto"), ("off", "Off"), ("custom", "My choice")], &mut pick, if custom { None } else { Some(("custom", "Choose a preset under More settings, Enhancement.")) });
        if pick != "custom" {
            s.shader = pick;
        }
        let now = if s.shader == "auto" { format!("Auto picks the sharpening for each episode (now: {}).", v.applied_shader) } else if custom { format!("Preset: {}. Change it under More settings, Enhancement.", s.shader) } else { "Plain picture, no sharpening.".to_string() };
        ui.add(egui::Label::new(muted(now)).wrap());
        toggle_row(ui, &mut s.sub_visible, "Subtitles", "Shows or hides subtitles. Keys: Alt+H or V.");
        toggle_row(ui, &mut s.autoplay, "Play the next episode", "Starts the next episode when one ends.");
        toggle_row(ui, &mut s.autodelete, "Delete watched episodes", "Deletes each downloaded episode once it is watched, to free disk space. Local files are never deleted.");
        toggle_row(ui, &mut s.light_mode, "Light mode", "Light panels with dark text. The video and the controls on it stay as they are.");
        toggle_row(
            ui,
            &mut s.phone,
            "Watch on phone",
            "Serves a page for phones in the same network: the playlist and a player. The phone plays in its browser from where you stopped, the PC stops, and the PC learns where the phone stopped. The link stays the same, so bookmark it once. Only devices in this network with the link get in. Windows may ask once whether the app may accept connections.",
        );
        if s.phone {
            if !v.phone_note.is_empty() {
                ui.add(egui::Label::new(RichText::new(v.phone_note.as_str()).small().color(RED())).wrap());
            } else if !v.phone_url.is_empty() {
                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    qr_code(ui, &v.phone_url, 148.0);
                    ui.add_space(4.0);
                    ui.vertical(|ui| {
                        ui.add_space(6.0);
                        ui.label(semibold("Scan with the phone", 13.5));
                        ui.add(egui::Label::new(muted("Same Wi-Fi as this PC. Then bookmark the page or add it to the home screen.")).wrap());
                    });
                });
                ui.add_space(6.0);
                if !v.phone_fixed.is_empty() {
                    link_card(
                        ui,
                        "Fixed link",
                        &v.phone_fixed,
                        "Never changes. The page switches to it by itself when the phone can use the name (most Android phones from Android 12 on).",
                    );
                }
                link_card(ui, "With this PC's address", &v.phone_url, "Works on every phone. It changes when the router gives the PC a new address.");
            }
        }
        ui.add_space(4.0);
        divider(ui);
    }

    /// Header of "More settings". Returns true while it is unfolded.
    fn more_header(&mut self, ui: &mut egui::Ui) -> bool {
        let (rect, resp) = header_row(
            ui,
            "More settings",
            self.more_open,
            "Every other setting: picture presets, colour, audio, speed limits, networks, shortcuts and more. They work in the background with the values they have.",
        );
        if resp.clicked() {
            self.more_open = !self.more_open;
        }
        if self.more_open {
            let mut child = ui.new_child(egui::UiBuilder::new().max_rect(rect.shrink2(vec2(6.0, 0.0))).layout(Layout::right_to_left(Align::Center)));
            fold_all_button(&mut child, LEFT_SECTIONS);
        }
        self.more_open
    }

    fn picture(&mut self, ui: &mut egui::Ui, v: &View) {
        let stack_name = &mut self.stack_name;
        let s = &mut self.settings;
        let d = Settings::default();
        let mut open_shots = false;
        section(ui, "Enhancement", |ui| {
            let rtx_ok = v.rtx_note.is_empty();
            let group = |ui: &mut egui::Ui, label: &str| {
                ui.label(RichText::new(label).small().color(TERT()));
            };
            group(ui, "Automatic");
            chips(ui, "p-auto", 3, &[("auto", "Auto"), ("off", "Off")], &mut s.shader, None);
            group(ui, "Anime line art");
            chips(
                ui,
                "p-line",
                3,
                &[("fast", "Fast"), ("balanced", "Balanced"), ("quality", "Quality"), ("ultra", "Ultra"), ("soft", "Soft"), ("denoise", "Denoise")],
                &mut s.shader,
                None,
            );
            group(ui, "Keeps texture");
            chips(ui, "p-tex", 3, &[("detail", "Detail"), ("fsr", "FSR"), ("nis", "NIS")], &mut s.shader, None);
            group(ui, "Graphics driver");
            chips(ui, "p-drv", 3, &[("rtx", "RTX Video")], &mut s.shader, if rtx_ok { None } else { Some(("rtx", v.rtx_note.as_str())) });
            if !s.my_stacks.is_empty() {
                group(ui, "My presets");
                let mut del = None;
                for (i, m) in s.my_stacks.clone().iter().enumerate() {
                    ui.horizontal(|ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.add(Link("Remove")).tip("Deletes this saved preset. The stages stay as they are.").clicked() {
                                del = Some(i);
                            }
                            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                let on = s.shader == "custom" && s.stack == m.stack;
                                if ui.selectable_label(on, m.name.as_str()).tip("A stack you saved. A click sets its three stages.").clicked() {
                                    s.stack = m.stack.clone();
                                    s.shader = "custom".into();
                                }
                            });
                        });
                    });
                }
                if let Some(i) = del {
                    s.my_stacks.remove(i);
                }
            }
            // the three stages: filled from the preset, and editable; an edit makes a custom stack
            let shown = if s.shader == "custom" {
                s.stack.clone()
            } else {
                let p = if s.shader == "auto" { v.applied_shader.as_str() } else { s.shader.as_str() };
                types::Stack::from_key(p).unwrap_or_else(|| types::Stack::of_preset(p))
            }
            .normalised(rtx_ok);
            let mut st = shown.clone();
            group(ui, if s.shader == "custom" { "Stages (custom)" } else { "Stages of this preset (nearest match)" });
            ui.add_enabled_ui(st.upscale != "rtx", |ui| {
                combo_named(
                    ui,
                    "Clean-up",
                    "First stage. Restore repairs blur and compression damage in drawn lines. Restore, soft does the same and sharpens less. Denoise removes noise and some fine texture. Not available with RTX Video as the upscaler, because RTX Video runs before all shaders.",
                    &mut st.clean,
                    types::STACK_CLEAN,
                );
            });
            let ups: Vec<(&str, &str)> = types::STACK_UPSCALE.iter().copied().filter(|o| o.0 != "rtx" || rtx_ok).collect();
            combo_named(
                ui,
                "Upscale",
                "Second stage. One upscaler doubles the picture size and the scaler does the rest. Two upscalers in a row are not offered: at this output size the second adds GPU load and no detail. None leaves the resize to the scaler. RTX Video allows no clean-up stage.",
                &mut st.upscale,
                &ups,
            );
            combo_named(
                ui,
                "Sharpener",
                "Last stage. Adaptive sharpen sharpens edges and leaves flat areas alone. The Sharpen slider below is separate and applies on top.",
                &mut st.sharpen,
                types::STACK_SHARPEN,
            );
            if st.sharpen == "adaptive" {
                slider_row(ui, "Strength", "Strength of the adaptive sharpener. 0.5 is the value the Detail preset uses. High values add halos.", &mut st.strength, 0.5, 0.1..=1.5, 0.05, 2, "");
            }
            let st = st.normalised(rtx_ok);
            if st != shown {
                s.stack = st.clone();
                s.shader = "custom".into();
            }
            if s.shader == "custom" && s.my_stacks.len() < 3 && !s.my_stacks.iter().any(|m| m.stack == s.stack) {
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let ok = !stack_name.trim().is_empty();
                        if ui.add_enabled(ok, egui::Button::new("Save as my preset")).tip("Keeps these three stages under the name, as an extra choice above. Up to 3.").clicked() {
                            s.my_stacks.push(types::MyStack { name: stack_name.trim().to_string(), stack: s.stack.clone() });
                            stack_name.clear();
                        }
                        ui.add(egui::TextEdit::singleline(stack_name).hint_text("Name").desired_width(f32::INFINITY));
                    });
                });
            }
            let note = if s.shader == "auto" && !v.shader_note.is_empty() {
                v.shader_note.clone()
            } else if s.shader == "rtx" && !rtx_ok {
                v.rtx_note.clone()
            } else if s.shader == "custom" {
                format!("Custom stack. GPU load: {}. Watch the note here for 10 s after a change: it says when frames are dropped.", st.load())
            } else if matches!(s.shader.as_str(), "auto" | "off") {
                preset_tip(&s.shader).to_string()
            } else {
                format!("{} GPU load: {}.", preset_tip(&s.shader), st.load())
            };
            ui.label(muted(note));
            if !v.drop_note.is_empty() {
                ui.add(egui::Label::new(RichText::new(v.drop_note.as_str()).small().color(RED())).wrap());
            }
            slider_row(ui, "Sharpen", "Sharpens edges after the preset. Small values such as 0.2 suit soft video. High values add halos. 0 is off.", &mut s.sharpen, d.sharpen, 0.0..=2.0, 0.05, 2, "");
            slider_row(ui, "Anti-ringing", "Reduces halos that the scaler leaves beside sharp edges. 0 is off. 0.6 suits most video.", &mut s.antiring, d.antiring, 0.0..=1.0, 0.05, 2, "");
            combo_named(
                ui,
                "Scaler",
                "How the picture is resized to the window. Sharpest uses the most GPU. Fast is the lightest. The name in brackets is the mpv scaler.",
                &mut s.scale,
                &[
                    ("ewa_lanczossharp", "Sharpest (ewa_lanczossharp)"),
                    ("ewa_lanczos", "Sharp (ewa_lanczos)"),
                    ("lanczos", "Sharp, lighter (lanczos)"),
                    ("spline36", "Smooth (spline36)"),
                    ("bilinear", "Fast (bilinear)"),
                ],
            );
            toggle_row(ui, &mut s.deband, "Deband", "Smooths visible steps in gradients such as skies. Adds a small GPU load.");
            ui.add_enabled_ui(s.deband, |ui| {
                slider_row(ui, "Deband strength", "How much banding is removed. High values can blur fine detail.", &mut s.deband_threshold, d.deband_threshold, 0..=100, 1.0, 0, "");
                slider_row(ui, "Deband grain", "Adds fine noise after debanding to hide leftover steps. 0 adds none.", &mut s.deband_grain, d.deband_grain, 0..=100, 1.0, 0, "");
            });
            toggle_row(ui, &mut s.interpolation, "Smooth motion", "Blends frames to match the screen refresh rate. Reduces judder in slow pans. Fast motion can look soft.");
        });

        let mut reset = false;
        section_with(
            ui,
            "Colour",
            |ui| {
                reset = ui
                    .add(egui::Button::new(RichText::new("Reset").small().color(MUTED())).frame(false))
                    .tip("Sets brightness, contrast, saturation, gamma, sharpen, deband and anti-ringing back to their defaults.")
                    .clicked();
            },
            |ui| {
            slider_row(ui, "Brightness", "Makes the whole picture lighter or darker. 0 leaves the video unchanged. Keys: W and E.", &mut s.brightness, d.brightness, -100..=100, 1.0, 0, "");
            slider_row(ui, "Contrast", "Widens or narrows the gap between dark and light areas. 0 leaves the video unchanged. Keys: R and T.", &mut s.contrast, d.contrast, -100..=100, 1.0, 0, "");
            slider_row(ui, "Saturation", "Makes colours stronger or weaker. 0 leaves the video unchanged. Keys: Y and U.", &mut s.saturation, d.saturation, -100..=100, 1.0, 0, "");
            slider_row(ui, "Gamma", "Lightens or darkens mid-tones and leaves black and white in place. 0 leaves the video unchanged.", &mut s.gamma, d.gamma, -100..=100, 1.0, 0, "");
            },
        );
        if reset {
            s.brightness = d.brightness;
            s.contrast = d.contrast;
            s.saturation = d.saturation;
            s.gamma = d.gamma;
            s.sharpen = d.sharpen;
            s.deband_threshold = d.deband_threshold;
            s.deband_grain = d.deband_grain;
            s.antiring = d.antiring;
        }

        section(ui, "Audio", |ui| {
            slider_row(ui, "Volume", "Playback volume in percent. Above 100 amplifies and can distort. Keys: Up and Down, or the mouse wheel over the video.", &mut s.volume, d.volume, 0.0..=(s.volume_max.clamp(100, 300) as f64), 1.0, 0, "");
            slider_row(ui, "Volume limit", "Highest volume the slider and the keys can reach, in percent. 100 never amplifies. Above 100 can distort loud parts.", &mut s.volume_max, d.volume_max, 100..=300, 10.0, 0, "");
            s.volume = s.volume.min(s.volume_max as f64);
            toggle_row(ui, &mut s.mute, "Mute", "Turns the sound off and keeps the volume setting. Key: M.");
            toggle_row(ui, &mut s.normalise, "Normalise loudness", "Raises quiet parts and lowers loud parts over time. Use when dialogue is quiet and action is loud. Key: Shift+N.");
            toggle_row(ui, &mut s.night_mode, "Night mode", "Narrows the loudness range more strongly, so quiet scenes are audible at low volume.");
            toggle_row(ui, &mut s.voice_boost, "Voice boost", "Raises the frequency range of speech. Use when dialogue is hard to hear.");
            slider_row(ui, "Bass", "Raises or lowers low frequencies. 0 dB leaves the sound unchanged.", &mut s.bass, d.bass, -12..=12, 1.0, 0, " dB");
            slider_row(ui, "Treble", "Raises or lowers high frequencies. 0 dB leaves the sound unchanged.", &mut s.treble, d.treble, -12..=12, 1.0, 0, " dB");
            if s.eq.len() != 10 {
                s.eq = vec![0; 10];
            }
            let name = types::EQ_PRESETS.iter().find(|p| p.1[..] == s.eq[..]).map(|p| p.0).unwrap_or("custom");
            egui::CollapsingHeader::new(RichText::new(format!("Equaliser: {}", name.to_lowercase())).color(MUTED())).icon(fold_chevron).id_salt("eq").show(ui, |ui| {
                ui.horizontal(|ui| {
                    for (label, gains) in types::EQ_PRESETS {
                        if ui.add(egui::Button::new(RichText::new(*label).small())).tip("Sets all ten bands to this preset.").clicked() {
                            s.eq = gains.to_vec();
                        }
                    }
                });
                for (i, hz) in types::EQ_BANDS.iter().enumerate() {
                    let label = if *hz >= 1000 { format!("{} kHz", hz / 1000) } else { format!("{hz} Hz") };
                    slider_row(ui, &label, "Raises or lowers this frequency band. 0 dB leaves it unchanged.", &mut s.eq[i], 0, -12..=12, 1.0, 0, " dB");
                }
            });
            text_row(ui, "Audio language", "Preferred audio language for every video: a name such as English or Japanese, or codes such as jpn,ja.", &mut s.audio_lang);
            if let Some(p) = s.audio_pick.clone() {
                if pick_row(ui, "audio", &p) {
                    s.audio_pick = None;
                    s.audio_lang = "English".into();
                }
            }
            slider_row(ui, "Audio delay", "Moves the sound later (positive) or earlier (negative). Use when lips and voice are out of step.", &mut s.audio_delay, d.audio_delay, -2.0..=2.0, 0.05, 2, " s");
        });

        section(ui, "Subtitles", |ui| {
            toggle_row(ui, &mut s.sub_visible, "Show subtitles", "Shows or hides subtitles. Keys: Alt+H or V.");
            text_row(ui, "Subtitle language", "Preferred subtitle language for every video: a name such as English, or codes such as eng,en.", &mut s.sub_lang);
            if let Some(p) = s.sub_pick.clone() {
                if pick_row(ui, "subtitle", &p) {
                    s.sub_pick = None;
                    s.sub_lang = "English".into();
                }
            }
            slider_row(ui, "Size", "Subtitle size relative to normal. 1.00x is unchanged.", &mut s.sub_scale, d.sub_scale, 0.5..=2.0, 0.05, 2, "x");
            slider_row(ui, "Font size", "Text size of plain subtitles. 38 is the mpv default. Size above multiplies it.", &mut s.sub_font_size, d.sub_font_size, 20..=80, 1.0, 0, "");
            let colours: Vec<&str> = types::SUB_COLOURS.iter().map(|c| c.0).collect();
            combo_row(ui, "Colour", "Text colour of plain subtitles.", &mut s.sub_colour, &colours);
            slider_row(ui, "Outline", "Thickness of the dark edge around subtitle text. 0 is none. A thicker edge reads better on bright video.", &mut s.sub_outline, d.sub_outline, 0.0..=6.0, 0.05, 2, "");
            toggle_row(
                ui,
                &mut s.sub_override,
                "Restyle styled subtitles",
                "Styled (ASS) subtitles bring their own font, colour and position. On replaces their style with the settings here. Signs and karaoke effects are lost. Off changes only their size.",
            );
            slider_row(ui, "Position", "Vertical subtitle position. 100 is the bottom of the picture, 0 is the top.", &mut s.sub_pos, d.sub_pos, 0..=100, 1.0, 0, "");
            slider_row(ui, "Delay", "Shows subtitles later (positive) or earlier (negative). Use when they are out of step with speech. Keys: . earlier, , later, / back to 0.", &mut s.sub_delay, d.sub_delay, -5.0..=5.0, 0.1, 1, " s");
        });

        section(ui, "Playback", |ui| {
            slider_row(ui, "Speed", "Playback speed. 1.00x is normal. Keys: X slower, C faster, Z back to 1.00x.", &mut s.speed, d.speed, 0.25..=3.0, 0.05, 2, "x");
            combo_row(ui, "Hardware decode", "Decodes video on the GPU. auto-safe picks a method that works. no decodes on the CPU and uses more power.", &mut s.hwdec, types::HWDECS);
            let mut gpus: Vec<&str> = vec!["auto"];
            gpus.extend(v.gpus.iter().map(|g| g.as_str()));
            if !gpus.iter().any(|g| *g == s.gpu) {
                gpus.push(s.gpu.as_str());
            }
            let mut gpu = s.gpu.clone();
            combo_row(ui, "GPU", "Graphics adapter that draws the video. A change applies from the next episode.", &mut gpu, &gpus);
            s.gpu = gpu;
            ui.label(muted(format!("Renders on: {}. A change applies from the next episode.", v.gpu_active)));
            if !v.perf.is_empty() {
                ui.label(muted(v.perf.as_str()));
            }
            toggle_row(ui, &mut s.fullscreen, "Start fullscreen", "Opens each episode in fullscreen. Keys for fullscreen: Enter, Alt+Enter, F11 or a double-click on the video. Esc leaves it.");
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .add(Link("Open"))
                        .tip("Opens the screenshots folder in Explorer.")
                        .clicked()
                    {
                        open_shots = true;
                    }
                    if ui
                        .add(Link("Change"))
                        .tip("Chooses another folder for screenshots.")
                        .clicked()
                    {
                        if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                            s.screenshot_dir = dir.to_string_lossy().into_owned();
                        }
                    }
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        let shown = if s.screenshot_dir.is_empty() { "Screenshots: folder next to the app".to_string() } else { format!("Screenshots: {}", s.screenshot_dir) };
                        ui.add(egui::Label::new(muted(shown)).truncate())
                            .tip("Where S and Ctrl+E save screenshots. Ctrl+C copies a frame to the clipboard and saves nothing.");
                    });
                });
            });
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.add(Link("Change")).tip("Chooses another folder for clips.").clicked() {
                        if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                            s.clip_dir = dir.to_string_lossy().into_owned();
                        }
                    }
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        let shown = if s.clip_dir.is_empty() { "Clips: folder \"clips\" next to the app".to_string() } else { format!("Clips: {}", s.clip_dir) };
                        ui.add(egui::Label::new(muted(shown)).truncate())
                            .tip("Where Ctrl+K saves a clip. Mark the start with [ and the end with ] first. The clip is encoded again as H.264 video with AAC sound, with the subtitles that show. A clip of 1 minute takes a few seconds on most PCs.");
                    });
                });
            });
            if !v.clip_note.is_empty() {
                ui.add(egui::Label::new(muted(v.clip_note.as_str())).wrap());
            }
            toggle_row(ui, &mut s.show_fps, "FPS counter", "Shows frames per second and dropped frames in a corner of the video. Dropped frames above 0 mean the preset is too heavy for this GPU.");
        });
        if open_shots {
            self.backend.send(Cmd::OpenScreenshots);
        }
    }

    fn library(&mut self, ui: &mut egui::Ui, v: &View) {
        let backend = &self.backend;
        let s = &mut self.settings;
        let d = Settings::default();
        section(ui, "Watching", |ui| {
            combo_row(
                ui,
                "On start",
                "What the app does when it opens and an episode was unfinished last time. Continue paused shows it at the saved position and waits for Space.",
                &mut s.on_start,
                types::ON_START,
            );
            toggle_row(ui, &mut s.remember_speed, "Remember speed", "Keeps the playback speed between runs. Off starts every run at 1.00x.");
            toggle_row(ui, &mut s.autoplay, "Autoplay next episode", "Starts the next episode when one ends.");
            {
                let mut options: Vec<(&str, &str)> = vec![
                    ("off", "Off"),
                    ("end", "After this episode"),
                    ("eps 2", "After 2 episodes"),
                    ("eps 3", "After 3 episodes"),
                    ("min 15", "In 15 minutes"),
                    ("min 30", "In 30 minutes"),
                    ("min 45", "In 45 minutes"),
                    ("min 60", "In 60 minutes"),
                    ("min 90", "In 90 minutes"),
                ];
                let now = v.sleep_note.trim_start_matches("Sleep timer: ").to_string();
                let now = now.chars().take(1).flat_map(char::to_uppercase).chain(now.chars().skip(1)).collect::<String>();
                let mut pick = if now.is_empty() { "off".to_string() } else { String::new() };
                if !now.is_empty() {
                    options.insert(0, ("", now.as_str()));
                }
                let before = pick.clone();
                combo_named(
                    ui,
                    "Sleep timer",
                    "Ends playback after a set time or a set number of episodes. By time, the video pauses. By episodes, the next one does not start. The app stays open and the PC stays on. Alt+Z shows this list on the video. Alt+X adds 15 minutes or 1 episode.",
                    &mut pick,
                    &options,
                );
                if pick != before {
                    backend.send(Cmd::Sleep(pick));
                }
            }
            slider_row(
                ui,
                "Next episode card",
                "Seconds before the end at which the name of the next episode shows on the video, with Play now and Cancel. With an outro skip, the end is where the outro starts. 0 never shows it. Needs autoplay.",
                &mut s.next_card_secs, d.next_card_secs,
                0..=30,
                1.0,
                0,
                " s",
            );
            toggle_row(
                ui,
                &mut s.per_show,
                "Remember style per show",
                "Each torrent keeps its own preset, colour, sound enhancers, equaliser and subtitle style. They come back when one of its episodes starts. Off uses one style for everything.",
            );
            if s.per_show
                && ui
                    .add(egui::Button::new(RichText::new("Use the current style for all shows").small().color(TEXT())))
                    .tip("Copies the current preset, colour, sound and subtitle style to every show. Styles stored per show are replaced. Changes made later are per show again.")
                    .clicked()
            {
                backend.send(Cmd::ProfileDefault);
            }
            combo_row(
                ui,
                "After the last one",
                "What happens when the last episode of the playlist plays to its end. A 30 s countdown with a Cancel button comes first. Stopping an episode by hand never starts it.",
                &mut s.after_queue,
                types::AFTER_QUEUE,
            );
            toggle_row(ui, &mut s.autodelete, "Delete after watching", "Deletes each downloaded episode once it is watched, to free disk space. Local files are never deleted.");
            slider_row(
                ui,
                "Counts as watched",
                "An episode closed after this point counts as watched. Before it, the position is saved for next time.",
                &mut s.watched_percent, d.watched_percent,
                50.0..=100.0,
                1.0,
                0,
                "%",
            );
        });

        section(ui, "Speed limits", |ui| self.downloads_bar(ui, v));
        section(ui, "Search", |ui| self.search_box(ui));
        let backend = &self.backend;
        let s = &mut self.settings;
        section(ui, "Uploading", |ui| {
            toggle_row(
                ui,
                &mut s.upload,
                "Upload to other peers",
                "Shares pieces of these files with other peers. Peers can see this computer's IP address, the same as while downloading. Off takes full effect at the next start. Until then upload is held at 16 KB/s.",
            );
            ui.add_enabled_ui(s.upload, |ui| {
                slider_row(
                    ui,
                    "Keep for seeding",
                    "Number of watched episodes kept on disk so they can still be uploaded. The older ones are deleted. 0 deletes each episode as soon as it is watched.",
                    &mut s.keep_seed, d.keep_seed,
                    0..=5,
                    1.0,
                    0,
                    " eps",
                );
            });
            ui.label(semibold("Incoming port", 12.5));
            for line in &v.port_note {
                ui.add(egui::Label::new(muted(line.as_str())).wrap());
            }
            ui.add(egui::Label::new(muted("This is what the app sees itself. It asks no test site.")).wrap());
        });

        section(ui, "Downloads", |ui| {
            slider_row(ui, "Download ahead", "Number of episodes downloaded ahead of the one playing. A higher number uses more disk space.", &mut s.prefetch, d.prefetch, 0..=10, 1.0, 0, " eps");
            toggle_row(ui, &mut s.ask_files, "Choose files when adding", "Shows the file list each time a torrent is added, so that only the chosen files download.");
            toggle_row(ui, &mut s.hide_emptied, "Hide emptied files", "Sets the Windows Hidden attribute on torrent files in the download folder that hold no playable data: watched episodes after their data is deleted, and placeholders of episodes that are not downloading yet. Emptied files stay as hidden placeholders because neighbouring episodes share small parts with them. Windows shows them when 'Hidden items' is on. Off shows all files again.");
            slider_row(
                ui,
                "Stop below",
                "All downloads stop while the download drive has less free space than this. They start again when there is room. A note shows at the top while they are stopped. 0 turns the check off.",
                &mut s.min_free_gb, d.min_free_gb,
                0.0..=50.0,
                0.5,
                1,
                " GB free",
            );
            ui.horizontal(|ui| {
                ui.label(muted("Filler list address"));
                ui.add(egui::TextEdit::singleline(&mut s.filler_url).desired_width(f32::INFINITY))
                    .tip("Page that Find filler episodes fetches. %s is replaced by the show name in lower case with hyphens. Must start with https://.");
            });
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.add(Link("Change")).clicked() {
                        let mut dlg = rfd::FileDialog::new();
                        if !s.download_dir.is_empty() {
                            dlg = dlg.set_directory(&s.download_dir);
                        }
                        if let Some(dir) = dlg.pick_folder() {
                            s.download_dir = dir.to_string_lossy().into_owned();
                        }
                    }
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        ui.add(egui::Label::new(muted(s.download_dir.as_str())).truncate())
                            .tip("Download folder. Applies to torrents added after the change.");
                    });
                });
            });
        });
        section(ui, "Networks", |ui| {
            toggle_row(
                ui,
                &mut s.multi_net,
                "Use several networks",
                "Spreads peer connections over the adapters ticked below, for example Wi-Fi and a phone hotspot together. It helps only when the internet line is the limit and several peers send data. One slow peer does not get faster. Mobile data is used up. Each peer sees the public address of the adapter its connection uses. Cost: outgoing connections use TCP only, and peers with IPv6 addresses are skipped while an adapter is ticked.",
            );
            if s.multi_net != v.net_on {
                let text = if s.multi_net { "Starts the next time the app starts." } else { "Stops the next time the app starts." };
                ui.label(RichText::new(text).small().color(TEXT()));
            }
            if s.multi_net {
                if v.net_on && !s.net_adapters.iter().any(|n| n.use_it) {
                    ui.add(egui::Label::new(muted("No adapter is ticked. Windows picks the adapter, as it does without this feature.")).wrap());
                }
                let mut total = (0.0, 0.0);
                for a in &v.nets {
                    total = (total.0 + a.down_bps, total.1 + a.up_bps);
                    let at = match s.net_adapters.iter().position(|n| n.name == a.name) {
                        Some(i) => i,
                        None => {
                            s.net_adapters.push(types::NetChoice { name: a.name.clone(), ..Default::default() });
                            s.net_adapters.len() - 1
                        }
                    };
                    let c = &mut s.net_adapters[at];
                    ui.add_space(2.0);
                    ui.checkbox(&mut c.use_it, RichText::new(a.name.as_str()).color(TEXT()))
                        .tip("Use this adapter for downloads. Its connections start within a few seconds and end when the tick is removed.");
                    let state = if a.up { "connected" } else { "not connected" };
                    let mut line = format!("{}  \u{00B7}  {}  \u{00B7}  {}", a.kind, a.ip, state);
                    if v.net_on && c.use_it {
                        line += &format!("  \u{00B7}  down {}  \u{00B7}  up {}  \u{00B7}  {} today", fmt_speed(a.down_bps), fmt_speed(a.up_bps), fmt_size(a.used));
                    }
                    ui.add(egui::Label::new(muted(line)).wrap());
                    if !a.note.is_empty() {
                        ui.add(egui::Label::new(RichText::new(a.note.as_str()).small().color(RED())).wrap());
                    }
                    if c.use_it {
                        toggle_row(ui, &mut c.metered, "Metered", "For a connection with a data limit, such as a phone hotspot. With an allowance set, the app stops using this adapter for the rest of the day once the allowance is used up.");
                        if c.metered {
                            slider_row(
                                ui,
                                "Allowance per day",
                                "Data the app may move through this adapter per day, downloads and uploads together. It counts only what this app sends through it. 0 sets no allowance.",
                                &mut c.cap_gb, 0.0,
                                0.0..=50.0,
                                0.5,
                                1,
                                " GB",
                            );
                        }
                    }
                }
                if v.net_on {
                    ui.label(muted(format!("Total  \u{00B7}  down {}  \u{00B7}  up {}", fmt_speed(total.0), fmt_speed(total.1))));
                }
            }
        });
        let confirm = &mut self.confirm_history;
        section(ui, "History", |ui| {
            let line = |ui: &mut egui::Ui, label: &str, (secs, eps): (f64, u32)| {
                ui.horizontal(|ui| {
                    ui.label(label);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(muted(format!("{}, {} {}", fmt_dur(secs), eps, if eps == 1 { "episode" } else { "episodes" })));
                    });
                });
            };
            let today = backend::today();
            let now = day_no(&today).unwrap_or(0);
            let h = &v.history;
            let age = |d: &DayStat| day_no(&d.date).map(|x| now - x).filter(|a| *a >= 0);
            let within = |n: i64| day_sum(h.iter().filter(|d| age(d).is_some_and(|a| a < n)));
            line(ui, "Today", within(1));
            line(ui, "Last 7 days", within(7));
            line(ui, "Last 30 days", within(30));
            if let Some(first) = h.first().filter(|d| age(d).is_some_and(|a| a >= 30)) {
                line(ui, &format!("Since {}", first.date), day_sum(h.iter()));
            }
            // one bar per day, the last 14 days, today at the right
            let days: Vec<DayStat> = (0..14).rev().map(|back| h.iter().find(|d| age(d) == Some(back)).cloned().unwrap_or_default()).collect();
            let top = days.iter().map(|d| d.secs).fold(0.0, f64::max);
            if top > 0.0 {
                let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 44.0), egui::Sense::hover());
                let w = rect.width() / 14.0;
                ui.painter().hline(rect.x_range(), rect.bottom() - 0.5, Stroke::new(1.0, BORDER()));
                for (i, d) in days.iter().enumerate().filter(|(_, d)| d.secs > 0.0) {
                    let slot = egui::Rect::from_min_size(egui::pos2(rect.left() + i as f32 * w, rect.top()), vec2(w - 3.0, rect.height()));
                    let bar_h = (d.secs / top) as f32 * (rect.height() - 2.0) + 2.0;
                    let bar = egui::Rect::from_min_max(egui::pos2(slot.left(), slot.bottom() - bar_h), slot.max);
                    ui.painter().rect_filled(bar, CornerRadius::same(2), if d.date == today { MUTED() } else { TERT() });
                    ui.interact(slot, ui.scope_id().with(("day", i)), egui::Sense::hover())
                        .on_hover_text(format!("{}: {}, {} {}", d.date, fmt_dur(d.secs), d.eps, if d.eps == 1 { "episode" } else { "episodes" }));
                }
            }
            ui.add(egui::Label::new(muted("Counts the time the video plays, per day. An episode counts when it reaches the watched mark. The list stays in the data folder on this PC.")).wrap());
            if *confirm {
                ui.horizontal_wrapped(|ui| {
                    ui.label("Delete the watch history? It cannot be brought back.");
                    if ui.button(RichText::new("Delete").color(RED())).clicked() {
                        backend.send(Cmd::ClearHistory);
                        *confirm = false;
                    }
                    if ui.button("Keep").clicked() {
                        *confirm = false;
                    }
                });
            } else if !h.is_empty() && ui.add(Link("Clear history")).tip("Deletes the watch history after a second click on Delete. Watched marks of episodes stay.").clicked() {
                *confirm = true;
            }
        });
        section(ui, "Windows", |ui| {
            ui.add(egui::Label::new(muted("Adds this app to the Open with list of video files and .torrent files. For this Windows user only. The default app of a file type stays as it is.")).wrap());
            ui.horizontal(|ui| {
                if ui.button("Add to Open with").tip("Writes entries under HKEY_CURRENT_USER\\Software\\Classes. Nothing is written until this button is clicked.").clicked() {
                    self.assoc_note = run_assoc(true);
                }
                if ui.button("Remove").tip("Deletes the entries that Add to Open with wrote.").clicked() {
                    self.assoc_note = run_assoc(false);
                }
            });
            if !self.assoc_note.is_empty() {
                ui.label(muted(self.assoc_note.as_str()));
            }
        });
        section(ui, "About", |ui| {
            ui.label(RichText::new(format!("Torrent Queue Player {}", env!("CARGO_PKG_VERSION"))).color(TEXT()));
            ui.label(muted(format!("Built {}", env!("TQP_BUILD_TIME"))));
            ui.horizontal(|ui| {
                if ui.button("Check for updates").tip("Asks GitHub once for the latest release of this app. The request holds the app name and version and nothing else.").clicked() {
                    self.backend.send(Cmd::UpdateCheck);
                }
                if !v.update.available.is_empty() {
                    ui.label(muted(format!("Version {} is available.", v.update.available)));
                }
            });
            if !v.update.note.is_empty() {
                ui.add(egui::Label::new(muted(v.update.note.as_str())).wrap());
            }
            toggle_row(ui, &mut self.settings.update_check_start, "Check for updates at start", "At each start the app asks GitHub once whether a newer release exists. The request holds the app name and version and nothing else. Without a network nothing happens.");
            toggle_row(ui, &mut self.settings.update_auto, "Install updates without asking", "A newer release is downloaded, checked and installed while nothing plays, and the app starts again. Off: a note with an Update button shows instead.");
            ui.add_space(4.0);
            ui.label(RichText::new("Bundled components").color(TEXT()));
            for (name, what, licence) in types::COMPONENTS {
                ui.add(egui::Label::new(muted(format!("{name}: {what}. {licence}."))).wrap());
            }
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                for (label, file) in [("Licences", "LICENSES.txt"), ("Changes", "CHANGELOG.txt")] {
                    if ui.add(Link(label)).tip(format!("Opens {file} from the app folder.")).clicked() && !test_bg() {
                        if let Some(dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(|p| p.to_path_buf())) {
                            let _ = std::process::Command::new("notepad.exe").arg(dir.join(file)).spawn();
                        }
                    }
                }
            });
        });
        section(ui, "Appearance", |ui| {
            toggle_row(ui, &mut self.settings.light_mode, "Light mode", "Light panels with dark text. The video and the controls on it stay as they are.");
            ui.label(muted("Accent colour"));
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(4.0, 4.0);
                let current = theme::parse_hex(&self.settings.accent).unwrap_or(theme::DEFAULT_ACCENT);
                for (name, c) in theme::ACCENTS {
                    let (rect, resp) = ui.allocate_exact_size(vec2(24.0, 24.0), egui::Sense::click());
                    ui.painter().circle_filled(rect.center(), 8.5, Color32::from_rgb(c[0], c[1], c[2]));
                    if current == *c {
                        ui.painter().circle_stroke(rect.center(), 11.0, Stroke::new(1.5, TEXT()));
                    }
                    if resp.tip(*name).clicked() {
                        self.settings.accent = if *c == theme::DEFAULT_ACCENT { String::new() } else { theme::to_hex(*c) };
                    }
                }
                let mut pick = current;
                if ui.color_edit_button_srgb(&mut pick).tip("Opens a colour picker for any other colour.").changed() {
                    self.settings.accent = theme::to_hex(pick);
                }
            });
            let p = theme::pal();
            ui.add(
                egui::Label::new(muted(format!(
                    "Contrast now: text {:.1}:1, secondary text {:.1}:1, accent as text {:.1}:1, text on accent buttons {:.1}:1. Each is the lowest value over the panel backgrounds. A picked colour with less than 4.5:1 as text is made {} until it has that.",
                    p.worst(p.text),
                    p.worst(p.muted),
                    p.worst(p.accent),
                    theme::contrast(p.on_accent, p.fill),
                    if self.settings.light_mode { "darker" } else { "lighter" }
                )))
                .wrap(),
            );
        });
        section(ui, "Keyboard shortcuts", |ui| self.keys_editor(ui));
    }

    /// Options > Keyboard shortcuts: every action with its keys, rebinding by key press, layouts.
    fn keys_editor(&mut self, ui: &mut egui::Ui) {
        ui.add(egui::Label::new(muted("One line per action, with its keys below it. A click on a key takes it away. \"Add key\" waits for the next key press. Changes are saved in data/input.conf; the file that comes with the app is not changed. They apply to the video that plays, and the menu on the video shows them from the next episode.")).wrap());
        let mut changed = false;
        ui.horizontal(|ui| {
            let shown = self.key_profile.clone();
            egui::ComboBox::from_id_salt("key_profile").icon(combo_chevron).selected_text(shown).width(120.0).show_ui(ui, |ui| {
                for p in keys::PROFILES {
                    ui.selectable_value(&mut self.key_profile, p.to_string(), *p);
                }
            });
            if ui.button("Use this layout").tip("Replaces every change made here with the keys of the chosen layout. PotPlayer is the layout the app comes with. mpv default gives mpv's own keys to the actions mpv has. Undo brings the old keys back until the app closes.").clicked() {
                self.key_undo = Some(self.keys.user.clone());
                self.keys.user = keys::Keys::profile(&self.key_profile);
                changed = true;
            }
            if self.key_undo.is_some() && ui.button("Undo").tip("Brings back the keys from before the last layout change.").clicked() {
                self.keys.user = self.key_undo.take().unwrap_or_default();
                changed = true;
            }
        });
        let lines = self.keys.user.len();
        ui.label(muted(if lines == 0 { "No key is changed.".to_string() } else { format!("Changed keys: {lines} lines in data/input.conf.") }));
        ui.add(egui::TextEdit::singleline(&mut self.key_filter).hint_text("Filter by action or key").desired_width(f32::INFINITY));
        // the key press the editor waited for
        if let (Some(cmd), Some(key)) = (self.key_capture.clone(), self.key_captured.take()) {
            self.key_capture = None;
            match self.keys.taken_by(&key, &cmd) {
                Some(owner) => self.key_conflict = Some((key, cmd, owner)),
                None => {
                    self.keys.bind(&key, &cmd);
                    changed = true;
                }
            }
        }
        let needle = self.key_filter.trim().to_lowercase();
        let mut group: Option<String> = None;
        for a in self.keys.actions() {
            if !needle.is_empty() && !a.label.to_lowercase().contains(&needle) && !a.keys.iter().any(|k| k.0.to_lowercase().contains(&needle)) {
                continue;
            }
            if group.as_deref() != Some(a.group.as_str()) {
                group = Some(a.group.clone());
                ui.add_space(4.0);
                ui.label(RichText::new(if a.group.is_empty() { "General" } else { a.group.as_str() }).color(TEXT()));
            }
            ui.add(egui::Label::new(muted(a.label.as_str())).wrap());
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(4.0, 4.0);
                ui.spacing_mut().button_padding = vec2(8.0, 3.0);
                for (key, user) in &a.keys {
                    let text = RichText::new(format!("{key}  \u{00D7}")).small().color(if *user { ACCENT() } else { HELP() });
                    if ui.add(egui::Button::new(text)).tip("Takes this key away from the action. A key shown in the accent colour is one you added.").clicked() {
                        if *user {
                            self.keys.user.retain(|(k, _)| k != key);
                        } else {
                            self.keys.unbind(key);
                        }
                        changed = true;
                    }
                }
                if self.key_capture.as_deref() == Some(a.cmd.as_str()) {
                    ui.label(RichText::new("Press a key. Esc cancels.").small().color(ACCENT()));
                } else if ui
                    .add(egui::Button::new(RichText::new("Add key").small().color(TERT())).fill(Color32::TRANSPARENT).stroke(Stroke::new(1.0, FAINT())))
                    .tip("Waits for the next key press and gives that key to this action. Numpad digits are taken as numpad keys. Mouse buttons cannot be taken here: write those in data/input.conf.")
                    .clicked()
                {
                    self.key_capture = Some(a.cmd.clone());
                    self.key_captured = None;
                    self.key_conflict = None;
                }
            });
            if let Some((key, cmd, owner)) = self.key_conflict.clone().filter(|c| c.1 == a.cmd) {
                ui.add(egui::Label::new(RichText::new(format!("{key} is the key for \"{owner}\". Replace takes it away from there.")).small().color(RED())).wrap());
                ui.horizontal(|ui| {
                    if ui.button("Replace").clicked() {
                        self.keys.bind(&key, &cmd);
                        self.key_conflict = None;
                        changed = true;
                    }
                    if ui.button("Cancel").clicked() {
                        self.key_conflict = None;
                    }
                });
            }
        }
        if changed {
            self.backend.send(Cmd::SetKeys(self.keys.user.clone()));
        }
        ui.add_space(6.0);
        ui.label(RichText::new("Media keys and controller").color(TEXT()));
        ui.add(egui::Label::new(muted("The media keys of the keyboard (play/pause, next, previous, stop) work while this window is in front.")).wrap());
        toggle_row(ui, &mut self.settings.media_global, "Media keys in other programs too", "The media keys act on this app while another program is in front. Other players that listen to these keys react as well. Off: only while this window is in front.");
        toggle_row(ui, &mut self.settings.media_panel, "Show in the Windows media panel", "The episode that plays shows in the media panel beside the volume flyout, with its position and a picture from it. Play, pause, next, previous and the seek bar there control the app. Phone docks such as Orbit read the same panel. Off: the app stays out of it.");
        toggle_row(ui, &mut self.settings.controller, "Use a game controller", "While this window is in front: A plays or pauses, the bumpers go to the previous or next episode, the triggers, the left stick and D-pad left or right seek 5 s, D-pad up or down change the volume. For Xbox-style controllers (XInput).");
        ui.add_space(6.0);
        ui.label(RichText::new("Lid and screen").color(TEXT()));
        toggle_row(ui, &mut self.settings.pause_on_lid, "Pause when the lid closes or the screen goes off", "Playback pauses when the laptop lid closes, the screen turns off or Windows goes to sleep. Downloads are not changed. The app only listens to Windows: it never puts the computer to sleep.");
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let v: View = self.backend.view.lock().unwrap().clone();
        let ctx = ui.ctx().clone();
        let playing = v.playing.is_some();
        if v.settings_seq != self.seen_seq {
            // changed from the on-video menu
            self.seen_seq = v.settings_seq;
            self.settings = v.settings.clone();
            self.sent = v.settings.clone();
        }

        // child window for the video, created once the native window exists
        if !self.video_tried {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            if let Ok(h) = frame.window_handle() {
                self.video_tried = true;
                if let RawWindowHandle::Win32(w) = h.as_raw() {
                    self.video = video::VideoWindow::new(w.hwnd.get());
                    if let Some(vw) = &self.video {
                        self.backend.video_hwnd.store(vw.id(), Ordering::Relaxed);
                    }
                    // background tests stay out of the panel, which the whole system sees
                    if !test_bg() || std::env::var_os("TQP_TEST_PANEL").is_some() {
                        let to_core = self.backend.sender();
                        self.panel = smtc::start(w.hwnd.get(), move |a| match a {
                            smtc::Action::Key(name) => to_core.send(Cmd::Pad(name.to_string())),
                            smtc::Action::Seek(t) => to_core.send(Cmd::Seek(t)),
                        });
                    }
                }
            }
        }

        // what the on-video menu or a key asked the window to do
        COLLAPSED.with(|c| *c.borrow_mut() = self.settings.collapsed.clone());
        let requests: Vec<String> = std::mem::take(&mut *self.backend.requests.lock().unwrap());
        for r in requests {
            match r.as_str() {
                "open-file" => self.open_dialog(false),
                "open-folder" => self.open_dialog(true),
                "toggle-playlist" => self.settings.right_open = !self.settings.right_open,
                "toggle-options" => self.settings.left_open = !self.settings.left_open,
                "paste-open" => {
                    self.paste_open = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::RequestPaste);
                }
                "jump-to-time" => {
                    self.jump = Some(String::new());
                    if let Some(vw) = &self.video {
                        vw.focus_app();
                    }
                }
                "shortcuts" => {
                    self.settings.left_open = true;
                    self.more_open = true;
                    self.settings.collapsed.retain(|t| t != "Keyboard shortcuts");
                    COLLAPSED.with(|c| c.borrow_mut().retain(|t| t != "Keyboard shortcuts"));
                }
                "on-top" => self.toggle_on_top(&ctx),
                "mini" => self.toggle_mini(&ctx),
                "open-releases" => open_in_browser(update::RELEASES_PAGE),
                "update-restart" => {
                    // the app's own new exe from its own folder, then this one closes the usual way
                    if let Some(dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(|p| p.to_path_buf())) {
                        let _ = std::process::Command::new(dir.join("TorrentQueuePlayer.exe")).arg("--updated").current_dir(&dir).spawn();
                    }
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                "focus" if !test_bg() => {
                    // a second copy was started: come to the front
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                r if r.starts_with("window-size ") => {
                    let factor: f32 = r[12..].parse().unwrap_or(1.0);
                    let (w, h) = v.video_size;
                    if w > 0 && h > 0 && !self.fullscreen && self.video_area.x > 0.0 {
                        let ppp = ctx.pixels_per_point();
                        let want = vec2(w as f32 * factor / ppp, h as f32 * factor / ppp);
                        let inner = ui.input(|i| i.viewport().inner_rect).map(|r| r.size()).unwrap_or(ctx.content_rect().size());
                        let size = (inner + want - self.video_area).max(vec2(640.0, 360.0));
                        ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(false));
                        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(size));
                    }
                }
                r if r.starts_with("queue-ended ") && &r[12..] == "close the app" => {
                    self.countdown = Some((std::time::Instant::now() + Duration::from_secs(30), r[12..].to_string()));
                    self.countdown_idle = false;
                }
                "skip-setup" => {
                    // the intro and outro times are in the torrent's card
                    self.settings.right_open = true;
                    self.open_skips = true;
                    self.settings.collapsed.retain(|t| t != "Torrents");
                    COLLAPSED.with(|c| c.borrow_mut().retain(|t| t != "Torrents"));
                }
                _ => {}
            }
        }
        let dropped: Vec<PathBuf> = ui.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).collect());
        if !dropped.is_empty() {
            self.settings.right_open = true;
            self.send(Cmd::Open { paths: dropped, play: true });
        }

        // a click on the panels takes keyboard focus back from the video
        if ui.input(|i| i.pointer.any_pressed()) {
            if let Some(vw) = &self.video {
                vw.focus_app();
            }
        }

        // fullscreen follows mpv's own property (f, double-click, Esc, its on-screen button)
        let want_fs = self.backend.fullscreen.load(Ordering::Relaxed);
        let look = (self.settings.light_mode, self.settings.accent.clone());
        if self.look.as_ref() != Some(&look) {
            apply_colours(&ctx, look.0, &look.1);
            self.look = Some(look);
        }
        // the shortcut editor waits for a key: that key goes to the editor and nowhere else
        if self.key_capture.is_some() {
            let (cancel, got) = ui.input(|i| (i.key_pressed(egui::Key::Escape), mpv_keys(&i.events).into_iter().next()));
            if cancel {
                self.key_capture = None;
            } else if got.is_some() {
                self.key_captured = got;
            }
            ui.input_mut(|i| i.events.retain(|e| !matches!(e, egui::Event::Key { .. } | egui::Event::Text(_) | egui::Event::Copy | egui::Event::Cut | egui::Event::Paste(_))));
        }
        // keys of the app's own actions follow the key bindings in use (bundled file and the user's changes)
        let pressed: Vec<String> = ui.input(|i| mpv_keys(&i.events));
        let typing = ctx.egui_wants_keyboard_input();
        let idle = !(playing && v.started);
        let hit = |what: &str, when: bool| when && pressed.iter().any(|k| self.keys.app_command(k) == Some(what) && (is_fkey(k) || !typing));
        let esc = ui.input(|i| i.key_pressed(egui::Key::Escape));
        let f11 = pressed.iter().any(|k| is_fkey(k) && self.keys.app_command(k) == Some("toggle-fullscreen"));
        // before the picture is up mpv cannot take the fullscreen key: the app handles it (text fields excepted)
        let f_key = !typing && idle && pressed.iter().any(|k| !is_fkey(k) && self.keys.app_command(k) == Some("toggle-fullscreen"));
        // panels and files: the same keys with and without a video
        let (f2, f3, f5, f6) = (hit("open-folder", true), hit("open-file", true), hit("toggle-options", true), hit("toggle-playlist", true));
        let (hit_reopen, hit_top, hit_mini) = (hit("reopen-last", idle), hit("on-top", idle), hit("mini", idle));
        // these never go to mpv as well: the app has acted on them
        let direct = |k: &str| {
            let c = self.keys.app_command(k);
            matches!(c, Some("open-folder" | "open-file" | "toggle-options" | "toggle-playlist")) || is_fkey(k) && c == Some("toggle-fullscreen")
        };
        let to_mpv: Vec<String> = pressed.iter().filter(|k| !direct(k)).cloned().collect();
        if hit_reopen {
            self.send(Cmd::ReopenLast);
        }
        if f2 {
            self.open_dialog(true);
        }
        if f3 {
            self.open_dialog(false);
        }
        if f5 {
            self.settings.left_open = !self.settings.left_open;
        }
        if f6 {
            self.settings.right_open = !self.settings.right_open;
        }
        // Ctrl+V outside a text field, or "Open > Link or path from the clipboard"
        let pasted: Vec<String> = ui.input(|i| i.events.iter().filter_map(|e| if let egui::Event::Paste(t) = e { Some(t.clone()) } else { None }).collect());
        if !pasted.is_empty() && (self.paste_open || !ctx.egui_wants_keyboard_input()) && !self.paste_request {
            self.paste_open = false;
            self.settings.right_open = true;
            for text in pasted {
                self.send(Cmd::Add(text));
            }
        }
        if f11 || f_key {
            self.send(Cmd::Fullscreen(!want_fs));
        }
        // while a picture is up Esc goes to mpv (closes its menu first, else "tqp exit-fullscreen")
        if esc && want_fs && !(playing && v.started) {
            self.send(Cmd::Fullscreen(false));
        }
        self.set_fullscreen(&ctx, want_fs);

        // keys go to mpv unless a text field is in use; pointing at the video ends text entry
        if playing && v.started {
            if self.video.as_ref().is_some_and(|vw| vw.hovered()) && ctx.egui_wants_keyboard_input() {
                ctx.memory_mut(|m| {
                    if let Some(id) = m.focused() {
                        m.surrender_focus(id);
                    }
                });
            }
            if !ctx.egui_wants_keyboard_input() {
                for key in to_mpv {
                    self.send(Cmd::Key(key));
                }
            }
        }

        if self.jump.is_some() && !playing {
            self.jump = None;
        }
        if self.fullscreen && self.jump.is_some() {
            egui::Panel::top("jump")
                .frame(egui::Frame::new().fill(BG()).inner_margin(Margin::symmetric(8, 0)))
                .resizable(false)
                .exact_size(44.0)
                .show_separator_line(false)
                .show(ui, |ui| {
                    let bar = ui.max_rect();
                    let rect = egui::Rect::from_center_size(bar.center(), vec2(300.0, 28.0));
                    ui.scope_builder(egui::UiBuilder::new().max_rect(rect).layout(Layout::left_to_right(Align::Center)), |ui| self.jump_field(ui, &v));
                });
        }
        if self.mini.is_some() {
            egui::Panel::top("pip")
                .frame(egui::Frame::new().fill(BG()))
                .resizable(false)
                .exact_size(PIP_STRIP)
                .show_separator_line(false)
                .show(ui, |ui| self.pip_strip(ui, &v));
        }
        if !self.fullscreen && self.mini.is_none() {
            egui::Panel::top("header")
                .frame(egui::Frame::new().fill(BG()).inner_margin(Margin::symmetric(8, 0)))
                .resizable(false)
                .exact_size(44.0)
                .show_separator_line(false)
                .show(ui, |ui| self.header(ui, &v));
            let u = &v.update;
            if self.updated_note || !u.busy.is_empty() || !u.error.is_empty() || (!u.available.is_empty() && !u.later) {
                egui::Panel::top("update")
                    .frame(egui::Frame::new().fill(BG()).inner_margin(Margin::symmetric(12, 4)))
                    .show_separator_line(false)
                    .show(ui, |ui| self.update_bar(ui, &v));
            }
            if !v.mpv_found || !v.shaders_found || !v.message.is_empty() || !v.guard.is_empty() {
                egui::Panel::top("banners")
                    .frame(egui::Frame::new().fill(BG()).inner_margin(Margin::symmetric(12, 8)))
                    .show_separator_line(false)
                    .show(ui, |ui| self.banners(ui, &v));
            }

            // drawers: animated width; the video child follows because egui cannot draw over it
            let drawer = egui::Frame::new().fill(CARD());
            let lt = ctx.animate_bool_with_time(egui::Id::unique("left_drawer"), self.settings.left_open, 0.18);
            if lt > 0.0 {
                egui::Panel::left("options").frame(drawer).resizable(false).show_separator_line(false).exact_size(LEFT_W * lt).show(ui, |ui| {
                    let area = ui.max_rect();
                    ui.set_clip_rect(area);
                    ui.painter().vline(area.right() - 0.5, area.y_range(), Stroke::new(1.0, BORDER()));
                    let full = egui::Rect::from_min_max(egui::pos2(area.right() - LEFT_W, area.top()), area.max).shrink2(vec2(12.0, 0.0));
                    let strip_on = ui.rect_contains_pointer(area) || std::env::var_os("TQP_TEST_HINT").is_some();
                    let (full, strip) = full.split_top_bottom_at_y(full.bottom() - if strip_on { HINT_H } else { 0.0 });
                    take_hint();
                    ui.scope_builder(egui::UiBuilder::new().max_rect(full), |ui| {
                        egui::ScrollArea::vertical().id_salt("options_scroll").auto_shrink([false, false]).show(ui, |ui| {
                            ui.spacing_mut().item_spacing.y = 8.0;
                            ui.add_space(8.0);
                            self.quick(ui, &v);
                            if self.more_header(ui) {
                                self.picture(ui, &v);
                                self.library(ui, &v);
                            }
                            ui.add_space(12.0);
                        });
                    });
                    if strip_on {
                        hint_strip(ui, strip);
                    }
                });
            }

            let rt = ctx.animate_bool_with_time(egui::Id::unique("right_drawer"), self.settings.right_open, 0.18);
            if rt == 0.0 {
                // opening the playlist again brings the current episode back into view
                self.scroll_target = None;
            }
            if rt > 0.0 {
                egui::Panel::right("playlist").frame(drawer).resizable(false).show_separator_line(false).exact_size(RIGHT_W * rt).show(ui, |ui| {
                    let area = ui.max_rect();
                    ui.set_clip_rect(area);
                    ui.painter().vline(area.left() + 0.5, area.y_range(), Stroke::new(1.0, BORDER()));
                    let full = egui::Rect::from_min_size(area.min, vec2(RIGHT_W, area.height())).shrink2(vec2(12.0, 0.0));
                    let strip_on = ui.rect_contains_pointer(area) || std::env::var_os("TQP_TEST_HINT").is_some();
                    let (full, strip) = full.split_top_bottom_at_y(full.bottom() - if strip_on { HINT_H } else { 0.0 });
                    take_hint();
                    ui.scope_builder(egui::UiBuilder::new().max_rect(full), |ui| {
                        ui.spacing_mut().item_spacing.y = 8.0;
                        ui.add_space(8.0);
                        if section_header(ui, "Add", |ui| fold_all_button(ui, RIGHT_SECTIONS)) {
                            self.add_box(ui);
                            if !v.recent.is_empty() {
                                let mut pick = None;
                                egui::ComboBox::from_id_salt("recent").icon(combo_chevron)
                                    .selected_text(muted("Recent"))
                                    .width(ui.available_width())
                                    .show_ui(ui, |ui| {
                                        for (input, name) in &v.recent {
                                            let shown = if name.is_empty() { input.as_str() } else { name.as_str() };
                                            let shown: String = shown.chars().take(60).collect();
                                            if ui.selectable_label(false, shown).clicked() {
                                                pick = Some(input.clone());
                                            }
                                        }
                                    })
                                    .response
                                    .tip("Files, folders and torrents opened lately. Choose one to add it to the playlist again. Ctrl+Y adds the most recent one that is not in the playlist.");
                                if let Some(input) = pick {
                                    self.send(Cmd::Add(input));
                                }
                            }
                        }
                        divider(ui);
                        if !v.sources.is_empty() {
                            let count = v.sources.len();
                            if section_header(ui, "Torrents", |ui| {
                                ui.label(muted(format!("{count}")));
                            }) {
                                egui::ScrollArea::vertical().id_salt("torrents_scroll").max_height(300.0).show(ui, |ui| {
                                    self.torrents(ui, &v);
                                });
                            }
                            divider(ui);
                        }
                        self.playlist(ui, &v);
                    });
                    if strip_on {
                        hint_strip(ui, strip);
                    }
                });
            }
        }

        // Ctrl+T without a video (with one, mpv sends "on-top")
        if hit_top {
            self.toggle_on_top(&ctx);
        }
        if hit_mini || std::mem::take(&mut self.pip_click) {
            self.toggle_mini(&ctx);
        }
        // a video that starts during the countdown cancels it (the view can still show the old one for a frame)
        if !playing {
            self.countdown_idle = true;
        } else if self.countdown_idle {
            self.countdown = None;
        }
        let mut video_rect = None;
        egui::CentralPanel::no_frame().show(ui, |ui| {
            let rect = ui.max_rect();
            self.video_area = rect.size();
            if self.countdown.is_some() {
                ui.painter().rect_filled(rect, CornerRadius::ZERO, WELL());
                self.countdown_card(ui);
                return;
            }
            self.choose.retain(|id, _| v.choosing.iter().any(|c| c.id == *id));
            if let Some(c) = v.choosing.first() {
                ui.painter().rect_filled(rect, CornerRadius::ZERO, WELL());
                self.choose_dialog(ui, &v, c);
                return;
            }
            match v.playing {
                Some(_) if v.started => {
                    ui.painter().rect_filled(rect, CornerRadius::ZERO, Color32::BLACK);
                    let ppp = ctx.pixels_per_point();
                    video_rect = Some([
                        (rect.min.x * ppp).round() as i32,
                        (rect.min.y * ppp).round() as i32,
                        (rect.width() * ppp).round() as i32,
                        (rect.height() * ppp).round() as i32,
                    ]);
                }
                Some(id) => {
                    ui.painter().rect_filled(rect, CornerRadius::ZERO, WELL());
                    self.buffering_card(ui, &v, id);
                }
                None => {
                    ui.painter().rect_filled(rect, CornerRadius::ZERO, WELL());
                    self.idle_card(ui, &v);
                }
            }
        });
        if let Some(vw) = &mut self.video {
            if vw.place(video_rect) && v.paused {
                self.send(Cmd::Redraw);
            }
        }
        // leaving fullscreen: the window system puts back its own idea of the old rectangle
        // (wrong for a snapped window), so the remembered one is applied once it is done
        if let (Some((rect, zoomed)), Some(t)) = (self.fs_restore, self.fs_at) {
            let left = ui.input(|i| !i.viewport().fullscreen.unwrap_or(false));
            if left && t.elapsed() > Duration::from_millis(60) {
                if let Some(vw) = &self.video {
                    vw.restore_app(rect, zoomed);
                    if t.elapsed() > Duration::from_millis(500) || vw.app_rect() == (rect, zoomed) {
                        self.fs_restore = None;
                    }
                }
            }
            if t.elapsed() > Duration::from_millis(1100) {
                self.fs_restore = None;
            }
        }
        // in fullscreen: the frame goes away a frame later, so the window is put over the screen again until it stays
        if self.fullscreen && self.fs_at.is_some() && !test_bg() {
            if let Some(vw) = &self.video {
                vw.fill_monitor();
            }
        }
        // the Windows media panel follows the episode that plays
        if let Some(tx) = &self.panel {
            let np = now_playing(&v, self.settings.media_panel);
            if np != self.panel_shown {
                if tx.send(np.clone()).is_err() {
                    self.panel = None;
                }
                self.panel_shown = np;
            }
        }
        // fullscreen: above the taskbar while the app is in front; back to the user's
        // "on top" choice when fullscreen ends or another app comes forward
        if !test_bg() {
            if let Some(vw) = &self.video {
                if self.fullscreen {
                    let front = vw.is_foreground();
                    vw.set_topmost(front || self.on_top);
                    // once the window has settled over the screen, let the taskbar see it activated
                    if front && !self.fs_nudged && self.fs_at.is_some_and(|t| t.elapsed() > Duration::from_millis(300)) {
                        self.fs_nudged = true;
                        vw.mark_fullscreen(true);
                        vw.reactivate();
                    }
                    if front {
                        ctx.request_repaint_after(Duration::from_millis(250));
                    }
                } else if self.fs_at.is_some() && self.mini.is_none() {
                    vw.set_topmost(self.on_top);
                }
            }
        }
        // after a fullscreen change the window settles over a few frames: keep following it
        if let Some(t) = self.fs_at {
            if t.elapsed() < Duration::from_millis(1200) {
                ctx.request_repaint();
            } else {
                self.fs_at = None;
                self.send(Cmd::Redraw);
            }
        }

        self.settings.collapsed = COLLAPSED.with(|c| c.borrow().clone());
        // remember the window rectangle once it has been still for a second
        let test = test_bg();
        let rect = ui.input(|i| {
            let vp = i.viewport();
            let plain = !vp.fullscreen.unwrap_or(false) && !vp.maximized.unwrap_or(false) && !vp.minimized.unwrap_or(false);
            match (vp.outer_rect, vp.inner_rect) {
                (Some(o), Some(inner)) if plain => Some([o.min.x, o.min.y, inner.width(), inner.height()]),
                _ => None,
            }
        });
        if let Some(r) = rect.filter(|_| !test && !self.fullscreen && self.mini.is_none()) {
            match self.win_seen {
                Some((seen, since)) if seen == r => {
                    if since.elapsed() >= Duration::from_secs(1) && self.settings.window != Some(r) {
                        self.settings.window = Some(r);
                    }
                }
                _ => {
                    self.win_seen = Some((r, std::time::Instant::now()));
                    ctx.request_repaint_after(Duration::from_millis(1100));
                }
            }
        }

        if self.settings != self.sent {
            self.sent = self.settings.clone();
            self.send(Cmd::Settings(self.settings.clone()));
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.send(Cmd::Quit);
        std::thread::sleep(Duration::from_millis(400));
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn media_panel_titles_drop_the_video_extension() {
        assert_eq!(super::without_video_ext("Show - 01.mkv"), "Show - 01");
        assert_eq!(super::without_video_ext("Show - 01.MP4"), "Show - 01");
        assert_eq!(super::without_video_ext("Vol. 2 The return"), "Vol. 2 The return");
        assert_eq!(super::without_video_ext(".mkv"), ".mkv");
    }

    use super::*;

    #[test]
    fn pip_resize_keeps_the_shape_and_the_bottom_corner() {
        // 480 x 270 picture plus a 22 px strip, at (1000, 600)
        let start = [1000, 600, 480, 292];
        // right end dragged 160 px right: wider, bottom left corner stays
        let r = pip_resize(start, 160, false, 22, 240, 3840);
        assert_eq!(r, [1000, 510, 640, 382]);
        assert_eq!(r[1] + r[3], 600 + 292);
        // left end dragged 160 px left: wider, bottom right corner stays
        let r = pip_resize(start, -160, true, 22, 240, 3840);
        assert_eq!(r, [840, 510, 640, 382]);
        assert_eq!(r[0] + r[2], 1000 + 480);
        // never smaller than the minimum
        let r = pip_resize(start, -1000, false, 22, 240, 3840);
        assert_eq!(r[2], 240);
    }

    #[test]
    fn fullscreen_is_one_pixel_taller_than_the_screen() {
        // never exactly the screen: that size lets the driver skip the video window (black picture)
        assert_eq!(video::fullscreen_rect([0, 0, 1920, 1080]), [0, 0, 1920, 1081]);
        assert_eq!(video::fullscreen_rect([-1920, 0, 1920, 1080]), [-1920, 0, 1920, 1081]);
    }

    #[test]
    fn pip_starts_in_the_bottom_right_corner() {
        let p = pip_corner(vec2(1920.0, 1080.0), vec2(480.0, 292.0));
        assert_eq!((p.x, p.y), (1416.0, 716.0));
        // a screen smaller than the window: never off the top left
        let p = pip_corner(vec2(300.0, 200.0), vec2(480.0, 292.0));
        assert_eq!((p.x, p.y), (0.0, 0.0));
    }

    #[test]
    fn numpad_digits_get_their_own_names() {
        let mut names = vec!["4".to_string(), "Ctrl+6".to_string(), "5".to_string(), "LEFT".to_string(), "F5".to_string()];
        // numpad 4 and numpad 6 are held; "5" comes from the digit row
        numpad_names(&mut names, |vk| matches!(vk, 0x64 | 0x66 | 0x35));
        assert_eq!(names, ["KP4", "Ctrl+KP6", "5", "LEFT", "F5"]);
        // both keys of one digit held: the name stays as it is
        let mut both = vec!["1".to_string()];
        numpad_names(&mut both, |vk| matches!(vk, 0x61 | 0x31));
        assert_eq!(both, ["1"]);
    }
}
