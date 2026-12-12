//! Colours of the window: a dark and a light set, and an accent colour the user can pick.
//! Text colours and the accent keep a contrast of at least 4.5:1 on the surfaces text stands on.

use eframe::egui::Color32;
use std::cell::Cell;

/// Lowest contrast the app accepts for text.
pub const MIN_CONTRAST: f32 = 4.5;
/// The accent the app ships with.
pub const DEFAULT_ACCENT: [u8; 3] = [255, 138, 61];
/// Accent colours offered next to the picker: name and colour.
pub const ACCENTS: &[(&str, [u8; 3])] =
    &[("Orange", DEFAULT_ACCENT), ("Blue", [76, 141, 255]), ("Green", [63, 185, 80]), ("Teal", [43, 179, 163]), ("Purple", [167, 139, 250]), ("Pink", [242, 107, 181]), ("Red", [242, 85, 90])];

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pal {
    pub bg: Color32,
    pub card: Color32,
    pub card_hi: Color32,
    pub border: Color32,
    pub widget: Color32,
    pub widget_hover: Color32,
    pub well: Color32,
    pub accent: Color32,
    /// Accent as the fill of buttons, switches and tick boxes.
    pub fill: Color32,
    /// Text and ticks on that fill.
    pub on_accent: Color32,
    pub text: Color32,
    pub muted: Color32,
    pub help: Color32,
    pub tert: Color32,
    pub blue: Color32,
    /// Outlines of inactive controls (not text).
    pub faint: Color32,
    pub hover: Color32,
    pub accent_tint: Color32,
    pub red: Color32,
    pub green: Color32,
    /// Text of a control under the pointer.
    pub strong: Color32,
    pub hover_line: Color32,
    pub pressed: Color32,
    /// Slider handle.
    pub knob: Color32,
    pub switch_off: Color32,
    pub switch_off_hover: Color32,
    pub err_bg: Color32,
    pub err_line: Color32,
    pub err_text: Color32,
}

const fn rgb(r: u8, g: u8, b: u8) -> Color32 {
    Color32::from_rgb(r, g, b)
}

fn luminance(c: Color32) -> f32 {
    let lin = |v: u8| {
        let v = v as f32 / 255.0;
        if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
    };
    0.2126 * lin(c.r()) + 0.7152 * lin(c.g()) + 0.0722 * lin(c.b())
}

/// WCAG contrast ratio of two colours, 1 to 21.
pub fn contrast(a: Color32, b: Color32) -> f32 {
    let (x, y) = (luminance(a), luminance(b));
    (x.max(y) + 0.05) / (x.min(y) + 0.05)
}

fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let m = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    rgb(m(a.r(), b.r()), m(a.g(), b.g()), m(a.b(), b.b()))
}

/// "#rrggbb" -> colour. Anything else: None (the default accent is used).
pub fn parse_hex(text: &str) -> Option<[u8; 3]> {
    let t = text.trim().trim_start_matches('#');
    if t.len() != 6 || !t.is_ascii() {
        return None;
    }
    let p = |i: usize| u8::from_str_radix(&t[i..i + 2], 16).ok();
    Some([p(0)?, p(2)?, p(4)?])
}

pub fn to_hex(c: [u8; 3]) -> String {
    format!("#{:02x}{:02x}{:02x}", c[0], c[1], c[2])
}

impl Pal {
    /// Surfaces that text and the accent stand on.
    pub fn surfaces(&self) -> [Color32; 6] {
        [self.bg, self.card, self.card_hi, self.widget, self.hover, self.well]
    }

    /// Lowest contrast of a colour over those surfaces.
    pub fn worst(&self, c: Color32) -> f32 {
        self.surfaces().iter().map(|s| contrast(c, *s)).fold(f32::MAX, f32::min)
    }
}

/// The colour set for a mode and an accent. The picked accent is made lighter (dark mode) or
/// darker (light mode) step by step until it has the contrast text needs.
pub fn palette(light: bool, accent: Option<[u8; 3]>) -> Pal {
    let mut p = if light {
        Pal {
            bg: rgb(244, 245, 248),
            card: rgb(255, 255, 255),
            card_hi: rgb(236, 238, 243),
            border: rgb(212, 215, 224),
            widget: rgb(228, 231, 238),
            widget_hover: rgb(212, 216, 226),
            well: rgb(233, 235, 241),
            accent: rgb(0, 0, 0),
            fill: rgb(0, 0, 0),
            on_accent: rgb(255, 255, 255),
            text: rgb(24, 26, 32),
            muted: rgb(74, 80, 96),
            help: rgb(54, 59, 74),
            tert: rgb(84, 90, 106),
            blue: rgb(28, 78, 200),
            faint: rgb(150, 156, 172),
            hover: rgb(234, 236, 242),
            accent_tint: rgb(0, 0, 0),
            red: rgb(184, 28, 28),
            green: rgb(16, 108, 50),
            strong: rgb(8, 9, 12),
            hover_line: rgb(160, 166, 182),
            pressed: rgb(196, 201, 214),
            knob: rgb(0, 0, 0),
            switch_off: rgb(150, 156, 172),
            switch_off_hover: rgb(130, 136, 152),
            err_bg: rgb(254, 228, 228),
            err_line: rgb(236, 160, 160),
            err_text: rgb(140, 24, 24),
        }
    } else {
        Pal {
            bg: rgb(11, 12, 16),
            card: rgb(19, 21, 27),
            card_hi: rgb(27, 30, 38),
            border: rgb(36, 38, 46),
            widget: rgb(30, 33, 41),
            widget_hover: rgb(42, 46, 56),
            well: rgb(8, 9, 12),
            accent: rgb(0, 0, 0),
            fill: rgb(0, 0, 0),
            on_accent: rgb(28, 16, 6),
            text: rgb(232, 234, 240),
            muted: rgb(160, 165, 180),
            help: rgb(196, 200, 212),
            tert: rgb(134, 139, 156),
            blue: rgb(110, 168, 255),
            faint: rgb(92, 97, 112),
            hover: rgb(28, 30, 37),
            accent_tint: rgb(38, 29, 24),
            red: rgb(244, 104, 104),
            green: rgb(110, 210, 140),
            strong: rgb(255, 255, 255),
            hover_line: rgb(70, 78, 96),
            pressed: rgb(60, 66, 82),
            knob: rgb(255, 255, 255),
            switch_off: rgb(42, 46, 56),
            switch_off_hover: rgb(58, 62, 74),
            err_bg: rgb(52, 26, 28),
            err_line: rgb(110, 50, 52),
            err_text: rgb(255, 190, 186),
        }
    };
    let picked = accent.unwrap_or(DEFAULT_ACCENT);
    let base = rgb(picked[0], picked[1], picked[2]);
    let toward = if light { rgb(0, 0, 0) } else { rgb(255, 255, 255) };
    p.accent = (0..=50).map(|i| mix(base, toward, i as f32 / 50.0)).find(|c| p.worst(*c) >= MIN_CONTRAST).unwrap_or(toward);
    // a fill is a shape, not text: 3:1 against the panels is enough, so it stays closer to the picked colour
    p.fill = if light { (0..=50).map(|i| mix(base, toward, i as f32 / 50.0)).find(|c| p.worst(*c) >= 3.0).unwrap_or(toward) } else { p.accent };
    if light || picked != DEFAULT_ACCENT {
        let (dark, white) = (rgb(0, 0, 0), rgb(255, 255, 255));
        p.on_accent = if contrast(dark, p.fill) >= contrast(white, p.fill) { dark } else { white };
        p.accent_tint = mix(p.card, p.accent, if light { 0.12 } else { 0.09 });
    }
    if light {
        p.knob = p.fill;
    }
    p
}

thread_local! {
    static PAL: Cell<Pal> = Cell::new(palette(false, None));
}

/// The colour set in use (window thread).
pub fn pal() -> Pal {
    PAL.with(|p| p.get())
}

pub fn set(p: Pal) {
    PAL.with(|c| c.set(p));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_and_accent_keep_their_contrast() {
        let mut report = String::new();
        let picks: Vec<Option<[u8; 3]>> = std::iter::once(None)
            .chain(ACCENTS.iter().map(|a| Some(a.1)))
            .chain([[0, 0, 0], [255, 255, 255], [128, 128, 128], [255, 255, 0], [0, 0, 255], [40, 10, 60]].map(Some))
            .collect();
        for light in [false, true] {
            for (i, pick) in picks.iter().enumerate() {
                let p = palette(light, *pick);
                let rows = [
                    ("body text", p.text),
                    ("secondary text", p.muted),
                    ("help text", p.help),
                    ("small labels", p.tert),
                    ("accent", p.accent),
                    ("red", p.red),
                    ("green", p.green),
                    ("blue", p.blue),
                ];
                for (name, c) in rows {
                    assert!(p.worst(c) >= MIN_CONTRAST, "{name} in {} mode, accent {pick:?}: {:.2}", if light { "light" } else { "dark" }, p.worst(c));
                    if i == 0 {
                        report += &format!("{} mode, {name}: {:.1}:1 at worst, {:.1}:1 on the panel background\n", if light { "light" } else { "dark" }, p.worst(c), contrast(c, p.bg));
                    }
                }
                let on = contrast(p.on_accent, p.fill);
                assert!(p.worst(p.fill) >= 3.0, "fill, light {light}, accent {pick:?}: {:.2}", p.worst(p.fill));
                assert!(on >= MIN_CONTRAST, "text on accent, light {light}, accent {pick:?}: {on:.2}");
                assert!(contrast(p.strong, p.widget_hover) >= MIN_CONTRAST && contrast(p.text, p.accent_tint) >= MIN_CONTRAST && contrast(p.err_text, p.err_bg) >= MIN_CONTRAST);
                if i == 0 {
                    report += &format!("{} mode, text on an accent button: {on:.1}:1; fill against the panels {:.1}:1; accent as text {:?}, as fill {:?}\n", if light { "light" } else { "dark" }, p.worst(p.fill), p.accent, p.fill);
                }
            }
        }
        let _ = std::fs::write(std::env::temp_dir().join("tqp-contrast.txt"), report);
        // the dark set with the default accent is the look the app had before themes
        let d = palette(false, None);
        assert_eq!((d.accent, d.on_accent, d.accent_tint), (rgb(255, 138, 61), rgb(28, 16, 6), rgb(38, 29, 24)));
        assert_eq!(parse_hex("#4C8dff"), Some([76, 141, 255]));
        assert_eq!((parse_hex(""), parse_hex("#12345"), parse_hex("zzzzzz")), (None, None, None));
        assert_eq!(to_hex([76, 141, 255]), "#4c8dff");
    }
}
