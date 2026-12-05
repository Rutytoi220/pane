//! Native GPU compositor view for streamed remote X11 GUI windows (`[APP]`).
//!
//! Each remote window owns a single `egui::TextureHandle`; incoming
//! `HostMsg::GuiWindowDamage` packets are LZ4-decompressed and patched directly
//! into the GPU texture via `TextureHandle::set_partial` without reallocating.

use egui::{
    Color32, ColorImage, Event, EventFilter, Key, PointerButton, Pos2, Rect, Sense, Stroke, StrokeKind, TextureHandle,
    TextureOptions, Vec2,
};
use pane_proto::ClientMsg;

use crate::theme;

pub(crate) const XK_CONTROL_L: u32 = 0xffe3;
pub(crate) const XK_SHIFT_L: u32 = 0xffe1;
pub(crate) const XK_ALT_L: u32 = 0xffe9;

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum HyperAlias {
    /// Map CapsLock to Hyper (Mod3 / KEY_HYPER = 194).
    CapsLock,
    /// Map Left Alt to Hyper (useful on Chromebooks without a CapsLock key).
    LeftAlt,
    /// Disable Hyper key aliasing.
    None,
}

impl HyperAlias {
    pub fn label(self) -> &'static str {
        match self {
            Self::CapsLock => "Caps->Hyper",
            Self::LeftAlt => "LAlt->Hyper",
            Self::None => "Hyper: Off",
        }
    }
}

pub struct GuiWindowPane {
    pub id: u32,
    pub workspace: u8,
    pub title: String,
    pub width: u16,
    pub height: u16,
    pub open: bool,
    pub active_sent: bool,
    pub want_focus: bool,
    texture: Option<TextureHandle>,
    last_mouse: Option<(i16, i16)>,
}

impl GuiWindowPane {
    pub fn new(id: u32, workspace: u8, title: String, width: u16, height: u16) -> Self {
        Self {
            id,
            workspace,
            title,
            width: width.max(1),
            height: height.max(1),
            open: true,
            active_sent: true,
            want_focus: true,
            texture: None,
            last_mouse: None,
        }
    }

    fn ensure_texture(&mut self, ctx: &egui::Context) -> &mut TextureHandle {
        if self.texture.is_none() {
            let img = ColorImage::filled([self.width as usize, self.height as usize], theme::BG_TERM);
            let tex = ctx.load_texture(format!("pane_gui_win_{}", self.id), img, TextureOptions::LINEAR);
            self.texture = Some(tex);
        }
        self.texture.as_mut().unwrap()
    }

    pub fn apply_resize(&mut self, ctx: &egui::Context, width: u16, height: u16) {
        let w = width.max(1);
        let h = height.max(1);
        if (self.width, self.height) != (w, h) {
            self.width = w;
            self.height = h;
            let img = ColorImage::filled([w as usize, h as usize], theme::BG_TERM);
            let tex = ctx.load_texture(format!("pane_gui_win_{}", self.id), img, TextureOptions::LINEAR);
            self.texture = Some(tex);
        }
    }

    /// Decompress an LZ4 RGBA sub-rectangle and patch it into the existing GPU
    /// texture in-place via `TextureHandle::set_partial`.
    pub fn apply_damage(
        &mut self,
        ctx: &egui::Context,
        x: u16,
        y: u16,
        width: u16,
        height: u16,
        rgba_lz4: &[u8],
    ) {
        if width == 0 || height == 0 {
            return;
        }
        let max_w = self.width as usize;
        let max_h = self.height as usize;
        if (x as usize) + (width as usize) > max_w || (y as usize) + (height as usize) > max_h {
            return;
        }
        let Ok(rgba) = lz4_flex::decompress_size_prepended(rgba_lz4) else {
            return;
        };
        let expected = (width as usize) * (height as usize) * 4;
        if rgba.len() != expected {
            return;
        }
        let patch = ColorImage::from_rgba_unmultiplied([width as usize, height as usize], &rgba);
        let tex = self.ensure_texture(ctx);
        tex.set_partial([x as usize, y as usize], patch, TextureOptions::LINEAR);
    }
}

/// Render the streamed GUI window texture and forward pointer, scroll, and
/// keyboard events back to `pane-host`. Returns `true` if clicked to focus.
pub fn show_gui_window(
    ui: &mut egui::Ui,
    win: &mut GuiWindowPane,
    focused: bool,
    super_held: bool,
    hyper_held: bool,
    right_alt_as_super: bool,
    right_alt_down: bool,
    hyper_alias: HyperAlias,
    left_alt_down: bool,
    out: &mut Vec<ClientMsg>,
) -> bool {
    let mut clicked = false;
    let avail = ui.available_size().max(Vec2::new(160.0, 120.0));
    let (outer_rect, resp) = ui.allocate_exact_size(avail, Sense::click_and_drag());

    let pointer_pressed_inside =
        resp.hovered() && ui.input(|i| i.pointer.any_pressed());
    if resp.clicked() || resp.drag_started() || resp.is_pointer_button_down_on() || pointer_pressed_inside {
        clicked = true;
        win.want_focus = true;
    }

    if win.want_focus || (focused && !resp.has_focus() && !ui.ctx().egui_wants_keyboard_input()) {
        resp.request_focus();
        win.want_focus = false;
    }
    let active_kbd = focused && (resp.has_focus() || !ui.ctx().egui_wants_keyboard_input());
    if active_kbd && resp.has_focus() {
        ui.memory_mut(|m| {
            m.set_focus_lock_filter(
                resp.id,
                EventFilter { tab: true, horizontal_arrows: true, vertical_arrows: true, escape: true },
            );
        });
    }

    // Fit the remote framebuffer cleanly inside `outer_rect` preserving aspect ratio.
    let src_w = f32::from(win.width).max(1.0);
    let src_h = f32::from(win.height).max(1.0);
    let scale = (outer_rect.width() / src_w).min(outer_rect.height() / src_h).max(0.05);
    let draw_size = Vec2::new(src_w * scale, src_h * scale);
    let img_rect = Rect::from_center_size(outer_rect.center(), draw_size);

    let painter = ui.painter_at(outer_rect);
    painter.rect_filled(outer_rect, 2.0, theme::BG_TERM);

    if let Some(tex) = &win.texture {
        let uv = Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0));
        painter.image(tex.id(), img_rect, uv, Color32::WHITE);
    } else {
        painter.text(
            outer_rect.center(),
            egui::Align2::CENTER_CENTER,
            "Waiting for first frame from Xvfb...",
            egui::FontId::monospace(12.0),
            theme::TEXT_MUTED,
        );
    }

    let border = if active_kbd { theme::BORDER_FOCUS } else { theme::BORDER };
    painter.rect_stroke(outer_rect, 2.0, Stroke::new(1.0, border), StrokeKind::Inside);

    // Map local pointer position inside `img_rect` to remote X11 window coordinates.
    let map_pos = |pos: Pos2| -> (i16, i16) {
        let nx = ((pos.x - img_rect.left()) / img_rect.width().max(1.0)).clamp(0.0, 1.0);
        let ny = ((pos.y - img_rect.top()) / img_rect.height().max(1.0)).clamp(0.0, 1.0);
        let rx = (nx * (src_w - 1.0)).round() as i16;
        let ry = (ny * (src_h - 1.0)).round() as i16;
        (rx, ry)
    };

    // Pointer move, mouse button press/release, and scroll wheel forwarding.
    let pointer_over_canvas = resp.hovered() || resp.dragged() || resp.is_pointer_button_down_on();
    if pointer_over_canvas {
        let hover_pos = ui.input(|i| i.pointer.hover_pos().or_else(|| i.pointer.interact_pos()));
        if let Some(pos) = hover_pos {
            let (rx, ry) = map_pos(pos);
            if win.last_mouse != Some((rx, ry)) {
                win.last_mouse = Some((rx, ry));
                out.push(ClientMsg::GuiMouseMove { win_id: win.id, x: rx, y: ry });
            }

            ui.input(|i| {
                for ev in &i.events {
                    if let Event::PointerButton { pos, button, pressed, .. } = ev
                        && outer_rect.contains(*pos)
                    {
                        let (bx, by) = map_pos(*pos);
                        let x11_btn = match button {
                            PointerButton::Primary => 1,
                            PointerButton::Middle => 2,
                            PointerButton::Secondary => 3,
                            PointerButton::Extra1 => 8,
                            PointerButton::Extra2 => 9,
                        };
                        out.push(ClientMsg::GuiMouseButton {
                            win_id: win.id,
                            button: x11_btn,
                            pressed: *pressed,
                            x: bx,
                            y: by,
                        });
                    }
                }
            });

            let scroll_y = ui.input(|i| i.smooth_scroll_delta.y);
            if scroll_y.abs() >= 4.0 {
                out.push(ClientMsg::GuiScroll {
                    win_id: win.id,
                    delta_y: scroll_y.round().clamp(-500.0, 500.0) as i16,
                    x: rx,
                    y: ry,
                });
            }
        }
    }

    // Keyboard forwarding when this `[APP]` window is focused.
    if active_kbd {
        let win_id = win.id;
        ui.input_mut(|i| {
            let cur_mods = i.modifiers;
            i.events.retain(|ev| match ev {
                Event::Copy => {
                    send_combo(win_id, XK_CONTROL_L, b'c' as u32, out);
                    false
                }
                Event::Cut => {
                    send_combo(win_id, XK_CONTROL_L, b'x' as u32, out);
                    false
                }
                Event::Paste(_) | Event::PasteImage(_) => {
                    send_combo(win_id, XK_CONTROL_L, b'v' as u32, out);
                    false
                }
                Event::Text(s) => {
                    let alt = cur_mods.alt
                        && !(right_alt_as_super && right_alt_down)
                        && !(hyper_alias == HyperAlias::LeftAlt && left_alt_down);
                    let super_mod = super_held || cur_mods.mac_cmd;
                    if !cur_mods.ctrl && !alt && !super_mod && !hyper_held {
                        for ch in s.chars() {
                            if let Some(ks) = char_to_keysym(ch) {
                                out.push(ClientMsg::GuiKey { win_id, keysym: ks, pressed: true, super_mod: false, hyper_mod: false });
                                out.push(ClientMsg::GuiKey { win_id, keysym: ks, pressed: false, super_mod: false, hyper_mod: false });
                            }
                        }
                        false
                    } else {
                        true
                    }
                }
                Event::Key { key, pressed, modifiers, .. } => {
                    if matches!(key, Key::SuperLeft | Key::SuperRight)
                        || (right_alt_as_super && *key == Key::AltRight)
                        || (hyper_alias == HyperAlias::CapsLock && *key == Key::CapsLock)
                        || (hyper_alias == HyperAlias::LeftAlt && *key == Key::AltLeft)
                    {
                        return false;
                    }
                    let ctrl = modifiers.ctrl || (modifiers.command && !cfg!(target_os = "macos"));
                    let alt = modifiers.alt
                        && !(right_alt_as_super && right_alt_down)
                        && !(hyper_alias == HyperAlias::LeftAlt && left_alt_down);
                    let shift = modifiers.shift;
                    let super_mod = super_held || modifiers.mac_cmd;
                    let hyper_mod = hyper_held;
                    let combo = ctrl || alt || super_mod || hyper_mod;
                    if let Some(ks) = special_key_to_keysym(*key) {
                        if combo && *pressed {
                            if shift {
                                out.push(ClientMsg::GuiKey { win_id, keysym: XK_SHIFT_L, pressed: true, super_mod: false, hyper_mod: false });
                            }
                            if ctrl {
                                out.push(ClientMsg::GuiKey { win_id, keysym: XK_CONTROL_L, pressed: true, super_mod: false, hyper_mod: false });
                            }
                            if alt {
                                out.push(ClientMsg::GuiKey { win_id, keysym: XK_ALT_L, pressed: true, super_mod: false, hyper_mod: false });
                            }
                            out.push(ClientMsg::GuiKey { win_id, keysym: ks, pressed: true, super_mod, hyper_mod });
                            out.push(ClientMsg::GuiKey { win_id, keysym: ks, pressed: false, super_mod, hyper_mod });
                            if alt {
                                out.push(ClientMsg::GuiKey { win_id, keysym: XK_ALT_L, pressed: false, super_mod: false, hyper_mod: false });
                            }
                            if ctrl {
                                out.push(ClientMsg::GuiKey { win_id, keysym: XK_CONTROL_L, pressed: false, super_mod: false, hyper_mod: false });
                            }
                            if shift {
                                out.push(ClientMsg::GuiKey { win_id, keysym: XK_SHIFT_L, pressed: false, super_mod: false, hyper_mod: false });
                            }
                        } else if !combo {
                            out.push(ClientMsg::GuiKey { win_id, keysym: ks, pressed: *pressed, super_mod: false, hyper_mod: false });
                        }
                        false
                    } else if combo && *pressed {
                        if let Some(ks) = key_to_keysym(*key, shift) {
                            if shift {
                                out.push(ClientMsg::GuiKey { win_id, keysym: XK_SHIFT_L, pressed: true, super_mod: false, hyper_mod: false });
                            }
                            if ctrl {
                                out.push(ClientMsg::GuiKey { win_id, keysym: XK_CONTROL_L, pressed: true, super_mod: false, hyper_mod: false });
                            }
                            if alt {
                                out.push(ClientMsg::GuiKey { win_id, keysym: XK_ALT_L, pressed: true, super_mod: false, hyper_mod: false });
                            }
                            out.push(ClientMsg::GuiKey { win_id, keysym: ks, pressed: true, super_mod, hyper_mod });
                            out.push(ClientMsg::GuiKey { win_id, keysym: ks, pressed: false, super_mod, hyper_mod });
                            if alt {
                                out.push(ClientMsg::GuiKey { win_id, keysym: XK_ALT_L, pressed: false, super_mod: false, hyper_mod: false });
                            }
                            if ctrl {
                                out.push(ClientMsg::GuiKey { win_id, keysym: XK_CONTROL_L, pressed: false, super_mod: false, hyper_mod: false });
                            }
                            if shift {
                                out.push(ClientMsg::GuiKey { win_id, keysym: XK_SHIFT_L, pressed: false, super_mod: false, hyper_mod: false });
                            }
                            false
                        } else {
                            true
                        }
                    } else if combo {
                        false
                    } else {
                        true
                    }
                }
                _ => true,
            });
        });
    }

    clicked
}

/// Draw the Mosh-style speculative typing overlay at `(caret)` with a crisp
/// monospace pill and subtle underline; vanishes when the real frame arrives.
pub(crate) fn paint_speculative_echo(ui: &egui::Ui, caret: Pos2, text: &str) {
    if text.is_empty() {
        return;
    }
    let painter = ui.painter();
    let font = egui::FontId::monospace(12.0);
    let galley = painter.layout_no_wrap(text.to_owned(), font.clone(), Color32::WHITE);
    let pad = Vec2::new(4.0, 2.0);
    let rect = Rect::from_min_size(caret + Vec2::new(2.0, 2.0), galley.size() + pad * 2.0);
    painter.rect_filled(rect, 4.0, Color32::from_rgba_unmultiplied(20, 24, 32, 220));
    painter.text(
        rect.min + pad,
        egui::Align2::LEFT_TOP,
        text,
        font,
        Color32::from_rgb(235, 240, 250),
    );
    let underline_y = rect.bottom() - 2.0;
    painter.line_segment(
        [
            Pos2::new(rect.left() + 2.0, underline_y),
            Pos2::new(rect.right() - 2.0, underline_y),
        ],
        Stroke::new(1.0, theme::ACCENT_CYAN),
    );
}

pub(crate) fn send_combo(win_id: u32, modifier_ks: u32, key_ks: u32, out: &mut Vec<ClientMsg>) {
    out.push(ClientMsg::GuiKey { win_id, keysym: modifier_ks, pressed: true, super_mod: false, hyper_mod: false });
    out.push(ClientMsg::GuiKey { win_id, keysym: key_ks, pressed: true, super_mod: false, hyper_mod: false });
    out.push(ClientMsg::GuiKey { win_id, keysym: key_ks, pressed: false, super_mod: false, hyper_mod: false });
    out.push(ClientMsg::GuiKey { win_id, keysym: modifier_ks, pressed: false, super_mod: false, hyper_mod: false });
}

pub(crate) fn char_to_keysym(ch: char) -> Option<u32> {
    let cp = ch as u32;
    if (0x20..=0x7e).contains(&cp) {
        Some(cp)
    } else if cp >= 0x100 {
        Some(0x0100_0000 | cp)
    } else {
        None
    }
}

pub(crate) fn special_key_to_keysym(key: Key) -> Option<u32> {
    Some(match key {
        Key::Enter => 0xff0d,
        Key::Backspace => 0xff08,
        Key::Tab => 0xff09,
        Key::Escape => 0xff1b,
        Key::Insert => 0xff63,
        Key::Delete => 0xffff,
        Key::Home => 0xff50,
        Key::End => 0xff57,
        Key::PageUp => 0xff55,
        Key::PageDown => 0xff56,
        Key::ArrowLeft => 0xff51,
        Key::ArrowUp => 0xff52,
        Key::ArrowRight => 0xff53,
        Key::ArrowDown => 0xff54,
        Key::F1 => 0xffbe,
        Key::F2 => 0xffbf,
        Key::F3 => 0xffc0,
        Key::F4 => 0xffc1,
        Key::F5 => 0xffc2,
        Key::F6 => 0xffc3,
        Key::F7 => 0xffc4,
        Key::F8 => 0xffc5,
        Key::F9 => 0xffc6,
        Key::F10 => 0xffc7,
        Key::F11 => 0xffc8,
        Key::F12 => 0xffc9,
        _ => return None,
    })
}

pub(crate) fn key_to_keysym(key: Key, shift: bool) -> Option<u32> {
    let ch = match key {
        Key::A => if shift { 'A' } else { 'a' },
        Key::B => if shift { 'B' } else { 'b' },
        Key::C => if shift { 'C' } else { 'c' },
        Key::D => if shift { 'D' } else { 'd' },
        Key::E => if shift { 'E' } else { 'e' },
        Key::F => if shift { 'F' } else { 'f' },
        Key::G => if shift { 'G' } else { 'g' },
        Key::H => if shift { 'H' } else { 'h' },
        Key::I => if shift { 'I' } else { 'i' },
        Key::J => if shift { 'J' } else { 'j' },
        Key::K => if shift { 'K' } else { 'k' },
        Key::L => if shift { 'L' } else { 'l' },
        Key::M => if shift { 'M' } else { 'm' },
        Key::N => if shift { 'N' } else { 'n' },
        Key::O => if shift { 'O' } else { 'o' },
        Key::P => if shift { 'P' } else { 'p' },
        Key::Q => if shift { 'Q' } else { 'q' },
        Key::R => if shift { 'R' } else { 'r' },
        Key::S => if shift { 'S' } else { 's' },
        Key::T => if shift { 'T' } else { 't' },
        Key::U => if shift { 'U' } else { 'u' },
        Key::V => if shift { 'V' } else { 'v' },
        Key::W => if shift { 'W' } else { 'w' },
        Key::X => if shift { 'X' } else { 'x' },
        Key::Y => if shift { 'Y' } else { 'y' },
        Key::Z => if shift { 'Z' } else { 'z' },
        Key::Num0 => if shift { ')' } else { '0' },
        Key::Num1 => if shift { '!' } else { '1' },
        Key::Num2 => if shift { '@' } else { '2' },
        Key::Num3 => if shift { '#' } else { '3' },
        Key::Num4 => if shift { '$' } else { '4' },
        Key::Num5 => if shift { '%' } else { '5' },
        Key::Num6 => if shift { '^' } else { '6' },
        Key::Num7 => if shift { '&' } else { '7' },
        Key::Num8 => if shift { '*' } else { '8' },
        Key::Num9 => if shift { '(' } else { '9' },
        Key::Space => ' ',
        Key::Minus => if shift { '_' } else { '-' },
        Key::Equals => if shift { '+' } else { '=' },
        Key::OpenBracket => if shift { '{' } else { '[' },
        Key::CloseBracket => if shift { '}' } else { ']' },
        Key::Backslash => if shift { '|' } else { '\\' },
        Key::Semicolon => if shift { ':' } else { ';' },
        Key::Quote => if shift { '"' } else { '\'' },
        Key::Backtick => if shift { '~' } else { '`' },
        Key::Comma => if shift { '<' } else { ',' },
        Key::Period => if shift { '>' } else { '.' },
        Key::Slash => if shift { '?' } else { '/' },
        Key::Colon => ':',
        Key::Pipe => '|',
        Key::Questionmark => '?',
        Key::Exclamationmark => '!',
        Key::OpenCurlyBracket => '{',
        Key::CloseCurlyBracket => '}',
        Key::Plus => '+',
        _ => return None,
    };
    Some(ch as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_ascii_and_special_keys_to_x11_keysyms() {
        assert_eq!(char_to_keysym('a'), Some(0x61));
        assert_eq!(char_to_keysym(' '), Some(0x20));
        assert_eq!(special_key_to_keysym(Key::Enter), Some(0xff0d));
        assert_eq!(special_key_to_keysym(Key::Escape), Some(0xff1b));
        assert_eq!(special_key_to_keysym(Key::ArrowLeft), Some(0xff51));
        assert_eq!(key_to_keysym(Key::C, false), Some(b'c' as u32));
        assert_eq!(key_to_keysym(Key::C, true), Some(b'C' as u32));
        assert_eq!(key_to_keysym(Key::Num1, false), Some(b'1' as u32));
        assert_eq!(key_to_keysym(Key::Space, false), Some(b' ' as u32));
        assert_eq!(key_to_keysym(Key::Slash, false), Some(b'/' as u32));
    }
}
