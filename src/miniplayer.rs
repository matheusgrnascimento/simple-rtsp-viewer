//! The miniplayer's title strip: the priority camera's status and name, and the
//! buttons to open the full app and to close the miniplayer. The window has no
//! Windows title bar in this mode, so the strip also moves it when dragged.
//!
//! The video below the strip is painted by the app, like a grid tile.

use egui::{pos2, vec2, FontId, Rect, Sense, Ui};

use crate::model::Connection;
use crate::pixel::{snap_pos, snap_rect};
use crate::probe::Probe;
use crate::theme;
use crate::widgets::{self, Skin};

/// Size of the strip's buttons, in points.
const BUTTON_SIZE: f32 = 32.0;
/// Space around the strip's content, in points.
const PADDING: f32 = 2.0;

/// What the user did on the strip in this frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeaderAction {
    /// Open the full app (the miniplayer closes).
    OpenApp,
    /// Close the miniplayer; the app keeps running in the background.
    Hide,
}

/// Draws the strip in `rect` and returns what the user did. `camera` is the
/// priority camera's name and status, `None` when there is no camera.
pub fn header(
    ui: &mut Ui,
    skin: &Skin<'_>,
    rect: Rect,
    camera: Option<(&str, Connection)>,
    probe: &Probe,
) -> Vec<HeaderAction> {
    let ppp = ui.ctx().pixels_per_point();
    let rect = snap_rect(rect, ppp);
    probe!(probe, "mini:header", rect);
    let mut actions = Vec::new();

    // Dragging the strip (anywhere but the buttons, which take the clicks)
    // moves the window.
    let drag = ui.interact(rect, ui.id().with("mini_header_drag"), Sense::drag());
    if drag.drag_started() {
        ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
    }

    let button_top = rect.center().y - BUTTON_SIZE / 2.0;
    let close_rect = Rect::from_min_size(
        pos2(rect.right() - PADDING - BUTTON_SIZE, button_top),
        vec2(BUTTON_SIZE, BUTTON_SIZE),
    );
    let open_rect = close_rect.translate(vec2(-BUTTON_SIZE - PADDING, 0.0));
    let buttons = [
        (
            open_rect,
            theme::ICON_OPEN,
            "^",
            "Open Simple RTSP Viewer",
            HeaderAction::OpenApp,
            "mini:open",
        ),
        (
            close_rect,
            theme::ICON_CLOSE,
            "x",
            "Close the miniplayer",
            HeaderAction::Hide,
            "mini:close",
        ),
    ];
    for (button_rect, glyph, fallback, tip, action, _probe_name) in buttons {
        let response = ui
            .allocate_ui_at_rect(button_rect, |ui| {
                widgets::icon_button(ui, skin, glyph, fallback, BUTTON_SIZE, false, false)
            })
            .inner
            .on_hover_text(tip);
        probe!(probe, _probe_name, response.rect);
        if response.clicked() {
            actions.push(action);
        }
    }

    // Status dot and name, left of the buttons.
    let palette = skin.palette;
    let (name, connection) = match camera {
        Some((name, connection)) => (name, Some(connection)),
        None => ("No cameras", None),
    };
    let mut text_left = rect.left() + 12.0;
    if let Some(connection) = connection {
        let dot = snap_pos(pos2(rect.left() + 16.0, rect.center().y), ppp);
        ui.painter()
            .circle_filled(dot, 4.0, widgets::status_color(connection));
        text_left = rect.left() + 28.0;
    }
    let max_width = (open_rect.left() - 8.0 - text_left).max(0.0);
    let galley = widgets::single_line(
        ui,
        name,
        FontId::proportional(13.0),
        palette.text,
        max_width,
    );
    let text_rect = Rect::from_min_size(
        pos2(text_left, rect.center().y - galley.size().y / 2.0),
        galley.size(),
    );
    probe!(probe, "mini:name", text_rect);
    widgets::paint_text_left(ui, galley, text_left, rect.center().y, palette.text);

    actions
}
