//! Public checks send no credentials. Only --auth opens authenticated realtime sessions.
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
    config::{AppConfig, CredentialsStore, EnvFileStore},
    desktop::CaptureRequest,
    models::ModelError,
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
pub(crate) struct Report(Vec<Check>);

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

/// Probe the overlay independently, even if capture needs additional tools.
#[cfg(target_os = "linux")]
async fn wayland_display(report: &mut Report, request: CaptureRequest) -> Result<(), super::Error> {
    use deskdive::session::Session;
    #[cfg(feature = "wayland")]
    {
        use deskdive::desktop::wayland::CaptureTool;
        let shell = deskdive::desktop::wayland::has_layer_shell();
        let detail = match shell {
            Some(true) => {
                "zwlr_layer_shell_v1 available for a transparent, click-through Guide overlay"
            }
            Some(false) => {
                "no zwlr_layer_shell_v1 — capture + terminal/MCP mode only (typical on stock GNOME)"
            }
            None => "could not verify zwlr_layer_shell_v1 on the current compositor",
        };
        report.check(
            "Wayland overlay",
            shell == Some(true),
            detail,
            "use Guide/DryRun preview in the terminal or X11/wlroots for an on-screen overlay",
        );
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
    report.check(
        "Input injection",
        false,
        "native Wayland is capture-only. Guide cannot click or type",
        "use --session x11 to drive XWayland windows only",
    );
    let fix = "use grim on wlroots, approve ScreenCast monitor sharing on GNOME, or run deskdive register on KDE Plasma";

    let desktop = match deskdive::desktop::desktop_for(Session::Wayland) {
        Ok(desktop) => desktop,
        Err(e) => {
            report.check("Wayland capture", false, e.to_string(), fix);
            return Ok(());
        }
    };
    let obs = match desktop.observe(request).await {
        Ok(obs) => obs,
        Err(e) => {
            report.check("Wayland capture", false, e.to_string(), fix);
            return Ok(());
        }
    };
    let via = desktop.capture_backend().unwrap_or("Wayland capture");
    report.check("Wayland capture", true, format!("via {via}"), "");
    #[cfg(feature = "wayland")]
    if let Some(hint) =
        deskdive::desktop::wayland::WaylandDesktop::blank_capture_diagnostic(&obs.frame)
    {
        report.check(
            "Wayland image",
            false,
            "the captured frame is entirely black",
            hint,
        );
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
    Ok(())
}

async fn display(
    report: &mut Report,
    hud: overlay::HudOptions,
    request: CaptureRequest,
) -> Result<(), super::Error> {
    #[cfg(target_os = "linux")]
    let (desktop, x11_desktop, xwayland): (
        std::sync::Arc<dyn DesktopBackend>,
        Option<deskdive::desktop::X11Desktop>,
        bool,
    ) = {
        use deskdive::session::{self, Outcome, Session};
        let (xwayland, hybrid) = match session::resolve() {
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
                    "deskdive doctor --session wayland (or --session x11 / --session hybrid)",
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
                    return wayland_display(report, request).await;
                }
                (
                    (session == Session::Wayland && control.backend == Session::X11)
                        || control.backend == Session::Hybrid,
                    control.backend == Session::Hybrid,
                )
            }
        };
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
        if hybrid {
            let desktop = deskdive::desktop::desktop_for(Session::Hybrid)?;
            report.check("DISPLAY", true, display, "");
            extensions(report);
            (desktop, None, xwayland)
        } else {
            let x11 = deskdive::desktop::X11Desktop::new()?;
            report.check("DISPLAY", true, display, "");
            extensions(report);
            let desktop: std::sync::Arc<dyn DesktopBackend> = std::sync::Arc::new(x11.clone());
            (desktop, Some(x11), xwayland)
        }
    };
    #[cfg(not(target_os = "linux"))]
    let (desktop, xwayland) = (deskdive::desktop::platform_desktop()?, false);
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
            if xwayland {
                "available for XWayland windows only"
            } else {
                "available"
            }
        } else {
            "unavailable"
        },
        if xwayland {
            "deskdive doctor --session wayland (or sign in on Xorg)"
        } else {
            DISPLAY_FIX
        },
    );
    let obs = desktop.observe(request.clone()).await?;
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
    let capture = desktop.observe(request).await;
    overlay.restore_after_capture().await?;
    // The guarded read may have retired a failed MIT-SHM segment.
    #[cfg(target_os = "linux")]
    if let Some(x11) = x11_desktop {
        report.check(
            "X11 capture",
            true,
            if x11.uses_shm() {
                "via MIT-SHM"
            } else {
                "via GetImage"
            },
            "",
        );
    } else if let Some(backend) = desktop.capture_backend() {
        report.check("Wayland capture", true, format!("via {backend}"), "");
    }
    let clean = capture?;
    let diag = overlay.hud_diagnostics();
    let mode = if let Some((scale, strategy)) = diag {
        report.check("HUD scale", true, format!("{scale:.2}x"), "");
        if requested == Some(overlay::CaptureStrategy::Reconstruct)
            && strategy == overlay::CaptureStrategy::Hide
        {
            "Reconstruct used the Hide fallback for this cycle check".to_owned()
        } else if strategy == overlay::CaptureStrategy::Hide && !caps.capture_exclusion {
            "Hide fallback capture cycle check (HUD hidden during capture)".to_owned()
        } else {
            format!("{strategy:?} capture cycle check")
        }
    } else {
        "No native HUD".to_owned()
    };
    let exclusion_ok = clean.bounds == obs.bounds
        && !clean.frame.is_empty()
        && (caps.capture_exclusion
            || matches!(
                diag,
                Some((
                    _,
                    overlay::CaptureStrategy::Native
                        | overlay::CaptureStrategy::Hide
                        | overlay::CaptureStrategy::Reconstruct
                ))
            ));
    report.check("Capture exclusion", exclusion_ok, mode, DISPLAY_FIX);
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

use deskdive::diagnostics::PROBE_TIMEOUT;
pub use deskdive::diagnostics::{ProbeFailure, probe};

fn local(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(host)) => host == "localhost",
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

fn selected_providers(
    config: &AppConfig,
    all_routes: bool,
) -> Result<Vec<(&str, deskdive::config::ProviderConfig)>, ModelError> {
    let mut selected = Vec::new();
    for (role, route) in config.routing.iter() {
        if let Some(provider) = config.active_provider(role, route)? {
            let resolved = (route.provider(), provider);
            if !selected.contains(&resolved) {
                selected.push(resolved);
            }
        }
    }
    if all_routes {
        for (name, provider) in &config.providers {
            if !selected.iter().any(|(active, _)| active == name) {
                selected.push((name, provider.clone()));
            }
        }
    }
    Ok(selected)
}

pub(crate) async fn models(
    report: &mut Report,
    config: &AppConfig,
    store: &dyn CredentialsStore,
    all_routes: bool,
) -> Result<(), ModelError> {
    let selected = selected_providers(config, all_routes)?;
    let audio = all_routes || config.routing.speech.provider() != "disabled";
    let mut endpoints = BTreeSet::new();
    let mut dexter = all_routes;
    let mut vlx = all_routes;
    for (_, provider) in &selected {
        let profile = provider.profile();
        let key = profile.credential_env();
        let fix = key
            .map(key_fix)
            .unwrap_or_else(|| "Check provider credentials".into());
        let label = provider
            .credential_name
            .as_deref()
            .or(key)
            .unwrap_or("Credentials");
        match store.resolve(provider) {
            Ok((Some(_), _)) => report.check(label, true, "present", ""),
            Ok((None, _)) => {}
            Err(ModelError::MissingEnv { .. }) => report.check(label, false, "missing", fix),
            Err(_) => report.check(
                label,
                false,
                "credentials file unavailable",
                "Check credentials file ownership and permissions",
            ),
        }
        if matches!(
            profile.adapter.as_str(),
            "disabled" | "os" | "direct" | "passthrough"
        ) {
            continue;
        }
        let Ok(url) = profile.probe_url() else {
            report.check(
                "Provider endpoint",
                false,
                "missing",
                "Configure the provider endpoint",
            );
            continue;
        };
        if local(&url) {
            dexter |= profile.adapter == "vla-msgpack";
            vlx |= matches!(provider.kind.as_str(), "vlx" | "os_then_vlx");
        }
        // Public probes intentionally exclude model query parameters.
        let mut url = url;
        url.set_query(None);
        endpoints.insert(url);
    }
    #[cfg(target_os = "linux")]
    if audio {
        for program in ["arecord", "aplay"] {
            report.check(
                program,
                executable(Command::new(program).arg("--version")).await,
                "voice audio tool",
                "sudo apt-get install alsa-utils",
            );
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = audio;
    if dexter {
        worker(
            report,
            "dexter",
            13,
            "torch transformers lerobot dexter_server vla_protocol msgpack websockets PIL",
        )
        .await;
    }
    if vlx {
        worker(
            report,
            "vlx",
            12,
            "torch transformers fla fastapi uvicorn PIL",
        )
        .await;
    }
    if dexter || vlx {
        report.check(
            "nvidia-smi",
            executable(Command::new("nvidia-smi").arg("-L")).await,
            "CUDA workers",
            "Check local worker GPU drivers",
        );
    }
    let probes = endpoints.into_iter().map(|url| async move {
        let result = probe(&url).await;
        (url.origin().ascii_serialization(), result)
    });
    for (origin, result) in futures::future::join_all(probes).await {
        match result {
            Ok(()) => report.check(origin, true, "connected", ""),
            Err(error) => report.check(
                origin,
                false,
                error.to_string(),
                match error {
                    ProbeFailure::Status(401 | 403) | ProbeFailure::WebSocketStatus(401 | 403) => {
                        "Check provider authentication"
                    }
                    _ => "Check the configured provider endpoint and network",
                },
            ),
        }
    }
    Ok(())
}

fn desktop_error_fix(message: &str) -> &'static str {
    if message.contains("GNOME XWayland") || message.contains("--session wayland") {
        "deskdive doctor --session wayland (or sign in on Xorg with --session x11)"
    } else {
        DISPLAY_FIX
    }
}

pub async fn run_with_options(
    config: &AppConfig,
    store: &dyn CredentialsStore,
    all_routes: bool,
    json: bool,
    hud: overlay::HudOptions,
) -> Result<(), super::Error> {
    config.validate()?;
    let mut report = Report::default();
    let request = CaptureRequest {
        monitor_id: config.control.monitor_id.clone(),
        ..Default::default()
    };
    if let Err(e) = display(&mut report, hud, request).await {
        let message = e.to_string();
        let fix = desktop_error_fix(&message);
        report.check("Desktop", false, message, fix);
    }
    models(&mut report, config, store, all_routes).await?;
    report.print(json)?;
    Ok(())
}

pub async fn run(
    config: &AppConfig,
    all_routes: bool,
    auth: bool,
    json: bool,
    hud: overlay::HudOptions,
) -> Result<(), super::Error> {
    let path = deskdive::config::default_config_dir()
        .ok_or("Home directory unavailable")?
        .join("env");
    let all_routes =
        all_routes || std::env::var("DESKDIVE_DOCTOR_ALL_ROUTES").as_deref() == Ok("1");
    let store = EnvFileStore::new(path);
    if auth {
        let selected = selected_providers(config, all_routes)?;
        let mut report = Report::default();
        for (name, provider) in selected {
            if !matches!(
                provider.profile().adapter.as_str(),
                "gemini-live" | "qwen-omni-realtime" | "openai-realtime"
            ) {
                continue;
            }
            let ok = timeout(
                PROBE_TIMEOUT,
                deskdive::models::routing::authenticate_realtime(&provider, &store),
            )
            .await
            .unwrap_or(false);
            report.check(
                "realtime_auth",
                ok,
                if ok {
                    format!("{name} authenticated")
                } else {
                    format!("{name} handshake failed")
                },
                "Check the realtime model, endpoint and API key",
            );
        }
        if report.0.is_empty() {
            report.check(
                "realtime_auth",
                false,
                "No realtime route selected",
                "Select a realtime provider",
            );
        }
        report.print(json)?;
        return Ok(());
    }
    run_with_options(config, &store, all_routes, json, hud).await
}

#[cfg(test)]
mod tests {
    use super::{DISPLAY_FIX, desktop_error_fix};

    #[test]
    fn gnome_masked_root_error_avoids_xvfb_suggestion() {
        let masked = desktop_error_fix("GNOME XWayland returned a blank desktop.");
        assert!(!masked.contains("xvfb-run"));
        assert!(masked.contains("--session wayland"));
        assert_eq!(desktop_error_fix("display vanished"), DISPLAY_FIX);
    }
}
