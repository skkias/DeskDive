//! Optional, capture-only Wayland path. Compositors differ in how they expose
//! screenshots: wlroots compositors work with `grim`, while KDE Plasma's KWin
//! serves screenshots over `org.kde.KWin.ScreenShot2` (with Spectacle as a
//! fallback). No global input capabilities are assumed in a Wayland session.

use std::collections::HashMap;
use std::io::Read;
use std::os::fd::AsFd;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use zbus::{Fd, OwnedVariant, Variant};

mod hyprland;

use super::kwin::{self, LogicalOutput};
use super::*;

#[derive(Clone, Debug, PartialEq)]
struct WaylandMonitor {
    info: MonitorInfo,
    /// Logical output rectangle from xdg-output, in the compositor's global
    /// logical layout. Used to map a uniform Spectacle fallback capture onto
    /// the native per-output pixel grid.
    logical: Rect,
}

#[derive(Clone)]
pub struct WaylandDesktop {
    core: Arc<DesktopCore>,
    monitors: Arc<Mutex<Vec<WaylandMonitor>>>,
    capture: Arc<Mutex<CaptureTool>>,
    /// Present in a Hyprland session using grim: the compositor's own monitors.
    hyprland: Option<hyprland::Hyprland>,
}

pub fn connect() -> Result<Arc<dyn DesktopBackend>, DesktopError> {
    Ok(Arc::new(WaylandDesktop::new()?))
}

/// Which capture mechanism this desktop session uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureTool {
    Grim,
    KWin,
    Spectacle,
}

impl CaptureTool {
    /// KWin does not implement wlr-screencopy, so KDE sessions call KWin's
    /// ScreenShot2 D-Bus interface directly (falling back to Spectacle).
    /// Everything else uses grim, the wlroots screencopy client.
    pub fn detect() -> Self {
        Self::detect_from(
            std::env::var("XDG_CURRENT_DESKTOP").ok().as_deref(),
            std::env::var("DESKTOP_SESSION").ok().as_deref(),
            std::env::var("KDE_FULL_SESSION").ok().as_deref(),
            std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok().as_deref(),
            std::env::var("SWAYSOCK").ok().as_deref(),
        )
    }

    fn detect_from(
        current_desktop: Option<&str>,
        desktop_session: Option<&str>,
        kde_full_session: Option<&str>,
        hyprland: Option<&str>,
        sway: Option<&str>,
    ) -> Self {
        let active = |value: Option<&str>| value.is_some_and(|value| !value.trim().is_empty());
        if active(hyprland) || active(sway) {
            return Self::Grim;
        }
        Self::from_session(current_desktop, desktop_session, kde_full_session)
    }

    fn from_session(
        current_desktop: Option<&str>,
        desktop_session: Option<&str>,
        kde_full_session: Option<&str>,
    ) -> Self {
        let mentions_kde = |value: &str| {
            value.split(':').any(|part| {
                let part = part.trim().to_ascii_lowercase();
                part == "kde" || part.contains("plasma")
            })
        };
        // XDG_CURRENT_DESKTOP describes the compositor this client is actually
        // running in. DESKTOP_SESSION and KDE_FULL_SESSION can leak in from a
        // parent Plasma session when a nested compositor starts, so they are
        // only consulted when XDG_CURRENT_DESKTOP is absent.
        if let Some(current) = current_desktop
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return if mentions_kde(current) {
                Self::KWin
            } else {
                Self::Grim
            };
        }
        if desktop_session.is_some_and(mentions_kde)
            || kde_full_session.is_some_and(|value| value.eq_ignore_ascii_case("true"))
        {
            Self::KWin
        } else {
            Self::Grim
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Grim => "grim",
            Self::KWin => "KWin ScreenShot2",
            Self::Spectacle => "spectacle",
        }
    }

    /// External binary needed by this mechanism, if any.
    pub fn command(self) -> Option<&'static str> {
        match self {
            Self::Grim => Some("grim"),
            Self::KWin => None,
            Self::Spectacle => Some("spectacle"),
        }
    }

    fn install_hint(self) -> &'static str {
        match self {
            Self::Grim => {
                "screen capture on Wayland needs `grim`. Install it with your package manager \
                 (pacman -S grim, apt install grim, dnf install grim)"
            }
            Self::KWin => "KWin ScreenShot2 is not available",
            Self::Spectacle => {
                "screen capture on KDE Wayland needs `spectacle`. Install it with your package manager \
                 (pacman -S spectacle, apt install spectacle, dnf install spectacle)"
            }
        }
    }

    fn timeout(self) -> Duration {
        match self {
            // A healthy grim capture takes well under a second. Anything this
            // slow means a wedged compositor, and waiting longer would hang
            // `doctor` and the session.
            Self::Grim => Duration::from_secs(10),
            Self::KWin => KWIN_TIMEOUT,
            // Spectacle starts a Qt process and PNG-encodes the whole desktop,
            // which takes a few seconds on a large multi-monitor setup.
            Self::Spectacle => Duration::from_secs(30),
        }
    }
}

const KWIN_SERVICE: &str = "org.kde.KWin";
const KWIN_PATH: &str = "/org/kde/KWin/ScreenShot2";
const KWIN_INTERFACE: &str = "org.kde.KWin.ScreenShot2";
const KWIN_NO_AUTHORIZED: &str = "org.kde.KWin.ScreenShot2.Error.NoAuthorized";
const KWIN_TIMEOUT: Duration = Duration::from_secs(10);

/// Runs `command` to completion, but never longer than `timeout`. On timeout
/// the child is killed and reaped, so nothing is left running or defunct.
pub(super) fn output_within(
    command: &mut std::process::Command,
    timeout: Duration,
) -> std::io::Result<std::process::Output> {
    use std::io::Read;
    use std::process::Stdio;

    // Drain both pipes on their own threads. A PNG is megabytes, and a full
    // pipe would block the child forever.
    fn drain(mut pipe: impl Read + Send + 'static) -> std::thread::JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = pipe.read_to_end(&mut bytes);
            bytes
        })
    }

    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = drain(child.stdout.take().expect("stdout is piped"));
    let stderr = drain(child.stderr.take().expect("stderr is piped"));

    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    Ok(std::process::Output {
        status,
        stdout: stdout.join().unwrap_or_default(),
        stderr: stderr.join().unwrap_or_default(),
    })
}

fn frame(tool: CaptureTool) -> Result<RgbaImage, DesktopError> {
    match tool {
        CaptureTool::Grim => grim_frame(),
        CaptureTool::KWin => Err(DesktopError::Backend(
            "KWin capture needs a monitor name".into(),
        )),
        CaptureTool::Spectacle => spectacle_frame(),
    }
}

fn launch_error(tool: CaptureTool, error: std::io::Error) -> DesktopError {
    match error.kind() {
        std::io::ErrorKind::NotFound => DesktopError::Unavailable(tool.install_hint().into()),
        std::io::ErrorKind::TimedOut => DesktopError::Unavailable(format!(
            "{} did not answer within {}s. The compositor may be unresponsive",
            tool.name(),
            tool.timeout().as_secs()
        )),
        _ => DesktopError::Unavailable(format!("{}: {error}", tool.name())),
    }
}

fn exit_error(tool: CaptureTool, status: &std::process::ExitStatus, stderr: &[u8]) -> DesktopError {
    let stderr = String::from_utf8_lossy(stderr);
    let detail = stderr.trim();
    if detail.is_empty() {
        DesktopError::Unavailable(format!("{} exited with {status}", tool.name()))
    } else {
        DesktopError::Unavailable(detail.to_owned())
    }
}

fn decode_png(bytes: &[u8]) -> Result<RgbaImage, DesktopError> {
    image::load_from_memory_with_format(bytes, image::ImageFormat::Png)
        .map(|img| img.into_rgba8())
        .map_err(|e| DesktopError::Backend(e.to_string()))
}

fn grim_frame() -> Result<RgbaImage, DesktopError> {
    grim_capture(&[])
}

/// `grim` with extra `selection` arguments, such as `-o NAME`.
fn grim_capture(selection: &[String]) -> Result<RgbaImage, DesktopError> {
    grim_capture_via(|| std::process::Command::new("grim"), selection)
}

/// Raw PPM spares grim a PNG encode and us the decode, which dominates a
/// capture. A grim too old to know `-t ppm` is asked again for a PNG.
fn grim_capture_via(
    grim: impl Fn() -> std::process::Command,
    selection: &[String],
) -> Result<RgbaImage, DesktopError> {
    let run = |filetype: &str| {
        output_within(
            grim().args(selection).args(["-t", filetype, "-"]),
            CaptureTool::Grim.timeout(),
        )
        .map_err(|e| launch_error(CaptureTool::Grim, e))
    };
    let mut output = run("ppm")?;
    if !output.status.success() && rejects_ppm(&output.stderr) {
        output = run("png")?;
    }
    if !output.status.success() {
        return Err(grim_exit_error(&output.status, &output.stderr));
    }
    decode_grim_frame(&output.stdout)
}

/// grim before PPM support dies with "invalid filetype ppm".
/// A real write failure (`Failed to write ppm`) must not match: retrying it
/// as PNG would hide the error when the second attempt succeeds.
fn rejects_ppm(stderr: &[u8]) -> bool {
    String::from_utf8_lossy(stderr)
        .to_ascii_lowercase()
        .contains("invalid filetype")
}

/// grim writes what `-t` asked for, but a wrapper or an old build may answer
/// with a PNG regardless, so the bytes decide how to read them.
fn decode_grim_frame(bytes: &[u8]) -> Result<RgbaImage, DesktopError> {
    if bytes.starts_with(PNG_SIGNATURE) {
        decode_png(bytes)
    } else {
        parse_ppm(bytes)
    }
}

const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
/// The most RGBA bytes a capture may take, as for the composed canvas.
const MAX_FRAME_BYTES: usize = 1 << 30;
/// No real desktop is wider or taller; a larger header is corruption.
const MAX_FRAME_SIDE: u32 = 1 << 16;

/// Binary PPM (`P6`, 8 bits per channel), the only variant grim writes.
///
/// The header is trusted for nothing: the pixel count it announces must equal
/// the bytes that actually arrived, so the allocation is never larger than
/// data already in memory.
fn parse_ppm(bytes: &[u8]) -> Result<RgbaImage, DesktopError> {
    let bad = |what: &str| DesktopError::Backend(format!("grim PPM: {what}"));
    let mut at = 0;
    // Header fields are separated by whitespace, and `#` starts a comment
    // that runs to the end of the line.
    let mut field = || -> Option<&[u8]> {
        loop {
            match bytes.get(at)? {
                b'#' => {
                    while *bytes.get(at)? != b'\n' {
                        at += 1;
                    }
                }
                b if b.is_ascii_whitespace() => at += 1,
                _ => break,
            }
        }
        let start = at;
        while bytes.get(at).is_some_and(|b| !b.is_ascii_whitespace()) {
            at += 1;
        }
        Some(&bytes[start..at])
    };
    // Plain digits only: no sign, and nothing a u32 cannot hold.
    let number = |text: Option<&[u8]>| -> Option<u32> {
        let text =
            text.filter(|t| !t.is_empty() && t.len() <= 10 && t.iter().all(u8::is_ascii_digit))?;
        std::str::from_utf8(text).ok()?.parse().ok()
    };
    if field() != Some(b"P6") {
        return Err(bad("not a binary PPM"));
    }
    let (width, height, depth) = (number(field()), number(field()), number(field()));
    let (Some(width), Some(height), Some(255)) = (width, height, depth) else {
        return Err(bad("unsupported header"));
    };
    if width == 0 || height == 0 || width > MAX_FRAME_SIDE || height > MAX_FRAME_SIDE {
        return Err(bad(&format!("implausible size {width}x{height}")));
    }
    let (width_px, height_px) = (width as usize, height as usize);
    let pixel_count = width_px
        .checked_mul(height_px)
        .ok_or_else(|| bad("size overflows"))?;
    let (rgb_len, rgba_len) = pixel_count
        .checked_mul(3)
        .zip(pixel_count.checked_mul(4))
        .ok_or_else(|| bad("size overflows"))?;
    if rgba_len > MAX_FRAME_BYTES {
        return Err(bad(&format!("{width}x{height} is too large")));
    }
    // Exactly one whitespace byte separates the header from the pixels.
    let pixels = bytes.get(at + 1..).ok_or_else(|| bad("truncated"))?;
    if pixels.len() != rgb_len {
        return Err(bad(&format!(
            "{width}x{height} needs {rgb_len} pixel bytes, got {}",
            pixels.len()
        )));
    }
    let (rgb, _) = pixels.as_chunks::<3>();
    let mut rgba = vec![0u8; rgba_len];
    let (out, _) = rgba.as_chunks_mut::<4>();
    for (out, [r, g, b]) in out.iter_mut().zip(rgb) {
        *out = [*r, *g, *b, 255];
    }
    RgbaImage::from_raw(width, height, rgba).ok_or_else(|| bad("size does not match the header"))
}

fn grim_exit_error(status: &std::process::ExitStatus, stderr: &[u8]) -> DesktopError {
    let stderr = String::from_utf8_lossy(stderr);
    let detail = stderr.trim();
    if detail.contains("wlr-screencopy") {
        DesktopError::Unavailable(format!(
            "this compositor does not support wlr-screencopy, which grim requires; \
             DeskDive's Wayland capture currently needs a wlroots compositor or KDE Plasma: {detail}"
        ))
    } else {
        exit_error(CaptureTool::Grim, status, stderr.as_bytes())
    }
}

/// A temporary directory created with mode 0700, so the screenshot inside is
/// never readable by other users and is removed after decoding or on error.
struct TempShot {
    dir: PathBuf,
    config: PathBuf,
    path: PathBuf,
}

impl TempShot {
    fn new() -> Result<Self, DesktopError> {
        let base = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|path| path.is_dir())
            .unwrap_or_else(std::env::temp_dir);
        let dir = base.join(format!("deskdive-shot-{}", uuid::Uuid::new_v4()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .map_err(|e| {
                DesktopError::Unavailable(format!(
                    "cannot create a screenshot directory in {}: {e}",
                    base.display()
                ))
            })?;
        let config = dir.join("config");
        if let Err(e) = std::fs::DirBuilder::new().mode(0o700).create(&config) {
            let _ = std::fs::remove_dir(&dir);
            return Err(DesktopError::Unavailable(format!(
                "cannot create a spectacle config directory in {}: {e}",
                dir.display()
            )));
        }
        let path = dir.join("screen.png");
        Ok(Self { dir, config, path })
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn config_path(&self) -> &Path {
        &self.config
    }
}

impl Drop for TempShot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn spectacle_command(shot: &TempShot) -> std::process::Command {
    let mut command = std::process::Command::new("spectacle");
    command
        .args([
            "--background",
            "--nonotify",
            "--fullscreen",
            "--new-instance",
            "--output",
        ])
        .arg(shot.path())
        .env("XDG_CONFIG_HOME", shot.config_path());
    command
}

fn spectacle_frame() -> Result<RgbaImage, DesktopError> {
    let tool = CaptureTool::Spectacle;
    let shot = TempShot::new()?;
    let mut command = spectacle_command(&shot);
    let output = output_within(&mut command, tool.timeout()).map_err(|e| launch_error(tool, e))?;
    if !output.status.success() {
        return Err(exit_error(tool, &output.status, &output.stderr));
    }
    let bytes = std::fs::read(shot.path()).map_err(|e| {
        DesktopError::Unavailable(format!("spectacle did not write a screenshot: {e}"))
    })?;
    decode_png(&bytes)
}

#[derive(Clone, Copy, Debug)]
struct KWinMeta {
    format: u32,
    width: u32,
    height: u32,
    stride: u32,
    scale: f64,
}

#[derive(Clone, Copy, Debug)]
struct KWinLayout {
    height: usize,
    stride: usize,
    row: usize,
    length: usize,
}

impl KWinMeta {
    fn from_results(results: &HashMap<String, OwnedVariant>) -> Result<Self, DesktopError> {
        if let Some(kind) = results.get("type") {
            let kind: &str = kind.try_into().map_err(|_| {
                DesktopError::Backend("KWin ScreenShot2 reply has an invalid type".into())
            })?;
            if kind != "raw" {
                return Err(DesktopError::Backend(format!(
                    "KWin ScreenShot2 returned unsupported image type {kind}"
                )));
            }
        }
        let get = |key: &str| -> Result<u32, DesktopError> {
            let value = results.get(key).ok_or_else(|| {
                DesktopError::Backend(format!("KWin ScreenShot2 reply is missing {key}"))
            })?;
            u32::try_from(value).map_err(|_| {
                DesktopError::Backend(format!("KWin ScreenShot2 reply has an invalid {key}"))
            })
        };
        let scale = results.get("scale").ok_or_else(|| {
            DesktopError::Backend("KWin ScreenShot2 reply is missing scale".into())
        })?;
        let scale = f64::try_from(scale).map_err(|_| {
            DesktopError::Backend("KWin ScreenShot2 reply has an invalid scale".into())
        })?;
        if !scale.is_finite() || scale <= 0.0 {
            return Err(DesktopError::Backend(format!(
                "KWin ScreenShot2 returned invalid scale {scale}"
            )));
        }
        let meta = Self {
            format: get("format")?,
            width: get("width")?,
            height: get("height")?,
            stride: get("stride")?,
            scale,
        };
        meta.layout()?;
        Ok(meta)
    }

    fn layout(&self) -> Result<KWinLayout, DesktopError> {
        let width =
            usize::try_from(self.width).map_err(|_| DesktopError::Backend("width".into()))?;
        let height =
            usize::try_from(self.height).map_err(|_| DesktopError::Backend("height".into()))?;
        let stride =
            usize::try_from(self.stride).map_err(|_| DesktopError::Backend("stride".into()))?;
        if width == 0 || height == 0 {
            return Err(DesktopError::Backend(format!(
                "KWin ScreenShot2 returned invalid geometry {}x{} stride {}",
                self.width, self.height, self.stride
            )));
        }
        let row = width
            .checked_mul(4)
            .ok_or_else(|| DesktopError::Backend("width overflow".into()))?;
        if stride < row {
            return Err(DesktopError::Backend(format!(
                "KWin ScreenShot2 returned invalid geometry {}x{} stride {}",
                self.width, self.height, self.stride
            )));
        }
        let length = stride
            .checked_mul(height)
            .ok_or_else(|| DesktopError::Backend("KWin ScreenShot2 frame size overflow".into()))?;
        Ok(KWinLayout {
            height,
            stride,
            row,
            length,
        })
    }
}

fn kwin_not_authorized(error: &zbus::Error) -> bool {
    matches!(error, zbus::Error::MethodError(name, _, _) if name.as_str() == KWIN_NO_AUTHORIZED)
}

/// D-Bus error names that mean the compositor service or bus is unavailable.
/// KWin's own errors (InvalidScreen, InvalidArgument, Cancelled) are protocol
/// failures for a live compositor and must not downgrade the capture backend.
fn kwin_dbus_unavailable_name(name: &str) -> bool {
    matches!(
        name,
        "org.freedesktop.DBus.Error.ServiceUnknown"
            | "org.freedesktop.DBus.Error.NameHasNoOwner"
            | "org.freedesktop.DBus.Error.NoReply"
            | "org.freedesktop.DBus.Error.Timeout"
            | "org.freedesktop.DBus.Error.TimedOut"
            | "org.freedesktop.DBus.Error.Disconnected"
            | "org.freedesktop.DBus.Error.NoServer"
            | "org.freedesktop.DBus.Error.IOError"
            | "org.freedesktop.DBus.Error.UnknownObject"
            | "org.freedesktop.DBus.Error.UnknownInterface"
            | "org.freedesktop.DBus.Error.UnknownMethod"
            | "org.freedesktop.DBus.Error.AccessDenied"
    )
}

fn kwin_dbus_unavailable(error: &zbus::Error) -> bool {
    match error {
        zbus::Error::FDO(error) => matches!(
            error.as_ref(),
            zbus::fdo::Error::ServiceUnknown(_)
                | zbus::fdo::Error::NameHasNoOwner(_)
                | zbus::fdo::Error::NoReply(_)
                | zbus::fdo::Error::Timeout(_)
                | zbus::fdo::Error::TimedOut(_)
                | zbus::fdo::Error::Disconnected(_)
                | zbus::fdo::Error::NoServer(_)
                | zbus::fdo::Error::IOError(_)
                | zbus::fdo::Error::UnknownObject(_)
                | zbus::fdo::Error::UnknownInterface(_)
                | zbus::fdo::Error::UnknownMethod(_)
                | zbus::fdo::Error::AccessDenied(_)
        ),
        zbus::Error::MethodError(name, _, _) => kwin_dbus_unavailable_name(name.as_str()),
        zbus::Error::InputOutput(_) => true,
        _ => false,
    }
}

fn kwin_call_error(error: zbus::Error) -> KWinCallError {
    if kwin_not_authorized(&error) {
        return KWinCallError::NotAuthorized(error);
    }
    let message = format!("KWin ScreenShot2 failed: {}", kwin_dbus_error(&error));
    if kwin_dbus_unavailable(&error) {
        KWinCallError::Failed(DesktopError::Unavailable(message))
    } else {
        KWinCallError::Failed(DesktopError::Backend(message))
    }
}

fn kwin_dbus_error(error: &zbus::Error) -> String {
    match error {
        zbus::Error::MethodError(name, message, _) => match message {
            Some(message) if !message.is_empty() => format!("{name}: {message}"),
            _ => name.to_string(),
        },
        other => other.to_string(),
    }
}

fn kwin_timeout() -> DesktopError {
    DesktopError::Unavailable(format!(
        "KWin ScreenShot2 did not answer within {}s. The compositor may be unresponsive",
        KWIN_TIMEOUT.as_secs()
    ))
}

fn kwin_unauthorized_error(error: &zbus::Error) -> DesktopError {
    DesktopError::Unavailable(format!(
        "KWin ScreenShot2 did not authorize DeskDive ({}); run \
         `deskdive register` to install ~/.local/share/applications/deskdive.desktop \
         with X-KDE-DBUS-Restricted-Interfaces={KWIN_INTERFACE}",
        kwin_dbus_error(error)
    ))
}

#[derive(Debug)]
enum KWinCallError {
    NotAuthorized(zbus::Error),
    Failed(DesktopError),
}

async fn kwin_call_once(
    connection: &zbus::Connection,
    screen: &str,
) -> Result<(UnixStream, KWinMeta), KWinCallError> {
    let (read_stream, write_stream) = UnixStream::pair().map_err(|e| {
        KWinCallError::Failed(DesktopError::Backend(format!(
            "cannot create KWin screenshot socket: {e}"
        )))
    })?;
    // Capture each monitor at its own native pixel resolution, with its real
    // scale reported back so capture, overlay and pointer dispatch can share
    // one explicit pixel contract.
    let options = HashMap::from([
        ("include-cursor", Variant::from(false)),
        ("native-resolution", Variant::from(true)),
    ]);
    let body = (screen, options, Fd::from(write_stream.as_fd()));
    let reply = connection
        .call_method(
            Some(KWIN_SERVICE),
            KWIN_PATH,
            Some(KWIN_INTERFACE),
            "CaptureScreen",
            &body,
        )
        .await
        .map_err(kwin_call_error)?;
    drop(write_stream);
    let results: HashMap<String, OwnedVariant> = reply.body().deserialize().map_err(|e| {
        KWinCallError::Failed(DesktopError::Backend(format!(
            "KWin ScreenShot2 returned an invalid reply: {e}"
        )))
    })?;
    let meta = KWinMeta::from_results(&results).map_err(KWinCallError::Failed)?;
    Ok((read_stream, meta))
}

fn kwin_runtime() -> Result<tokio::runtime::Runtime, DesktopError> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| DesktopError::Backend(format!("cannot start KWin capture runtime: {e}")))
}

/// One native-resolution monitor capture plus the compositor's reported scale.
struct KWinCapture {
    image: RgbaImage,
    scale: f64,
}

/// Capture all requested screens with one runtime and one D-Bus connection.
/// The caller supplies one deadline shared by every monitor in this frame.
fn kwin_capture_screens(
    screens: &[String],
    deadline: Instant,
) -> Result<Vec<(String, KWinCapture)>, DesktopError> {
    if screens.is_empty() {
        return Ok(Vec::new());
    }
    if deadline <= Instant::now() {
        return Err(kwin_timeout());
    }
    let (sender, receiver) = mpsc::sync_channel(1);
    let names = screens.to_vec();
    std::thread::Builder::new()
        .name("kwin-screenshot".into())
        .spawn(move || {
            let result = (|| {
                let runtime = kwin_runtime()?;
                let result = runtime.block_on(async {
                    let connection = match tokio::time::timeout_at(
                        tokio::time::Instant::from_std(deadline),
                        zbus::Connection::session(),
                    )
                    .await
                    {
                        Ok(Ok(connection)) => connection,
                        Ok(Err(error)) => {
                            return Err(DesktopError::Unavailable(format!(
                                "KWin ScreenShot2 cannot connect to the session bus: {error}"
                            )));
                        }
                        Err(_) => return Err(kwin_timeout()),
                    };
                    let mut output = Vec::with_capacity(names.len());
                    for screen in &names {
                        if Instant::now() >= deadline {
                            return Err(kwin_timeout());
                        }
                        let call = tokio::time::timeout_at(
                            tokio::time::Instant::from_std(deadline),
                            kwin_call_once(&connection, screen),
                        )
                        .await;
                        let (stream, meta) = match call {
                            Ok(Ok(reply)) => reply,
                            Ok(Err(KWinCallError::NotAuthorized(error))) => {
                                return Err(kwin_unauthorized_error(&error));
                            }
                            Ok(Err(KWinCallError::Failed(error))) => return Err(error),
                            Err(_) => return Err(kwin_timeout()),
                        };
                        let data = read_kwin_stream(stream, &meta, deadline)?;
                        let image = decode_kwin_frame(meta, data)?;
                        output.push((
                            screen.clone(),
                            KWinCapture {
                                image,
                                scale: meta.scale,
                            },
                        ));
                    }
                    Ok(output)
                });
                drop(runtime);
                result
            })();
            let _ = sender.send(result);
        })
        .map_err(|e| DesktopError::Backend(format!("cannot start KWin capture thread: {e}")))?;
    receiver
        .recv()
        .map_err(|_| DesktopError::Backend("KWin ScreenShot2 worker stopped unexpectedly".into()))?
}

fn read_kwin_stream(
    mut stream: UnixStream,
    meta: &KWinMeta,
    deadline: Instant,
) -> Result<Vec<u8>, DesktopError> {
    let layout = meta.layout()?;
    if layout.length > 1 << 30 {
        return Err(DesktopError::Backend(format!(
            "KWin ScreenShot2 image is too large ({} bytes)",
            layout.length
        )));
    }
    let mut data = vec![0u8; layout.length];
    let mut filled = 0;
    while filled < layout.length {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(kwin_timeout());
        }
        stream.set_read_timeout(Some(remaining)).map_err(|e| {
            DesktopError::Backend(format!("cannot set KWin screenshot read timeout: {e}"))
        })?;
        match stream.read(&mut data[filled..]) {
            Ok(0) => {
                return Err(DesktopError::Backend(
                    "KWin ScreenShot2 sent a truncated frame".into(),
                ));
            }
            Ok(read) => filled += read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                return Err(kwin_timeout());
            }
            Err(error) => {
                return Err(DesktopError::Backend(format!(
                    "KWin ScreenShot2 frame read failed: {error}"
                )));
            }
        }
    }
    Ok(data)
}

fn unpremultiply(pixel: &mut [u8]) {
    let alpha = u16::from(pixel[3]);
    if alpha == 0 {
        pixel[..3].fill(0);
    } else if alpha != 255 {
        for channel in &mut pixel[..3] {
            *channel = ((u16::from(*channel) * 255 + alpha / 2) / alpha).min(255) as u8;
        }
    }
}

fn decode_kwin_frame(meta: KWinMeta, mut data: Vec<u8>) -> Result<RgbaImage, DesktopError> {
    let layout = meta.layout()?;
    if data.len() != layout.length {
        return Err(DesktopError::Backend(format!(
            "KWin ScreenShot2 frame size does not match {}x{} stride {}",
            meta.width, meta.height, meta.stride
        )));
    }
    if layout.stride != layout.row {
        let mut packed = Vec::with_capacity(layout.row.saturating_mul(layout.height));
        for y in 0..layout.height {
            let start = y * layout.stride;
            packed.extend_from_slice(&data[start..start + layout.row]);
        }
        data = packed;
    }
    match meta.format {
        // QImage::Format_RGB32: B,G,R,0xff
        4 => {
            for pixel in data.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
                pixel[3] = 255;
            }
        }
        // QImage::Format_ARGB32: B,G,R,A
        5 => {
            for pixel in data.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
        }
        // QImage::Format_ARGB32_Premultiplied: B,G,R,A (premultiplied)
        6 => {
            for pixel in data.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
                unpremultiply(pixel);
            }
        }
        // QImage::Format_RGBX8888: R,G,B,X
        16 => {
            for pixel in data.as_chunks_mut::<4>().0 {
                pixel[3] = 255;
            }
        }
        // QImage::Format_RGBA8888: R,G,B,A
        17 => {}
        // QImage::Format_RGBA8888_Premultiplied: R,G,B,A (premultiplied)
        18 => {
            for pixel in data.as_chunks_mut::<4>().0 {
                unpremultiply(pixel);
            }
        }
        format => {
            return Err(DesktopError::Backend(format!(
                "KWin ScreenShot2 returned unsupported QImage format {format}"
            )));
        }
    }
    RgbaImage::from_raw(meta.width, meta.height, data).ok_or_else(|| {
        DesktopError::Backend(format!(
            "KWin ScreenShot2 returned a {}x{} frame with the wrong byte length",
            meta.width, meta.height
        ))
    })
}

fn extent(frame: &RgbaImage) -> Rect {
    Rect {
        x: 0,
        y: 0,
        width: frame.width(),
        height: frame.height(),
    }
}

fn overlaps(a: Rect, b: Rect) -> bool {
    let end = |start: i32, len: u32| i64::from(start) + i64::from(len);
    i64::from(a.x) < end(b.x, b.width)
        && i64::from(b.x) < end(a.x, a.width)
        && i64::from(a.y) < end(b.y, b.height)
        && i64::from(b.y) < end(a.y, a.height)
}

fn sum_rects<'a>(rects: impl Iterator<Item = &'a Rect>, what: &str) -> Result<Rect, DesktopError> {
    let mut iter = rects;
    let first = iter
        .next()
        .ok_or_else(|| DesktopError::Unavailable(format!("no {what}")))?;
    if first.width == 0 || first.height == 0 {
        return Err(DesktopError::Backend(format!("empty {what} rectangle")));
    }
    let mut left = i64::from(first.x);
    let mut top = i64::from(first.y);
    let mut right = left + i64::from(first.width);
    let mut bottom = top + i64::from(first.height);
    for rect in iter {
        if rect.width == 0 || rect.height == 0 {
            return Err(DesktopError::Backend(format!("empty {what} rectangle")));
        }
        left = left.min(i64::from(rect.x));
        top = top.min(i64::from(rect.y));
        right = right.max(i64::from(rect.x) + i64::from(rect.width));
        bottom = bottom.max(i64::from(rect.y) + i64::from(rect.height));
    }
    let width = u32::try_from(right - left)
        .map_err(|_| DesktopError::Backend(format!("{what} width overflow")))?;
    let height = u32::try_from(bottom - top)
        .map_err(|_| DesktopError::Backend(format!("{what} height overflow")))?;
    let x = i32::try_from(left).map_err(|_| DesktopError::Backend(format!("{what} x overflow")))?;
    let y = i32::try_from(top).map_err(|_| DesktopError::Backend(format!("{what} y overflow")))?;
    Ok(Rect {
        x,
        y,
        width,
        height,
    })
}

fn monitor_union(monitors: &[WaylandMonitor]) -> Result<Rect, DesktopError> {
    sum_rects(monitors.iter().map(|m| &m.info.bounds), "monitor bounds")
}

fn logical_union(monitors: &[WaylandMonitor]) -> Result<Rect, DesktopError> {
    sum_rects(
        monitors.iter().map(|m| &m.logical),
        "logical monitor bounds",
    )
}

struct MonitorFact {
    name: String,
    logical: Rect,
    native: (u32, u32),
    scale: f64,
}

fn place_monitors(mut facts: Vec<MonitorFact>) -> Result<Vec<WaylandMonitor>, DesktopError> {
    if facts.is_empty() {
        return Err(DesktopError::Unavailable("no Wayland monitors".into()));
    }
    let left = facts.iter().map(|f| f.logical.x).min().unwrap();
    let top = facts.iter().map(|f| f.logical.y).min().unwrap();
    let mut peak_x = 0.0_f64;
    let mut peak_y = 0.0_f64;
    for fact in &facts {
        if !fact.scale.is_finite() || fact.scale <= 0.0 {
            return Err(DesktopError::Backend(format!(
                "monitor {} has invalid scale {}",
                fact.name, fact.scale
            )));
        }
        if fact.logical.width == 0 || fact.logical.height == 0 {
            return Err(DesktopError::Backend(format!(
                "monitor {} has an empty logical rectangle",
                fact.name
            )));
        }
        peak_x = peak_x
            .max(fact.scale)
            .max(f64::from(fact.native.0) / f64::from(fact.logical.width));
        peak_y = peak_y
            .max(fact.scale)
            .max(f64::from(fact.native.1) / f64::from(fact.logical.height));
    }
    if !peak_x.is_finite() || !peak_y.is_finite() || peak_x <= 0.0 || peak_y <= 0.0 {
        return Err(DesktopError::Backend("invalid monitor scale factor".into()));
    }
    facts.sort_by(|a, b| {
        (a.logical.x, a.logical.y, &a.name).cmp(&(b.logical.x, b.logical.y, &b.name))
    });
    let mut monitors = Vec::with_capacity(facts.len());
    for (index, fact) in facts.into_iter().enumerate() {
        let (width, height) = fact.native;
        if width == 0 || height == 0 {
            return Err(DesktopError::Backend(format!(
                "monitor {} has invalid native size {width}x{height}",
                fact.name
            )));
        }
        // Ceil placement so rounded-down xdg-output logical sizes cannot make
        // a native-width monitor intrude into its neighbour.
        let x = ((i64::from(fact.logical.x) - i64::from(left)) as f64 * peak_x).ceil();
        let y = ((i64::from(fact.logical.y) - i64::from(top)) as f64 * peak_y).ceil();
        if !x.is_finite()
            || !y.is_finite()
            || x < f64::from(i32::MIN)
            || x > f64::from(i32::MAX)
            || y < f64::from(i32::MIN)
            || y > f64::from(i32::MAX)
        {
            return Err(DesktopError::Backend(format!(
                "monitor {} position is outside the desktop",
                fact.name
            )));
        }
        let bounds = Rect {
            x: x.round() as i32,
            y: y.round() as i32,
            width,
            height,
        };
        if bounds.x.checked_add_unsigned(width - 1).is_none()
            || bounds.y.checked_add_unsigned(height - 1).is_none()
        {
            return Err(DesktopError::Backend(format!(
                "monitor {} bounds overflow",
                fact.name
            )));
        }
        monitors.push(WaylandMonitor {
            info: MonitorInfo {
                id: fact.name,
                bounds,
                scale_factor: fact.scale,
                primary: index == 0,
            },
            logical: fact.logical,
        });
    }
    Ok(monitors)
}

fn fallback_monitors_from_outputs(
    outputs: &[LogicalOutput],
) -> Result<Vec<WaylandMonitor>, DesktopError> {
    place_monitors(
        outputs
            .iter()
            .map(|output| MonitorFact {
                name: output.name.clone(),
                logical: output.logical,
                native: output.native,
                scale: output.scale,
            })
            .collect(),
    )
}

fn init_kwin_monitors(outputs: &[LogicalOutput]) -> Result<Vec<WaylandMonitor>, DesktopError> {
    let deadline = Instant::now() + KWIN_TIMEOUT;
    let names: Vec<String> = outputs.iter().map(|output| output.name.clone()).collect();
    let captures = kwin_capture_screens(&names, deadline)?;
    let by_name: HashMap<String, KWinCapture> = captures.into_iter().collect();
    let mut facts = Vec::with_capacity(outputs.len());
    for output in outputs {
        let captured = by_name.get(&output.name).ok_or_else(|| {
            DesktopError::Backend(format!(
                "KWin ScreenShot2 did not return screen {}",
                output.name
            ))
        })?;
        facts.push(MonitorFact {
            name: output.name.clone(),
            logical: output.logical,
            native: captured.image.dimensions(),
            scale: captured.scale,
        });
    }
    let monitors = place_monitors(facts)?;
    Ok(monitors)
}

fn copy_monitor(canvas: &mut RgbaImage, bounds: Rect, source: &RgbaImage, monitor: Rect) {
    let left = i64::from(bounds.x).max(i64::from(monitor.x));
    let top = i64::from(bounds.y).max(i64::from(monitor.y));
    let right = (i64::from(bounds.x) + i64::from(bounds.width))
        .min(i64::from(monitor.x) + i64::from(monitor.width));
    let bottom = (i64::from(bounds.y) + i64::from(bounds.height))
        .min(i64::from(monitor.y) + i64::from(monitor.height));
    if right <= left || bottom <= top {
        return;
    }
    let width = (right - left) as usize;
    let height = (bottom - top) as usize;
    let src_x = (left - i64::from(monitor.x)) as u32;
    let src_y = (top - i64::from(monitor.y)) as u32;
    let dst_x = (left - i64::from(bounds.x)) as u32;
    let dst_y = (top - i64::from(bounds.y)) as u32;
    let row_bytes = width * 4;
    let src_width = source.width() as usize;
    let dst_width = canvas.width() as usize;
    let source_bytes = source.as_raw();
    let target = canvas.as_mut();
    for row in 0..height {
        let src_start = ((src_y as usize + row) * src_width + src_x as usize) * 4;
        let dst_start = ((dst_y as usize + row) * dst_width + dst_x as usize) * 4;
        target[dst_start..dst_start + row_bytes]
            .copy_from_slice(&source_bytes[src_start..src_start + row_bytes]);
    }
}

fn blank_canvas(bounds: Rect) -> Result<RgbaImage, DesktopError> {
    if bounds.width == 0 || bounds.height == 0 {
        return Err(DesktopError::InvalidInput(format!("bounds {bounds:?}")));
    }
    let pixels = (bounds.width as usize)
        .checked_mul(bounds.height as usize)
        .and_then(|count| count.checked_mul(4))
        .ok_or_else(|| DesktopError::Backend("capture canvas is too large".into()))?;
    if pixels > MAX_FRAME_BYTES {
        return Err(DesktopError::Backend(format!(
            "capture canvas is too large ({} bytes)",
            pixels
        )));
    }
    Ok(RgbaImage::from_pixel(
        bounds.width,
        bounds.height,
        image::Rgba([0, 0, 0, 255]),
    ))
}

fn capture_targets(
    monitors: &[WaylandMonitor],
    bounds: Rect,
) -> Result<Vec<&WaylandMonitor>, DesktopError> {
    if bounds.width == 0
        || bounds.height == 0
        || bounds.x.checked_add_unsigned(bounds.width - 1).is_none()
        || bounds.y.checked_add_unsigned(bounds.height - 1).is_none()
    {
        return Err(DesktopError::InvalidInput(format!("bounds {bounds:?}")));
    }
    let hit: Vec<&WaylandMonitor> = monitors
        .iter()
        .filter(|monitor| overlaps(monitor.info.bounds, bounds))
        .collect();
    if hit.is_empty() {
        return Err(DesktopError::Backend(
            "capture bounds are outside every monitor".into(),
        ));
    }
    Ok(hit)
}

fn capture_kwin_region(
    monitors: &[WaylandMonitor],
    bounds: Rect,
) -> Result<RgbaImage, DesktopError> {
    let hit = capture_targets(monitors, bounds)?;
    let mut canvas = blank_canvas(bounds)?;
    let deadline = Instant::now() + KWIN_TIMEOUT;
    let names: Vec<String> = hit.iter().map(|monitor| monitor.info.id.clone()).collect();
    let captures = kwin_capture_screens(&names, deadline)?;
    for monitor in hit {
        let (_, captured) = captures
            .iter()
            .find(|(name, _)| name == &monitor.info.id)
            .ok_or_else(|| {
                DesktopError::Backend(format!(
                    "KWin ScreenShot2 did not return screen {}",
                    monitor.info.id
                ))
            })?;
        if captured.image.dimensions() != (monitor.info.bounds.width, monitor.info.bounds.height) {
            return Err(DesktopError::Backend(format!(
                "KWin ScreenShot2 screen {} returned {}x{}, expected {}x{}",
                monitor.info.id,
                captured.image.width(),
                captured.image.height(),
                monitor.info.bounds.width,
                monitor.info.bounds.height
            )));
        }
        if (captured.scale - monitor.info.scale_factor).abs() > 0.02 {
            return Err(DesktopError::Backend(format!(
                "KWin ScreenShot2 screen {} changed scale from {} to {}",
                monitor.info.id, monitor.info.scale_factor, captured.scale
            )));
        }
        copy_monitor(&mut canvas, bounds, &captured.image, monitor.info.bounds);
    }
    Ok(canvas)
}

fn capture_spectacle_region(
    monitors: &[WaylandMonitor],
    bounds: Rect,
) -> Result<RgbaImage, DesktopError> {
    // Reject invalid regions and empty monitor hits before paying for a
    // multi-second Spectacle subprocess.
    capture_targets(monitors, bounds)?;
    logical_union(monitors)?;
    let frame = spectacle_frame()?;
    map_spectacle_frame(&frame, monitors, bounds)
}

fn map_spectacle_frame(
    frame: &RgbaImage,
    monitors: &[WaylandMonitor],
    bounds: Rect,
) -> Result<RgbaImage, DesktopError> {
    let workspace = logical_union(monitors)?;
    let scale_x = f64::from(frame.width()) / f64::from(workspace.width);
    let scale_y = f64::from(frame.height()) / f64::from(workspace.height);
    if !scale_x.is_finite()
        || !scale_y.is_finite()
        || scale_x <= 0.0
        || scale_y <= 0.0
        || (scale_x - scale_y).abs() > 0.02
    {
        return Err(DesktopError::Backend(format!(
            "spectacle returned {}x{} for logical desktop {}x{}; cannot map it onto the native monitor grid",
            frame.width(),
            frame.height(),
            workspace.width,
            workspace.height
        )));
    }
    let hit = capture_targets(monitors, bounds)?;
    let mut canvas = blank_canvas(bounds)?;
    for monitor in hit {
        let logical = monitor.logical;
        let sx = ((i64::from(logical.x) - i64::from(workspace.x)) as f64 * scale_x).round() as i64;
        let sy = ((i64::from(logical.y) - i64::from(workspace.y)) as f64 * scale_y).round() as i64;
        let sw = (f64::from(logical.width) * scale_x).round() as i64;
        let sh = (f64::from(logical.height) * scale_y).round() as i64;
        let left = i64::from(bounds.x).max(i64::from(monitor.info.bounds.x));
        let top = i64::from(bounds.y).max(i64::from(monitor.info.bounds.y));
        let right = (i64::from(bounds.x) + i64::from(bounds.width))
            .min(i64::from(monitor.info.bounds.x) + i64::from(monitor.info.bounds.width));
        let bottom = (i64::from(bounds.y) + i64::from(bounds.height))
            .min(i64::from(monitor.info.bounds.y) + i64::from(monitor.info.bounds.height));
        if right <= left || bottom <= top || sw <= 0 || sh <= 0 {
            continue;
        }
        let frame_stride = frame.width() as usize;
        let canvas_stride = canvas.width() as usize;
        let source = frame.as_raw();
        let target = canvas.as_mut();
        let source_xs: Vec<usize> = (left..right)
            .map(|dx| {
                let monitor_x = (dx - i64::from(monitor.info.bounds.x)) as u64;
                (sx + (monitor_x * sw as u64 / u64::from(monitor.info.bounds.width)) as i64)
                    .clamp(0, i64::from(frame.width()) - 1) as usize
            })
            .collect();
        let dst_x0 = (left - i64::from(bounds.x)) as usize;
        for dy in top..bottom {
            let monitor_y = (dy - i64::from(monitor.info.bounds.y)) as u64;
            let source_y = (sy
                + (monitor_y * sh as u64 / u64::from(monitor.info.bounds.height)) as i64)
                .clamp(0, i64::from(frame.height()) - 1) as usize;
            let source_row = source_y * frame_stride * 4;
            let dst_row = ((dy - i64::from(bounds.y)) as usize * canvas_stride + dst_x0) * 4;
            for (offset, source_x) in source_xs.iter().enumerate() {
                let src = source_row + source_x * 4;
                let dst = dst_row + offset * 4;
                target[dst..dst + 4].copy_from_slice(&source[src..src + 4]);
            }
        }
    }
    Ok(canvas)
}

fn unavailable() -> DesktopError {
    DesktopError::Unavailable("Wayland input".into())
}

fn kwin_error_is_unavailable(error: &DesktopError) -> bool {
    matches!(error, DesktopError::Unavailable(_))
}

impl WaylandDesktop {
    pub fn new() -> Result<Self, DesktopError> {
        let detected = CaptureTool::detect();
        if detected == CaptureTool::KWin {
            return Self::new_kwin();
        }
        let probe = frame(CaptureTool::Grim)?;
        let bounds = extent(&probe);
        let monitor = WaylandMonitor {
            info: MonitorInfo {
                id: "wayland".into(),
                bounds,
                scale_factor: 1.0,
                primary: true,
            },
            logical: bounds,
        };
        let desktop = Self {
            core: Arc::default(),
            monitors: Arc::new(Mutex::new(vec![monitor])),
            capture: Arc::new(Mutex::new(CaptureTool::Grim)),
            hyprland: hyprland::Hyprland::from_env(),
        };
        desktop.refresh_hyprland();
        Ok(desktop)
    }

    fn new_kwin() -> Result<Self, DesktopError> {
        let outputs = match kwin::logical_outputs() {
            Ok(outputs) => outputs,
            Err(discovery) if kwin_error_is_unavailable(&discovery) => {
                let probe = spectacle_frame().map_err(|fallback| {
                    DesktopError::Unavailable(format!(
                        "{discovery}; spectacle fallback also failed: {fallback}"
                    ))
                })?;
                let bounds = extent(&probe);
                tracing::warn!(
                    "KWin output discovery failed ({discovery}); using spectacle fallback"
                );
                let monitor = WaylandMonitor {
                    info: MonitorInfo {
                        id: "wayland".into(),
                        bounds,
                        scale_factor: 1.0,
                        primary: true,
                    },
                    logical: bounds,
                };
                return Ok(Self {
                    core: Arc::default(),
                    monitors: Arc::new(Mutex::new(vec![monitor])),
                    capture: Arc::new(Mutex::new(CaptureTool::Spectacle)),
                    hyprland: None,
                });
            }
            Err(discovery) => return Err(discovery),
        };
        match init_kwin_monitors(&outputs) {
            Ok(monitors) => Ok(Self {
                core: Arc::default(),
                monitors: Arc::new(Mutex::new(monitors)),
                capture: Arc::new(Mutex::new(CaptureTool::KWin)),
                hyprland: None,
            }),
            Err(primary) if kwin_error_is_unavailable(&primary) => {
                let monitors = fallback_monitors_from_outputs(&outputs)?;
                let bounds = monitor_union(&monitors)?;
                capture_spectacle_region(&monitors, bounds).map_err(|fallback| {
                    DesktopError::Unavailable(format!(
                        "{primary}; spectacle fallback also failed: {fallback}"
                    ))
                })?;
                tracing::warn!(
                    "KWin ScreenShot2 capture failed ({primary}); falling back to spectacle"
                );
                Ok(Self {
                    core: Arc::default(),
                    monitors: Arc::new(Mutex::new(monitors)),
                    capture: Arc::new(Mutex::new(CaptureTool::Spectacle)),
                    hyprland: None,
                })
            }
            Err(primary) => Err(primary),
        }
    }

    /// Re-read Hyprland's monitors into the snapshot. When it stops
    /// answering, warn once and fall back to the single whole-desktop monitor.
    fn refresh_hyprland(&self) {
        use std::sync::atomic::Ordering::Relaxed;
        let Some(hyprland) = &self.hyprland else {
            return;
        };
        let answer = hyprland.monitors();
        let mut snapshot = self.monitors.lock().unwrap();
        match answer {
            Ok(monitors) => {
                *snapshot = monitors;
                if !hyprland.typed.swap(true, Relaxed) {
                    tracing::info!("Hyprland is answering again");
                }
            }
            Err(e) if hyprland.typed.swap(false, Relaxed) => {
                tracing::warn!("{e}. Treating the desktop as one monitor.");
                *snapshot = vec![hyprland::single_monitor(&snapshot)];
            }
            Err(_) => {}
        }
    }

    /// Hyprland and its monitors, while they are what the snapshot holds.
    fn hyprland_snapshot(&self) -> Option<(&hyprland::Hyprland, Vec<WaylandMonitor>)> {
        let hyprland = self.hyprland.as_ref()?;
        let snapshot = self.monitors.lock().unwrap();
        hyprland
            .typed
            .load(std::sync::atomic::Ordering::Relaxed)
            .then(|| (hyprland, snapshot.clone()))
    }
}

impl Driver for WaylandDesktop {
    fn core(&self) -> &DesktopCore {
        &self.core
    }

    fn capture_backend(&self) -> Option<&'static str> {
        Some(self.capture.lock().unwrap().name())
    }

    fn monitors(&self) -> Result<Vec<MonitorInfo>, DesktopError> {
        self.refresh_hyprland();
        Ok(self
            .monitors
            .lock()
            .unwrap()
            .iter()
            .map(|monitor| monitor.info.clone())
            .collect())
    }
    fn capture(&self, bounds: Rect) -> Result<RgbaImage, DesktopError> {
        let tool = *self.capture.lock().unwrap();
        match tool {
            CaptureTool::Grim => {
                // The snapshot `monitors()` took for this observation. A typed
                // desktop is never captured as one whole-desktop frame.
                if let Some((hyprland, monitors)) = self.hyprland_snapshot() {
                    return hyprland.capture(&monitors, bounds);
                }
                let image = frame(CaptureTool::Grim)?;
                if let Some(monitor) = self.monitors.lock().unwrap().first_mut() {
                    let bounds = extent(&image);
                    monitor.info.bounds = bounds;
                    monitor.logical = bounds;
                }
                Ok(image)
            }
            CaptureTool::Spectacle => {
                let monitors = self.monitors.lock().unwrap().clone();
                capture_spectacle_region(&monitors, bounds)
            }
            CaptureTool::KWin => {
                let monitors = self.monitors.lock().unwrap().clone();
                match capture_kwin_region(&monitors, bounds) {
                    Ok(image) => Ok(image),
                    Err(primary) if kwin_error_is_unavailable(&primary) => {
                        match capture_spectacle_region(&monitors, bounds) {
                            Ok(image) => {
                                tracing::warn!(
                                    "KWin ScreenShot2 capture failed ({primary}); falling back to spectacle"
                                );
                                *self.capture.lock().unwrap() = CaptureTool::Spectacle;
                                Ok(image)
                            }
                            Err(fallback) => Err(DesktopError::Unavailable(format!(
                                "{primary}; spectacle fallback also failed: {fallback}"
                            ))),
                        }
                    }
                    Err(primary) => Err(primary),
                }
            }
        }
    }
    fn active_window(&self) -> Result<Option<WindowInfo>, DesktopError> {
        let Some((hyprland, monitors)) = self.hyprland_snapshot() else {
            return Ok(None);
        };
        // Which window has focus is context, not something an observation
        // should fail over.
        Ok(hyprland.active_window(&monitors).unwrap_or_else(|e| {
            tracing::debug!("active window unavailable: {e}");
            None
        }))
    }
    fn pointer(&self) -> Result<Option<(i32, i32, bool, bool)>, DesktopError> {
        Ok(None)
    }
    fn move_to(&self, _: i32, _: i32) -> Result<(), DesktopError> {
        Err(unavailable())
    }
    fn button(&self, _: MouseButton, _: bool) -> Result<(), DesktopError> {
        Err(unavailable())
    }
    fn wheel(&self, _: i32) -> Result<(), DesktopError> {
        Err(unavailable())
    }
    fn key(&self, _: &str, _: bool) -> Result<(), DesktopError> {
        Err(unavailable())
    }
    async fn type_text(&self, _: &str) -> Result<(), DesktopError> {
        Err(unavailable())
    }
    fn input_events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        // No physical input monitoring is claimed, so there is nothing to report.
        // An error here would end the whole session, including observation.
        Box::pin(futures::stream::pending())
    }
    fn caps(&self) -> Capabilities {
        Capabilities {
            capture: true,
            ..Capabilities::default()
        }
    }
}

#[cfg(test)]
mod grim_frames {
    use super::*;

    fn ppm(header: &str, pixels: &[u8]) -> Vec<u8> {
        [header.as_bytes(), pixels].concat()
    }

    fn png(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
        let mut bytes = std::io::Cursor::new(Vec::new());
        RgbaImage::from_pixel(width, height, image::Rgba(rgba))
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        bytes.into_inner()
    }

    #[test]
    fn grims_ppm_becomes_opaque_rgba() {
        let image = parse_ppm(&ppm("P6\n2 1\n255\n", &[1, 2, 3, 4, 5, 6])).unwrap();
        assert_eq!(image.dimensions(), (2, 1));
        assert_eq!(image.get_pixel(0, 0).0, [1, 2, 3, 255]);
        assert_eq!(image.get_pixel(1, 0).0, [4, 5, 6, 255]);
    }

    #[test]
    fn rows_stay_in_order() {
        let pixels: Vec<u8> = (0..2 * 3 * 3).collect();
        let image = parse_ppm(&ppm("P6\n2 3\n255\n", &pixels)).unwrap();
        assert_eq!(image.get_pixel(1, 0).0, [3, 4, 5, 255]);
        assert_eq!(image.get_pixel(0, 2).0, [12, 13, 14, 255]);
        assert_eq!(image.get_pixel(1, 2).0, [15, 16, 17, 255]);
    }

    #[test]
    fn pixel_bytes_that_look_like_whitespace_or_comments_are_pixels() {
        // 0x0a, 0x20 and 0x23 ('#') directly after the header.
        let image = parse_ppm(&ppm("P6\n1 2\n255\n", &[10, 32, 35, 35, 10, 32])).unwrap();
        assert_eq!(image.get_pixel(0, 0).0, [10, 32, 35, 255]);
        assert_eq!(image.get_pixel(0, 1).0, [35, 10, 32, 255]);
    }

    #[test]
    fn headers_may_use_any_whitespace_and_comments() {
        let image = parse_ppm(&ppm("P6 # made by hand\n1\t1\r\n255 ", &[7, 8, 9])).unwrap();
        assert_eq!(image.get_pixel(0, 0).0, [7, 8, 9, 255]);
        let image = parse_ppm(&ppm("P6\n# a\n# b\n1 # c\n1\n# d\n255\n", &[7, 8, 9])).unwrap();
        assert_eq!(image.get_pixel(0, 0).0, [7, 8, 9, 255]);
    }

    #[test]
    fn a_truncated_frame_is_an_error() {
        let pixels = [1, 2, 3, 4, 5, 6];
        for cut in 0..pixels.len() {
            let bytes = ppm("P6\n2 1\n255\n", &pixels[..cut]);
            assert!(parse_ppm(&bytes).is_err(), "{cut} pixel bytes");
        }
        let whole = ppm("P6\n2 1\n255\n", &pixels);
        for cut in 0..whole.len() - pixels.len() {
            assert!(parse_ppm(&whole[..cut]).is_err(), "{cut} bytes");
        }
    }

    #[test]
    fn bytes_after_the_pixels_are_an_error() {
        for extra in [&[0][..], b"\n", &[1, 2, 3]] {
            let bytes = ppm("P6\n1 1\n255\n", &[[1, 2, 3].as_slice(), extra].concat());
            assert!(parse_ppm(&bytes).is_err(), "{extra:?}");
        }
    }

    #[test]
    fn a_huge_header_is_refused_without_allocating_for_it() {
        // 4 GiB of RGB announced, three bytes sent. Were the header trusted
        // for the allocation, these would abort the test process.
        for header in [
            "P6\n4294967295 4294967295\n255\n",
            "P6\n65536 65536\n255\n",
            "P6\n65535 65535\n255\n",
            "P6\n40000 40000\n255\n",
            "P6\n1 65537\n255\n",
            "P6\n99999999999 1\n255\n",
        ] {
            let error = parse_ppm(&ppm(header, &[1, 2, 3])).unwrap_err();
            assert!(error.to_string().contains("PPM"), "{header:?}: {error}");
        }
    }

    #[test]
    fn a_side_beyond_any_real_desktop_is_refused_even_when_the_bytes_match() {
        let side = MAX_FRAME_SIDE as usize + 1;
        for header in [
            format!("P6\n{side} 1\n255\n"),
            format!("P6\n1 {side}\n255\n"),
        ] {
            let error = parse_ppm(&ppm(&header, &vec![0; side * 3])).unwrap_err();
            assert!(error.to_string().contains("implausible"), "{error}");
        }
        // The largest side itself is fine.
        let side = MAX_FRAME_SIDE as usize;
        let image = parse_ppm(&ppm(&format!("P6\n{side} 1\n255\n"), &vec![7; side * 3])).unwrap();
        assert_eq!(image.dimensions(), (MAX_FRAME_SIDE, 1));
    }

    #[test]
    fn a_frame_over_the_size_cap_is_refused_even_when_all_its_bytes_arrive() {
        // 16385 x 16384 RGBA is one row over MAX_FRAME_BYTES. The check
        // precedes any payload comparison, so no payload is needed.
        let error = parse_ppm(&ppm("P6\n16385 16384\n255\n", &[0; 3])).unwrap_err();
        assert!(error.to_string().contains("too large"), "{error}");
    }

    #[test]
    fn only_eight_bit_binary_ppm_is_accepted() {
        let one = [1, 2, 3];
        for (name, bytes) in [
            ("empty", Vec::new()),
            ("text ppm", ppm("P3\n1 1\n255\n", &one)),
            ("pgm", ppm("P5\n1 1\n255\n", &[1])),
            ("png", png(1, 1, [1, 2, 3, 255])),
            ("16 bit", ppm("P6\n1 1\n65535\n", &[0; 6])),
            ("maxval 254", ppm("P6\n1 1\n254\n", &one)),
            ("maxval 1", ppm("P6\n1 1\n1\n", &one)),
            ("maxval 0", ppm("P6\n1 1\n0\n", &one)),
            ("no size", ppm("P6\n", &[])),
            ("no maxval", ppm("P6\n1 1\n", &one)),
            ("zero width", ppm("P6\n0 1\n255\n", &[])),
            ("zero height", ppm("P6\n1 0\n255\n", &[])),
            ("negative", ppm("P6\n-1 1\n255\n", &one)),
            ("signed", ppm("P6\n+1 1\n255\n", &one)),
            ("fractional", ppm("P6\n1.0 1\n255\n", &one)),
            ("lowercase magic", ppm("p6\n1 1\n255\n", &one)),
            ("no whitespace after magic", ppm("P61 1\n255\n", &one)),
            ("no whitespace before pixels", b"P6\n1 1\n255".to_vec()),
            ("header only", b"P6\n1 1\n255\n".to_vec()),
            ("unterminated comment", b"P6 # forever".to_vec()),
            ("comment glued to maxval", ppm("P6\n1 1\n255#x\n", &one)),
        ] {
            assert!(parse_ppm(&bytes).is_err(), "{name}");
        }
    }

    /// A stand-in for `grim`, run through `sh` so that no executable bit or
    /// PATH change is needed. It logs its arguments, one run per line, to
    /// `args`, then runs `body` with `$D` set to its own directory.
    struct FakeGrim {
        dir: tempfile::TempDir,
    }

    impl FakeGrim {
        fn new(body: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let script = format!("D=$(dirname \"$0\")\necho \"$*\" >> \"$D/args\"\n{body}\n");
            std::fs::write(dir.path().join("grim.sh"), script).unwrap();
            Self { dir }
        }

        fn file(self, name: &str, bytes: &[u8]) -> Self {
            std::fs::write(self.dir.path().join(name), bytes).unwrap();
            self
        }

        fn command(&self) -> std::process::Command {
            let mut command = std::process::Command::new("sh");
            command.arg(self.dir.path().join("grim.sh"));
            command
        }

        fn runs(&self) -> Vec<String> {
            std::fs::read_to_string(self.dir.path().join("args"))
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect()
        }

        fn capture(&self, selection: &[&str]) -> Result<RgbaImage, DesktopError> {
            let selection: Vec<String> = selection.iter().map(|s| (*s).to_owned()).collect();
            grim_capture_via(|| self.command(), &selection)
        }
    }

    const SERVES_BOTH: &str = r#"case "$*" in
*"-t ppm"*) cat "$D/frame.ppm" ;;
*"-t png"*) cat "$D/frame.png" ;;
esac"#;

    #[test]
    fn grim_is_asked_for_ppm_with_its_selection_and_read_as_ppm() {
        let grim = FakeGrim::new(SERVES_BOTH)
            .file("frame.ppm", &ppm("P6\n2 1\n255\n", &[1, 2, 3, 4, 5, 6]))
            // A PNG of another colour would show up if the wrong one was read.
            .file("frame.png", &png(2, 1, [9, 9, 9, 255]));
        let image = grim.capture(&["-o", "DP-4", "-s", "0.5"]).unwrap();
        assert_eq!(image.get_pixel(1, 0).0, [4, 5, 6, 255]);
        assert_eq!(grim.runs(), ["-o DP-4 -s 0.5 -t ppm -"]);
    }

    #[test]
    fn an_old_grim_that_rejects_ppm_is_asked_for_a_png() {
        let grim = FakeGrim::new(
            r#"case "$*" in
*"-t ppm"*) echo "invalid filetype ppm" >&2; exit 1 ;;
*) cat "$D/frame.png" ;;
esac"#,
        )
        .file("frame.png", &png(3, 2, [10, 20, 30, 255]));
        let image = grim.capture(&["-o", "eDP-2"]).unwrap();
        assert_eq!(image.dimensions(), (3, 2));
        assert_eq!(image.get_pixel(2, 1).0, [10, 20, 30, 255]);
        assert_eq!(grim.runs(), ["-o eDP-2 -t ppm -", "-o eDP-2 -t png -"]);
    }

    #[test]
    fn a_png_answer_to_a_ppm_request_is_still_decoded() {
        let grim =
            FakeGrim::new(r#"cat "$D/frame.png""#).file("frame.png", &png(2, 2, [1, 2, 3, 255]));
        let image = grim.capture(&[]).unwrap();
        assert_eq!(image.dimensions(), (2, 2));
        assert_eq!(image.get_pixel(1, 1).0, [1, 2, 3, 255]);
        assert_eq!(grim.runs().len(), 1);
    }

    #[test]
    fn other_failures_are_not_retried_and_keep_their_message() {
        let grim = FakeGrim::new(
            r#"echo "compositor doesn't support the wlr-screencopy-unstable-v1 protocol" >&2; exit 1"#,
        );
        let error = grim.capture(&[]).unwrap_err();
        assert!(matches!(error, DesktopError::Unavailable(_)), "{error:?}");
        assert!(error.to_string().contains("wlr-screencopy"), "{error}");
        assert_eq!(grim.runs().len(), 1);

        let grim = FakeGrim::new("exit 3");
        let error = grim.capture(&[]).unwrap_err();
        assert!(matches!(error, DesktopError::Unavailable(_)), "{error:?}");
        assert!(error.to_string().contains("grim exited"), "{error}");
        assert_eq!(grim.runs().len(), 1);

        // grim's own write error names ppm. A PNG retry that succeeds must
        // not turn that into a successful capture.
        let grim = FakeGrim::new(
            r#"case "$*" in
*"-t ppm"*) echo "Failed to write ppm; only 1 of 2 bytes written" >&2; exit 1 ;;
*) cat "$D/frame.png" ;;
esac"#,
        )
        .file("frame.png", &png(1, 1, [9, 9, 9, 255]));
        let error = grim.capture(&[]).unwrap_err();
        assert!(error.to_string().contains("Failed to write ppm"), "{error}");
        assert_eq!(grim.runs().len(), 1);
    }

    #[test]
    fn a_png_fallback_that_also_fails_reports_the_second_error() {
        let grim = FakeGrim::new(
            r#"case "$*" in
*"-t ppm"*) echo "invalid filetype ppm" >&2 ;;
*) echo "no such output" >&2 ;;
esac
exit 1"#,
        );
        let error = grim.capture(&[]).unwrap_err();
        assert!(error.to_string().contains("no such output"), "{error}");
        assert_eq!(grim.runs().len(), 2);
    }

    #[test]
    fn a_truncated_or_padded_stream_from_grim_is_an_error() {
        for payload in [
            ppm("P6\n2 1\n255\n", &[1, 2, 3]),
            ppm("P6\n1 1\n255\n", &[1, 2, 3, 4]),
        ] {
            let grim = FakeGrim::new(r#"cat "$D/frame.ppm""#).file("frame.ppm", &payload);
            let error = grim.capture(&[]).unwrap_err();
            assert!(matches!(error, DesktopError::Backend(_)), "{error:?}");
        }
    }

    #[test]
    fn a_grim_that_is_not_installed_still_says_how_to_install_it() {
        let error = grim_capture_via(|| std::process::Command::new("deskdive-no-such-grim"), &[])
            .unwrap_err();
        assert!(matches!(error, DesktopError::Unavailable(_)), "{error:?}");
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use futures::{FutureExt, StreamExt};

    use super::*;

    /// Built directly, so no capture helper or compositor is needed.
    fn desktop() -> WaylandDesktop {
        let bounds = Rect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        };
        WaylandDesktop {
            core: Arc::default(),
            monitors: Arc::new(Mutex::new(vec![WaylandMonitor {
                info: MonitorInfo {
                    id: "wayland".into(),
                    bounds,
                    scale_factor: 1.0,
                    primary: true,
                },
                logical: bounds,
            }])),
            capture: Arc::new(Mutex::new(CaptureTool::Grim)),
            hyprland: None,
        }
    }

    #[test]
    fn kde_sessions_use_kwin_and_others_use_grim() {
        use CaptureTool::{Grim, KWin};
        for (current, session, full) in [
            (Some("KDE"), None, None),
            (Some("KDE:GNOME"), None, None),
            (Some("KDE"), Some("gnome"), Some("false")),
            (Some("plasma"), None, None),
            (None, Some("plasma"), None),
            (
                None,
                Some("/usr/share/wayland-sessions/plasma.desktop"),
                None,
            ),
            (None, None, Some("true")),
        ] {
            assert_eq!(
                CaptureTool::from_session(current, session, full),
                KWin,
                "{current:?}/{session:?}/{full:?}"
            );
        }
        for (current, session, full) in [
            (Some("Hyprland"), None, None),
            (Some("sway"), None, None),
            (Some("GNOME"), Some("gnome"), Some("false")),
            (Some("sway"), Some("plasma"), Some("true")),
            (None, None, None),
        ] {
            assert_eq!(
                CaptureTool::from_session(current, session, full),
                Grim,
                "{current:?}/{session:?}/{full:?}"
            );
        }
    }

    #[test]
    fn a_spectacle_scratch_directory_is_private_and_removed_on_drop() {
        let shot = TempShot::new().unwrap();
        let dir = shot.dir.clone();
        let config = shot.config.clone();
        let path = shot.path().to_owned();
        assert!(dir.is_dir());
        assert!(config.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                std::fs::metadata(&config).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        std::fs::write(&path, b"not really a png").unwrap();
        let command = spectacle_command(&shot);
        assert!(
            command
                .get_envs()
                .any(|(name, value)| name == "XDG_CONFIG_HOME"
                    && value == Some(config.as_os_str()))
        );
        drop(shot);
        assert!(!path.exists());
        assert!(!config.exists());
        assert!(!dir.exists());
    }

    #[test]
    fn a_failing_grim_explains_when_the_compositor_lacks_wlr_screencopy() {
        let status = std::process::Command::new("sh")
            .args(["-c", "exit 1"])
            .status()
            .unwrap();
        let error = grim_exit_error(
            &status,
            b"compositor doesn't support wlr-screencopy-unstable-v1\n",
        );
        let message = error.to_string();
        assert!(
            message.contains("wlr-screencopy") && message.contains("wlroots"),
            "{message}"
        );
    }

    fn kwin_results(pairs: &[(&str, Variant<'_>)]) -> HashMap<String, OwnedVariant> {
        pairs
            .iter()
            .map(|(key, value)| {
                (
                    (*key).to_owned(),
                    OwnedVariant::try_from(value.try_clone().unwrap()).unwrap(),
                )
            })
            .collect()
    }

    #[test]
    fn kwin_meta_requires_a_valid_scale_and_reads_the_screen_reply() {
        let results = kwin_results(&[
            ("type", Variant::from("raw")),
            ("format", Variant::from(16u32)),
            ("width", Variant::from(1440u32)),
            ("height", Variant::from(2560u32)),
            ("stride", Variant::from(5760u32)),
            ("scale", Variant::from(1.2f64)),
        ]);
        let meta = KWinMeta::from_results(&results).unwrap();
        assert_eq!((meta.width, meta.height, meta.stride), (1440, 2560, 5760));
        assert!((meta.scale - 1.2).abs() < f64::EPSILON);

        let missing_scale = kwin_results(&[
            ("type", Variant::from("raw")),
            ("format", Variant::from(16u32)),
            ("width", Variant::from(1u32)),
            ("height", Variant::from(1u32)),
            ("stride", Variant::from(4u32)),
        ]);
        assert!(KWinMeta::from_results(&missing_scale).is_err());

        let bad_scale = kwin_results(&[
            ("type", Variant::from("raw")),
            ("format", Variant::from(16u32)),
            ("width", Variant::from(1u32)),
            ("height", Variant::from(1u32)),
            ("stride", Variant::from(4u32)),
            ("scale", Variant::from(0.0f64)),
        ]);
        assert!(KWinMeta::from_results(&bad_scale).is_err());

        let png = kwin_results(&[("type", Variant::from("png"))]);
        assert!(KWinMeta::from_results(&png).is_err());
    }

    #[test]
    fn the_kwin_stream_reader_handles_split_writes_truncation_and_timeout() {
        let meta = KWinMeta {
            format: 16,
            width: 2,
            height: 1,
            stride: 8,
            scale: 1.0,
        };
        let (read, mut write) = UnixStream::pair().unwrap();
        let writer = std::thread::spawn(move || {
            write.write_all(&[1, 2, 3, 4, 5, 6, 7, 8]).unwrap();
        });
        let data = read_kwin_stream(read, &meta, Instant::now() + Duration::from_secs(2)).unwrap();
        writer.join().unwrap();
        assert_eq!(data, vec![1, 2, 3, 4, 5, 6, 7, 8]);

        let (read, mut write) = UnixStream::pair().unwrap();
        write.write_all(&[1, 2, 3]).unwrap();
        drop(write);
        let error =
            read_kwin_stream(read, &meta, Instant::now() + Duration::from_secs(2)).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("truncated"), "{message}");

        let (read, _write) = UnixStream::pair().unwrap();
        let started = Instant::now();
        let error =
            read_kwin_stream(read, &meta, Instant::now() + Duration::from_millis(150)).unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(2));
        let message = error.to_string();
        assert!(message.contains("did not answer"), "{message}");
    }

    #[test]
    fn kwin_raw_frames_convert_common_qimage_formats_and_stride() {
        let pixel = |format: u32, bytes: [u8; 4]| -> RgbaImage {
            let meta = KWinMeta {
                format,
                width: 2,
                height: 1,
                stride: 12,
                scale: 1.0,
            };
            // Two pixels per row, with four bytes of row padding.
            let data = vec![
                bytes[0], bytes[1], bytes[2], bytes[3], bytes[0], bytes[1], bytes[2], bytes[3], 0,
                0, 0, 0,
            ];
            decode_kwin_frame(meta, data).unwrap()
        };
        // Format 4 (RGB32): B,G,R,X -> R,G,B,255.
        assert_eq!(pixel(4, [1, 2, 3, 0])[(0, 0)], image::Rgba([3, 2, 1, 255]));
        // Format 5 (ARGB32): B,G,R,A -> R,G,B,A.
        assert_eq!(pixel(5, [1, 2, 3, 4])[(0, 0)], image::Rgba([3, 2, 1, 4]));
        // Format 6 (ARGB32_Premultiplied): B,G,R,A -> unpremultiplied RGBA.
        assert_eq!(
            pixel(6, [128, 64, 32, 255])[(0, 0)],
            image::Rgba([32, 64, 128, 255])
        );
        // Format 16 (RGBX8888): R,G,B,X -> R,G,B,255.
        assert_eq!(pixel(16, [1, 2, 3, 0])[(0, 0)], image::Rgba([1, 2, 3, 255]));
        // Format 17 (RGBA8888): already RGBA.
        assert_eq!(pixel(17, [1, 2, 3, 4])[(0, 0)], image::Rgba([1, 2, 3, 4]));
        // Format 18 (RGBA8888_Premultiplied): unpremultiplied in place.
        assert_eq!(
            pixel(18, [32, 64, 128, 255])[(0, 0)],
            image::Rgba([32, 64, 128, 255])
        );
        let meta = KWinMeta {
            format: 99,
            width: 1,
            height: 1,
            stride: 4,
            scale: 1.0,
        };
        assert!(decode_kwin_frame(meta, vec![0; 4]).is_err());
    }

    #[test]
    fn kwin_raw_frames_skip_padding_rows_and_unpremultiply() {
        let meta = KWinMeta {
            format: 16,
            width: 2,
            height: 2,
            stride: 12,
            scale: 1.0,
        };
        let data = vec![
            10, 20, 30, 0, 40, 50, 60, 0, 99, 99, 99, 99, 70, 80, 90, 0, 11, 22, 33, 0, 88, 88, 88,
            88,
        ];
        let image = decode_kwin_frame(meta, data).unwrap();
        assert_eq!(image[(0, 0)], image::Rgba([10, 20, 30, 255]));
        assert_eq!(image[(1, 0)], image::Rgba([40, 50, 60, 255]));
        assert_eq!(image[(0, 1)], image::Rgba([70, 80, 90, 255]));
        assert_eq!(image[(1, 1)], image::Rgba([11, 22, 33, 255]));

        // RGBA8888_Premultiplied with alpha 0, partial alpha, and an
        // out-of-range premultiplied channel that must clamp to 255.
        let meta = KWinMeta {
            format: 18,
            width: 3,
            height: 1,
            stride: 12,
            scale: 1.0,
        };
        let image = decode_kwin_frame(meta, vec![0, 0, 0, 0, 128, 64, 32, 128, 200, 200, 200, 100])
            .unwrap();
        assert_eq!(image[(0, 0)], image::Rgba([0, 0, 0, 0]));
        assert_eq!(image[(1, 0)], image::Rgba([255, 128, 64, 128]));
        assert_eq!(image[(2, 0)], image::Rgba([255, 255, 255, 100]));

        // ARGB32_Premultiplied: B,G,R,A bytes are swapped before un-premultiplying.
        let meta = KWinMeta {
            format: 6,
            width: 1,
            height: 1,
            stride: 4,
            scale: 1.0,
        };
        let image = decode_kwin_frame(meta, vec![128, 64, 32, 128]).unwrap();
        assert_eq!(image[(0, 0)], image::Rgba([64, 128, 255, 128]));
    }

    #[test]
    fn an_observation_only_session_reports_no_input_events_instead_of_failing() {
        // The control owner ends the session on any error from this stream.
        assert!(desktop().input_events().next().now_or_never().is_none());
    }

    #[test]
    fn a_command_that_never_answers_is_stopped_instead_of_waited_out() {
        let mut command = std::process::Command::new("sleep");
        command.arg("60");
        let started = Instant::now();
        let error = output_within(&mut command, Duration::from_millis(200)).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    /// Children of this process that are dead but not yet waited for.
    fn zombie_children() -> usize {
        let me = std::process::id().to_string();
        std::fs::read_dir("/proc")
            .unwrap()
            .flatten()
            .filter_map(|entry| std::fs::read_to_string(entry.path().join("stat")).ok())
            .filter(|stat| {
                // Format: "pid (name) state ppid ...". The name may contain
                // spaces, so split after its closing parenthesis.
                let mut rest = stat.rsplit_once(')').unwrap().1.split_whitespace();
                let (state, ppid) = (rest.next(), rest.next());
                state == Some("Z") && ppid == Some(me.as_str())
            })
            .count()
    }

    #[test]
    fn a_timed_out_child_is_killed_and_reaped() {
        let mut command = std::process::Command::new("sleep");
        command.arg("61.375");
        let _ = output_within(&mut command, Duration::from_millis(200));
        // Other tests briefly leave zombies before they reap them. Only one
        // that never goes away is a leak.
        let deadline = Instant::now() + Duration::from_secs(3);
        while zombie_children() > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(zombie_children(), 0, "the timed-out child must be reaped");
    }

    #[test]
    fn a_finished_command_returns_all_of_its_output() {
        // Larger than a pipe buffer (64 KiB), so undrained pipes would deadlock.
        let mut command = std::process::Command::new("sh");
        command.args(["-c", "head -c 300000 /dev/zero; echo oops >&2; exit 3"]);
        let output = output_within(&mut command, Duration::from_secs(10)).unwrap();
        assert_eq!(output.stdout.len(), 300_000);
        assert_eq!(output.stderr, b"oops\n");
        assert_eq!(output.status.code(), Some(3));
    }

    #[test]
    fn a_missing_command_is_reported_as_not_found() {
        let mut command = std::process::Command::new("deskdive-no-such-tool");
        let error = output_within(&mut command, Duration::from_secs(1)).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn native_monitors_keep_their_pixels_and_never_overlap() {
        let logical = |x, y, width, height| Rect {
            x,
            y,
            width,
            height,
        };
        let monitors = place_monitors(vec![
            MonitorFact {
                name: "left".into(),
                logical: logical(0, 0, 3840, 1600),
                native: (3840, 1600),
                scale: 1.0,
            },
            MonitorFact {
                name: "right".into(),
                logical: logical(3840, 0, 1200, 2133),
                native: (1440, 2560),
                scale: 1.2,
            },
            MonitorFact {
                name: "bottom".into(),
                logical: logical(1434, 1600, 1600, 900),
                native: (1600, 900),
                scale: 1.0,
            },
        ])
        .unwrap();
        let find = |id: &str| monitors.iter().find(|m| m.info.id == id).unwrap();
        let left = find("left");
        let right = find("right");
        let bottom = find("bottom");
        assert_eq!(left.info.bounds, logical(0, 0, 3840, 1600));
        assert_eq!(right.info.bounds, logical(4608, 0, 1440, 2560));
        assert_eq!(bottom.info.bounds, logical(1721, 1921, 1600, 900));
        assert_eq!(right.info.scale_factor, 1.2);
        assert!(left.info.primary && !right.info.primary);
        for (i, a) in monitors.iter().enumerate() {
            for b in &monitors[i + 1..] {
                assert!(
                    !overlaps(a.info.bounds, b.info.bounds),
                    "{} overlaps {}",
                    a.info.id,
                    b.info.id
                );
            }
        }
        assert_eq!(monitor_union(&monitors).unwrap(), logical(0, 0, 6048, 2821));
        assert_eq!(logical_union(&monitors).unwrap(), logical(0, 0, 5040, 2500));
    }

    #[test]
    fn fractional_scaled_neighbours_do_not_overlap_by_a_pixel() {
        let monitors = place_monitors(vec![
            MonitorFact {
                name: "left".into(),
                logical: Rect {
                    x: 0,
                    y: 0,
                    width: 1371,
                    height: 771,
                },
                native: (1920, 1080),
                scale: 1.4,
            },
            MonitorFact {
                name: "right".into(),
                logical: Rect {
                    x: 1371,
                    y: 0,
                    width: 1371,
                    height: 771,
                },
                native: (1920, 1080),
                scale: 1.4,
            },
        ])
        .unwrap();
        assert_eq!(monitors[0].info.bounds.width, 1920);
        assert!(monitors[1].info.bounds.x >= 1920, "{monitors:?}");
        assert!(!overlaps(monitors[0].info.bounds, monitors[1].info.bounds));
    }

    #[test]
    fn spectacle_capture_is_remapped_onto_the_native_monitor_grid() {
        let monitors = place_monitors(vec![
            MonitorFact {
                name: "left".into(),
                logical: Rect {
                    x: 0,
                    y: 0,
                    width: 4,
                    height: 2,
                },
                native: (4, 2),
                scale: 1.0,
            },
            MonitorFact {
                name: "right".into(),
                logical: Rect {
                    x: 4,
                    y: 0,
                    width: 2,
                    height: 2,
                },
                native: (3, 3),
                scale: 1.5,
            },
        ])
        .unwrap();
        let mut spectacled = RgbaImage::from_pixel(12, 4, image::Rgba([200, 200, 200, 255]));
        for y in 0..4 {
            for x in 0..12 {
                let color = if x < 8 {
                    [10, 20, 30, 255]
                } else {
                    [40, 50, 60, 255]
                };
                spectacled.put_pixel(x, y, image::Rgba(color));
            }
        }
        let bounds = monitor_union(&monitors).unwrap();
        let mapped = map_spectacle_frame(&spectacled, &monitors, bounds).unwrap();
        assert_eq!(mapped.dimensions(), (9, 3));
        assert_eq!(mapped.get_pixel(0, 0), &image::Rgba([10, 20, 30, 255]));
        assert_eq!(mapped.get_pixel(3, 1), &image::Rgba([10, 20, 30, 255]));
        assert_eq!(mapped.get_pixel(4, 0), &image::Rgba([0, 0, 0, 255]));
        assert_eq!(mapped.get_pixel(0, 2), &image::Rgba([0, 0, 0, 255]));
        assert_eq!(mapped.get_pixel(6, 0), &image::Rgba([40, 50, 60, 255]));
        assert_eq!(mapped.get_pixel(8, 2), &image::Rgba([40, 50, 60, 255]));
    }

    #[test]
    fn composing_monitors_fills_gaps_black_and_places_each_native_image() {
        let monitors = place_monitors(vec![
            MonitorFact {
                name: "left".into(),
                logical: Rect {
                    x: 0,
                    y: 0,
                    width: 4,
                    height: 2,
                },
                native: (4, 2),
                scale: 1.0,
            },
            MonitorFact {
                name: "right".into(),
                logical: Rect {
                    x: 4,
                    y: 0,
                    width: 2,
                    height: 2,
                },
                native: (3, 3),
                scale: 1.5,
            },
        ])
        .unwrap();
        let left = RgbaImage::from_pixel(4, 2, image::Rgba([10, 20, 30, 255]));
        let right = RgbaImage::from_pixel(3, 3, image::Rgba([40, 50, 60, 255]));
        assert_eq!(monitors[0].info.bounds.width, 4);
        assert_eq!(monitors[1].info.bounds.x, 6);
        let mut canvas = blank_canvas(Rect {
            x: 0,
            y: 0,
            width: 9,
            height: 3,
        })
        .unwrap();
        copy_monitor(
            &mut canvas,
            Rect {
                x: 0,
                y: 0,
                width: 9,
                height: 3,
            },
            &left,
            monitors[0].info.bounds,
        );
        copy_monitor(
            &mut canvas,
            Rect {
                x: 0,
                y: 0,
                width: 9,
                height: 3,
            },
            &right,
            monitors[1].info.bounds,
        );
        assert_eq!(canvas.get_pixel(0, 0), &image::Rgba([10, 20, 30, 255]));
        assert_eq!(canvas.get_pixel(4, 0), &image::Rgba([0, 0, 0, 255]));
        assert_eq!(canvas.get_pixel(6, 0), &image::Rgba([40, 50, 60, 255]));
        assert_eq!(canvas.get_pixel(8, 2), &image::Rgba([40, 50, 60, 255]));
    }

    #[test]
    fn spectacle_rejects_invalid_bounds_before_spawning_a_capture() {
        let monitors = vec![WaylandMonitor {
            info: MonitorInfo {
                id: "wayland".into(),
                bounds: Rect {
                    x: 0,
                    y: 0,
                    width: 4,
                    height: 4,
                },
                scale_factor: 1.0,
                primary: true,
            },
            logical: Rect {
                x: 0,
                y: 0,
                width: 4,
                height: 4,
            },
        }];
        let invalid = capture_spectacle_region(
            &monitors,
            Rect {
                x: 0,
                y: 0,
                width: 0,
                height: 4,
            },
        )
        .unwrap_err();
        assert!(matches!(invalid, DesktopError::InvalidInput(_)));
        let outside = capture_spectacle_region(
            &monitors,
            Rect {
                x: 10,
                y: 10,
                width: 4,
                height: 4,
            },
        )
        .unwrap_err();
        assert!(matches!(outside, DesktopError::Backend(_)));
    }

    #[test]
    fn nested_compositor_markers_take_priority_over_inherited_kde_vars() {
        use CaptureTool::{Grim, KWin};
        assert_eq!(
            CaptureTool::detect_from(
                Some("KDE"),
                Some("plasma"),
                Some("true"),
                Some("hyprland-token"),
                None,
            ),
            Grim
        );
        assert_eq!(
            CaptureTool::detect_from(
                Some("KDE"),
                Some("plasma"),
                Some("true"),
                None,
                Some("/run/user/1000/sway.sock"),
            ),
            Grim
        );
        assert_eq!(
            CaptureTool::detect_from(Some("KDE"), None, None, None, Some(" ")),
            KWin
        );
    }

    #[test]
    fn kwin_dbus_errors_distinguish_availability_from_screen_errors() {
        use zbus::fdo::Error as Fdo;
        let unavailable = [
            Fdo::ServiceUnknown("no service".into()),
            Fdo::NameHasNoOwner("no owner".into()),
            Fdo::NoReply("no reply".into()),
            Fdo::Timeout("timeout".into()),
            Fdo::TimedOut("timed out".into()),
            Fdo::Disconnected("disconnected".into()),
            Fdo::NoServer("no server".into()),
            Fdo::IOError("io".into()),
            Fdo::UnknownObject("unknown object".into()),
            Fdo::UnknownInterface("unknown interface".into()),
            Fdo::UnknownMethod("unknown method".into()),
            Fdo::AccessDenied("access denied".into()),
        ];
        for error in unavailable {
            let outcome = kwin_call_error(zbus::Error::FDO(Box::new(error)));
            assert!(
                matches!(outcome, KWinCallError::Failed(DesktopError::Unavailable(_))),
                "{outcome:?}"
            );
        }
        for name in [
            "org.kde.KWin.ScreenShot2.Error.InvalidScreen",
            "org.kde.KWin.ScreenShot2.Error.InvalidArgument",
            "org.kde.KWin.ScreenShot2.Error.Cancelled",
            "org.kde.KWin.ScreenShot2.Error.NoAuthorized",
        ] {
            assert!(
                !kwin_dbus_unavailable_name(name),
                "{name} must not be classified as service unavailability"
            );
        }
        for name in [
            "org.freedesktop.DBus.Error.ServiceUnknown",
            "org.freedesktop.DBus.Error.NameHasNoOwner",
            "org.freedesktop.DBus.Error.UnknownObject",
            "org.freedesktop.DBus.Error.UnknownInterface",
            "org.freedesktop.DBus.Error.UnknownMethod",
            "org.freedesktop.DBus.Error.AccessDenied",
        ] {
            assert!(kwin_dbus_unavailable_name(name), "{name}");
        }
        let io = kwin_call_error(zbus::Error::InputOutput(std::sync::Arc::new(
            std::io::Error::other("bus io"),
        )));
        assert!(
            matches!(io, KWinCallError::Failed(DesktopError::Unavailable(_))),
            "{io:?}"
        );
        let invalid_args = kwin_call_error(zbus::Error::FDO(Box::new(Fdo::InvalidArgs(
            "bad screen".into(),
        ))));
        assert!(
            matches!(
                invalid_args,
                KWinCallError::Failed(DesktopError::Backend(_))
            ),
            "{invalid_args:?}"
        );
        let protocol = kwin_call_error(zbus::Error::IncorrectType);
        assert!(
            matches!(protocol, KWinCallError::Failed(DesktopError::Backend(_))),
            "{protocol:?}"
        );
    }
    #[test]
    fn only_availability_failures_trigger_runtime_fallback() {
        assert!(kwin_error_is_unavailable(&DesktopError::Unavailable(
            "KWin unavailable".into()
        )));
        for error in [
            DesktopError::Backend("geometry changed".into()),
            DesktopError::InvalidInput("bounds".into()),
            DesktopError::StaleObservation(1),
            DesktopError::Cancelled,
        ] {
            assert!(!kwin_error_is_unavailable(&error), "{error:?}");
        }
        let empty = Rect {
            x: 0,
            y: 0,
            width: 0,
            height: 1,
        };
        assert!(sum_rects(std::iter::once(&empty), "test").is_err());
    }

    #[test]
    fn only_capture_is_claimed() {
        let caps = desktop().caps();
        assert!(caps.capture);
        assert!(!caps.input_injection && !caps.physical_input_monitoring);
        assert!(!caps.capture_exclusion);
    }
}
