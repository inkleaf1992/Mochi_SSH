//! 原生终端视图：vt100 解析 + egui 自绘网格 + 键盘/IME 输入编码。
use crate::theme::{ansi_color, Palette};
use eframe::egui::{self, Align2, Color32, FontId, Pos2, Rect, Sense, Stroke, Vec2};

pub struct TermOutput {
    pub input: Vec<u8>,
    pub resized: Option<(u16, u16)>,
    pub copy: Option<String>,
    pub paste: bool,
}

pub struct TerminalView {
    pub parser: vt100::Parser,
    pub cols: u16,
    pub rows: u16,
    pub scroll: usize,
    sel_start: Option<(u16, u16)>,
    sel_end: Option<(u16, u16)>,
}

impl TerminalView {
    pub fn new(cols: u16, rows: u16) -> Self {
        Self {
            parser: vt100::Parser::new(rows.max(5), cols.max(20), 5000),
            cols: cols.max(20),
            rows: rows.max(5),
            scroll: 0,
            sel_start: None,
            sel_end: None,
        }
    }

    pub fn process(&mut self, text: &str) {
        self.parser.process(text.as_bytes());
    }

    /// 最近 `count` 行文本（用于 AI 上下文/命令历史辅助）。
    pub fn last_lines(&self, count: usize) -> String {
        let contents = self.parser.screen().contents();
        let lines: Vec<&str> = contents.lines().collect();
        let start = lines.len().saturating_sub(count);
        lines[start..].join("\n")
    }

    fn selection_text(&self) -> Option<String> {
        let (a, b) = (self.sel_start?, self.sel_end?);
        let ((sr, sc), (er, ec)) = if a <= b { (a, b) } else { (b, a) };
        let screen = self.parser.screen();
        let mut out = String::new();
        for row in sr..=er.min(self.rows.saturating_sub(1)) {
            let (c0, c1) = if row == sr && row == er {
                (sc, ec)
            } else if row == sr {
                (sc, self.cols.saturating_sub(1))
            } else if row == er {
                (0, ec)
            } else {
                (0, self.cols.saturating_sub(1))
            };
            let mut line = String::new();
            for col in c0..=c1 {
                if let Some(cell) = screen.cell(row, col) {
                    let text = cell.contents();
                    if text.is_empty() {
                        line.push(' ');
                    } else {
                        line.push_str(text);
                    }
                }
            }
            out.push_str(line.trim_end());
            if row != er {
                out.push('\n');
            }
        }
        if out.is_empty() {
            None
        } else {
            Some(out)
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn pos_to_cell(
        &self,
        pos: Pos2,
        origin: Pos2,
        pad: f32,
        cell_w: f32,
        cell_h: f32,
    ) -> (u16, u16) {
        let col = (((pos.x - origin.x - pad) / cell_w).floor() as i32)
            .clamp(0, self.cols as i32 - 1) as u16;
        let row = (((pos.y - origin.y - pad) / cell_h).floor() as i32)
            .clamp(0, self.rows as i32 - 1) as u16;
        (row, col)
    }

    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        pal: &Palette,
        font_size: f32,
        allow_input: bool,
    ) -> TermOutput {
        let mut out = TermOutput {
            input: Vec::new(),
            resized: None,
            copy: None,
            paste: false,
        };
        let mut focused = false;
        let avail = ui.available_size();
        let (rect, response) = ui.allocate_exact_size(avail, Sense::click_and_drag());
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 0.0, pal.terminal_bg);

        let cell_w = (font_size * 0.6).max(4.0);
        let cell_h = (font_size * 1.3).max(8.0);
        let pad = 4.0;
        let cols = (((rect.width() - pad * 2.0) / cell_w).floor() as i32).clamp(20, 400) as u16;
        let rows = (((rect.height() - pad * 2.0) / cell_h).floor() as i32).clamp(5, 200) as u16;
        if cols != self.cols || rows != self.rows {
            self.cols = cols;
            self.rows = rows;
            self.parser.set_size(rows, cols);
            out.resized = Some((cols, rows));
        }

        if response.clicked() || response.drag_started() {
            response.request_focus();
        }
        focused = response.has_focus();

        if response.hovered() {
            let dy = ui.input(|i| i.raw_scroll_delta.y);
            if dy.abs() > 0.5 {
                let mut step = (dy / cell_h).round() as i32;
                if step == 0 {
                    step = if dy > 0.0 { 1 } else { -1 };
                }
                let next = (self.scroll as i32 + step).clamp(0, 5000) as usize;
                self.scroll = next;
            }
        }
        self.parser.screen_mut().set_scrollback(self.scroll);

        if let Some(pos) = response.interact_pointer_pos() {
            if response.drag_started() || response.dragged() {
                let cell = self.pos_to_cell(pos, rect.min, pad, cell_w, cell_h);
                if response.drag_started() {
                    self.sel_start = Some(cell);
                }
                if self.sel_start.is_some() {
                    self.sel_end = Some(cell);
                }
            } else if response.clicked() && self.sel_start.is_some() {
                self.sel_start = None;
                self.sel_end = None;
            }
        }

        let (crow, ccol) = self.parser.screen().cursor_position();
        let cursor_hidden = self.parser.screen().hide_cursor();
        if let (Some(a), Some(b)) = (self.sel_start, self.sel_end) {
            let ((sr, sc), (er, ec)) = if a <= b { (a, b) } else { (b, a) };
            for row in sr..=er.min(rows.saturating_sub(1)) {
                let c0 = if row == sr { sc } else { 0 };
                let c1 = if row == er {
                    ec
                } else {
                    cols.saturating_sub(1)
                };
                let x0 = rect.min.x + pad + c0 as f32 * cell_w;
                let x1 = rect.min.x + pad + (c1 as f32 + 1.0) * cell_w;
                let y0 = rect.min.y + pad + row as f32 * cell_h;
                painter.rect_filled(
                    Rect::from_min_max(Pos2::new(x0, y0), Pos2::new(x1, y0 + cell_h)),
                    0.0,
                    pal.selection,
                );
            }
        }

        {
            let screen = self.parser.screen();
            for row in 0..rows {
                for col in 0..cols {
                    let Some(cell) = screen.cell(row, col) else {
                        continue;
                    };
                    let text = cell.contents();
                    let inverse = cell.inverse();
                    let raw_fg = match cell.fgcolor() {
                        vt100::Color::Default => pal.terminal_fg,
                        vt100::Color::Idx(index) => ansi_color(index, pal),
                        vt100::Color::Rgb(r, g, b) => Color32::from_rgb(r, g, b),
                    };
                    let raw_bg = match cell.bgcolor() {
                        vt100::Color::Default => None,
                        vt100::Color::Idx(index) => Some(ansi_color(index, pal)),
                        vt100::Color::Rgb(r, g, b) => Some(Color32::from_rgb(r, g, b)),
                    };
                    let (fg, bg) = if inverse {
                        (raw_bg.unwrap_or(pal.terminal_bg), Some(raw_fg))
                    } else {
                        (raw_fg, raw_bg)
                    };
                    let x = rect.min.x + pad + col as f32 * cell_w;
                    let y = rect.min.y + pad + row as f32 * cell_h;
                    if let Some(bg) = bg {
                        painter.rect_filled(
                            Rect::from_min_size(Pos2::new(x, y), Vec2::new(cell_w, cell_h)),
                            0.0,
                            bg,
                        );
                    }
                    if text.is_empty() || text == " " {
                        continue;
                    }
                    painter.text(
                        Pos2::new(x, y),
                        Align2::LEFT_TOP,
                        text,
                        FontId::monospace(font_size),
                        fg,
                    );
                    if cell.underline() {
                        painter.line_segment(
                            [
                                Pos2::new(x, y + cell_h - 1.5),
                                Pos2::new(x + cell_w, y + cell_h - 1.5),
                            ],
                            Stroke::new(1.0, fg),
                        );
                    }
                }
            }
        }

        if focused && !cursor_hidden && self.scroll == 0 && crow < rows && ccol < cols {
            let x = rect.min.x + pad + ccol as f32 * cell_w;
            let y = rect.min.y + pad + crow as f32 * cell_h;
            let cursor_rect = Rect::from_min_size(Pos2::new(x, y), Vec2::new(cell_w, cell_h));
            painter.rect_stroke(cursor_rect, 0.0, Stroke::new(1.5, pal.cursor));
        }

        if allow_input && focused {
            let ctrl_held = ui.input(|i| i.modifiers.ctrl);
            let alt_held = ui.input(|i| i.modifiers.alt);
            let events = ui.input(|i| i.events.clone());
            for event in events {
                match event {
                    egui::Event::Text(text) => {
                        if !ctrl_held && !alt_held && !text.is_empty() {
                            out.input.extend_from_slice(text.as_bytes());
                        }
                    }
                    egui::Event::Paste(text) => out.input.extend_from_slice(text.as_bytes()),
                    egui::Event::Ime(ime) => {
                        if let egui::ImeEvent::Commit(text) = ime {
                            out.input.extend_from_slice(text.as_bytes());
                        }
                    }
                    egui::Event::Key {
                        key,
                        pressed: true,
                        modifiers,
                        ..
                    } => {
                        if modifiers.ctrl && modifiers.shift && key == egui::Key::C {
                            out.copy = self.selection_text();
                        } else if modifiers.ctrl && modifiers.shift && key == egui::Key::V {
                            out.paste = true;
                        } else if let Some(bytes) = key_to_bytes(key, modifiers) {
                            out.input.extend_from_slice(&bytes);
                        }
                    }
                    _ => {}
                }
            }
        }

        if !out.input.is_empty() || out.paste {
            self.scroll = 0;
            self.parser.screen_mut().set_scrollback(0);
        }
        out
    }
}

fn ctrl_byte(key: egui::Key) -> Option<u8> {
    use egui::Key::*;
    let byte = match key {
        A => 1,
        B => 2,
        C => 3,
        D => 4,
        E => 5,
        F => 6,
        G => 7,
        H => 8,
        I => 9,
        J => 10,
        K => 11,
        L => 12,
        M => 13,
        N => 14,
        O => 15,
        P => 16,
        Q => 17,
        R => 18,
        S => 19,
        T => 20,
        U => 21,
        V => 22,
        W => 23,
        X => 24,
        Y => 25,
        Z => 26,
        Space => 0,
        _ => return None,
    };
    Some(byte)
}

fn key_to_bytes(key: egui::Key, modifiers: egui::Modifiers) -> Option<Vec<u8>> {
    use egui::Key::*;
    if modifiers.ctrl && !modifiers.alt {
        if let Some(byte) = ctrl_byte(key) {
            return Some(vec![byte]);
        }
    }
    let sequence: &[u8] = match key {
        Enter => b"\r",
        Backspace => b"\x7f",
        Tab => b"\t",
        Escape => b"\x1b",
        ArrowUp => b"\x1b[A",
        ArrowDown => b"\x1b[B",
        ArrowRight => b"\x1b[C",
        ArrowLeft => b"\x1b[D",
        Home => b"\x1b[H",
        End => b"\x1b[F",
        PageUp => b"\x1b[5~",
        PageDown => b"\x1b[6~",
        Delete => b"\x1b[3~",
        Insert => b"\x1b[2~",
        F1 => b"\x1bOP",
        F2 => b"\x1bOQ",
        F3 => b"\x1bOR",
        F4 => b"\x1bOS",
        F5 => b"\x1b[15~",
        F6 => b"\x1b[17~",
        F7 => b"\x1b[18~",
        F8 => b"\x1b[19~",
        F9 => b"\x1b[20~",
        F10 => b"\x1b[21~",
        F11 => b"\x1b[23~",
        F12 => b"\x1b[24~",
        _ => return None,
    };
    let mut out = sequence.to_vec();
    if modifiers.alt && !modifiers.ctrl {
        out.insert(0, 0x1b);
    }
    Some(out)
}
