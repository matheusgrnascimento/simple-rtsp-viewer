//! RTSP camera discovery on the local network.
//!
//! In two stages: first it tries to open the RTSP port on every address of the
//! network interfaces' subnets (parallel TCP connections with a short timeout),
//! while asking which ONVIF cameras are there (`onvif`); then, only on the
//! addresses with the port open, it opens the video paths of the known brands
//! through FFmpeg, to confirm it is a camera and read the resolution. Each
//! subnet is limited to a /24 (254 addresses).
//!
//! The scan itself never sends a login. In RTSP the server picks how the client
//! authenticates, and any device on the network listening on the port could ask
//! for "Basic" authentication and receive the password in plain text. Devices
//! that ask for a login are listed as such, and get the default login only when
//! the user chooses to test them (`test_login`).

use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::Semaphore;
use tokio::task::{JoinHandle, JoinSet};

use crate::brands::StreamPaths;
use crate::credentials::Credentials;
use crate::onvif::{self, Announcement};
use crate::rtsp_url;
use crate::streaming::input;

/// Timeout for the RTSP port to accept the connection. On a local network a
/// camera answers within a few milliseconds.
const CONNECT_TIMEOUT: Duration = Duration::from_millis(700);
/// Simultaneous port probe connections.
const PORT_SCAN_CONCURRENCY: usize = 128;
/// Cameras tested by FFmpeg at the same time.
const PROBE_CONCURRENCY: usize = 6;
/// FFmpeg network timeout when testing a path.
const PROBE_TIMEOUT: Duration = Duration::from_secs(4);

/// Video found on an RTSP path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoInfo {
    pub width: u32,
    pub height: u32,
    pub codec: String,
}

impl std::fmt::Display for VideoInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}×{} {}", self.width, self.height, self.codec)
    }
}

/// Camera found on the network, or other device with the RTSP port open, and what
/// testing its video paths found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundDevice {
    pub ip: Ipv4Addr,
    pub state: DeviceState,
    /// What it says about itself, if it is an ONVIF camera.
    pub announced: Option<Announcement>,
}

/// What is known about a device with the RTSP port open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceState {
    /// Its video opened without a login.
    Open(FoundVideo),
    /// It asked for a login; it has not been sent one.
    NeedsLogin,
    /// The default login is being tested on it.
    Testing,
    /// Its video opened with the default login.
    Verified(FoundVideo),
    /// Not usable: the reason (path not found, login refused...).
    Failed(String),
    /// An ONVIF camera without the RTSP port open.
    PortClosed,
}

/// The video of a device and the paths it opened with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundVideo {
    pub main: VideoInfo,
    /// Substream, if it opened.
    pub sub: Option<VideoInfo>,
    /// `sub` is only set when the substream opened.
    pub paths: StreamPaths,
}

impl DeviceState {
    /// The video, when it opened.
    pub fn video(&self) -> Option<&FoundVideo> {
        match self {
            DeviceState::Open(video) | DeviceState::Verified(video) => Some(video),
            _ => None,
        }
    }
}

/// Why a path did not open.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ProbeError {
    /// The device asked for a login, or refused the one sent.
    Login,
    /// The device answered, but has no video on this path: another one may
    /// work.
    Path(String),
    /// Anything else, which another path would not solve.
    Other(String),
}

impl std::fmt::Display for ProbeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProbeError::Login => f.write_str("login refused"),
            ProbeError::Path(reason) | ProbeError::Other(reason) => f.write_str(reason),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanStage {
    /// Probing the RTSP port on each address.
    Ports,
    /// Opening the video paths on the addresses that answered.
    Probing,
    Done,
}

/// Scan progress, shared with the UI.
#[derive(Debug, Clone)]
pub struct ScanProgress {
    pub stage: ScanStage,
    /// Finished items and total of the current stage.
    pub done: usize,
    pub total: usize,
    /// Scanned subnets, like "192.168.50.0/24".
    pub networks: Vec<String>,
    /// Addresses with the port open, in IP order.
    pub found: Vec<FoundDevice>,
}

pub type SharedProgress = Arc<Mutex<ScanProgress>>;

/// What to look for.
#[derive(Debug, Clone)]
pub struct ScanRequest {
    pub port: u16,
    /// Video paths to try on each device, in this order, until one works.
    pub paths: Vec<StreamPaths>,
}

impl ScanRequest {
    /// The same paths, with the ones of the brand the device announced first.
    fn for_device(mut self, announced: Option<&Announcement>) -> Self {
        if let Some(brand) = announced.and_then(|announced| announced.brand) {
            self.paths.sort_by_key(|paths| paths.main != brand.main);
        }
        self
    }
}

/// Starts the scan in the background (needs an active tokio runtime) and
/// returns the progress, updated after each address. `on_progress` is called on
/// every update (the UI uses it to repaint).
pub fn start_scan(
    request: ScanRequest,
    on_progress: impl Fn() + Send + Sync + 'static,
) -> SharedProgress {
    let networks = local_networks();
    let own: BTreeSet<Ipv4Addr> = networks.iter().map(|(ip, _)| *ip).collect();
    let hosts: BTreeSet<Ipv4Addr> = networks
        .iter()
        .flat_map(|(ip, prefix)| hosts_in_network(*ip, *prefix))
        .filter(|host| !own.contains(host))
        .collect();

    let progress = Arc::new(Mutex::new(ScanProgress {
        stage: ScanStage::Ports,
        done: 0,
        total: hosts.len(),
        networks: networks
            .iter()
            .map(|(ip, prefix)| network_label(*ip, *prefix))
            .collect(),
        found: Vec::new(),
    }));
    let shared = progress.clone();

    tokio::spawn(async move {
        let hosts = Arc::new(hosts);
        // At the same time as the search by port.
        let announced = tokio::spawn(onvif::discover(own, hosts.clone()));
        run_scan(request, &hosts, announced, shared, Arc::new(on_progress)).await;
    });
    progress
}

/// Tests an RTSP path through FFmpeg and reads the video. Blocking: call it on
/// its own thread (e.g. `spawn_blocking`).
pub fn probe(url: &str) -> Result<VideoInfo, String> {
    open_video(url).map_err(|err| err.to_string())
}

fn open_video(url: &str) -> Result<VideoInfo, ProbeError> {
    let input = input::open(url, PROBE_TIMEOUT).map_err(describe_error)?;
    let stream = input
        .streams()
        .best(ffmpeg_next::media::Type::Video)
        .ok_or_else(|| ProbeError::Path("no video on this path".to_owned()))?;
    let parameters = stream.parameters();
    if !input::is_allowed_video(parameters.id()) {
        return Err(ProbeError::Other(format!(
            "unsupported video ({})",
            parameters.id().name().to_uppercase()
        )));
    }
    // SAFETY: reads fields of a valid `AVCodecParameters` while `input` is
    // open.
    let (width, height) = unsafe {
        let raw = parameters.as_ptr();
        ((*raw).width, (*raw).height)
    };
    Ok(VideoInfo {
        width: u32::try_from(width).unwrap_or(0),
        height: u32::try_from(height).unwrap_or(0),
        codec: parameters.id().name().to_uppercase(),
    })
}

/// Short message for the most common errors when opening an RTSP path.
fn describe_error(err: ffmpeg_next::Error) -> ProbeError {
    use ffmpeg_next::Error;
    match err {
        Error::HttpUnauthorized | Error::HttpForbidden => ProbeError::Login,
        Error::HttpNotFound => ProbeError::Path("path not found".to_owned()),
        // How other cameras refuse a path they do not have; some just close the
        // connection.
        Error::HttpBadRequest
        | Error::HttpOther4xx
        | Error::HttpServerError
        | Error::InvalidData
        | Error::Eof
        | Error::Other {
            errno: ffmpeg_next::error::ECONNRESET,
        } => ProbeError::Path(err.to_string()),
        other => ProbeError::Other(other.to_string()),
    }
}

/// Private IPv4 addresses of the network interfaces (no loopback or
/// link-local), with the prefix length of each subnet.
fn local_networks() -> Vec<(Ipv4Addr, u8)> {
    let Ok(interfaces) = if_addrs::get_if_addrs() else {
        return Vec::new();
    };
    interfaces
        .into_iter()
        .filter_map(|interface| match interface.addr {
            if_addrs::IfAddr::V4(v4) => Some((v4.ip, v4.prefixlen)),
            if_addrs::IfAddr::V6(_) => None,
        })
        .filter(|(ip, _)| ip.is_private() && !ip.is_loopback() && !ip.is_link_local())
        .collect()
}

/// Host addresses of the subnet of `ip`, limited to a /24 (larger subnets are
/// scanned only within the /24 of `ip` itself). Excludes the network and
/// broadcast addresses; empty for /31 and /32.
pub fn hosts_in_network(ip: Ipv4Addr, prefix: u8) -> Vec<Ipv4Addr> {
    let prefix = prefix.clamp(24, 32);
    if prefix >= 31 {
        return Vec::new();
    }
    let mask = u32::MAX << (32 - prefix);
    let network = u32::from(ip) & mask;
    let broadcast = network | !mask;
    ((network + 1)..broadcast).map(Ipv4Addr::from).collect()
}

fn network_label(ip: Ipv4Addr, prefix: u8) -> String {
    let prefix = prefix.clamp(24, 32);
    let mask = u32::MAX.checked_shl(32 - u32::from(prefix)).unwrap_or(0);
    format!("{}/{prefix}", Ipv4Addr::from(u32::from(ip) & mask))
}

async fn run_scan(
    request: ScanRequest,
    hosts: &BTreeSet<Ipv4Addr>,
    announced: JoinHandle<BTreeMap<Ipv4Addr, Announcement>>,
    progress: SharedProgress,
    on_progress: Arc<dyn Fn() + Send + Sync>,
) {
    let open = find_open_ports(hosts, request.port, &progress, &on_progress).await;
    let mut announced = announced.await.unwrap_or_default();

    update(&progress, &on_progress, |progress| {
        progress.stage = ScanStage::Probing;
        progress.done = 0;
        progress.total = open.len();
        // The cameras the search by port cannot see.
        progress.found = announced
            .iter()
            .filter(|(ip, _)| !open.contains(ip))
            .map(|(ip, announced)| FoundDevice {
                ip: *ip,
                state: DeviceState::PortClosed,
                announced: Some(announced.clone()),
            })
            .collect();
    });

    let semaphore = Arc::new(Semaphore::new(PROBE_CONCURRENCY));
    let mut probes = JoinSet::new();
    for ip in open {
        let semaphore = semaphore.clone();
        let announced = announced.remove(&ip);
        let request = request.clone().for_device(announced.as_ref());
        probes.spawn(async move {
            let _permit = semaphore.acquire_owned().await.ok()?;
            tokio::task::spawn_blocking(move || FoundDevice {
                ip,
                state: probe_device(ip, &request, None),
                announced,
            })
            .await
            .ok()
        });
    }
    while let Some(result) = probes.join_next().await {
        let device = result.ok().flatten();
        update(&progress, &on_progress, |progress| {
            if let Some(device) = device {
                progress.found.push(device);
                progress.found.sort_by_key(|device| device.ip);
            }
            progress.done += 1;
        });
    }

    update(&progress, &on_progress, |progress| {
        progress.stage = ScanStage::Done;
    });
}

async fn find_open_ports(
    hosts: &BTreeSet<Ipv4Addr>,
    port: u16,
    progress: &SharedProgress,
    on_progress: &Arc<dyn Fn() + Send + Sync>,
) -> Vec<Ipv4Addr> {
    let semaphore = Arc::new(Semaphore::new(PORT_SCAN_CONCURRENCY));
    let mut checks = JoinSet::new();
    for &ip in hosts {
        let semaphore = semaphore.clone();
        checks.spawn(async move {
            let _permit = semaphore.acquire_owned().await.ok()?;
            let connected =
                tokio::time::timeout(CONNECT_TIMEOUT, tokio::net::TcpStream::connect((ip, port)))
                    .await;
            matches!(connected, Ok(Ok(_))).then_some(ip)
        });
    }

    let mut open = Vec::new();
    while let Some(result) = checks.join_next().await {
        if let Ok(Some(ip)) = result {
            open.push(ip);
        }
        update(progress, on_progress, |progress| progress.done += 1);
    }
    open.sort();
    open
}

/// Tries the paths of the request on `ip`, with `credentials` or without any
/// login, until one opens.
///
/// It goes on only while the device says it does not have the path. A refused
/// login ends it: cameras lock the login after a few wrong attempts.
fn probe_device(
    ip: Ipv4Addr,
    request: &ScanRequest,
    credentials: Option<&Credentials>,
) -> DeviceState {
    let host = ip.to_string();
    let url = |path: &str| rtsp_url::build(&host, request.port, path, credentials);

    let mut refused = "no path to try".to_owned();
    for paths in &request.paths {
        let main = match open_video(&url(&paths.main)) {
            Ok(main) => main,
            Err(ProbeError::Login) if credentials.is_none() => return DeviceState::NeedsLogin,
            Err(ProbeError::Path(reason)) => {
                refused = reason;
                continue;
            }
            Err(err) => return DeviceState::Failed(err.to_string()),
        };
        let sub = paths.sub.as_deref().and_then(|sub| {
            let video = open_video(&url(sub)).ok()?;
            Some((video, sub.to_owned()))
        });
        let (sub, sub_path) = sub.unzip();
        let video = FoundVideo {
            main,
            sub,
            paths: StreamPaths {
                main: paths.main.clone(),
                sub: sub_path,
            },
        };
        return if credentials.is_some() {
            DeviceState::Verified(video)
        } else {
            DeviceState::Open(video)
        };
    }
    DeviceState::Failed(if request.paths.len() > 1 {
        "none of the known video paths worked".to_owned()
    } else {
        refused
    })
}

/// Tests the default login on the devices at `ips`, which the user chose
/// (they asked for a login during the scan). Each one shows `Testing` and
/// then the result, in `progress`. Needs an active tokio runtime.
pub fn test_login(
    progress: &SharedProgress,
    ips: Vec<Ipv4Addr>,
    request: ScanRequest,
    credentials: Credentials,
    on_progress: impl Fn() + Send + Sync + 'static,
) {
    let on_progress: Arc<dyn Fn() + Send + Sync> = Arc::new(on_progress);
    set_state(progress, &on_progress, &ips, || DeviceState::Testing);

    let devices: Vec<(Ipv4Addr, ScanRequest)> = {
        let progress = progress.lock().unwrap_or_else(PoisonError::into_inner);
        let chosen = progress.found.iter().filter(|it| ips.contains(&it.ip));
        chosen
            .map(|it| (it.ip, request.clone().for_device(it.announced.as_ref())))
            .collect()
    };
    let semaphore = Arc::new(Semaphore::new(PROBE_CONCURRENCY));
    for (ip, request) in devices {
        let semaphore = semaphore.clone();
        let credentials = credentials.clone();
        let progress = progress.clone();
        let on_progress = on_progress.clone();
        tokio::spawn(async move {
            let Ok(_permit) = semaphore.acquire_owned().await else {
                return;
            };
            let state =
                tokio::task::spawn_blocking(move || probe_device(ip, &request, Some(&credentials)))
                    .await
                    .unwrap_or_else(|err| DeviceState::Failed(err.to_string()));
            set_state(&progress, &on_progress, &[ip], || state.clone());
        });
    }
}

fn set_state(
    progress: &SharedProgress,
    on_progress: &Arc<dyn Fn() + Send + Sync>,
    ips: &[Ipv4Addr],
    state: impl Fn() -> DeviceState,
) {
    update(progress, on_progress, |progress| {
        for device in &mut progress.found {
            if ips.contains(&device.ip) {
                device.state = state();
            }
        }
    });
}

fn update(
    progress: &SharedProgress,
    on_progress: &Arc<dyn Fn() + Send + Sync>,
    change: impl FnOnce(&mut ScanProgress),
) {
    change(&mut progress.lock().unwrap_or_else(PoisonError::into_inner));
    on_progress();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::brands::{Brand, BRANDS};

    #[test]
    fn slash_24_has_254_hosts_without_network_and_broadcast() {
        let hosts = hosts_in_network(Ipv4Addr::new(192, 168, 100, 110), 24);
        assert_eq!(hosts.len(), 254);
        assert_eq!(hosts.first(), Some(&Ipv4Addr::new(192, 168, 100, 1)));
        assert_eq!(hosts.last(), Some(&Ipv4Addr::new(192, 168, 100, 254)));
    }

    #[test]
    fn larger_networks_are_limited_to_the_own_slash_24() {
        let hosts = hosts_in_network(Ipv4Addr::new(10, 1, 2, 3), 16);
        assert_eq!(hosts.len(), 254);
        assert!(hosts.iter().all(|host| host.octets()[..3] == [10, 1, 2]));
        assert_eq!(network_label(Ipv4Addr::new(10, 1, 2, 3), 16), "10.1.2.0/24");
    }

    #[test]
    fn smaller_networks_keep_their_size() {
        let hosts = hosts_in_network(Ipv4Addr::new(192, 168, 1, 70), 26);
        assert_eq!(hosts.len(), 62);
        assert_eq!(hosts.first(), Some(&Ipv4Addr::new(192, 168, 1, 65)));
        assert!(hosts_in_network(Ipv4Addr::new(192, 168, 1, 1), 31).is_empty());
        assert!(hosts_in_network(Ipv4Addr::new(192, 168, 1, 1), 32).is_empty());
    }

    #[test]
    fn the_scan_never_sends_the_login_and_testing_it_does() {
        ffmpeg_next::init().expect("FFmpeg initializes");
        let (port, requests) = crate::streaming::test_device::basic_auth();
        let request = ScanRequest {
            port,
            paths: BRANDS.iter().map(Brand::paths).collect(),
        };
        let ip = Ipv4Addr::LOCALHOST;
        let login = Credentials {
            username: "admin".to_owned(),
            password: "secret".to_owned(),
        };

        assert_eq!(probe_device(ip, &request, None), DeviceState::NeedsLogin);
        let anonymous = requests.lock().expect("requests").clone();
        assert!(!anonymous.is_empty(), "the device was not contacted");
        assert!(
            anonymous
                .iter()
                .all(|r| !r.to_ascii_lowercase().contains("authorization")),
            "the scan sent a login: {anonymous:?}"
        );

        // Only the explicit test sends it (and this device refuses it).
        assert_eq!(
            probe_device(ip, &request, Some(&login)),
            DeviceState::Failed("login refused".to_owned())
        );
        let all = requests.lock().expect("requests").clone();
        let sent: Vec<&String> = all
            .iter()
            .filter(|r| r.to_ascii_lowercase().contains("authorization: basic"))
            .collect();
        assert!(!sent.is_empty());
        // A refused login is not tried again with the other brands' paths: the
        // camera would lock it.
        assert!(sent.iter().all(|r| r.contains("/stream1")), "{sent:?}");
    }

    #[test]
    fn a_missing_path_goes_on_to_the_next_brand() {
        ffmpeg_next::init().expect("FFmpeg initializes");
        let (port, requests) = crate::streaming::test_device::without_paths();
        let request = ScanRequest {
            port,
            paths: BRANDS.iter().map(Brand::paths).collect(),
        };
        assert_eq!(
            probe_device(Ipv4Addr::LOCALHOST, &request, None),
            DeviceState::Failed("none of the known video paths worked".to_owned())
        );
        let asked = requests.lock().expect("requests").clone();
        for brand in &BRANDS {
            let path = format!("{} RTSP/1.0", brand.main);
            assert!(
                asked.iter().any(|request| request.contains(&path)),
                "{} was not tried",
                brand.name
            );
        }

        // With a single path, the reason is the camera's.
        let one = ScanRequest {
            port,
            paths: vec![BRANDS[0].paths()],
        };
        assert_eq!(
            probe_device(Ipv4Addr::LOCALHOST, &one, None),
            DeviceState::Failed("path not found".to_owned())
        );
    }

    #[test]
    fn the_announced_brand_is_tried_first() {
        let request = ScanRequest {
            port: 554,
            paths: BRANDS.iter().map(Brand::paths).collect(),
        };
        let announced = Announcement {
            name: None,
            brand: crate::brands::named_in("Reolink"),
        };
        let ordered = request.clone().for_device(Some(&announced));
        assert_eq!(ordered.paths[0].main, "/Preview_01_main");
        // The others keep their order, and none is added or lost.
        assert_eq!(ordered.paths[1], request.paths[0]);
        assert_eq!(ordered.paths.len(), request.paths.len());
        assert_eq!(request.clone().for_device(None).paths, request.paths);
        // The paths the user chose are the only ones tried.
        let one = ScanRequest {
            port: 554,
            paths: vec![BRANDS[0].paths()],
        };
        assert_eq!(one.clone().for_device(Some(&announced)).paths, one.paths);
    }

    #[test]
    fn a_scan_joins_the_open_ports_and_the_announced_cameras() {
        ffmpeg_next::init().expect("FFmpeg initializes");
        let (port, _requests) = crate::streaming::test_device::basic_auth();
        let runtime = tokio::runtime::Runtime::new().expect("test runtime");
        let camera = |name: &str| Announcement {
            name: Some(name.to_owned()),
            brand: None,
        };
        // Nothing listens on this address of the computer itself.
        let silent = Ipv4Addr::new(127, 0, 0, 77);
        let hosts = BTreeSet::from([Ipv4Addr::LOCALHOST, silent]);
        let progress: SharedProgress = Arc::new(Mutex::new(ScanProgress {
            stage: ScanStage::Ports,
            done: 0,
            total: hosts.len(),
            networks: Vec::new(),
            found: Vec::new(),
        }));
        let request = ScanRequest {
            port,
            paths: vec![BRANDS[0].paths()],
        };
        runtime.block_on(async {
            let announced = BTreeMap::from([
                (Ipv4Addr::LOCALHOST, camera("Door")),
                (silent, camera("Garage")),
            ]);
            let announced = tokio::spawn(async move { announced });
            run_scan(
                request,
                &hosts,
                announced,
                progress.clone(),
                Arc::new(|| {}),
            )
            .await;
        });
        let progress = progress.lock().expect("progress");
        assert_eq!(progress.stage, ScanStage::Done);
        let expected = [
            (Ipv4Addr::LOCALHOST, DeviceState::NeedsLogin, "Door"),
            (silent, DeviceState::PortClosed, "Garage"),
        ]
        .map(|(ip, state, name)| FoundDevice {
            ip,
            state,
            announced: Some(camera(name)),
        });
        assert_eq!(progress.found, expected);
    }

    #[test]
    fn video_info_is_shown_with_resolution_and_codec() {
        let info = VideoInfo {
            width: 2560,
            height: 1440,
            codec: "H264".to_owned(),
        };
        assert_eq!(info.to_string(), "2560×1440 H264");
    }
}
