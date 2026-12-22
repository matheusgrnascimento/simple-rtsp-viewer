//! Sidebar: the app's actions, the list of cameras with their status and,
//! while a camera is enlarged, the controls of that camera.
//!
//! Everything that used to float over the video (resolution, sound) lives
//! here, in its own column, so no control can ever cover another one or the
//! picture. The sidebar only draws and reports what the user did as
//! `SidebarAction`s; `ui.rs` applies them.
//!
//! Layout is a plain vertical flow of full-width rows (each component
//! allocates its own rectangle), inside one scroll area, so a short window
//! scrolls instead of overlapping rows.

use egui::{
    vec2, Align, Color32, Frame, Layout, Margin, PopupCloseBehavior, ScrollArea, Sense, SidePanel,
};

use crate::model::Connection;
use crate::pixel::{hairline, hairline_stroke, snap_rect};
use crate::probe::Probe;
use crate::theme::{self, Palette};
use crate::widgets::{self, Skin};

/// Total width of the sidebar, expanded and collapsed (icons only).
pub const EXPANDED_WIDTH: f32 = 296.0;
pub const COLLAPSED_WIDTH: f32 = 64.0;

/// Space around the content, in points.
const MARGIN_X: f32 = 12.0;
const MARGIN_Y: f32 = 8.0;
const HEADER_HEIGHT: f32 = 48.0;

/// Gap between consecutive rows.
const ROW_GAP: f32 = 4.0;

/// Hover texts of the actions with a keyboard shortcut.
const REFRESH_TIP: &str = "Reconnect every camera (F5)";
const FULL_SCREEN_TIP: &str = "Full screen (F11)";
const SAVE_PICTURE_TIP: &str = "Save a picture of the video in the Pictures folder (Ctrl+S)";
const COPY_PICTURE_TIP: &str = "Copy a picture of the video (Ctrl+C)";
const NO_VIDEO_TIP: &str = "The camera has no live video now";

/// A camera in the list.
pub struct CameraEntry<'a> {
    pub id: &'a str,
    pub name: &'a str,
    /// Host (and port when not the default), shown under the name.
    pub address: String,
    pub connection: Connection,
}

/// Sound controls of the enlarged camera.
pub struct AudioControls {
    pub muted: bool,
    /// Volume from 0 to 1.
    pub volume: f32,
    /// Volume at which the camera audio plays at its original level (marked
    /// on the slider).
    pub default_volume: f32,
}

/// The enlarged camera's controls.
pub struct Viewing<'a> {
    pub name: &'a str,
    /// Address and which stream is open, under the name.
    pub detail: String,
    /// `Some(on)` when the camera has a substream (so there is a choice);
    /// `on` is whether the main stream is open.
    pub high_resolution: Option<bool>,
    /// There is live video to take a picture of.
    pub live: bool,
    /// `Some` when the stream has audio the app can play.
    pub audio: Option<AudioControls>,
}

/// Everything the sidebar needs to draw.
pub struct SidebarInput<'a> {
    pub palette: &'a Palette,
    /// The Windows icon font is available.
    pub icons: bool,
    /// Mica is on: the panel is transparent so it shows through.
    pub mica: bool,
    pub collapsed: bool,
    /// False while a dialog is open: everything is inert.
    pub enabled: bool,
    pub cameras: &'a [CameraEntry<'a>],
    /// `id` of the enlarged camera.
    pub enlarged: Option<&'a str>,
    /// `id` of the camera the miniplayer shows.
    pub miniplayer: Option<&'a str>,
    /// Tells whether Windows starts the app; asked only while the menu that
    /// shows it is open, because the user can also change it in Windows.
    pub start_with_windows: fn() -> bool,
    pub viewing: Option<Viewing<'a>>,
}

/// What the user did in the sidebar in this frame.
#[derive(Debug, Clone, PartialEq)]
pub enum SidebarAction {
    AddCamera,
    Scan,
    Import,
    Export,
    Refresh,
    FullScreen,
    SharedLogin,
    /// Close the app (the window's close button only hides it).
    Quit,
    SetStartWithWindows(bool),
    ToggleCollapsed,
    /// Enlarge the camera, or go back to the grid if it already is.
    Select(String),
    Edit(String),
    Remove(String),
    /// Make the camera the one the miniplayer shows.
    ShowInMiniplayer(String),
    BackToGrid,
    /// Save a picture of the enlarged camera to a file.
    SavePicture,
    /// Copy a picture of the enlarged camera to the clipboard.
    CopyPicture,
    SetHighResolution(bool),
    SetMuted(bool),
    SetVolume(f32),
}

/// Draws the sidebar at the left of the window and returns what the user did.
pub fn show(ctx: &egui::Context, input: &SidebarInput<'_>, probe: &Probe) -> Vec<SidebarAction> {
    let total_width = if input.collapsed {
        COLLAPSED_WIDTH
    } else {
        EXPANDED_WIDTH
    };
    let fill = if input.mica {
        Color32::TRANSPARENT
    } else {
        input.palette.window_background
    };
    let frame = Frame::none()
        .fill(fill)
        .inner_margin(Margin::symmetric(MARGIN_X, MARGIN_Y));

    let mut actions = Vec::new();
    // In egui the width of a side panel includes its frame margins.
    let panel = SidePanel::left("simple_rtsp_viewer_sidebar")
        .exact_width(total_width)
        .resizable(false)
        .show_separator_line(false)
        .frame(frame)
        .show(ctx, |ui| {
            // Rows are packed with a small gap and no horizontal spacing.
            ui.spacing_mut().item_spacing = vec2(0.0, ROW_GAP);
            ui.add_enabled_ui(input.enabled, |ui| {
                let skin = Skin {
                    palette: input.palette,
                    icons: input.icons,
                };
                if input.collapsed {
                    rail(ui, &skin, input, &mut actions, probe);
                } else {
                    expanded(ui, &skin, input, &mut actions, probe);
                }
            });
        });

    // The line between the sidebar and the content: one physical pixel, on
    // the panel's right edge.
    let ppp = ctx.pixels_per_point();
    let panel_rect = panel.response.rect;
    let line = snap_rect(
        egui::Rect::from_min_max(
            egui::pos2(panel_rect.right() - hairline(ppp), panel_rect.top()),
            panel_rect.right_bottom(),
        ),
        ppp,
    );
    ctx.layer_painter(panel.response.layer_id)
        .rect_filled(line, 0.0, input.palette.divider);

    probe!(probe, "container:sidebar", panel_rect);
    actions
}

// ---------------------------------------------------------------------------
// Expanded
// ---------------------------------------------------------------------------

fn expanded(
    ui: &mut egui::Ui,
    skin: &Skin<'_>,
    input: &SidebarInput<'_>,
    actions: &mut Vec<SidebarAction>,
    probe: &Probe,
) {
    // Header, pinned above the scrolling part.
    let toggle = ui
        .allocate_ui_with_layout(
            vec2(ui.available_width(), HEADER_HEIGHT),
            Layout::left_to_right(Align::Center),
            |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                if skin.icons {
                    let (rect, _) = ui.allocate_exact_size(vec2(24.0, 24.0), Sense::hover());
                    widgets::paint_icon(
                        ui,
                        theme::ICON_VIDEO,
                        20.0,
                        rect.center(),
                        skin.palette.accent,
                    );
                    probe!(probe, "sidebar:logo", rect);
                }
                let title_width = (ui.available_width() - widgets::ICON_BUTTON - 8.0).max(1.0);
                let (title_rect, _) =
                    ui.allocate_exact_size(vec2(title_width, 24.0), Sense::hover());
                let galley = widgets::single_line(
                    ui,
                    "Simple RTSP Viewer",
                    theme::semibold(16.0),
                    skin.palette.text,
                    title_width,
                );
                widgets::paint_text_left(
                    ui,
                    galley,
                    title_rect.left(),
                    title_rect.center().y,
                    skin.palette.text,
                );
                probe!(probe, "sidebar:title", title_rect);

                let button = widgets::icon_button(
                    ui,
                    skin,
                    theme::ICON_MENU,
                    "<",
                    widgets::ICON_BUTTON,
                    false,
                    false,
                )
                .on_hover_text("Collapse the sidebar");
                probe!(probe, "sidebar:toggle", button.rect);
                button.clicked()
            },
        )
        .inner;
    if toggle {
        actions.push(SidebarAction::ToggleCollapsed);
    }

    ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing = vec2(0.0, ROW_GAP);
            // The scroll bar takes its own space instead of floating over the
            // rows.
            ui.spacing_mut().scroll = egui::style::ScrollStyle::solid();

            if let Some(viewing) = &input.viewing {
                viewing_card(ui, skin, viewing, actions, probe);
                ui.add_space(8.0);
            }

            let add = widgets::button(ui, skin, theme::ICON_ADD, "Add camera", true);
            probe!(probe, "sidebar:add", add.rect);
            if add.clicked() {
                actions.push(SidebarAction::AddCamera);
            }
            ui.add_space(4.0);

            let items = [
                (theme::ICON_SEARCH, "Scan network", "", SidebarAction::Scan),
                (
                    theme::ICON_REFRESH,
                    "Refresh",
                    REFRESH_TIP,
                    SidebarAction::Refresh,
                ),
                (
                    theme::ICON_FULL_SCREEN,
                    "Full screen",
                    FULL_SCREEN_TIP,
                    SidebarAction::FullScreen,
                ),
                (
                    theme::ICON_KEY,
                    "Default login",
                    "",
                    SidebarAction::SharedLogin,
                ),
            ];
            for (glyph, label, tip, action) in items {
                let mut item = widgets::nav_item(ui, skin, glyph, label, false);
                if !tip.is_empty() {
                    item = item.on_hover_text(tip);
                }
                probe!(probe, format!("sidebar:{label}"), item.rect);
                if item.clicked() {
                    actions.push(action);
                }
            }
            let more = widgets::nav_item(ui, skin, theme::ICON_MORE, "More", false);
            probe!(probe, "sidebar:More", more.rect);
            more_menu(ui, &more, input, actions, probe);
            let quit = widgets::nav_item(ui, skin, theme::ICON_POWER, "Quit", false);
            probe!(probe, "sidebar:Quit", quit.rect);
            if quit.clicked() {
                actions.push(SidebarAction::Quit);
            }

            widgets::divider(ui, skin);
            widgets::section_header(ui, skin, "Cameras", Some(input.cameras.len()));

            if input.cameras.is_empty() {
                widgets::paragraph(
                    ui,
                    skin,
                    "No cameras yet. Add one by its address, or scan the network to find them.",
                );
            }
            for camera in input.cameras {
                let selected = input.enlarged == Some(camera.id);
                let row = widgets::camera_row(
                    ui,
                    skin,
                    camera.connection,
                    camera.name,
                    &camera.address,
                    selected,
                );
                probe!(probe, format!("sidebar:camera:{}", camera.id), row.rect);
                camera_menu(&row, camera.id, input.miniplayer, actions);
                if row.clicked() {
                    actions.push(SidebarAction::Select(camera.id.to_owned()));
                }
            }
        });
}

/// Menu of the "More" item, below it: what is seldom used.
fn more_menu(
    ui: &egui::Ui,
    item: &egui::Response,
    input: &SidebarInput<'_>,
    actions: &mut Vec<SidebarAction>,
    _probe: &Probe,
) {
    let id = egui::Id::new("simple_rtsp_viewer_more_menu");
    if item.clicked() {
        ui.memory_mut(|memory| memory.toggle_popup(id));
    }
    egui::popup_below_widget(ui, id, item, PopupCloseBehavior::CloseOnClick, |ui| {
        ui.set_min_width(200.0);
        // Flat items, like the ones of the context menus.
        let widgets = &mut ui.visuals_mut().widgets;
        widgets.inactive.weak_bg_fill = Color32::TRANSPARENT;
        for state in [
            &mut widgets.inactive,
            &mut widgets.hovered,
            &mut widgets.active,
        ] {
            state.bg_stroke = egui::Stroke::NONE;
        }
        let import = ui.button("Import cameras…");
        probe!(_probe, "sidebar:more:import", import.rect);
        if import.clicked() {
            actions.push(SidebarAction::Import);
        }
        let export = ui
            .add_enabled(
                !input.cameras.is_empty(),
                egui::Button::new("Export cameras…"),
            )
            .on_hover_text("Saves the list to a file to import later, without the logins")
            .on_disabled_hover_text("There are no cameras to export");
        probe!(_probe, "sidebar:more:export", export.rect);
        if export.clicked() {
            actions.push(SidebarAction::Export);
        }
        ui.separator();
        let mut on = (input.start_with_windows)();
        let start = ui
            .checkbox(&mut on, "Start with Windows")
            .on_hover_text("Starts in the background, with only the icon next to the clock");
        probe!(_probe, "sidebar:more:start", start.rect);
        if start.changed() {
            actions.push(SidebarAction::SetStartWithWindows(on));
        }
    });
}

/// Context menu of a camera in the list.
fn camera_menu(
    row: &egui::Response,
    id: &str,
    miniplayer: Option<&str>,
    actions: &mut Vec<SidebarAction>,
) {
    row.context_menu(|ui| {
        ui.set_min_width(160.0);
        if ui.button("Edit…").clicked() {
            actions.push(SidebarAction::Edit(id.to_owned()));
            ui.close_menu();
        }
        let shown = miniplayer == Some(id);
        let show = ui
            .add_enabled(!shown, egui::Button::new("Show in miniplayer"))
            .on_disabled_hover_text("The miniplayer already shows this camera");
        if show.clicked() {
            actions.push(SidebarAction::ShowInMiniplayer(id.to_owned()));
            ui.close_menu();
        }
        ui.separator();
        if ui.button("Remove…").clicked() {
            actions.push(SidebarAction::Remove(id.to_owned()));
            ui.close_menu();
        }
    });
}

/// The enlarged camera's card: name, resolution switch, sound and a way back
/// to the grid.
fn viewing_card(
    ui: &mut egui::Ui,
    skin: &Skin<'_>,
    viewing: &Viewing<'_>,
    actions: &mut Vec<SidebarAction>,
    probe: &Probe,
) {
    let palette = skin.palette;
    let ppp = ui.ctx().pixels_per_point();
    let card = Frame::none()
        .fill(palette.card_background)
        .stroke(hairline_stroke(ppp, palette.divider))
        .rounding(8.0)
        .inner_margin(Margin::same(12.0))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing = vec2(0.0, ROW_GAP);
            let width = ui.available_width();

            let (rect, _) = ui.allocate_exact_size(vec2(width, 22.0), Sense::hover());
            let galley =
                widgets::single_line(ui, viewing.name, theme::semibold(15.0), palette.text, width);
            widgets::paint_text_left(ui, galley, rect.left(), rect.center().y, palette.text);
            probe!(probe, "sidebar:viewing:name", rect);

            let (rect, _) = ui.allocate_exact_size(vec2(width, 18.0), Sense::hover());
            let galley = widgets::single_line(
                ui,
                &viewing.detail,
                egui::FontId::proportional(12.0),
                palette.text_secondary,
                width,
            );
            widgets::paint_text_left(
                ui,
                galley,
                rect.left(),
                rect.center().y,
                palette.text_secondary,
            );
            probe!(probe, "sidebar:viewing:detail", rect);
            ui.add_space(6.0);

            if let Some(high) = viewing.high_resolution {
                let mut value = high;
                let row = widgets::switch_row(ui, skin, "Higher resolution", &mut value);
                probe!(probe, "sidebar:viewing:resolution", row.rect);
                if row.changed() {
                    actions.push(SidebarAction::SetHighResolution(value));
                }
            }

            if let Some(audio) = &viewing.audio {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    let (glyph, fallback, tip) = if audio.muted {
                        (theme::ICON_MUTE, "Unmute", "Turn the sound on")
                    } else {
                        (theme::ICON_VOLUME, "Mute", "Mute")
                    };
                    let mute = widgets::icon_button(
                        ui,
                        skin,
                        glyph,
                        fallback,
                        widgets::ICON_BUTTON,
                        false,
                        false,
                    )
                    .on_hover_text(tip);
                    probe!(probe, "sidebar:viewing:mute", mute.rect);
                    if mute.clicked() {
                        actions.push(SidebarAction::SetMuted(!audio.muted));
                    }

                    // Greyed out while muted: the button turns the sound on.
                    ui.add_enabled_ui(!audio.muted, |ui| {
                        let mut volume = audio.volume;
                        let width = ui.available_width();
                        let slider = widgets::slider(
                            ui,
                            skin,
                            &mut volume,
                            width,
                            Some(audio.default_volume),
                        )
                        .on_hover_text(
                            "Volume. The tick is the camera's original level; \
                             above it boosts quiet microphones.",
                        );
                        probe!(probe, "sidebar:viewing:volume", slider.rect);
                        if slider.changed() {
                            actions.push(SidebarAction::SetVolume(volume));
                        }
                    });
                });
            }

            ui.add_enabled_ui(viewing.live, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    let width = ui.available_width() - widgets::ICON_BUTTON - 4.0;
                    let save = ui
                        .allocate_ui(vec2(width, widgets::ICON_BUTTON), |ui| {
                            widgets::nav_item(ui, skin, theme::ICON_CAMERA, "Save picture", false)
                        })
                        .inner
                        .on_hover_text(SAVE_PICTURE_TIP)
                        .on_disabled_hover_text(NO_VIDEO_TIP);
                    probe!(probe, "sidebar:viewing:save-picture", save.rect);
                    if save.clicked() {
                        actions.push(SidebarAction::SavePicture);
                    }
                    let copy = widgets::icon_button(
                        ui,
                        skin,
                        theme::ICON_COPY,
                        "C",
                        widgets::ICON_BUTTON,
                        false,
                        false,
                    )
                    .on_hover_text(COPY_PICTURE_TIP)
                    .on_disabled_hover_text(NO_VIDEO_TIP);
                    probe!(probe, "sidebar:viewing:copy-picture", copy.rect);
                    if copy.clicked() {
                        actions.push(SidebarAction::CopyPicture);
                    }
                });
            });

            ui.add_space(4.0);
            let back = widgets::button(ui, skin, theme::ICON_BACK_TO_WINDOW, "Back to grid", false);
            probe!(probe, "sidebar:viewing:back", back.rect);
            if back.clicked() {
                actions.push(SidebarAction::BackToGrid);
            }
        });
    probe!(probe, "container:sidebar:viewing-card", card.response.rect);
    let _ = (&card, hairline(ppp));
}

// ---------------------------------------------------------------------------
// Collapsed (icons only)
// ---------------------------------------------------------------------------

fn rail(
    ui: &mut egui::Ui,
    skin: &Skin<'_>,
    input: &SidebarInput<'_>,
    actions: &mut Vec<SidebarAction>,
    probe: &Probe,
) {
    let size = widgets::ICON_BUTTON;

    // Header: just the button that expands the sidebar.
    let (header, _) = ui.allocate_exact_size(vec2(size, HEADER_HEIGHT), Sense::hover());
    let button_rect = egui::Rect::from_center_size(header.center(), vec2(size, size));
    let expand = ui
        .allocate_ui_at_rect(button_rect, |ui| {
            widgets::icon_button(ui, skin, theme::ICON_MENU, ">", size, false, false)
                .on_hover_text("Expand the sidebar")
        })
        .inner;
    probe!(probe, "sidebar:toggle", expand.rect);
    if expand.clicked() {
        actions.push(SidebarAction::ToggleCollapsed);
    }

    // The rail never shows a scroll bar (it would not fit next to the
    // buttons); the mouse wheel still scrolls it.
    ScrollArea::vertical()
        .auto_shrink([false, false])
        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing = vec2(0.0, ROW_GAP);

            let add = widgets::icon_button(ui, skin, theme::ICON_ADD, "+", size, false, true)
                .on_hover_text("Add camera");
            probe!(probe, "sidebar:add", add.rect);
            if add.clicked() {
                actions.push(SidebarAction::AddCamera);
            }
            ui.add_space(4.0);

            let buttons = [
                (theme::ICON_SEARCH, "S", "Scan network", SidebarAction::Scan),
                (
                    theme::ICON_REFRESH,
                    "R",
                    REFRESH_TIP,
                    SidebarAction::Refresh,
                ),
                (
                    theme::ICON_FULL_SCREEN,
                    "F",
                    FULL_SCREEN_TIP,
                    SidebarAction::FullScreen,
                ),
                (
                    theme::ICON_KEY,
                    "L",
                    "Default login",
                    SidebarAction::SharedLogin,
                ),
            ];
            for (glyph, fallback, tip, action) in buttons {
                let button = widgets::icon_button(ui, skin, glyph, fallback, size, false, false)
                    .on_hover_text(tip);
                probe!(probe, format!("sidebar:{tip}"), button.rect);
                if button.clicked() {
                    actions.push(action);
                }
            }
            let more = widgets::icon_button(ui, skin, theme::ICON_MORE, "…", size, false, false)
                .on_hover_text("More");
            probe!(probe, "sidebar:More", more.rect);
            more_menu(ui, &more, input, actions, probe);
            let quit = widgets::icon_button(ui, skin, theme::ICON_POWER, "Q", size, false, false)
                .on_hover_text("Quit");
            probe!(probe, "sidebar:Quit", quit.rect);
            if quit.clicked() {
                actions.push(SidebarAction::Quit);
            }

            widgets::divider(ui, skin);

            for (index, camera) in input.cameras.iter().enumerate() {
                let selected = input.enlarged == Some(camera.id);
                let chip = widgets::camera_chip(ui, skin, camera.connection, index + 1, selected)
                    .on_hover_text(format!(
                        "{}\n{} · {}",
                        camera.name,
                        camera.address,
                        camera.connection.label()
                    ));
                probe!(probe, format!("sidebar:camera:{}", camera.id), chip.rect);
                camera_menu(&chip, camera.id, input.miniplayer, actions);
                if chip.clicked() {
                    actions.push(SidebarAction::Select(camera.id.to_owned()));
                }
            }

            if let Some(viewing) = &input.viewing {
                widgets::divider(ui, skin);

                let back = widgets::icon_button(
                    ui,
                    skin,
                    theme::ICON_BACK_TO_WINDOW,
                    "<",
                    size,
                    false,
                    false,
                )
                .on_hover_text("Back to grid");
                probe!(probe, "sidebar:viewing:back", back.rect);
                if back.clicked() {
                    actions.push(SidebarAction::BackToGrid);
                }

                if let Some(high) = viewing.high_resolution {
                    let toggle = widgets::icon_button(ui, skin, "", "HD", size, high, false)
                        .on_hover_text(if high {
                            "Back to the substream"
                        } else {
                            "Higher resolution (main stream)"
                        });
                    probe!(probe, "sidebar:viewing:resolution", toggle.rect);
                    if toggle.clicked() {
                        actions.push(SidebarAction::SetHighResolution(!high));
                    }
                }

                if let Some(audio) = &viewing.audio {
                    let (glyph, fallback, tip) = if audio.muted {
                        (theme::ICON_MUTE, "M", "Turn the sound on")
                    } else {
                        (theme::ICON_VOLUME, "V", "Mute")
                    };
                    let mute = widgets::icon_button(ui, skin, glyph, fallback, size, false, false)
                        .on_hover_text(tip);
                    probe!(probe, "sidebar:viewing:mute", mute.rect);
                    if mute.clicked() {
                        actions.push(SidebarAction::SetMuted(!audio.muted));
                    }
                }

                ui.add_enabled_ui(viewing.live, |ui| {
                    for (glyph, fallback, tip, action, _name) in [
                        (
                            theme::ICON_CAMERA,
                            "P",
                            SAVE_PICTURE_TIP,
                            SidebarAction::SavePicture,
                            "sidebar:viewing:save-picture",
                        ),
                        (
                            theme::ICON_COPY,
                            "C",
                            COPY_PICTURE_TIP,
                            SidebarAction::CopyPicture,
                            "sidebar:viewing:copy-picture",
                        ),
                    ] {
                        let button =
                            widgets::icon_button(ui, skin, glyph, fallback, size, false, false)
                                .on_hover_text(tip)
                                .on_disabled_hover_text(NO_VIDEO_TIP);
                        probe!(probe, _name, button.rect);
                        if button.clicked() {
                            actions.push(action);
                        }
                    }
                });
            }
        });
}
