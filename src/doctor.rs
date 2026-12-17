//! Local readiness checks. Never send credentials, prompts or screen pixels to a probe.
use std::{
    collections::BTreeSet,
    io::{self, Write},
    path::Path,
    process::Stdio,
    time::Duration,
};

#[cfg(target_os = "linux")]
use deskdive::desktop::DesktopBackend;
use deskdive::{
    desktop::CaptureRequest,
    models::{
        ModelError,
        routing::{self, RoutingConfig},
    },
    overlay::{self, PillState, Scene},
};
use futures::{FutureExt, StreamExt};
use serde::Serialize;
use tokio::{process::Command, time::timeout};
use url::Url;

#[derive(Serialize)]
struct Check {
    name: String,
    ok: bool,
    detail: String,
    fix: Option<String>,
}

#[derive(Default)]
struct Report(Vec<Check>);

impl Report {
    fn check(
        &mut self,
        name: impl Into<String>,
        ok: bool,
        detail: impl Into<String>,
        fix: impl Into<String>,
    ) {
        self.0.push(Check {
            name: name.into(),
            ok,
            detail: detail.into(),
            fix: (!ok).then(|| fix.into()),
        });
    }

    fn print(&self, json: bool) -> io::Result<()> {
        let mut out = io::stdout().lock();
        if json {
            let mut next = Vec::new();
            for fix in self.0.iter().filter_map(|c| c.fix.as_deref()) {
                if !next.contains(&fix) {
                    next.push(fix);
                }
            }
            let status = if next.is_empty() { "ok" } else { "issues" };
            if next.is_empty() {
                next.push("deskdive run --text-only");
            }
            serde_json::to_writer(
                &mut out,
                &serde_json::json!({
                    "status":status, "checks":self.0, "next_steps":next
                }),
            )?;
            return writeln!(out);
        }
        writeln!(out, "DeskDive diagnostics")?;
        for check in &self.0 {
            let status = if check.ok { "ok" } else { "missing" };
            writeln!(out, "[{status}] {} {}", check.name, check.detail)?;
            if let Some(fix) = &check.fix {
                writeln!(out, "  Fix: {fix}")?;
            }
        }
        Ok(())
    }
}

async fn executable(command: &mut Command) -> bool {
    let probe = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .status();
    matches!(timeout(Duration::from_secs(3), probe).await, Ok(Ok(status)) if status.success())
}

async fn worker(report: &mut Report, name: &str, minor: u8, modules: &str) {
    let directory = format!("engine/{name}/.venv");
    // Installed binaries must never probe paths on the build machine.
    let python = Path::new(&directory).join(if cfg!(windows) {
        "Scripts/python.exe"
    } else {
        "bin/python"
    });
    // Do not import CUDA or load weights in the diagnostic process.
    let check = format!(
        "import sys, importlib.util as u; sys.exit(0 if sys.version_info[:2] == (3,{minor}) and all(u.find_spec(m) for m in '{modules}'.split()) else 1)"
    );
    let ok = executable(Command::new(&python).args(["-I", "-c", &check])).await;
    let setup = if python.exists() {
        String::new()
    } else if cfg!(windows) {
        format!("py -3.{minor} -m venv {directory} && ")
    } else {
        format!("python3.{minor} -m venv {directory} && ")
    };
    let fix = format!(
        "{setup}{} -m pip install -r engine/{name}/requirements.txt",
        python.display()
    );
    report.check(
        directory,
        ok,
        format!("(optional Python 3.{minor} worker)"),
        fix,
    );
}

#[cfg(target_os = "linux")]
const DISPLAY_FIX: &str = "xvfb-run -a deskdive doctor";
#[cfg(not(target_os = "linux"))]
const DISPLAY_FIX: &str = "deskdive run --headless --text-only";

#[cfg(target_os = "linux")]
fn extensions(report: &mut Report) {
    use x11rb::protocol::xproto::ConnectionExt;
    let Ok((conn, _)) = x11rb::connect(None) else {
        return;
    };
    for name in [
        "RANDR",
        "MIT-SHM",
        "XTEST",
        "XInputExtension",
        "SHAPE",
        "RENDER",
        "XFIXES",
        "Composite",
        "XKEYBOARD",
    ] {
        let available = conn
            .query_extension(name.as_bytes())
            .is_ok_and(|reply| reply.reply().is_ok_and(|r| r.present));
        report.check(
            format!("X11 {name}"),
            available,
            if available {
                "available"
            } else {
                "unavailable on this server"
            },
            DISPLAY_FIX,
        );
    }
}

/// Hyprland is the instance signature capture detection already trusts, or a
/// desktop name of Hyprland. Neither path runs `hyprctl`.
#[cfg(target_os = "linux")]
fn hyprland_session_from(signature: Option<&str>, current_desktop: Option<&str>) -> bool {
    let signed_in = signature.is_some_and(|value| !value.trim().is_empty());
    let named = current_desktop.is_some_and(|desktop| {
        desktop
            .split(':')
            .any(|part| part.trim().eq_ignore_ascii_case("hyprland"))
    });
    signed_in || named
}

#[cfg(target_os = "linux")]
fn hyprland_session() -> bool {
    hyprland_session_from(
        std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok().as_deref(),
        std::env::var("XDG_CURRENT_DESKTOP").ok().as_deref(),
    )
}

/// Grim on Hyprland still publishes one fused output with id `wayland`.
/// Returning this sentence does not capture per output.
#[cfg(target_os = "linux")]
fn hyprland_grim_synthetic_detail<'a>(
    hyprland: bool,
    capture: &str,
    monitor_ids: impl IntoIterator<Item = &'a str>,
) -> Option<&'static str> {
    if !hyprland || capture != "grim" {
        return None;
    }
    let mut ids = monitor_ids.into_iter();
    match (ids.next(), ids.next()) {
        (Some("wayland"), None) => Some("Hyprland, grim, one synthetic monitor"),
        _ => None,
    }
}

/// Wayland has no X11 extensions to probe and no native overlay yet, so it
/// reports the parts that exist and says plainly which do not.
#[cfg(target_os = "linux")]
async fn wayland_display(report: &mut Report) -> Result<(), super::Error> {
    use deskdive::session::Session;
    #[cfg(feature = "wayland")]
    {
        use deskdive::desktop::wayland::CaptureTool;
        if CaptureTool::detect() == CaptureTool::KWin {
            let registration = deskdive::desktop::kwin::inspect_current();
            report.check(
                "KWin desktop entry",
                registration.ok,
                registration.detail,
                registration.fix.unwrap_or_default(),
            );
        }
    }
    let fix = "install a Wayland capture tool (grim on wlroots, or spectacle on KDE Plasma); on KDE run deskdive register";
    let desktop = match deskdive::desktop::desktop_for(Session::Wayland) {
        Ok(desktop) => desktop,
        Err(e) => {
            report.check("Wayland capture", false, e.to_string(), fix);
            return Ok(());
        }
    };
    let obs = match desktop.observe(CaptureRequest::default()).await {
        Ok(obs) => obs,
        Err(e) => {
            report.check("Wayland capture", false, e.to_string(), fix);
            return Ok(());
        }
    };
    let via = desktop.capture_backend().unwrap_or("Wayland capture");
    report.check("Wayland capture", true, format!("via {via}"), "");
    if let Some(detail) = hyprland_grim_synthetic_detail(
        hyprland_session(),
        via,
        obs.monitors.iter().map(|monitor| monitor.id.as_str()),
    ) {
        report.check("Hyprland monitors", true, detail, "");
    }
    for m in &obs.monitors {
        let b = m.bounds;
        report.check(
            format!("Monitor {}", m.id),
            true,
            format!(
                "{}x{} at ({}, {}) · {:.2}x{}",
                b.width,
                b.height,
                b.x,
                b.y,
                m.scale_factor,
                if m.primary { " primary" } else { "" }
            ),
            "",
        );
    }
    report.check(
        "Input injection",
        false,
        "not available on Wayland yet (in development)",
        "use --session x11 to drive XWayland windows only",
    );
    Ok(())
}

async fn display(report: &mut Report, hud: overlay::HudOptions) -> Result<(), super::Error> {
    #[cfg(target_os = "linux")]
    let desktop = {
        use deskdive::session::{self, Outcome, Session};
        match session::resolve() {
            Outcome::Headless => {
                report.check(
                    "DISPLAY",
                    false,
                    "unset. Use a graphical session for desktop control.",
                    DISPLAY_FIX,
                );
                return Ok(());
            }
            Outcome::Unreachable { reason } => {
                report.check("Display session", false, reason, DISPLAY_FIX);
                return Ok(());
            }
            Outcome::NeedsChoice { reason, .. } => {
                report.check(
                    "Display session",
                    false,
                    reason,
                    "deskdive doctor --session wayland (or --session x11)",
                );
                return Ok(());
            }
            Outcome::Unsupported {
                session,
                how,
                reason,
            } => {
                report.check("Display session", true, format!("{session}, {how}"), "");
                report.check(
                    format!("{session} support"),
                    false,
                    reason,
                    "cargo install --locked --features wayland --git https://github.com/lymvista/DeskDive",
                );
                return Ok(());
            }
            Outcome::Ready {
                session,
                how,
                control,
            } => {
                report.check("Display session", true, format!("{session}, {how}"), "");
                if let Some(note) = control.note {
                    report.check("Display control", true, note, "");
                }
                if control.backend == Session::Wayland {
                    return wayland_display(report).await;
                }
            }
        }
        let display = std::env::var("DISPLAY").unwrap_or_default();
        if display.is_empty() {
            report.check(
                "DISPLAY",
                false,
                "unset. Use an X11 session for desktop control.",
                DISPLAY_FIX,
            );
            return Ok(());
        }
        let desktop = deskdive::desktop::X11Desktop::new()?;
        report.check("DISPLAY", true, display, "");
        extensions(report);
        desktop
    };
    #[cfg(not(target_os = "linux"))]
    let desktop = deskdive::desktop::platform_desktop()?;
    let caps = desktop.capabilities();
    let monitoring = caps.physical_input_monitoring
        && !matches!(
            desktop.events().next().now_or_never(),
            Some(None | Some(Err(_)))
        );
    report.check(
        if cfg!(target_os = "linux") {
            "XI2 physical input monitoring"
        } else {
            "Physical input monitoring"
        },
        monitoring,
        if monitoring { "active" } else { "unavailable" },
        DISPLAY_FIX,
    );
    report.check(
        "Input injection",
        caps.input_injection,
        if caps.input_injection {
            "available"
        } else {
            "unavailable"
        },
        DISPLAY_FIX,
    );
    let obs = desktop.observe(CaptureRequest::default()).await?;
    for m in &obs.monitors {
        let b = m.bounds;
        report.check(
            format!("Monitor {}", m.id),
            true,
            format!(
                "{}x{} at ({}, {}) · {:.1} DPI ({:.2}x){}",
                b.width,
                b.height,
                b.x,
                b.y,
                m.scale_factor * 96.,
                m.scale_factor,
                if m.primary { " primary" } else { "" }
            ),
            "",
        );
    }
    let overlay = overlay::platform_overlay_with_options(hud)?;
    overlay
        .present_hud(
            Scene {
                revision: 0,
                bounds: obs.bounds,
                shapes: vec![],
                pill: PillState::Ready,
            },
            Default::default(),
        )
        .await?;
    overlay.hide_for_capture().await?;
    let requested = overlay.hud_diagnostics().map(|(_, strategy)| strategy);
    let capture = desktop.observe(CaptureRequest::default()).await;
    overlay.restore_after_capture().await?;
    // The guarded read may have retired a failed MIT-SHM segment.
    #[cfg(target_os = "linux")]
    report.check(
        "X11 capture",
        true,
        if desktop.uses_shm() {
            "via MIT-SHM"
        } else {
            "via GetImage"
        },
        "",
    );
    let clean = capture?;
    let mode = if let Some((scale, strategy)) = overlay.hud_diagnostics() {
        report.check("HUD scale", true, format!("{scale:.2}x"), "");
        if requested == Some(overlay::CaptureStrategy::Reconstruct)
            && strategy == overlay::CaptureStrategy::Hide
        {
            "Reconstruct used the Hide fallback for this cycle check".to_owned()
        } else {
            format!("{strategy:?} capture cycle check")
        }
    } else {
        "No native HUD".to_owned()
    };
    report.check(
        "Capture exclusion",
        caps.capture_exclusion && clean.bounds == obs.bounds,
        mode,
        DISPLAY_FIX,
    );
    Ok(())
}

fn key_fix(key: &str) -> String {
    if cfg!(windows) {
        format!(
            "$env:{key} = [System.Net.NetworkCredential]::new('', (Read-Host '{key}' -AsSecureString)).Password"
        )
    } else {
        format!("read -rs -p '{key} ' {key} && export {key}")
    }
}

async fn models(report: &mut Report, config: &RoutingConfig) {
    let mut keys = BTreeSet::from(["DEEPSEEK_API_KEY", "GEMINI_API_KEY"]);
    let mut endpoints = BTreeSet::new();
    for profile in config.profiles.values() {
        keys.extend(profile.credential_env());
        if let Ok(endpoint) = profile.endpoint_url()
            && let Ok(mut url) = Url::parse(endpoint)
        {
            url.set_path("/");
            endpoints.insert(url);
        }
    }
    for key in keys {
        let present = routing::credential_present(key);
        report.check(
            key,
            present,
            if present { "present" } else { "missing" },
            key_fix(key),
        );
    }
    match routing::build_models(config) {
        Ok(_) => report.check("Model routing", true, "ready", ""),
        Err(error) => {
            let fix = match &error {
                ModelError::MissingEnv { variable, .. } => key_fix(variable),
                _ => "deskdive doctor --config deskdive.example.toml".into(),
            };
            report.check("Model routing", false, error.to_string(), fix);
        }
    }
    // Check each origin without transmitting credentials, paths or model input.
    let probes = endpoints.into_iter().map(|url| async move {
        let ok = routing::endpoint_reachable(&url).await;
        (url, ok)
    });
    for (url, ok) in futures::future::join_all(probes).await {
        let fix = match (url.host_str(), url.port_or_known_default()) {
            (Some("127.0.0.1"), Some(8001)) => {
                "engine/vlx/.venv/bin/python engine/grounder/serve.py --model Qwen/Qwen3.5-4B"
            }
            (Some("127.0.0.1"), Some(8765)) => {
                "(cd engine/dexter && .venv/bin/python -m deskdive_dexter --model-dir \"$DEXTER_MODEL_DIR\" --device cuda:0)"
            }
            (Some("127.0.0.1"), Some(8000)) => {
                "(cd engine/vlx && .venv/bin/python -m deskdive_vlx --model-dir \"$VLX_MODEL_DIR\" --device cuda:0)"
            }
            _ => "deskdive doctor --config deskdive.example.toml",
        };
        report.check(
            url.origin().ascii_serialization(),
            ok,
            if ok {
                "TCP reachable"
            } else {
                "TCP unreachable"
            },
            fix,
        );
    }
}

pub async fn run(
    config: Result<RoutingConfig, super::Error>,
    json: bool,
    hud: overlay::HudOptions,
) -> Result<(), super::Error> {
    let mut report = Report::default();
    let config = match config {
        Ok(config) => config,
        Err(error) => {
            let fix = "deskdive doctor --config deskdive.example.toml";
            if json {
                report.check("Configuration", false, error.to_string(), fix);
                report.print(true)?;
                return Err(error);
            }
            return Err(format!("{error}\n  Fix: {fix}").into());
        }
    };
    if let Err(e) = display(&mut report, hud).await {
        report.check("Desktop", false, e.to_string(), DISPLAY_FIX);
    }
    #[cfg(target_os = "linux")]
    for program in ["arecord", "aplay"] {
        report.check(
            program,
            executable(Command::new(program).arg("--version")).await,
            "voice audio tool",
            "sudo apt-get install alsa-utils",
        );
    }
    worker(
        &mut report,
        "dexter",
        13,
        "torch transformers lerobot dexter_server vla_protocol msgpack websockets PIL",
    )
    .await;
    worker(
        &mut report,
        "vlx",
        12,
        "torch transformers fla fastapi uvicorn PIL",
    )
    .await;
    report.check(
        "nvidia-smi",
        executable(Command::new("nvidia-smi").arg("-L")).await,
        "optional CUDA workers",
        if cfg!(windows) {
            "Start-Process https://www.nvidia.com/drivers/"
        } else if cfg!(target_os = "macos") {
            "deskdive run --text-only"
        } else {
            "xdg-open https://www.nvidia.com/drivers/"
        },
    );
    models(&mut report, &config).await;
    report.print(json)?;
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::{hyprland_grim_synthetic_detail, hyprland_session_from};

    #[test]
    fn hyprland_grim_reports_one_synthetic_monitor() {
        assert_eq!(
            hyprland_grim_synthetic_detail(true, "grim", ["wayland"]),
            Some("Hyprland, grim, one synthetic monitor")
        );
    }

    #[test]
    fn synthetic_monitor_line_stays_off_kde_sway_and_real_outputs() {
        assert_eq!(
            hyprland_grim_synthetic_detail(false, "grim", ["wayland"]),
            None,
            "sway and other grim sessions are not labeled Hyprland"
        );
        assert_eq!(
            hyprland_grim_synthetic_detail(true, "spectacle", ["wayland"]),
            None
        );
        assert_eq!(
            hyprland_grim_synthetic_detail(true, "KWin ScreenShot2", ["eDP-1"]),
            None
        );
        assert_eq!(
            hyprland_grim_synthetic_detail(true, "grim", ["DP-1", "DP-2"]),
            None
        );
        assert_eq!(
            hyprland_grim_synthetic_detail(true, "grim", ["wayland", "DP-1"]),
            None
        );
        assert_eq!(
            hyprland_grim_synthetic_detail(true, "grim", std::iter::empty()),
            None
        );
    }

    #[test]
    fn hyprland_session_uses_the_instance_signature_or_desktop_name() {
        assert!(hyprland_session_from(Some("abc"), Some("KDE")));
        assert!(hyprland_session_from(None, Some("Hyprland")));
        assert!(hyprland_session_from(None, Some("HYPRLAND")));
        assert!(hyprland_session_from(Some("  "), Some("ubuntu:Hyprland")));
        assert!(!hyprland_session_from(Some("  "), Some("sway")));
        assert!(!hyprland_session_from(None, Some("ubuntu:GNOME")));
        assert!(!hyprland_session_from(None, Some("KDE")));
        assert!(!hyprland_session_from(None, None));
    }
}
