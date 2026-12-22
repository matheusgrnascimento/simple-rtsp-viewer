//! Windows 11 style dialogs: add and edit camera, default login, network camera
//! scan and removal confirmation.
//!
//! The dialogs only collect and validate data; the app writes the library and
//! the credential vault, based on the returned `DialogAction`.

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex, PoisonError};

use crate::brands::{self, Brand, StreamPaths, BRANDS};
use crate::credentials::Credentials;
use crate::discovery::{self, DeviceState, ScanRequest, ScanStage, SharedProgress, VideoInfo};
use crate::import;
use crate::keys;
use crate::probe::Probe;
use crate::rtsp_url;
use crate::store::{self, CameraAuth, ScanSettings, StoredCamera};
use crate::theme::Palette;

/// Width of the dialog content.
const DIALOG_WIDTH: f32 = 440.0;

/// Height the list of brands may take when open: all of them, without scrolling.
const BRAND_LIST_HEIGHT: f32 = 320.0;

/// Height of the buttons that accept or cancel a dialog.
const FOOTER_HEIGHT: f32 = 32.0;

/// App data the dialogs read.
pub struct DialogEnv<'a> {
    pub palette: &'a Palette,
    pub shared: Option<&'a Credentials>,
    pub cameras: &'a [StoredCamera],
    pub probe: &'a Probe,
}

/// What the app should do after drawing the dialog.
pub enum DialogAction {
    /// Nothing: the dialog stays open.
    None,
    /// Close without changes.
    Close,
    /// Save the camera (new or edited) and its own login, if any.
    SaveCamera {
        camera: StoredCamera,
        own: Option<Credentials>,
    },
    SaveSharedLogin(Credentials),
    /// Add the cameras picked in the scan, remembering the parameters used.
    AddCameras {
        cameras: Vec<StoredCamera>,
        scan: ScanSettings,
    },
    RemoveCamera(String),
}

pub enum Dialog {
    Camera(CameraForm),
    SharedLogin(LoginForm),
    Scan(ScanDialog),
    ConfirmRemove { id: String, label: String },
}

impl Dialog {
    pub fn show(&mut self, ctx: &egui::Context, env: &DialogEnv<'_>) -> DialogAction {
        // An open list (the brands) gets the keys: Esc closes only it.
        let list_open = ctx.memory(|memory| memory.any_popup_open());
        if !list_open && ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
            return DialogAction::Close;
        }
        let enter = !list_open && keys::enter_accepts(ctx);
        match self {
            Dialog::Camera(form) => form.show(ctx, env, enter),
            Dialog::SharedLogin(form) => form.show(ctx, env, enter),
            Dialog::Scan(scan) => scan.show(ctx, env, enter),
            Dialog::ConfirmRemove { id, label } => show_confirm_remove(ctx, env, id, label),
        }
    }
}

// ---------------------------------------------------------------------------
// Add / edit camera
// ---------------------------------------------------------------------------

type TestResult = Arc<Mutex<Option<Result<VideoInfo, String>>>>;

pub struct CameraForm {
    /// `id` of the camera being edited; `None` for a new camera.
    editing: Option<String>,
    name: String,
    host: String,
    port: String,
    main_path: String,
    sub_path: String,
    auth: CameraAuth,
    own_username: String,
    own_password: String,
    error: Option<String>,
    /// Result of the "Test connection" button (`None` inside = in progress).
    test: Option<TestResult>,
    /// The first field still has to get the keyboard focus.
    focus_first: bool,
}

impl CameraForm {
    /// Form for a new camera, with the default port and paths.
    pub fn new(defaults: &ScanSettings) -> Self {
        Self {
            editing: None,
            name: String::new(),
            host: String::new(),
            port: defaults.port.to_string(),
            main_path: defaults.main_path.clone(),
            sub_path: defaults.sub_path.clone(),
            auth: CameraAuth::Shared,
            own_username: String::new(),
            own_password: String::new(),
            error: None,
            test: None,
            focus_first: true,
        }
    }

    /// Form filled in with an existing camera.
    pub fn edit(camera: &StoredCamera, own: Option<&Credentials>) -> Self {
        Self {
            editing: Some(camera.id.clone()),
            name: camera.name.clone().unwrap_or_default(),
            host: camera.host.clone(),
            port: camera.port.to_string(),
            main_path: camera.main_path.clone(),
            sub_path: camera.sub_path.clone().unwrap_or_default(),
            auth: camera.auth,
            own_username: own.map(|login| login.username.clone()).unwrap_or_default(),
            own_password: own.map(|login| login.password.clone()).unwrap_or_default(),
            error: None,
            test: None,
            focus_first: true,
        }
    }

    /// Validates the fields and builds the camera to save.
    fn validated(
        &self,
        cameras: &[StoredCamera],
    ) -> Result<(StoredCamera, Option<Credentials>), String> {
        let name = self.name.trim();
        if name.chars().count() > 100 {
            return Err("The name can have at most 100 characters.".to_owned());
        }
        let host = self.host.trim();
        if !rtsp_url::is_valid_host(host) {
            return Err("Enter the camera's IP, its name or its full rtsp:// address.".to_owned());
        }
        let port: u16 = self
            .port
            .trim()
            .parse()
            .ok()
            .filter(|port| *port > 0)
            .ok_or_else(|| "Invalid port.".to_owned())?;
        let main_path = rtsp_url::normalize_path(&self.main_path);
        if main_path.len() <= 1 {
            return Err("Enter the main stream path.".to_owned());
        }
        let sub_path = Some(self.sub_path.trim())
            .filter(|path| !path.is_empty())
            .map(rtsp_url::normalize_path);
        if sub_path.as_deref() == Some(main_path.as_str()) {
            return Err("The substream needs a path different from the main one.".to_owned());
        }
        if !import::is_valid_rtsp_url(&rtsp_url::build(host, port, &main_path, None)) {
            return Err("Invalid RTSP address.".to_owned());
        }

        let own = (self.auth == CameraAuth::Own).then(|| Credentials {
            username: self.own_username.trim().to_owned(),
            password: self.own_password.clone(),
        });
        if let Some(login) = &own {
            login.validate()?;
        }

        let camera = StoredCamera {
            id: self.editing.clone().unwrap_or_else(store::new_camera_id),
            name: (!name.is_empty()).then(|| name.to_owned()),
            host: host.to_owned(),
            port,
            main_path,
            sub_path,
            auth: self.auth,
        };
        if cameras
            .iter()
            .any(|other| other.id != camera.id && other.same_stream(&camera))
        {
            return Err("This camera is already in the list.".to_owned());
        }
        Ok((camera, own))
    }

    /// Splits a full `rtsp://` address in the address field (what cameras'
    /// manuals give) into the fields of the form. A login in it becomes this
    /// camera's own login, unless it is the default one.
    fn split_address(&mut self, shared: Option<&Credentials>) {
        let Some(url) = rtsp_url::parse_address(&self.host) else {
            return;
        };
        self.host = url.host;
        self.port = url.port.to_string();
        if url.path.len() > 1 && url.path != rtsp_url::normalize_path(&self.main_path) {
            // The substream path was the pair of the other main path.
            self.sub_path = brands::with_main_path(&url.path)
                .and_then(|brand| brand.sub)
                .unwrap_or_default()
                .to_owned();
            self.main_path = url.path;
        }
        match url.credentials {
            Some(login) if shared == Some(&login) => self.auth = CameraAuth::Shared,
            Some(login) => {
                self.auth = CameraAuth::Own;
                self.own_username = login.username;
                self.own_password = login.password;
            }
            None => {}
        }
    }

    /// Fills in the paths of `brand`, and its port unless another was typed on
    /// purpose.
    fn use_brand(&mut self, brand: &Brand) {
        if brands::is_usual_port(&self.port) {
            self.port = brand.port.to_string();
        }
        self.main_path = brand.main.to_owned();
        self.sub_path = brand.sub.unwrap_or_default().to_owned();
    }

    fn start_test(&mut self, ctx: &egui::Context, env: &DialogEnv<'_>) {
        self.split_address(env.shared);
        let (camera, own) = match self.validated(env.cameras) {
            Ok(valid) => valid,
            Err(err) => {
                self.error = Some(err);
                return;
            }
        };
        self.error = None;
        let login = match camera.auth {
            CameraAuth::Shared => env.shared.cloned(),
            CameraAuth::None => None,
            CameraAuth::Own => own,
        };
        let url = rtsp_url::build(&camera.host, camera.port, &camera.main_path, login.as_ref());

        let result: TestResult = Arc::new(Mutex::new(None));
        self.test = Some(result.clone());
        let ctx = ctx.clone();
        tokio::task::spawn_blocking(move || {
            let outcome = discovery::probe(&url);
            *result.lock().unwrap_or_else(PoisonError::into_inner) = Some(outcome);
            ctx.request_repaint();
        });
    }

    fn show(&mut self, ctx: &egui::Context, env: &DialogEnv<'_>, enter: bool) -> DialogAction {
        let title = if self.editing.is_some() {
            "Edit camera"
        } else {
            "Add camera"
        };
        let response = dialog_window(title).show(ctx, |ui| {
            ui.set_width(DIALOG_WIDTH);
            egui::Grid::new("camera_form")
                .num_columns(2)
                .spacing([12.0, 10.0])
                .show(ui, |ui| {
                    ui.label("Address");
                    let address = text_field(ui, &mut self.host, "IP, name or rtsp:// address");
                    focus_once(&address, &mut self.focus_first);
                    let pasted = address.changed()
                        && ui.input(|input| {
                            input
                                .events
                                .iter()
                                .any(|event| matches!(event, egui::Event::Paste(_)))
                        });
                    if pasted || address.lost_focus() {
                        self.split_address(env.shared);
                    }
                    ui.end_row();

                    ui.label("Name");
                    text_field(ui, &mut self.name, "Optional, e.g. Garage");
                    ui.end_row();

                    ui.label("Brand");
                    let current = brands::with_paths(&typed_paths(&self.main_path, &self.sub_path));
                    if let BrandChoice::Brand(brand) = brand_list(ui, env, current.into(), false) {
                        self.use_brand(brand);
                    }
                    ui.end_row();

                    ui.label("Port");
                    ui.add(egui::TextEdit::singleline(&mut self.port).desired_width(80.0));
                    ui.end_row();

                    ui.label("Main stream");
                    text_field(ui, &mut self.main_path, "/stream1");
                    ui.end_row();

                    ui.label("Substream");
                    text_field(ui, &mut self.sub_path, "Optional, e.g. /stream2");
                    ui.end_row();

                    ui.label("Login");
                    ui.vertical(|ui| {
                        let shared_label = if env.shared.is_some() {
                            "Default login"
                        } else {
                            "Default login (not set yet)"
                        };
                        ui.radio_value(&mut self.auth, CameraAuth::Shared, shared_label);
                        ui.radio_value(
                            &mut self.auth,
                            CameraAuth::Own,
                            "Login for this camera only",
                        );
                        ui.radio_value(&mut self.auth, CameraAuth::None, "No login");
                    });
                    ui.end_row();

                    if self.auth == CameraAuth::Own {
                        ui.label("Username");
                        text_field(ui, &mut self.own_username, "");
                        ui.end_row();

                        ui.label("Password");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.own_password)
                                .password(true)
                                .desired_width(f32::INFINITY),
                        );
                        ui.end_row();
                    }
                });

            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let testing = self.test.as_ref().is_some_and(|test| {
                    test.lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .is_none()
                });
                if ui
                    .add_enabled(!testing, secondary_button("Test connection"))
                    .clicked()
                {
                    self.start_test(ctx, env);
                }
                if let Some(test) = &self.test {
                    match &*test.lock().unwrap_or_else(PoisonError::into_inner) {
                        None => {
                            ui.spinner();
                            ui.label("Connecting…");
                        }
                        Some(Ok(info)) => {
                            ui.colored_label(
                                env.palette.success_text,
                                format!("Connected: {info}"),
                            );
                        }
                        Some(Err(err)) => {
                            ui.colored_label(env.palette.critical_text, format!("Failed: {err}"));
                        }
                    }
                }
            });

            show_error(ui, env, self.error.as_deref());
            let footer = footer(ui, env, "Save", true);
            if footer.cancel.clicked() {
                return DialogAction::Close;
            }
            if footer.accept || enter {
                self.split_address(env.shared);
                match self.validated(env.cameras) {
                    Ok((camera, own)) => return DialogAction::SaveCamera { camera, own },
                    Err(err) => self.error = Some(err),
                }
            }
            DialogAction::None
        });
        inner_action(response)
    }
}

// ---------------------------------------------------------------------------
// Default login
// ---------------------------------------------------------------------------

pub struct LoginForm {
    username: String,
    password: String,
    show_password: bool,
    error: Option<String>,
    /// The first field still has to get the keyboard focus.
    focus_first: bool,
}

impl LoginForm {
    pub fn new(current: Option<&Credentials>) -> Self {
        Self {
            username: current
                .map(|login| login.username.clone())
                .unwrap_or_default(),
            password: current
                .map(|login| login.password.clone())
                .unwrap_or_default(),
            show_password: false,
            error: None,
            focus_first: true,
        }
    }

    fn show(&mut self, ctx: &egui::Context, env: &DialogEnv<'_>, enter: bool) -> DialogAction {
        let response = dialog_window("Default camera login").show(ctx, |ui| {
            ui.set_width(DIALOG_WIDTH);
            secondary_text(
                ui,
                env,
                "Used by cameras with the \"Default login\" option, and by the network scan on \
                 the devices you choose to test. It is kept in the Windows Credential Manager.",
            );
            ui.add_space(8.0);
            egui::Grid::new("login_form")
                .num_columns(2)
                .spacing([12.0, 10.0])
                .show(ui, |ui| {
                    ui.label("Username");
                    let username = text_field(ui, &mut self.username, "");
                    focus_once(&username, &mut self.focus_first);
                    ui.end_row();

                    ui.label("Password");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.password)
                            .password(!self.show_password)
                            .desired_width(f32::INFINITY),
                    );
                    ui.end_row();

                    ui.label("");
                    ui.checkbox(&mut self.show_password, "Show password");
                    ui.end_row();
                });

            show_error(ui, env, self.error.as_deref());
            let footer = footer(ui, env, "Save", true);
            if footer.cancel.clicked() {
                return DialogAction::Close;
            }
            if footer.accept || enter {
                let login = Credentials {
                    username: self.username.trim().to_owned(),
                    password: self.password.clone(),
                };
                match login.validate() {
                    Ok(()) => return DialogAction::SaveSharedLogin(login),
                    Err(err) => self.error = Some(err),
                }
            }
            DialogAction::None
        });
        inner_action(response)
    }
}

// ---------------------------------------------------------------------------
// Network scan
// ---------------------------------------------------------------------------

/// Camera found and checked (or not) to be added.
struct Selection {
    checked: bool,
    name: String,
}

pub struct ScanDialog {
    port: String,
    /// Try the paths of every known brand, not only the ones below.
    any_brand: bool,
    main_path: String,
    sub_path: String,
    /// Scan in progress or finished.
    progress: Option<SharedProgress>,
    /// Parameters of the scan in progress or finished.
    scanned_with: Option<ScanRequest>,
    selection: BTreeMap<Ipv4Addr, Selection>,
    error: Option<String>,
}

impl ScanDialog {
    pub fn new(defaults: &ScanSettings) -> Self {
        Self {
            port: defaults.port.to_string(),
            any_brand: true,
            main_path: defaults.main_path.clone(),
            sub_path: defaults.sub_path.clone(),
            progress: None,
            scanned_with: None,
            selection: BTreeMap::new(),
            error: None,
        }
    }

    /// What to look for, from the fields. With "Any brand", the paths of the
    /// last cameras added go first: a home usually has cameras of one brand.
    fn request(&self) -> Result<ScanRequest, String> {
        let port: u16 = self
            .port
            .trim()
            .parse()
            .ok()
            .filter(|port| *port > 0)
            .ok_or_else(|| "Invalid port.".to_owned())?;
        let typed = typed_paths(&self.main_path, &self.sub_path);
        let mut paths = Vec::new();
        if typed.main.len() > 1 {
            paths.push(typed);
        } else if !self.any_brand {
            return Err("Enter the main stream path.".to_owned());
        }
        if self.any_brand {
            for brand in &BRANDS {
                if paths.iter().all(|known| known.main != brand.main) {
                    paths.push(brand.paths());
                }
            }
        }
        Ok(ScanRequest { port, paths })
    }

    fn start(&mut self, ctx: &egui::Context) {
        let request = match self.request() {
            Ok(request) => request,
            Err(err) => {
                self.error = Some(err);
                return;
            }
        };
        self.error = None;
        self.selection.clear();

        let ctx = ctx.clone();
        self.progress = Some(discovery::start_scan(request.clone(), move || {
            ctx.request_repaint()
        }));
        self.scanned_with = Some(request);
    }

    /// The brand and the port, and the paths unless they do not matter.
    fn show_fields(&mut self, ui: &mut egui::Ui, env: &DialogEnv<'_>) {
        let known = brands::with_paths(&typed_paths(&self.main_path, &self.sub_path));
        let current = if self.any_brand {
            BrandChoice::Any
        } else {
            known.into()
        };
        ui.horizontal(|ui| {
            ui.label("Brand");
            match brand_list(ui, env, current, true) {
                BrandChoice::Unchanged => {}
                BrandChoice::Any => self.any_brand = true,
                BrandChoice::Other => self.any_brand = false,
                BrandChoice::Brand(brand) => {
                    self.any_brand = false;
                    if brands::is_usual_port(&self.port) {
                        self.port = brand.port.to_string();
                    }
                    self.main_path = brand.main.to_owned();
                    self.sub_path = brand.sub.unwrap_or_default().to_owned();
                }
            }
            ui.label("Port");
            ui.add(egui::TextEdit::singleline(&mut self.port).desired_width(52.0));
        });
        if !self.any_brand {
            // Not a grid: its columns start narrow and cut the paths.
            ui.horizontal(|ui| {
                for (label, value) in [
                    ("Main", &mut self.main_path),
                    ("Substream", &mut self.sub_path),
                ] {
                    ui.label(label);
                    ui.add(egui::TextEdit::singleline(value).desired_width(150.0));
                }
            });
        }
    }

    fn show(&mut self, ctx: &egui::Context, env: &DialogEnv<'_>, enter: bool) -> DialogAction {
        let snapshot = self.progress.as_ref().map(|progress| {
            progress
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        });
        let running = snapshot
            .as_ref()
            .is_some_and(|progress| progress.stage != ScanStage::Done);

        let response = dialog_window("Scan the network for cameras").show(ctx, |ui| {
            ui.set_width(DIALOG_WIDTH + 80.0);
            secondary_text(
                ui,
                env,
                "Looks for cameras on your local network, by their RTSP port and by ONVIF, \
                 and tests the video paths of the known brands without a login. Devices that \
                 ask for one get the default login only when you test them.",
            );
            if env.shared.is_none() {
                ui.add_space(4.0);
                ui.colored_label(
                    env.palette.critical_text,
                    "Default login not set: cameras that ask for a login can be found but not \
                     tested.",
                );
            }
            ui.add_space(8.0);

            ui.add_enabled_ui(!running, |ui| self.show_fields(ui, env));
            ui.add_space(8.0);

            ui.horizontal(|ui| {
                let label = if snapshot.is_some() {
                    "Scan again"
                } else {
                    "Scan"
                };
                // Enter starts the first scan; afterwards it adds the cameras.
                let scan = ui.add_enabled(!running, accent_button(label, env.palette));
                if scan.clicked() || (enter && snapshot.is_none()) {
                    self.start(ctx);
                }
                if let Some(progress) = &snapshot {
                    if !progress.networks.is_empty() {
                        secondary_text(
                            ui,
                            env,
                            &format!("Network: {}", progress.networks.join(", ")),
                        );
                    }
                }
            });

            if let Some(progress) = &snapshot {
                ui.add_space(8.0);
                show_scan_progress(ui, progress, self.scanned_with.as_ref());
                ui.add_space(4.0);
                self.show_results(ui, env, progress);
            }

            show_error(ui, env, self.error.as_deref());

            let to_add = self.selected_cameras(snapshot.as_ref());
            let label = match to_add.len() {
                0 => "Add".to_owned(),
                count => format!("Add ({count})"),
            };
            let can_add = !to_add.is_empty() && !running;
            let footer = footer(ui, env, &label, can_add);
            if footer.cancel.clicked() {
                return DialogAction::Close;
            }
            if footer.accept || (enter && can_add) {
                // The next camera is probably like these: its form and the next
                // scan start with the same paths.
                if let Some(first) = to_add.first() {
                    let scan = ScanSettings {
                        port: first.port,
                        main_path: first.main_path.clone(),
                        sub_path: first.sub_path.clone().unwrap_or_default(),
                    };
                    return DialogAction::AddCameras {
                        cameras: to_add,
                        scan,
                    };
                }
            }
            DialogAction::None
        });
        inner_action(response)
    }

    fn show_results(
        &mut self,
        ui: &mut egui::Ui,
        env: &DialogEnv<'_>,
        progress: &discovery::ScanProgress,
    ) {
        let port = self
            .scanned_with
            .as_ref()
            .map_or(rtsp_url::DEFAULT_PORT, |scan| scan.port);
        if progress.stage == ScanStage::Done && progress.found.is_empty() {
            secondary_text(
                ui,
                env,
                "No camera was found: no device has this port open or answers ONVIF.",
            );
            return;
        }

        let already_added = |device: &discovery::FoundDevice| {
            let ip = device.ip.to_string();
            env.cameras
                .iter()
                .any(|camera| camera.host == ip && camera.port == port)
        };
        let mut to_test: Option<Vec<Ipv4Addr>> = None;
        let needs_login: Vec<Ipv4Addr> = progress
            .found
            .iter()
            .filter(|device| device.state == DeviceState::NeedsLogin && !already_added(device))
            .map(|device| device.ip)
            .collect();
        if progress.stage == ScanStage::Done && !needs_login.is_empty() {
            secondary_text(
                ui,
                env,
                &format!(
                    "{} device(s) asked for a login. Test only the ones you recognize: \
                     testing sends them the default login.",
                    needs_login.len()
                ),
            );
            let test_all = ui
                .add_enabled(
                    env.shared.is_some(),
                    egui::Button::new(format!(
                        "Test the default login on all {}",
                        needs_login.len()
                    )),
                )
                .on_disabled_hover_text("Set the default login first.");
            if test_all.clicked() {
                to_test = Some(needs_login.clone());
            }
            ui.add_space(4.0);
        }

        egui::ScrollArea::vertical()
            .max_height(260.0)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                for device in &progress.found {
                    let announced = device.announced.as_ref();
                    let name = announced.and_then(|announced| announced.name.as_deref());
                    let ip = match name {
                        Some(name) => format!("{} · {name}", device.ip),
                        None => device.ip.to_string(),
                    };
                    let usable = !matches!(
                        device.state,
                        DeviceState::Failed(_) | DeviceState::PortClosed
                    );
                    if usable && already_added(device) {
                        secondary_text(ui, env, &format!("{ip} · already in the list"));
                        continue;
                    }

                    match &device.state {
                        DeviceState::Open(video) | DeviceState::Verified(video) => {
                            let entry =
                                self.selection
                                    .entry(device.ip)
                                    .or_insert_with(|| Selection {
                                        checked: true,
                                        // With the number, because cameras of the
                                        // same model announce the same name.
                                        name: format!(
                                            "{} {}",
                                            name.unwrap_or("Camera"),
                                            device.ip.octets()[3]
                                        ),
                                    });
                            ui.horizontal(|ui| {
                                ui.checkbox(&mut entry.checked, "");
                                ui.add(
                                    egui::TextEdit::singleline(&mut entry.name)
                                        .desired_width(140.0),
                                );
                                let sub = video
                                    .sub
                                    .as_ref()
                                    .map(|sub| format!(" · substream {}×{}", sub.width, sub.height))
                                    .unwrap_or_else(|| " · no substream".to_owned());
                                let open = if matches!(device.state, DeviceState::Open(_)) {
                                    " · no login"
                                } else {
                                    ""
                                };
                                // The name is already in the field.
                                ui.label(format!("{} · {}{sub}{open}", device.ip, video.main));
                            });
                        }
                        DeviceState::NeedsLogin => {
                            ui.horizontal(|ui| {
                                secondary_text(ui, env, &format!("{ip} · asks for a login"));
                                let test = ui
                                    .add_enabled(
                                        env.shared.is_some(),
                                        egui::Button::new("Test login"),
                                    )
                                    .on_hover_text("Sends the default login to this device.")
                                    .on_disabled_hover_text("Set the default login first.");
                                if test.clicked() {
                                    to_test = Some(vec![device.ip]);
                                }
                            });
                        }
                        DeviceState::Testing => {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                secondary_text(
                                    ui,
                                    env,
                                    &format!("{ip} · testing the default login…"),
                                );
                            });
                        }
                        DeviceState::Failed(err) => {
                            secondary_text(ui, env, &format!("{ip} · port open, but {err}"));
                        }
                        DeviceState::PortClosed => {
                            secondary_text(
                                ui,
                                env,
                                &format!(
                                    "{ip} · port {port} is closed: turn RTSP on in the camera's \
                                     settings"
                                ),
                            );
                        }
                    }
                }
            });

        if let (Some(ips), Some(shared), Some(request), Some(shared_progress)) = (
            to_test,
            env.shared,
            self.scanned_with.as_ref(),
            self.progress.as_ref(),
        ) {
            let ctx = ui.ctx().clone();
            discovery::test_login(
                shared_progress,
                ips,
                request.clone(),
                shared.clone(),
                move || ctx.request_repaint(),
            );
        }
    }

    /// Cameras checked to be added, ready to save.
    fn selected_cameras(&self, progress: Option<&discovery::ScanProgress>) -> Vec<StoredCamera> {
        let (Some(progress), Some(scan)) = (progress, &self.scanned_with) else {
            return Vec::new();
        };
        progress
            .found
            .iter()
            .filter_map(|device| {
                let paths = &device.state.video()?.paths;
                let selection = self.selection.get(&device.ip)?;
                selection.checked.then(|| StoredCamera {
                    id: store::new_camera_id(),
                    name: Some(selection.name.trim().to_owned()).filter(|name| !name.is_empty()),
                    host: device.ip.to_string(),
                    port: scan.port,
                    main_path: paths.main.clone(),
                    sub_path: paths.sub.clone(),
                    // A camera that opened without a login is never sent one.
                    auth: if matches!(device.state, DeviceState::Open(_)) {
                        CameraAuth::None
                    } else {
                        CameraAuth::Shared
                    },
                })
            })
            .collect()
    }
}

fn show_scan_progress(
    ui: &mut egui::Ui,
    progress: &discovery::ScanProgress,
    scan: Option<&ScanRequest>,
) {
    let port = scan.map_or(rtsp_url::DEFAULT_PORT, |scan| scan.port);
    let fraction = if progress.total == 0 {
        1.0
    } else {
        progress.done as f32 / progress.total as f32
    };
    let text = match progress.stage {
        ScanStage::Ports => format!(
            "Looking for port {port} on {} addresses… ({}/{})",
            progress.total, progress.done, progress.total
        ),
        ScanStage::Probing => format!(
            "Testing {} device(s) with the port open… ({}/{})",
            progress.total, progress.done, progress.total
        ),
        ScanStage::Done => {
            let cameras = progress
                .found
                .iter()
                .filter(|device| device.state.video().is_some())
                .count();
            let asking = progress
                .found
                .iter()
                .filter(|device| device.state == DeviceState::NeedsLogin)
                .count();
            if asking == 0 {
                format!("Scan finished: {cameras} camera(s) responding.")
            } else {
                format!(
                    "Scan finished: {cameras} camera(s) responding, {asking} asking for a login."
                )
            }
        }
    };
    ui.add(egui::ProgressBar::new(fraction).text(text));
}

// ---------------------------------------------------------------------------
// Remove camera
// ---------------------------------------------------------------------------

fn show_confirm_remove(
    ctx: &egui::Context,
    env: &DialogEnv<'_>,
    id: &str,
    label: &str,
) -> DialogAction {
    let response = dialog_window("Remove camera").show(ctx, |ui| {
        ui.set_width(DIALOG_WIDTH - 80.0);
        ui.label(format!("Remove \"{label}\" from the list?"));
        secondary_text(ui, env, "It can be added again later.");
        let footer = footer(ui, env, "Remove", true);
        // Enter answers with the harmless button until the user picks another.
        if ui.memory(|memory| memory.focused()).is_none() {
            footer.cancel.request_focus();
        }
        if footer.accept {
            DialogAction::RemoveCamera(id.to_owned())
        } else if footer.cancel.clicked() {
            DialogAction::Close
        } else {
            DialogAction::None
        }
    });
    inner_action(response)
}

// ---------------------------------------------------------------------------
// Shared pieces
// ---------------------------------------------------------------------------

fn dialog_window(title: &str) -> egui::Window<'static> {
    egui::Window::new(title.to_owned())
        .id(egui::Id::new((
            "simple_rtsp_viewer_dialog",
            title.to_owned(),
        )))
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
}

fn inner_action(response: Option<egui::InnerResponse<Option<DialogAction>>>) -> DialogAction {
    response
        .and_then(|response| response.inner)
        .unwrap_or(DialogAction::None)
}

/// Paths typed in two fields, ready to use: the substream is optional.
fn typed_paths(main: &str, sub: &str) -> StreamPaths {
    StreamPaths {
        main: rtsp_url::normalize_path(main),
        sub: Some(sub.trim())
            .filter(|sub| !sub.is_empty())
            .map(rtsp_url::normalize_path),
    }
}

/// What a list of brands shows or what was picked in it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BrandChoice {
    /// Nothing was picked in this frame.
    Unchanged,
    /// Every known brand.
    Any,
    /// Paths that are not of a known brand.
    Other,
    Brand(&'static Brand),
}

impl From<Option<&'static Brand>> for BrandChoice {
    fn from(brand: Option<&'static Brand>) -> Self {
        brand.map_or(BrandChoice::Other, BrandChoice::Brand)
    }
}

impl BrandChoice {
    fn label(self) -> &'static str {
        match self {
            BrandChoice::Any => "Any brand",
            BrandChoice::Brand(brand) => brand.name,
            BrandChoice::Other | BrandChoice::Unchanged => "Other",
        }
    }
}

/// Drop-down list of the known brands, showing `current`. With `for_scan` it
/// also offers every brand at once and typing the paths of another one; in the
/// form of a camera, "Other" only shows that the paths were typed.
fn brand_list(
    ui: &mut egui::Ui,
    env: &DialogEnv<'_>,
    current: BrandChoice,
    for_scan: bool,
) -> BrandChoice {
    let known = BRANDS.iter().map(BrandChoice::Brand);
    let mut choices: Vec<BrandChoice> = known.collect();
    if for_scan {
        choices.insert(0, BrandChoice::Any);
        choices.push(BrandChoice::Other);
    }
    let mut picked = BrandChoice::Unchanged;
    let list = egui::ComboBox::from_id_source("brand")
        .selected_text(current.label())
        .width(210.0)
        .height(BRAND_LIST_HEIGHT)
        .show_ui(ui, |ui| {
            for choice in choices {
                let item = ui.selectable_label(choice == current, choice.label());
                probe!(
                    env.probe,
                    format!("dialog:brand:{}", choice.label()),
                    item.rect
                );
                if item.clicked() {
                    picked = choice;
                }
            }
        });
    probe!(env.probe, "dialog:brand", list.response.rect);
    picked
}

fn text_field(ui: &mut egui::Ui, value: &mut String, hint: &str) -> egui::Response {
    ui.add(
        egui::TextEdit::singleline(value)
            .hint_text(hint)
            .desired_width(f32::INFINITY),
    )
}

/// Gives `response` the keyboard focus when the dialog opens. Repeated until
/// it has it: egui ignores the request in the frame that only measures a new
/// window.
fn focus_once(response: &egui::Response, pending: &mut bool) {
    if !*pending {
        return;
    }
    if response.has_focus() {
        *pending = false;
    } else {
        response.request_focus();
    }
}

fn secondary_text(ui: &mut egui::Ui, env: &DialogEnv<'_>, text: &str) {
    ui.add(egui::Label::new(egui::RichText::new(text).color(env.palette.text_secondary)).wrap());
}

fn show_error(ui: &mut egui::Ui, env: &DialogEnv<'_>, error: Option<&str>) {
    if let Some(error) = error {
        ui.add_space(6.0);
        ui.colored_label(env.palette.critical_text, error);
    }
}

/// Primary button, in the Windows accent color.
pub fn accent_button(text: &str, palette: &Palette) -> egui::Button<'static> {
    egui::Button::new(egui::RichText::new(text.to_owned()).color(palette.on_accent))
        .fill(palette.accent)
        .min_size(egui::vec2(96.0, 32.0))
}

pub fn secondary_button(text: &str) -> egui::Button<'static> {
    egui::Button::new(text.to_owned()).min_size(egui::vec2(96.0, 32.0))
}

/// What the user did in the footer of a dialog.
struct Footer {
    /// The primary button was clicked.
    accept: bool,
    cancel: egui::Response,
}

/// Bottom of a dialog: the primary button and Cancel, at the right.
fn footer(ui: &mut egui::Ui, env: &DialogEnv<'_>, primary: &str, primary_enabled: bool) -> Footer {
    ui.add_space(16.0);
    // With its own height: a right-to-left layout otherwise takes all the
    // height the window could have, which stretches the dialog.
    let size = egui::vec2(ui.available_width(), FOOTER_HEIGHT);
    let layout = egui::Layout::right_to_left(egui::Align::Center);
    let row = ui.allocate_ui_with_layout(size, layout, |ui| {
        let cancel = ui.add(secondary_button("Cancel"));
        let accept = ui
            .add_enabled(primary_enabled, accent_button(primary, env.palette))
            .clicked();
        Footer { accept, cancel }
    });
    probe!(env.probe, "dialog:footer", row.response.rect);
    row.inner
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form() -> CameraForm {
        let mut form = CameraForm::new(&ScanSettings::default());
        form.host = "192.168.50.124".to_owned();
        form
    }

    #[test]
    fn new_camera_form_uses_default_paths_and_shared_login() {
        let (camera, own) = form().validated(&[]).unwrap();
        assert_eq!(camera.host, "192.168.50.124");
        assert_eq!(camera.port, 554);
        assert_eq!(camera.main_path, "/stream1");
        assert_eq!(camera.sub_path.as_deref(), Some("/stream2"));
        assert_eq!(camera.auth, CameraAuth::Shared);
        assert_eq!(camera.name, None);
        assert!(own.is_none());
    }

    #[test]
    fn paths_are_normalized_and_empty_substream_is_none() {
        let mut form = form();
        form.main_path = "live/main".to_owned();
        form.sub_path = "  ".to_owned();
        let (camera, _) = form.validated(&[]).unwrap();
        assert_eq!(camera.main_path, "/live/main");
        assert_eq!(camera.sub_path, None);
    }

    #[test]
    fn invalid_fields_are_reported() {
        let mut bad_host = form();
        bad_host.host = "living room camera".to_owned();
        assert!(bad_host.validated(&[]).is_err());

        let mut bad_port = form();
        bad_port.port = "0".to_owned();
        assert!(bad_port.validated(&[]).is_err());

        let mut same_paths = form();
        same_paths.sub_path = "/stream1".to_owned();
        assert!(same_paths.validated(&[]).is_err());

        let mut bad_login = form();
        bad_login.auth = CameraAuth::Own;
        bad_login.own_username = String::new();
        assert!(bad_login.validated(&[]).is_err());
    }

    #[test]
    fn own_login_is_returned_separately() {
        let mut form = form();
        form.auth = CameraAuth::Own;
        form.own_username = " admin ".to_owned();
        form.own_password = "secret".to_owned();
        let (camera, own) = form.validated(&[]).unwrap();
        assert_eq!(camera.auth, CameraAuth::Own);
        let own = own.unwrap();
        assert_eq!(own.username, "admin");
        assert_eq!(own.password, "secret");
    }

    #[test]
    fn duplicate_camera_is_rejected_but_editing_itself_is_fine() {
        let (existing, _) = form().validated(&[]).unwrap();
        assert!(form().validated(std::slice::from_ref(&existing)).is_err());

        let mut editing = CameraForm::edit(&existing, None);
        editing.name = "Garage".to_owned();
        let (edited, _) = editing.validated(std::slice::from_ref(&existing)).unwrap();
        assert_eq!(edited.id, existing.id);
        assert_eq!(edited.name.as_deref(), Some("Garage"));
    }

    /// Draws `dialog` for one frame with `events` and returns what it asked for.
    fn frame(
        ctx: &egui::Context,
        dialog: &mut Dialog,
        shared: Option<&Credentials>,
        probe: &Probe,
        events: Vec<egui::Event>,
    ) -> DialogAction {
        let palette = Palette::new(true, egui::Color32::BLUE);
        let mut action = DialogAction::None;
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 760.0),
            )),
            events,
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            let env = DialogEnv {
                palette: &palette,
                shared,
                cameras: &[],
                probe,
            };
            action = dialog.show(ctx, &env);
        });
        action
    }

    /// A few frames without input, as when the dialog just opened.
    fn open(ctx: &egui::Context, dialog: &mut Dialog, probe: &Probe) {
        for _ in 0..4 {
            probe.take();
            frame(ctx, dialog, None, probe, vec![]);
        }
    }

    fn camera_form(dialog: &Dialog) -> &CameraForm {
        match dialog {
            Dialog::Camera(form) => form,
            _ => panic!("not the camera dialog"),
        }
    }

    #[test]
    fn dialogs_are_as_tall_as_their_content() {
        let scan = ScanSettings::default();
        let dialogs = [
            ("Add camera", Dialog::Camera(CameraForm::new(&scan))),
            (
                "Default camera login",
                Dialog::SharedLogin(LoginForm::new(None)),
            ),
            (
                "Scan the network for cameras",
                Dialog::Scan(ScanDialog::new(&scan)),
            ),
            (
                "Remove camera",
                Dialog::ConfirmRemove {
                    id: "a".to_owned(),
                    label: "Garage".to_owned(),
                },
            ),
        ];
        for (title, mut dialog) in dialogs {
            let ctx = egui::Context::default();
            let probe = Probe::default();
            open(&ctx, &mut dialog, &probe);
            let recorded = probe.take();
            let (_, footer) = recorded
                .iter()
                .find(|(name, _)| name == "dialog:footer")
                .expect("the footer was drawn");
            let id = egui::Id::new(("simple_rtsp_viewer_dialog", title.to_owned()));
            let window = ctx
                .memory(|memory| memory.area_rect(id))
                .unwrap_or_else(|| panic!("{title}: the window was not drawn"));
            let below = window.max.y - footer.max.y;
            assert!(
                (0.0..=24.0).contains(&below),
                "{title}: {below} points of empty space under the buttons"
            );
            assert!((footer.height() - FOOTER_HEIGHT).abs() < 0.5, "{title}");
        }
    }

    #[test]
    fn typing_starts_in_the_first_field_and_enter_saves() {
        let ctx = egui::Context::default();
        let probe = Probe::default();
        let mut dialog = Dialog::Camera(CameraForm::new(&ScanSettings::default()));
        open(&ctx, &mut dialog, &probe);

        // Nothing typed yet: Enter tries to save, and says what is missing.
        let enter = || vec![keys::press(egui::Key::Enter)];
        let action = frame(&ctx, &mut dialog, None, &probe, enter());
        assert!(matches!(action, DialogAction::None));
        assert!(camera_form(&dialog).error.is_some());

        let mut dialog = Dialog::Camera(CameraForm::new(&ScanSettings::default()));
        let ctx = egui::Context::default();
        open(&ctx, &mut dialog, &probe);
        let typed = vec![egui::Event::Text("192.0.2.7".to_owned())];
        frame(&ctx, &mut dialog, None, &probe, typed);
        match frame(&ctx, &mut dialog, None, &probe, enter()) {
            DialogAction::SaveCamera { camera, .. } => assert_eq!(camera.host, "192.0.2.7"),
            _ => panic!("Enter did not save"),
        }
    }

    #[test]
    fn enter_never_removes_a_camera_by_itself() {
        let ctx = egui::Context::default();
        let probe = Probe::default();
        let mut dialog = Dialog::ConfirmRemove {
            id: "a".to_owned(),
            label: "Garage".to_owned(),
        };
        open(&ctx, &mut dialog, &probe);
        let enter = vec![keys::press(egui::Key::Enter)];
        let action = frame(&ctx, &mut dialog, None, &probe, enter);
        assert!(matches!(action, DialogAction::Close));
    }

    #[test]
    fn a_pasted_address_fills_the_form_at_once() {
        let ctx = egui::Context::default();
        let probe = Probe::default();
        let mut dialog = Dialog::Camera(CameraForm::new(&ScanSettings::default()));
        open(&ctx, &mut dialog, &probe);
        let url = "rtsp://admin:secret@192.0.2.7:8554/Streaming/Channels/101";
        let paste = vec![egui::Event::Paste(url.to_owned())];
        frame(&ctx, &mut dialog, None, &probe, paste);

        let form = camera_form(&dialog);
        assert_eq!(form.host, "192.0.2.7");
        assert_eq!(form.port, "8554");
        assert_eq!(form.main_path, "/Streaming/Channels/101");
        // The substream is the pair of this path in the same brand.
        assert_eq!(form.sub_path, "/Streaming/Channels/102");
        assert_eq!(form.auth, CameraAuth::Own);
        assert_eq!(form.own_username, "admin");
        assert_eq!(form.own_password, "secret");
    }

    /// The two halves of a click at `pos`, one per frame.
    fn click(
        ctx: &egui::Context,
        dialog: &mut Dialog,
        probe: &Probe,
        pos: egui::Pos2,
    ) -> DialogAction {
        let mut action = DialogAction::None;
        for pressed in [true, false] {
            let button = egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            let events = vec![egui::Event::PointerMoved(pos), button];
            action = frame(ctx, dialog, None, probe, events);
        }
        action
    }

    #[test]
    fn picking_a_brand_fills_the_paths_and_the_port() {
        let ctx = egui::Context::default();
        let probe = Probe::default();
        let mut dialog = Dialog::Camera(form());
        open(&ctx, &mut dialog, &probe);
        let rects = probe.take();
        let rect = |name: &str| {
            let found = rects.iter().find(|(known, _)| known == name);
            found.map(|(_, rect)| *rect)
        };
        let list = rect("dialog:brand").expect("the list of brands");
        click(&ctx, &mut dialog, &probe, list.center());
        assert!(ctx.memory(|memory| memory.any_popup_open()));

        // Esc closes the list and not the dialog; another one, the dialog.
        let press = |key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let esc = vec![press(egui::Key::Escape)];
        let action = frame(&ctx, &mut dialog, None, &probe, esc.clone());
        assert!(matches!(action, DialogAction::None));
        frame(&ctx, &mut dialog, None, &probe, vec![]);
        assert!(!ctx.memory(|memory| memory.any_popup_open()));
        let action = frame(&ctx, &mut dialog, None, &probe, esc);
        assert!(matches!(action, DialogAction::Close));

        // The first brand is the one of the form: pick the second.
        frame(&ctx, &mut dialog, None, &probe, vec![]);
        click(&ctx, &mut dialog, &probe, list.center());
        probe.take();
        frame(&ctx, &mut dialog, None, &probe, vec![]);
        let name = format!("dialog:brand:{}", BRANDS[1].name);
        let second = probe
            .take()
            .into_iter()
            .find(|(known, _)| *known == name)
            .expect("the second brand")
            .1;
        click(&ctx, &mut dialog, &probe, second.center());
        let form = camera_form(&dialog);
        assert_eq!(form.main_path, BRANDS[1].main);
        assert_eq!(Some(form.sub_path.as_str()), BRANDS[1].sub);
    }

    #[test]
    fn a_brand_keeps_a_port_typed_on_purpose() {
        let foscam = BRANDS.iter().find(|brand| brand.port == 88);
        let foscam = foscam.expect("a brand with a port of its own");
        let mut form = form();
        form.use_brand(foscam);
        assert_eq!(form.port, "88");
        form.port = "8554".to_owned();
        form.use_brand(&BRANDS[0]);
        assert_eq!(form.port, "8554");
        form.use_brand(foscam);
        assert_eq!(form.port, "8554");
        assert_eq!(form.main_path, foscam.main);
    }

    #[test]
    fn a_scan_tries_the_paths_of_the_last_cameras_first() {
        let defaults = ScanSettings {
            port: 554,
            main_path: "/Streaming/Channels/101".to_owned(),
            sub_path: String::new(),
        };
        let mut dialog = ScanDialog::new(&defaults);
        let any = dialog.request().expect("a valid request");
        assert_eq!(any.paths.len(), BRANDS.len(), "no path is tried twice");
        assert_eq!(any.paths[0].main, "/Streaming/Channels/101");
        assert_eq!(any.paths[0].sub, None);

        // One brand, or the paths typed, are the only ones tried.
        dialog.any_brand = false;
        dialog.main_path = "live".to_owned();
        let one = dialog.request().expect("a valid request");
        assert_eq!(one.paths.len(), 1);
        assert_eq!(one.paths[0].main, "/live");
        dialog.main_path.clear();
        assert!(dialog.request().is_err());
        dialog.port = "0".to_owned();
        assert!(dialog.request().is_err());
    }

    #[test]
    fn splitting_an_address_keeps_what_it_does_not_say() {
        let shared = Credentials {
            username: "admin".to_owned(),
            password: "secret".to_owned(),
        };
        // The default login and the usual path: only the host changes.
        let mut known = form();
        known.host = "rtsp://admin:secret@192.0.2.7/stream1".to_owned();
        known.split_address(Some(&shared));
        assert_eq!(known.host, "192.0.2.7");
        assert_eq!(known.auth, CameraAuth::Shared);
        assert_eq!(known.own_password, "");
        assert_eq!(known.sub_path, "/stream2");

        // Only a port after the host.
        let mut port = form();
        port.host = "192.0.2.7:8554".to_owned();
        port.split_address(None);
        assert_eq!(
            (port.host.as_str(), port.port.as_str()),
            ("192.0.2.7", "8554")
        );
        assert_eq!(port.main_path, "/stream1");
        assert_eq!(port.auth, CameraAuth::Shared);

        // Another protocol stays in the field, and is refused when saving.
        let mut http = form();
        http.host = "http://192.0.2.7/video".to_owned();
        http.split_address(None);
        assert_eq!(http.host, "http://192.0.2.7/video");
        assert!(http.validated(&[]).is_err());
    }
}
