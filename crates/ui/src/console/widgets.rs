//! Fixed dashboard primitives. All dimensions are in console points, scaled
//! once at the surface. Text supplied by a source is clipped to its cell.
use egui::{pos2, vec2, Align2, Color32, FontId, Rect, Response, Sense, Stroke, StrokeKind, Ui};

pub(super) const BACK: Color32 = Color32::from_rgb(12, 15, 20);
pub(super) const PANEL: Color32 = Color32::from_rgb(24, 30, 38);
pub(super) const HEAD: Color32 = Color32::from_rgb(34, 42, 52);
pub(super) const FACE: Color32 = Color32::from_rgb(45, 55, 68);
pub(super) const HOVER: Color32 = Color32::from_rgb(62, 76, 92);
pub(super) const BORDER: Color32 = Color32::from_rgb(56, 67, 81);
pub(super) const INK: Color32 = Color32::from_rgb(241, 246, 252);
pub(super) const DIM: Color32 = Color32::from_rgb(167, 182, 201);
pub(super) const RED: Color32 = Color32::from_rgb(230, 40, 59);
pub(super) const ALERT: Color32 = Color32::from_rgb(255, 97, 103);
pub(super) const OK: Color32 = Color32::from_rgb(66, 219, 159);
pub(super) const AMBER: Color32 = Color32::from_rgb(255, 190, 77);
pub(super) const BLUE: Color32 = Color32::from_rgb(105, 187, 255);
pub(super) const BUSES: [Color32; 3] = [
    BLUE,
    Color32::from_rgb(180, 151, 255),
    Color32::from_rgb(67, 211, 198),
];

pub(super) fn cell(x: f32, y: f32, w: f32, h: f32) -> Rect {
    Rect::from_min_size(pos2(x, y), vec2(w, h))
}

pub(super) fn left(ui: &Ui, r: Rect, value: impl Into<String>, size: f32, color: Color32) {
    let text = value.into();
    let text = text.lines().next().unwrap_or("");
    ui.painter().with_clip_rect(r).text(
        r.left_center(),
        Align2::LEFT_CENTER,
        text,
        FontId::proportional(size),
        color,
    );
}

pub(super) fn center(ui: &Ui, r: Rect, value: impl ToString, size: f32, color: Color32) {
    ui.painter().with_clip_rect(r).text(
        r.center(),
        Align2::CENTER_CENTER,
        value,
        FontId::proportional(size),
        color,
    );
}

pub(super) fn number(ui: &Ui, r: Rect, value: impl ToString, size: f32, color: Color32) {
    ui.painter().with_clip_rect(r).text(
        r.center(),
        Align2::CENTER_CENTER,
        value,
        FontId::monospace(size),
        color,
    );
}

pub(super) fn edge(ui: &Ui, r: Rect, color: Color32) {
    ui.painter()
        .rect_stroke(r, 3, Stroke::new(1_f32, color), StrokeKind::Inside);
}

pub(super) fn section(ui: &Ui, area: Rect, title: &str) -> Rect {
    ui.painter().rect_filled(area, 5, PANEL);
    let r = cell(area.left(), area.top(), area.width(), 34.);
    ui.painter().rect_filled(r, 4, HEAD);
    left(ui, r.shrink2(vec2(12., 0.)), title, 14., INK);
    edge(ui, area, BORDER);
    cell(
        area.left() + 8.,
        r.bottom() + 6.,
        area.width() - 16.,
        area.height() - 48.,
    )
}

pub(super) fn row(ui: &Ui, area: Rect, index: u8, count: u8) -> Rect {
    let h = area.height() / f32::from(count);
    let r = cell(
        area.left(),
        area.top() + f32::from(index) * h,
        area.width(),
        h,
    );
    if index > 0 {
        ui.painter()
            .line_segment([r.left_top(), r.right_top()], Stroke::new(1_f32, BORDER));
    }
    r
}

pub(super) fn hit(ui: &Ui, rect: Rect, id: impl std::hash::Hash) -> Response {
    ui.interact(rect, ui.make_persistent_id(id), Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand)
}

pub(super) fn key(
    ui: &Ui,
    r: Rect,
    id: impl std::hash::Hash,
    text: &str,
    on: Option<Color32>,
) -> Response {
    let action = hit(ui, r, id);
    let bg = on.unwrap_or(if action.hovered() { HOVER } else { FACE });
    let fg = if on.is_some() && on != Some(RED) {
        BACK
    } else {
        INK
    };
    ui.painter().rect_filled(r, 4, bg);
    if action.hovered() {
        edge(ui, r, INK);
    }
    center(ui, r, text, 13.5, fg);
    action
}

pub(super) fn pill(ui: &Ui, area: Rect, label: &str, tint: Color32) {
    ui.painter().rect_filled(area, 3, tint.gamma_multiply(0.15));
    center(ui, area, label, 12., tint);
}

pub(super) fn clock(seconds: u64) -> String {
    format!(
        "{:02}:{:02}:{:02}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    )
}

pub(super) fn warn(value: u64) -> Color32 {
    if value == 0 {
        DIM
    } else {
        ALERT
    }
}
