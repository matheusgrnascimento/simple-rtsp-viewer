# Simple RTSP Viewer

Simple desktop viewer for watching multiple RTSP cameras in a grid. The project is written in Rust, uses `egui`/`eframe` for the interface and FFmpeg to connect to, decode and convert the video streams.

## Features

- cameras managed by the app itself: add, edit and remove them from the interface;
- local network discovery, by RTSP port and by ONVIF, that knows the video paths of the [common brands](#brands);
- camera logins kept in the Windows Credential Manager, never in a file;
- import and export of the list of cameras as a JSON file;
- **pictures** of a camera, saved to a file or copied, at the full resolution of the stream being shown;
- a **sidebar** (collapsible to icons) with the actions, the list of cameras with their live status, and, for the enlarged camera, its resolution, sound and a way back to the grid. Nothing floats over the video, so no control can cover another or the picture;
- simultaneous display of the streams in a responsive grid that picks the number of columns that gives the largest video for the window shape;
- visual indicators for connected, reconnecting and failed streams;
- automatic reconnection with progressive backoff when a stream drops, and a **Refresh** action to reconnect every camera;
- camera reordering by drag and drop;
- double-click a tile, or click a camera in the sidebar, to enlarge it (double-click, `Esc` or **Back to grid** returns);
- press 1 to 9 to enlarge the camera at that position; the same number again returns to the grid, another number switches to that camera;
- **full screen** (`F11`) with only the video, and [keyboard shortcuts](#keyboard) for the common actions;
- scroll over the enlarged camera to zoom in and out around the pointer, and drag to move the zoomed picture (the zoom resets when you leave the camera or switch to another);
- substream (lower resolution) everywhere by default; the enlarged camera has a **Higher resolution** switch in the sidebar to use the main stream;
- camera sound: the grid is silent, and enlarging a camera plays its audio through the default Windows output device, with mute and volume controls (see [Sound](#sound));
- frames scaled (bicubic) to their exact on-screen size in physical pixels during decoding and drawn 1:1, with borders and text aligned to the pixel grid at any display scaling, for a sharp picture and interface;
- GPU video decoding (D3D11VA), falling back to the CPU automatically when the GPU does not support the video;
- Windows 11 look: light/dark theme following the system, Windows accent color, Segoe fonts and Mica backdrop;
- one app per Windows session: opening it again brings the running window to the front;
- runs in the background with an icon in the notification area, and a **miniplayer** of a chosen camera on right-click (see [Background and miniplayer](#background-and-miniplayer));
- optional start with Windows, in the background;
- grid order, volume, sidebar state, and the size and position of the window and of the miniplayer saved automatically;
- support for cameras with authentication, without exposing credentials in the logs.

## Requirements

- stable Rust;
- FFmpeg 7.x (tested with 7.1) with shared libraries and development headers;
- libclang from LLVM 19, used by bindgen while compiling the FFmpeg bindings. `ffmpeg-sys-next` 7.1 uses bindgen 0.70, which generates invalid bindings with recent LLVM releases (LLVM 23, for example, fails).

### Windows

The `setup.ps1` script installs Rust and the Visual Studio Build Tools with `winget`, downloads FFmpeg 7.1 (shared build) and a portable copy of libclang 19 (a download of about 800 MB on the first run, no administrator rights needed), sets the environment variables and builds the executable in release mode:

```powershell
powershell -ExecutionPolicy Bypass -File .\setup.ps1
```

To use tools that are already installed, or to only configure FFmpeg and build:

```powershell
.\setup.ps1 -SkipInstall
```

## Manual build

With `FFMPEG_DIR`, `LIBCLANG_PATH` (the `bin` folder of an LLVM 19 install, containing `libclang.dll`) and the FFmpeg shared library directory set in the environment:

```bash
cargo build --release
```

## Installer

`installer\build-installer.ps1` builds two installers in `dist\`, both with the executable (C runtime linked statically, so no Visual C++ Redistributable is needed), the FFmpeg DLLs it uses and the license files. The installed executable is `Simple RTSP Viewer.exe`.

`SimpleRtspViewer-<version>-setup.exe` is a Windows 11 style installer (`installer\setup`, a small Rust program with the files compressed inside). It installs for the current user only, to `%LocalAppData%\Programs\Simple RTSP Viewer`, with no administrator rights; it updates in place, replaces an MSI install, and has its own uninstaller in Settings > Apps. It needs the Rust MSVC toolchain to build.

`SimpleRtspViewer-<version>-x64.msi` is the standard installer, for deployment tools. It installs for all users to `Program Files\Simple RTSP Viewer` by default; the Advanced button of the first page switches to the current user only (`%LocalAppData%\Programs\Simple RTSP Viewer`, no administrator prompt). It closes the running app when it updates, adds a Start menu shortcut, offers to open the app at the end and can be removed from Windows Settings > Apps. It needs [WiX Toolset 5](https://wixtoolset.org) with the UI and Util extensions:

```powershell
dotnet tool install --global wix --version 5.0.2
wix extension add -g WixToolset.UI.wixext/5.0.2
wix extension add -g WixToolset.Util.wixext/5.0.2
powershell -ExecutionPolicy Bypass -File .\installer\build-installer.ps1
```

The bundled FFmpeg build is licensed under the GPL v3; its license is installed in the `licenses` folder.

## Cameras

Cameras are managed from the sidebar (the button at its top collapses it to icons; hover an icon for its name):

- **Add camera**: address, port, name, brand, main stream and substream paths, and the login (the default one, one for this camera only, or none). Choosing the brand fills in its [paths and port](#brands). A full address (`rtsp://user:password@192.168.1.10:554/stream1`, as in the camera's manual) pasted in the address field fills the other fields; its login becomes the login of this camera only, unless it is the default one, and the substream is cleared when the path is not of a known brand, for you to fill in. The "Test connection" button checks the camera before saving.
- **Scan network**: probes the RTSP port (554 by default) on every address of the local network, limited to 254 addresses per interface, asks the same addresses which ONVIF cameras are there, and opens the video paths **without a login**: the ones of the last camera added, then the ones of every known brand, or only the brand you choose. A camera that answers ONVIF is listed with its name, and the paths of its brand are tried first; if its RTSP port is closed, the list says so, because RTSP is usually an option in the camera's settings. Cameras that respond are listed with their IP and resolution, and you choose which ones to add. Devices that ask for a login are listed as such, and get the default login only when you click **Test login** (or test them all): in RTSP the device decides how the password is sent, and a device that is not a camera of yours could ask for it in plain text, so test only devices you recognize. A refused login is never tried again on the other paths, because cameras lock the login after a few wrong attempts.
- **Refresh** (`F5`): reconnects every camera, without waiting for the reconnection backoff.
- **Full screen** (`F11`): only the video, on the whole screen. `F11` or the context menu of a camera leaves it, and so does `Esc` in the grid.
- **Default login**: username and password used by the cameras, and by the network scan on the devices you choose to test. They are kept in the Windows Credential Manager as a generic credential of the "Simple RTSP Viewer" service.
- **More**: **Import cameras…** merges the cameras of a JSON file (format below) into the list, **Export cameras…** saves the list to such a file, and **Start with Windows** (see [Background and miniplayer](#background-and-miniplayer)).
- **Cameras list**: every camera with a status dot (green connected, amber connecting, red disconnected or waiting for you to fix something, such as a refused login), its name and address. Click one to enlarge it (click it again to go back); right-click to edit or remove it. Right-clicking a tile in the grid offers the same.

**Save picture**, in the sidebar while a camera is enlarged or in the context menu of any camera, saves the current picture as a PNG in `Pictures\Simple RTSP Viewer`, named after the camera, the date and the time. The button next to it copies the picture instead. Both take it at the full resolution of the stream being shown, whatever the zoom or the size of the window: turn on **Higher resolution** for the best picture.

When a camera has no video, its tile says why: **Login refused**, **Camera not answering** (off, or a wrong address), **Stream path not found**, **Video not supported** or, when a connection drops, **Reconnecting…**. The app keeps trying by itself, up to every 30 seconds; a refused login is repeated much less often (30 seconds, then up to 10 minutes), because cameras lock the login after a few wrong attempts. Changing the login or using **Refresh** tries again at once.

The list is stored in `%APPDATA%\Simple RTSP Viewer\cameras.json`, without any password, already in grid order. The same file keeps the volume, the mute choice, the sidebar state, the size and position of the window and of the miniplayer for the next time the app opens.

### Brands

In RTSP each maker chooses the path of the video. The app knows the ones below, from each maker's support pages or manuals; only TP-Link Tapo was tested with a real camera. A model can differ, or have the paths changed in its settings: if so, choose **Other** in the scan, or type the paths in the camera's form.

| Brand | Main stream | Substream | Port |
|---|---|---|---|
| TP-Link Tapo, VIGI | `/stream1` | `/stream2` | 554 |
| Intelbras, Dahua, Amcrest | `/cam/realmonitor?channel=1&subtype=0` | `/cam/realmonitor?channel=1&subtype=1` | 554 |
| Hikvision | `/Streaming/Channels/101` | `/Streaming/Channels/102` | 554 |
| Reolink | `/Preview_01_main` | `/Preview_01_sub` | 554 |
| Uniview | `/media/video1` | `/media/video2` | 554 |
| Axis | `/axis-media/media.amp` | `/axis-media/media.amp?resolution=640x360` | 554 |
| Hanwha Wisenet | `/profile2/media.smp` | | 554 |
| Foscam | `/videoMain` | `/videoSub` | 88 |

A scan looks at one port: for a Foscam camera, choose the brand (or type its port) in the scan.

### Import file

The import file is a JSON file with a list of cameras, up to 64 at a time. The `url` field is required; `name` and `substream_url` are optional:

```json
[
  {
    "url": "rtsp://user:password@192.168.1.10:554/stream1",
    "substream_url": "rtsp://user:password@192.168.1.10:554/stream2",
    "name": "Front door"
  },
  {
    "url": "rtsp://192.168.1.20/stream1",
    "name": "Garage"
  }
]
```

`substream_url` points to the camera's secondary stream, which has a lower resolution (on TP-Link Tapo cameras, for example, `stream1` is the main stream and `stream2` the secondary one). The app shows it by default, also when a camera is enlarged, which cuts CPU and network usage considerably; the main stream is only opened with the **Higher resolution** button of the enlarged camera. Without `substream_url`, the camera always uses `url`. An invalid `substream_url` is ignored without dropping the camera.

On import, the login embedded in the URLs goes to the Credential Manager: the first login found becomes the default login (if there is none yet), and cameras with a different login get their own login. Cameras already in the list are skipped.

**Export cameras…** writes the same format, without any username or password, so the file can be kept as a backup or taken to another computer. Each camera gets a `login` field that says which login it uses: `default` (the default login), `own` (one for this camera only) or `none`. After importing it elsewhere, set the default login and enter the login of the cameras that have their own: the app tells how many there are.

On the first run, if there is a `cameras.json` in the current folder (the format of the previous version), it is imported automatically, keeping the order from `layout.json`. After that, these two files are no longer used; since the old `cameras.json` has the password in plain text, you should delete it. It is ignored by Git to avoid accidentally committing real addresses and credentials.

## Keyboard

| Key | Action |
|---|---|
| `1` to `9` | enlarges the camera at that position; again, returns to the grid |
| `←` `→` | previous and next camera, while one is enlarged |
| `Esc` | returns to the grid, or leaves the full screen |
| `Ctrl+S` | saves a picture of the enlarged camera |
| `Ctrl+C` | copies a picture of the enlarged camera |
| `F5` | reconnects every camera |
| `F11` | enters or leaves the full screen |
| `Tab`, `Enter` | moves between the controls and the cameras (outlined), and uses the outlined one |

In a dialog, `Enter` is the main button and `Esc` cancels; when removing a camera, `Enter` cancels unless you move to **Remove**.

## Background and miniplayer

Only one copy of the app runs per Windows session. Opening it again (from the Start menu, a shortcut or the executable) does not start a second one: it shows the window of the one already running.

Closing the window does not close the app: it keeps running in the background, with its icon in the notification area (next to the clock; it may be in the overflow menu behind the arrow). The first time, a notification says so. In the background no camera is open, so the app uses no network or CPU for video.

- **Click** the icon to open the app again, as it was.
- **Right-click** the icon to open the **miniplayer**: a small window, always on top, in the bottom-right corner of the screen, with one camera (its substream, without sound). Right-click the icon again to close it. Drag it by its title or its video to move it, or by an edge or a corner to resize it: the video keeps its proportions, and it opens there with that size the next time. Its buttons open the full app or close it, and double-clicking the video opens the full app.
- **Right-click the miniplayer** for its menu: another camera, **Open Simple RTSP Viewer** and **Quit**.
- The miniplayer shows the camera chosen in its menu, or with **Show in miniplayer** in the context menu of a camera (in the sidebar or in the grid). Without a choice it shows the first camera of the grid. The choice is saved.
- To close the app for real, use **Quit** in the miniplayer's menu or in the sidebar.

**More > Start with Windows**, off by default, opens the app in the background when you sign in: only the icon, with no window and no camera open. It is an entry of the current user, that you can also turn off in Windows Settings > Apps > Startup. `"Simple RTSP Viewer.exe" --background` does the same by hand.

The installers close the running app before updating it, also when it is in the background.

## Sound

The grid never plays sound: the audio packets of every stream are read together with the video but dropped without being decoded, so the cameras in the grid cost nothing for audio. When you enlarge a camera, the app starts decoding the audio of the stream it already has open (the substream or the main one, there is no reconnection), converts it to stereo at the sample rate of the default output device and plays it. Going back to the grid, or enlarging another camera, moves or stops the sound; the output device is paused while no camera is enlarged.

The sidebar shows, in the card of the enlarged camera (only if the stream has audio):

- a **mute button**, which also stops decoding the audio while muted;
- a **volume slider**. Half way (marked with a tick) plays the camera audio at its original level and full volume boosts it by 12 dB, because camera microphones are usually quiet. The mute and volume choices are the same for every camera and are remembered between runs.

The accepted audio codecs are the ones cameras use: G.711 (A-law and µ-law), G.726, AAC and Opus. G.711 A-law (8 kHz, mono, what TP-Link Tapo cameras send) is the one tested, with real camera data; the others go through the same path but were not tested. A track in any other codec is treated as no sound.

The sound follows the default Windows output device: when it changes or is unplugged, the app opens the new one. If no output can be opened, the app shows an error once and keeps trying while a camera is enlarged.

## Log

The app logs what it does (connections, failures, crashes) to `%LOCALAPPDATA%\Simple RTSP Viewer\logs\simple-rtsp-viewer.log`. At 2 MB the file becomes `simple-rtsp-viewer.old.log`, replacing the previous one, so the log never takes more than 4 MB. It has the addresses of the cameras but never a login. The `RUST_LOG` environment variable (`debug`, for example) changes the level.

## Security

Everything a camera sends goes through FFmpeg, so the app opens it with allow lists: only RTSP over TCP (no files or other protocols), only the RTSP demuxer, and only the video codecs of cameras (H.264, HEVC and MJPEG) and the audio codecs above. A stream in any other codec is refused before a decoder is opened for it. Keep the bundled FFmpeg on the latest 7.1.x release.

The network scan stays in the local networks of the computer. The ONVIF search sends one question to them, without any login or anything about you or the computer; it only counts answers that come from the addresses being scanned, uses them to show a name and to choose the paths to try first, and ignores the addresses written inside them.

The setup loads the DLLs it uses only from `System32`, never from the folder it runs in (usually Downloads), where a planted DLL with a system name would otherwise run inside it.

## Running

```powershell
.\target\release\simple-rtsp-viewer.exe
```

A camera file passed as an argument is imported into the list on startup:

```powershell
.\target\release\simple-rtsp-viewer.exe other-cameras.json
```

Two environment variables turn off features that depend on the video driver, useful to compare performance or to work around problems:

| Variable | Effect when `0` |
|---|---|
| `RTSP_VIEWER_GPU_DECODE` | decodes on the CPU instead of the GPU |
| `RTSP_VIEWER_MICA` | uses a solid background instead of Mica |

```powershell
$env:RTSP_VIEWER_GPU_DECODE = "0"; .\target\release\simple-rtsp-viewer.exe
```

## Tests

```bash
cargo test
```

The interface has layout tests that draw it without a window at several window sizes (down to the 720x480 minimum), display scales (100%, 150%, 200%), themes and numbers of cameras (0 to 64), and fail if any component overlaps another, leaves its area or covers the sidebar. They do not open any camera connection. Two manual benchmarks exist for tuning (they are ignored by default):

```bash
# cost of each pixel-converter filter (swscale), per frame
cargo test --release scaler_benchmark -- --ignored --nocapture
# cost of one frame of the interface
cargo test --release ui_frame_benchmark -- --ignored --nocapture
```

## License

MIT. See [LICENSE](LICENSE).
