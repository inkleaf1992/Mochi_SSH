use eframe::egui::{self, Color32, Stroke};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ThemeKind {
    Mochi,
    Night,
    Mint,
}

impl ThemeKind {
    pub fn from_id(id: &str) -> Self {
        match id {
            "night" => Self::Night,
            "mint" => Self::Mint,
            _ => Self::Mochi,
        }
    }
    pub fn dark(self) -> bool {
        matches!(self, Self::Night)
    }
}

#[derive(Clone)]
pub struct Palette {
    pub bg: Color32,
    pub surface: Color32,
    pub sidebar: Color32,
    pub border: Color32,
    pub text: Color32,
    pub muted: Color32,
    pub accent: Color32,
    pub accent_soft: Color32,
    pub terminal_bg: Color32,
    pub terminal_fg: Color32,
    pub cursor: Color32,
    pub selection: Color32,
    pub ansi: [Color32; 16],
}

fn rgb(hex: u32) -> Color32 {
    Color32::from_rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

pub fn palette(kind: ThemeKind) -> Palette {
    match kind {
        ThemeKind::Mochi => Palette {
            bg: rgb(0xfbf9f7),
            surface: rgb(0xfffdfc),
            sidebar: rgb(0xf7f3f1),
            border: rgb(0xe9e1df),
            text: rgb(0x48414d),
            muted: rgb(0x79707c),
            accent: rgb(0xa44d70),
            accent_soft: rgb(0xf6e4eb),
            terminal_bg: rgb(0xfcfaf8),
            terminal_fg: rgb(0x49404e),
            cursor: rgb(0xa44d70),
            selection: Color32::from_rgba_unmultiplied(0xdc, 0xb2, 0xc5, 0x80),
            ansi: [
                rgb(0x4a4050),
                rgb(0xac4168),
                rgb(0x3b805e),
                rgb(0x936a27),
                rgb(0x5d6bb3),
                rgb(0x9755aa),
                rgb(0x337c86),
                rgb(0xd8cbd5),
                rgb(0x87768e),
                rgb(0xc2537a),
                rgb(0x448b68),
                rgb(0x9a742c),
                rgb(0x6c79bd),
                rgb(0xa164b3),
                rgb(0x34838d),
                rgb(0xf4ebf0),
            ],
        },
        ThemeKind::Night => Palette {
            bg: rgb(0x25222e),
            surface: rgb(0x2b2835),
            sidebar: rgb(0x292532),
            border: rgb(0x42394c),
            text: rgb(0xeee3ed),
            muted: rgb(0xb8aabb),
            accent: rgb(0xdb9aba),
            accent_soft: rgb(0x4b354b),
            terminal_bg: rgb(0x23212c),
            terminal_fg: rgb(0xede0ef),
            cursor: rgb(0xe8a1c3),
            selection: Color32::from_rgba_unmultiplied(0xa7, 0x6c, 0x9a, 0x60),
            ansi: [
                rgb(0x51465a),
                rgb(0xf08eab),
                rgb(0xa1d0ab),
                rgb(0xedc895),
                rgb(0xb3b5ee),
                rgb(0xd3aceb),
                rgb(0x9bd9da),
                rgb(0xe9e0ec),
                rgb(0xa091ae),
                rgb(0xffadbd),
                rgb(0xb9e9c1),
                rgb(0xffe0ac),
                rgb(0xced1ff),
                rgb(0xeac6ff),
                rgb(0xb9f0ef),
                rgb(0xffffff),
            ],
        },
        ThemeKind::Mint => Palette {
            bg: rgb(0xf6faf7),
            surface: rgb(0xfdfffd),
            sidebar: rgb(0xedf4ef),
            border: rgb(0xdce7df),
            text: rgb(0x394b40),
            muted: rgb(0x62776a),
            accent: rgb(0x47775f),
            accent_soft: rgb(0xe0eee4),
            terminal_bg: rgb(0xf8fcf9),
            terminal_fg: rgb(0x394b40),
            cursor: rgb(0x47775f),
            selection: Color32::from_rgba_unmultiplied(0xba, 0xdc, 0xc5, 0x80),
            ansi: [
                rgb(0x3f5147),
                rgb(0xa94764),
                rgb(0x347753),
                rgb(0x8e6b24),
                rgb(0x5a6eab),
                rgb(0x8d5a9f),
                rgb(0x2d7980),
                rgb(0xceddd2),
                rgb(0x788d7c),
                rgb(0xb94a6b),
                rgb(0x33825a),
                rgb(0x947022),
                rgb(0x5e78b9),
                rgb(0xa06bae),
                rgb(0x34818b),
                rgb(0xeff9f2),
            ],
        },
    }
}

pub fn ansi_color(index: u8, pal: &Palette) -> Color32 {
    let idx = index as usize;
    if idx < 16 {
        pal.ansi[idx]
    } else if idx < 232 {
        let n = (idx - 16) as u8;
        let r = if n / 36 > 0 { 55 + (n / 36) * 40 } else { 0 };
        let g = if (n / 6) % 6 > 0 { 55 + ((n / 6) % 6) * 40 } else { 0 };
        let b = if n % 6 > 0 { 55 + (n % 6) * 40 } else { 0 };
        Color32::from_rgb(r, g, b)
    } else {
        let v = 8 + (idx as u8 - 232) * 10;
        Color32::from_rgb(v, v, v)
    }
}

pub fn apply(ctx: &egui::Context, kind: ThemeKind) {
    let pal = palette(kind);
    let mut visuals = if kind.dark() {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };
    visuals.panel_fill = pal.bg;
    visuals.window_fill = pal.surface;
    visuals.extreme_bg_color = pal.terminal_bg;
    visuals.faint_bg_color = pal.sidebar;
    visuals.override_text_color = Some(pal.text);
    visuals.selection.bg_fill = pal.accent_soft;
    visuals.selection.stroke = Stroke::new(1.0, pal.accent);
    visuals.hyperlink_color = pal.accent;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, pal.border);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, pal.text);
    visuals.widgets.inactive.bg_fill = pal.surface;
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, pal.text);
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, pal.border);
    visuals.widgets.hovered.bg_fill = pal.accent_soft;
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, pal.accent);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, pal.accent);
    visuals.widgets.active.bg_fill = pal.accent_soft;
    visuals.widgets.active.fg_stroke = Stroke::new(1.0, pal.accent);
    visuals.window_stroke = Stroke::new(1.0, pal.border);
    ctx.set_visuals(visuals);
}
