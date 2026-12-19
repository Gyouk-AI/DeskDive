//! Which display server is this process running under: Wayland or X11?
//!
//! Environment variables alone are not enough. A Wayland desktop also exports
//! `DISPLAY` for XWayland, and a stale `DISPLAY` can outlive its X server. So
//! each candidate is probed, and the session type breaks ties.
//!
//! Precedence, strongest first:
//! 1. `--session` (see [`set_requested`]) or `DESKDIVE_SESSION`
//! 2. Auto-detection, which needs no input from the user
//! 3. A remembered answer, used only when detection is ambiguous
//! 4. Asking the user ([`ask`]), when a terminal is available
//!
//! Detection says what the desktop *is*. [`Control`] says which backend DeskDive
//! can drive on it today. They differ on a Wayland desktop with XWayland: until
//! native Wayland control exists, it is still driven through XWayland, as it
//! always has been. Both come out of [`resolve`], so `run`, `mcp`, `bench`,
//! `doctor` and the overlay all make the same decision.
//!
//! This module never prompts by itself. The binary decides when asking is safe,
//! for example never on the MCP channel, where stdin carries the protocol.

use std::{
    fmt,
    io::{self, BufRead, Write},
    path::{Path, PathBuf},
    str::FromStr,
    sync::{Mutex, OnceLock},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Session {
    X11,
    Wayland,
    Hybrid,
}

impl Session {
    /// The spelling accepted by `--session` and stored in the remembered answer.
    pub fn id(self) -> &'static str {
        match self {
            Self::X11 => "x11",
            Self::Wayland => "wayland",
            Self::Hybrid => "hybrid",
        }
    }
}

impl fmt::Display for Session {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::X11 => "X11",
            Self::Wayland => "Wayland",
            Self::Hybrid => "Hybrid",
        })
    }
}

impl FromStr for Session {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "x11" | "x" | "xorg" => Ok(Self::X11),
            "wayland" | "wl" => Ok(Self::Wayland),
            "hybrid" => Ok(Self::Hybrid),
            _ => Err(format!(
                "'{}' is not 'wayland', 'x11', or 'hybrid'",
                s.trim()
            )),
        }
    }
}

/// What the machine can tell us. Abstracted so every scenario is testable.
pub trait Probe {
    /// A set, non-empty environment variable.
    fn var(&self, name: &str) -> Option<String>;
    fn wayland_reachable(&self, display: &str) -> bool;
    fn x11_reachable(&self, display: &str) -> bool;
}

pub struct System;

impl Probe for System {
    fn var(&self, name: &str) -> Option<String> {
        std::env::var(name).ok().filter(|v| !v.trim().is_empty())
    }

    fn wayland_reachable(&self, display: &str) -> bool {
        let path = if display.starts_with('/') {
            PathBuf::from(display)
        } else {
            match self.var("XDG_RUNTIME_DIR") {
                Some(runtime) => Path::new(&runtime).join(display),
                None => return false,
            }
        };
        std::os::unix::net::UnixStream::connect(path).is_ok()
    }

    fn x11_reachable(&self, display: &str) -> bool {
        x11_answers(Path::new("/tmp"), display)
    }
}

/// The number of a local X display (`:1`, `:1.0`, `unix:1`). Remote and unusual
/// forms have none.
fn x11_number(display: &str) -> Option<&str> {
    let number = display
        .strip_prefix("unix:")
        .or_else(|| display.strip_prefix(':'))?
        .split('.')
        .next()?;
    (!number.is_empty() && number.bytes().all(|b| b.is_ascii_digit())).then_some(number)
}

/// Whether the process named in an X server's lock file is running. Every local
/// server (Xorg, Xvfb, Xwayland) writes its pid to `/tmp/.X<N>-lock`.
fn x11_lock_is_live(lock: &Path) -> bool {
    std::fs::read_to_string(lock)
        .ok()
        .and_then(|text| text.trim().parse::<u32>().ok())
        .is_some_and(|pid| pid > 0 && Path::new(&format!("/proc/{pid}")).exists())
}

/// Whether an X server answers on `display`, with `tmp` as the directory that
/// holds `.X11-unix/` and the lock files (`/tmp`).
///
/// This avoids touching the server whenever it can. An X server resets itself
/// when its last client disconnects, and drops connections that arrive while it
/// does. A bare Xvfb, as in containers and CI, has no other clients, so a probe
/// that connects and leaves can break the real connection made just after it.
/// A live pid in the lock file, with the socket present, is proof enough and
/// needs no connection. Only without one (an on-demand Xwayland, a lock from
/// another pid namespace) does it connect, without any X handshake. Stale files
/// from a dead server fail both ways.
fn x11_answers(tmp: &Path, display: &str) -> bool {
    let Some(number) = x11_number(display) else {
        return x11rb::connect(Some(display)).is_ok();
    };
    let socket = tmp.join(".X11-unix").join(format!("X{number}"));
    if !socket.exists() {
        // It may listen only in the abstract namespace.
        return x11rb::connect(Some(display)).is_ok();
    }
    x11_lock_is_live(&tmp.join(format!(".X{number}-lock")))
        || std::os::unix::net::UnixStream::connect(socket).is_ok()
}

/// True when a Wayland compositor answers on this machine's `WAYLAND_DISPLAY`.
pub fn wayland_reachable() -> bool {
    System
        .var("WAYLAND_DISPLAY")
        .is_some_and(|d| System.wayland_reachable(&d))
}

/// True when an X server answers on this machine's `DISPLAY`. This is also
/// true on Wayland desktops that run XWayland.
pub fn x11_reachable() -> bool {
    System
        .var("DISPLAY")
        .is_some_and(|d| System.x11_reachable(&d))
}

#[derive(Debug, PartialEq, Eq)]
pub enum Detection {
    Found {
        session: Session,
        evidence: String,
    },
    /// Signals contradict each other. Only the user can settle it.
    Ambiguous {
        reason: String,
        /// What the session itself declares, for when nobody can be asked.
        fallback: Session,
    },
    /// Variables are set, but nothing answers on them.
    Unreachable {
        reason: String,
    },
    /// No display variables at all: SSH, a container, a TTY or CI.
    Headless,
}

pub fn detect_with(probe: &impl Probe) -> Detection {
    let declared = probe
        .var("XDG_SESSION_TYPE")
        .and_then(|v| v.parse::<Session>().ok());
    let wayland = probe.var("WAYLAND_DISPLAY");
    let x11 = probe.var("DISPLAY");
    let wayland_ok = wayland.as_deref().filter(|d| probe.wayland_reachable(d));
    let x11_ok = x11.as_deref().filter(|d| probe.x11_reachable(d));

    match (wayland_ok, x11_ok) {
        (Some(w), None) => Detection::Found {
            session: Session::Wayland,
            evidence: format!("WAYLAND_DISPLAY={w} is reachable"),
        },
        (None, Some(x)) => Detection::Found {
            session: Session::X11,
            evidence: format!("DISPLAY={x} is reachable"),
        },
        (Some(w), Some(x)) => match declared {
            Some(Session::X11) => Detection::Ambiguous {
                reason: format!(
                    "XDG_SESSION_TYPE says x11, but a Wayland compositor also answers on \
                     WAYLAND_DISPLAY={w} (a nested compositor, perhaps)"
                ),
                fallback: Session::X11,
            },
            // Wayland desktops export DISPLAY too, for XWayland apps.
            _ => Detection::Found {
                session: Session::Wayland,
                evidence: format!("WAYLAND_DISPLAY={w} is reachable; DISPLAY={x} is XWayland"),
            },
        },
        (None, None) => match (wayland, x11) {
            (None, None) => Detection::Headless,
            (w, x) => Detection::Unreachable {
                reason: format!(
                    "{} set, but nothing answers there. The display server may have \
                     stopped, or this shell is outside the graphical session",
                    [
                        w.map(|v| format!("WAYLAND_DISPLAY={v}")),
                        x.map(|v| format!("DISPLAY={v}")),
                    ]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(" and ")
                ),
            },
        },
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum How {
    /// `--session` or `DESKDIVE_SESSION`.
    Requested(&'static str),
    Detected(String),
    Remembered,
}

impl fmt::Display for How {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Requested(source) => write!(f, "chosen with {source}"),
            Self::Detected(evidence) => write!(f, "detected: {evidence}"),
            Self::Remembered => f.write_str("remembered answer"),
        }
    }
}

/// Which backend drives a desktop, as opposed to what kind of desktop it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Control {
    pub backend: Session,
    /// Why `backend` differs from the detected session, for `doctor` and logs.
    pub note: Option<&'static str>,
}

const XWAYLAND_NOTE: &str = "Wayland desktop, driving its XWayland windows. Native Wayland \
    control is capture-only for now. Try it with --session wayland.";

const HYBRID_NOTE: &str = "Hybrid mode: native Wayland screen capture paired with XWayland \
    input injection (Wayland HUD, fail-closed Confirm, no native Wayland takeover).";

pub(crate) const NO_WAYLAND_BUILD: &str = "this build has no Wayland support. Rebuild with \
    --features wayland, or use --session x11 to drive XWayland windows only";

/// Native Wayland is capture-only, so a Wayland session that also offers
/// XWayland keeps using X11 unless the user chose Wayland. That is what
/// DeskDive did before sessions were detected.
pub fn control_with(
    probe: &impl Probe,
    session: Session,
    how: &How,
    wayland_built: bool,
) -> Result<Control, String> {
    match session {
        Session::X11 => Ok(Control {
            backend: Session::X11,
            note: None,
        }),
        Session::Wayland => {
            // Only a guess is second-guessed. When the user chose Wayland, X11
            // is never consulted: a hung X server must not stall that choice.
            let xwayland = matches!(how, How::Detected(_))
                && probe
                    .var("DISPLAY")
                    .is_some_and(|d| x11_number(&d).is_some() && probe.x11_reachable(&d));
            if xwayland {
                if wayland_built {
                    Ok(Control {
                        backend: Session::Hybrid,
                        note: Some(HYBRID_NOTE),
                    })
                } else {
                    Ok(Control {
                        backend: Session::X11,
                        note: Some(XWAYLAND_NOTE),
                    })
                }
            } else if wayland_built {
                Ok(Control {
                    backend: Session::Wayland,
                    note: None,
                })
            } else {
                Err(NO_WAYLAND_BUILD.into())
            }
        }
        Session::Hybrid => {
            if !wayland_built {
                return Err(NO_WAYLAND_BUILD.into());
            }
            Ok(Control {
                backend: Session::Hybrid,
                note: Some(HYBRID_NOTE),
            })
        }
    }
}

fn hybrid_sockets_error(probe: &impl Probe) -> Option<String> {
    let wayland_ok = probe
        .var("WAYLAND_DISPLAY")
        .is_some_and(|d| probe.wayland_reachable(&d));
    let display = probe.var("DISPLAY");
    let local_x11_ok = display
        .as_deref()
        .is_some_and(|d| x11_number(d).is_some() && probe.x11_reachable(d));
    if !wayland_ok || !local_x11_ok {
        return Some(
            "--session hybrid requires both a reachable Wayland compositor \
             (WAYLAND_DISPLAY) and a local XWayland display (DISPLAY)"
                .into(),
        );
    }
    None
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Ready {
        session: Session,
        how: How,
        control: Control,
    },
    /// The session is known, but this build cannot drive it.
    Unsupported {
        session: Session,
        how: How,
        reason: String,
    },
    /// Not for the machine to guess. A caller that cannot ask (`mcp`, a script)
    /// may use `fallback`, which is what DeskDive did before sessions were
    /// detected. It is `None` when the user's own input was the problem.
    NeedsChoice {
        reason: String,
        fallback: Option<Session>,
    },
    Unreachable {
        reason: String,
    },
    Headless,
}

fn ready(probe: &impl Probe, session: Session, how: How, wayland_built: bool) -> Outcome {
    if session == Session::Hybrid
        && wayland_built
        && let Some(reason) = hybrid_sockets_error(probe)
    {
        return Outcome::Unreachable { reason };
    }
    match control_with(probe, session, &how, wayland_built) {
        Ok(control) => Outcome::Ready {
            session,
            how,
            control,
        },
        Err(reason) => Outcome::Unsupported {
            session,
            how,
            reason,
        },
    }
}

pub fn resolve_with(
    probe: &impl Probe,
    requested: Option<Session>,
    remembered: Option<Session>,
    wayland_built: bool,
) -> Outcome {
    if let Some(session) = requested {
        return ready(probe, session, How::Requested("--session"), wayland_built);
    }
    if let Some(value) = probe.var("DESKDIVE_SESSION") {
        return match value.parse() {
            Ok(session) => ready(
                probe,
                session,
                How::Requested("DESKDIVE_SESSION"),
                wayland_built,
            ),
            Err(e) => Outcome::NeedsChoice {
                reason: format!("DESKDIVE_SESSION: {e}"),
                fallback: None,
            },
        };
    }
    match detect_with(probe) {
        Detection::Found { session, evidence } => {
            ready(probe, session, How::Detected(evidence), wayland_built)
        }
        Detection::Ambiguous { reason, fallback } => match remembered {
            Some(session) => ready(probe, session, How::Remembered, wayland_built),
            None => Outcome::NeedsChoice {
                reason,
                fallback: Some(fallback),
            },
        },
        Detection::Unreachable { reason } => Outcome::Unreachable { reason },
        Detection::Headless => Outcome::Headless,
    }
}

static REQUESTED: OnceLock<Session> = OnceLock::new();
static RESOLVED: Memo = Memo(Mutex::new(None));

/// Holds the one decision. Computing it probes sockets, so it must not repeat.
struct Memo(Mutex<Option<Outcome>>);

impl Memo {
    fn get(&self, compute: impl FnOnce() -> Outcome) -> Outcome {
        let mut slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
        slot.get_or_insert_with(compute).clone()
    }

    fn clear(&self) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// Fixes the session for the whole process: from `--session`, from the user's
/// answer to [`ask`], or from a fallback nobody could be asked about. Later
/// calls are ignored.
pub fn set_requested(session: Session) {
    if REQUESTED.set(session).is_ok() {
        // Whatever was decided before no longer stands.
        RESOLVED.clear();
    }
}

/// The decision every part of DeskDive shares. It is made once per process, and
/// again only after [`set_requested`] changes the question, so probing the
/// display servers never repeats and every caller sees the same answer.
pub fn resolve() -> Outcome {
    RESOLVED.get(|| {
        resolve_with(
            &System,
            REQUESTED.get().copied(),
            remembered(),
            cfg!(feature = "wayland"),
        )
    })
}

/// Where the remembered answer lives, next to the credentials file.
pub fn remembered_path() -> Option<PathBuf> {
    Some(std::env::home_dir()?.join(".config/deskdive/session"))
}

pub fn remembered() -> Option<Session> {
    std::fs::read_to_string(remembered_path()?)
        .ok()?
        .parse()
        .ok()
}

pub fn remember(session: Session) -> io::Result<PathBuf> {
    let path = remembered_path()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no home directory"))?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&path, format!("{}\n", session.id()))?;
    Ok(path)
}

/// Returns whether there was anything to forget.
pub fn forget() -> io::Result<bool> {
    let Some(path) = remembered_path() else {
        return Ok(false);
    };
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Answer {
    pub session: Session,
    pub remember: bool,
}

/// Asks which display server the user is on. None when input ends or three
/// answers in a row are unintelligible, so a closed pipe can never loop.
pub fn ask(
    reason: &str,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> io::Result<Option<Answer>> {
    writeln!(
        output,
        "DeskDive couldn't tell which display server you're using:\n  {reason}\n"
    )?;
    writeln!(
        output,
        "Which one are you using?\n  1) Wayland\n  2) X11\n(Not sure? Run: echo $XDG_SESSION_TYPE)"
    )?;
    let mut line = String::new();
    let mut session = None;
    for _ in 0..3 {
        write!(output, "Choice [1/2]: ")?;
        output.flush()?;
        line.clear();
        if input.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        session = match line.trim() {
            "1" => Some(Session::Wayland),
            "2" => Some(Session::X11),
            other => other.parse().ok(),
        };
        if session.is_some() {
            break;
        }
    }
    let Some(session) = session else {
        return Ok(None);
    };
    write!(output, "Remember this choice for next time? [y/N]: ")?;
    output.flush()?;
    line.clear();
    input.read_line(&mut line)?;
    Ok(Some(Answer {
        session,
        remember: matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes"),
    }))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    #[derive(Default)]
    struct Fake {
        vars: HashMap<&'static str, &'static str>,
        wayland_up: bool,
        x11_up: bool,
    }

    impl Fake {
        fn new(vars: &[(&'static str, &'static str)], wayland_up: bool, x11_up: bool) -> Self {
            Self {
                vars: vars.iter().copied().collect(),
                wayland_up,
                x11_up,
            }
        }
    }

    impl Probe for Fake {
        fn var(&self, name: &str) -> Option<String> {
            self.vars.get(name).map(|v| v.to_string())
        }
        fn wayland_reachable(&self, _: &str) -> bool {
            self.wayland_up
        }
        fn x11_reachable(&self, _: &str) -> bool {
            self.x11_up
        }
    }

    fn found(session: Session) -> impl Fn(&Detection) -> bool {
        move |d| matches!(d, Detection::Found { session: s, .. } if *s == session)
    }

    #[test]
    fn hyprland_with_xwayland_is_wayland() {
        // Both servers answer, as on any modern Wayland desktop.
        for declared in [Some("wayland"), None] {
            let mut vars = vec![("WAYLAND_DISPLAY", "wayland-1"), ("DISPLAY", ":1")];
            if let Some(d) = declared {
                vars.push(("XDG_SESSION_TYPE", d));
            }
            assert!(found(Session::Wayland)(&detect_with(&Fake::new(
                &vars, true, true
            ))));
        }
    }

    #[test]
    fn plain_x11_session_is_x11() {
        let fake = Fake::new(
            &[("DISPLAY", ":0"), ("XDG_SESSION_TYPE", "x11")],
            false,
            true,
        );
        assert!(found(Session::X11)(&detect_with(&fake)));
    }

    #[test]
    fn wayland_without_xwayland_is_wayland() {
        let fake = Fake::new(&[("WAYLAND_DISPLAY", "wayland-0")], true, false);
        assert!(found(Session::Wayland)(&detect_with(&fake)));
    }

    #[test]
    fn a_stale_display_does_not_beat_a_live_compositor() {
        // DISPLAY is exported but its X server is gone.
        let fake = Fake::new(
            &[("WAYLAND_DISPLAY", "wayland-1"), ("DISPLAY", ":0")],
            true,
            false,
        );
        assert!(found(Session::Wayland)(&detect_with(&fake)));
    }

    #[test]
    fn contradicting_signals_are_ambiguous() {
        // An X11 desktop running a nested Wayland compositor.
        let fake = Fake::new(
            &[
                ("WAYLAND_DISPLAY", "wayland-1"),
                ("DISPLAY", ":0"),
                ("XDG_SESSION_TYPE", "x11"),
            ],
            true,
            true,
        );
        assert!(matches!(detect_with(&fake), Detection::Ambiguous { .. }));
    }

    #[test]
    fn no_variables_means_headless() {
        assert_eq!(detect_with(&Fake::default()), Detection::Headless);
        // A TTY login says so in XDG_SESSION_TYPE but offers no display.
        let tty = Fake::new(&[("XDG_SESSION_TYPE", "tty")], false, false);
        assert_eq!(detect_with(&tty), Detection::Headless);
    }

    #[test]
    fn dead_sockets_are_unreachable_not_headless() {
        let fake = Fake::new(&[("DISPLAY", ":0")], false, false);
        let Detection::Unreachable { reason } = detect_with(&fake) else {
            panic!("expected Unreachable");
        };
        assert!(reason.contains("DISPLAY=:0"), "{reason}");
    }

    fn ambiguous() -> Fake {
        Fake::new(
            &[
                ("WAYLAND_DISPLAY", "wayland-1"),
                ("DISPLAY", ":0"),
                ("XDG_SESSION_TYPE", "x11"),
            ],
            true,
            true,
        )
    }

    #[test]
    fn explicit_choice_beats_everything() {
        let outcome = resolve_with(
            &ambiguous(),
            Some(Session::X11),
            Some(Session::Wayland),
            true,
        );
        assert_eq!(
            outcome,
            Outcome::Ready {
                session: Session::X11,
                how: How::Requested("--session"),
                control: Control {
                    backend: Session::X11,
                    note: None
                }
            }
        );
    }

    #[test]
    fn environment_override_is_validated() {
        let mut fake = ambiguous();
        fake.vars.insert("DESKDIVE_SESSION", "Wayland");
        assert!(matches!(
            resolve_with(&fake, None, None, true),
            Outcome::Ready {
                session: Session::Wayland,
                how: How::Requested("DESKDIVE_SESSION"),
                ..
            }
        ));
        fake.vars.insert("DESKDIVE_SESSION", "mir");
        let Outcome::NeedsChoice { reason, .. } = resolve_with(&fake, None, None, true) else {
            panic!("a typo must not be silently ignored");
        };
        assert!(reason.contains("'mir'"), "{reason}");
    }

    #[test]
    fn only_disagreeing_signals_offer_a_fallback_never_a_typo() {
        // Signals that disagree: whoever cannot ask may use what the session declares,
        // which is what DeskDive did before it could tell.
        assert!(matches!(
            resolve_with(&ambiguous(), None, None, true),
            Outcome::NeedsChoice {
                fallback: Some(Session::X11),
                ..
            }
        ));
        // A typo is the user's mistake. Guessing would hide it.
        let mut typo = ambiguous();
        typo.vars.insert("DESKDIVE_SESSION", "mir");
        assert!(matches!(
            resolve_with(&typo, None, None, true),
            Outcome::NeedsChoice { fallback: None, .. }
        ));
    }

    #[test]
    fn remembered_answer_only_applies_when_detection_is_ambiguous() {
        // Ambiguous: the remembered answer is used, then asking is avoided.
        assert!(matches!(
            resolve_with(&ambiguous(), None, Some(Session::X11), true),
            Outcome::Ready {
                session: Session::X11,
                how: How::Remembered,
                ..
            }
        ));
        assert!(matches!(
            resolve_with(&ambiguous(), None, None, true),
            Outcome::NeedsChoice { .. }
        ));
        // Detectable: a stale remembered answer must not override reality.
        let wayland = Fake::new(&[("WAYLAND_DISPLAY", "wayland-1")], true, false);
        assert!(matches!(
            resolve_with(&wayland, None, Some(Session::X11), true),
            Outcome::Ready {
                session: Session::Wayland,
                how: How::Detected(_),
                ..
            }
        ));
    }

    fn hyprland() -> Fake {
        Fake::new(
            &[
                ("WAYLAND_DISPLAY", "wayland-1"),
                ("DISPLAY", ":1"),
                ("XDG_SESSION_TYPE", "wayland"),
            ],
            true,
            true,
        )
    }

    fn ready(outcome: Outcome) -> (Session, Control) {
        match outcome {
            Outcome::Ready {
                session, control, ..
            } => (session, control),
            other => panic!("expected a ready session, got {other:?}"),
        }
    }

    #[test]
    fn a_detected_wayland_desktop_with_xwayland_uses_hybrid_when_built() {
        let (session, control) = ready(resolve_with(&hyprland(), None, None, true));
        assert_eq!(session, Session::Wayland);
        assert_eq!(control.backend, Session::Hybrid);
        assert!(control.note.is_some());

        let (session, control) = ready(resolve_with(&hyprland(), None, None, false));
        assert_eq!(session, Session::Wayland);
        assert_eq!(control.backend, Session::X11);
        assert!(
            control
                .note
                .is_some_and(|n| n.contains("--session wayland"))
        );
    }

    #[test]
    fn a_wayland_desktop_without_xwayland_uses_native_wayland_when_built() {
        let pure = Fake::new(&[("WAYLAND_DISPLAY", "wayland-1")], true, false);
        let (session, control) = ready(resolve_with(&pure, None, None, true));
        assert_eq!(
            (session, control.backend),
            (Session::Wayland, Session::Wayland)
        );
        assert_eq!(control.note, None);
        let Outcome::Unsupported {
            session, reason, ..
        } = resolve_with(&pure, None, None, false)
        else {
            panic!("a build without the feature cannot drive native Wayland");
        };
        assert_eq!(session, Session::Wayland);
        assert!(reason.contains("--features wayland"), "{reason}");
    }

    #[test]
    fn a_dead_xwayland_does_not_pull_a_wayland_desktop_back_to_x11() {
        let stale = Fake::new(
            &[("WAYLAND_DISPLAY", "wayland-1"), ("DISPLAY", ":1")],
            true,
            false,
        );
        let (_, control) = ready(resolve_with(&stale, None, None, true));
        assert_eq!(control.backend, Session::Wayland);
    }

    #[test]
    fn choosing_wayland_selects_native_wayland_even_beside_xwayland() {
        // Requested, from the environment, and remembered are all the user's choice.
        let mut env = hyprland();
        env.vars.insert("DESKDIVE_SESSION", "wayland");
        for outcome in [
            resolve_with(&hyprland(), Some(Session::Wayland), None, true),
            resolve_with(&env, None, None, true),
            resolve_with(&ambiguous(), None, Some(Session::Wayland), true),
        ] {
            let (session, control) = ready(outcome);
            assert_eq!(
                (session, control.backend, control.note),
                (Session::Wayland, Session::Wayland, None)
            );
        }
        // Without the feature, choosing it is an error that says how to fix it.
        let outcome = resolve_with(&hyprland(), Some(Session::Wayland), None, false);
        let Outcome::Unsupported { reason, .. } = outcome else {
            panic!("{outcome:?}");
        };
        assert!(reason.contains("--features wayland") && reason.contains("--session x11"));
    }

    #[test]
    fn x11_is_always_driven_as_x11() {
        for built in [false, true] {
            let (session, control) =
                ready(resolve_with(&hyprland(), Some(Session::X11), None, built));
            assert_eq!(
                (session, control.backend, control.note),
                (Session::X11, Session::X11, None)
            );
        }
    }

    /// Fails the test if anything asks whether X11 is up.
    struct NoXProbe(Fake);

    impl Probe for NoXProbe {
        fn var(&self, name: &str) -> Option<String> {
            self.0.var(name)
        }
        fn wayland_reachable(&self, display: &str) -> bool {
            self.0.wayland_reachable(display)
        }
        fn x11_reachable(&self, display: &str) -> bool {
            panic!("probed X11 at {display}");
        }
    }

    #[test]
    fn choosing_wayland_never_consults_x11() {
        // DISPLAY is set and would answer, but an unresponsive X server must not
        // be able to stall a choice that does not depend on it.
        let probe = NoXProbe(Fake::new(
            &[("WAYLAND_DISPLAY", "wayland-1"), ("DISPLAY", ":1")],
            true,
            true,
        ));
        for built in [false, true] {
            // Flag, then the environment variable.
            let outcome = resolve_with(&probe, Some(Session::Wayland), None, built);
            assert!(matches!(
                outcome,
                Outcome::Ready { .. } | Outcome::Unsupported { .. }
            ));
        }
        let probe = NoXProbe(Fake::new(
            &[
                ("DESKDIVE_SESSION", "wayland"),
                ("WAYLAND_DISPLAY", "wayland-1"),
                ("DISPLAY", ":1"),
            ],
            true,
            true,
        ));
        let (session, control) = ready(resolve_with(&probe, None, None, true));
        assert_eq!(
            (session, control.backend),
            (Session::Wayland, Session::Wayland)
        );
    }

    #[test]
    fn the_decision_is_made_once_until_the_question_changes() {
        use std::cell::Cell;
        let memo = Memo(Mutex::new(None));
        let computed = Cell::new(0);
        let compute = || {
            computed.set(computed.get() + 1);
            Outcome::Headless
        };
        for _ in 0..3 {
            assert_eq!(memo.get(compute), Outcome::Headless);
        }
        assert_eq!(computed.get(), 1, "later callers reuse the first answer");
        memo.clear();
        memo.get(compute);
        assert_eq!(computed.get(), 2);
    }

    fn answer(text: &str) -> (Option<Answer>, String) {
        let mut output = Vec::new();
        let result = ask("because", &mut text.as_bytes(), &mut output).unwrap();
        (result, String::from_utf8(output).unwrap())
    }

    #[test]
    fn prompt_accepts_numbers_and_names_and_offers_to_remember() {
        for (input, session, remember) in [
            ("1\ny\n", Session::Wayland, true),
            ("2\n\n", Session::X11, false),
            ("X11\nno\n", Session::X11, false),
            ("Wayland\nYES\n", Session::Wayland, true),
        ] {
            let (result, _) = answer(input);
            assert_eq!(result, Some(Answer { session, remember }), "{input:?}");
        }
    }

    #[test]
    fn prompt_retries_then_gives_up_instead_of_looping() {
        let (result, output) = answer("what\n??\nhm\n1\n");
        assert_eq!(result, None);
        assert_eq!(output.matches("Choice [1/2]").count(), 3);
        // A closed pipe ends immediately.
        assert_eq!(answer("").0, None);
        let (result, _) = answer("nope\n2\n\n");
        assert_eq!(result.unwrap().session, Session::X11);
    }

    #[test]
    fn prompt_explains_why_it_is_asking() {
        let (_, output) = answer("1\n\n");
        assert!(output.contains("because") && output.contains("XDG_SESSION_TYPE"));
    }

    #[test]
    fn session_names_parse_loosely_and_reject_typos() {
        assert_eq!("  WAYLAND ".parse(), Ok(Session::Wayland));
        assert_eq!("Xorg".parse(), Ok(Session::X11));
        assert_eq!("hybrid".parse(), Ok(Session::Hybrid));
        assert_eq!(" HYBRID ".parse(), Ok(Session::Hybrid));
        assert!("mir".parse::<Session>().is_err());
    }

    #[test]
    fn hybrid_requires_wayland_build_and_both_sockets() {
        let both = Fake::new(
            &[("WAYLAND_DISPLAY", "wayland-0"), ("DISPLAY", ":0")],
            true,
            true,
        );
        let Outcome::Ready {
            session, control, ..
        } = resolve_with(&both, Some(Session::Hybrid), None, true)
        else {
            panic!("expected hybrid to resolve ready when both sockets are reachable");
        };
        assert_eq!(session, Session::Hybrid);
        assert_eq!(control.backend, Session::Hybrid);
        assert!(control.note.is_some());

        // Without --features wayland -> Unsupported (advises rebuild).
        assert!(matches!(
            resolve_with(&both, Some(Session::Hybrid), None, false),
            Outcome::Unsupported {
                session: Session::Hybrid,
                ..
            }
        ));

        // Missing/unreachable X11 -> Unreachable (not Unsupported).
        let no_x11 = Fake::new(&[("WAYLAND_DISPLAY", "wayland-0")], true, false);
        assert!(matches!(
            resolve_with(&no_x11, Some(Session::Hybrid), None, true),
            Outcome::Unreachable { .. }
        ));

        // Unreachable Wayland socket -> Unreachable (not Unsupported).
        let dead_wayland = Fake::new(
            &[("WAYLAND_DISPLAY", "wayland-0"), ("DISPLAY", ":0")],
            false,
            true,
        );
        assert!(matches!(
            resolve_with(&dead_wayland, Some(Session::Hybrid), None, true),
            Outcome::Unreachable { .. }
        ));

        // Remote / SSH-forwarded DISPLAY must not pair with a local Wayland socket.
        let ssh_display = Fake::new(
            &[
                ("WAYLAND_DISPLAY", "wayland-0"),
                ("DISPLAY", "localhost:10.0"),
            ],
            true,
            true,
        );
        assert!(matches!(
            resolve_with(&ssh_display, Some(Session::Hybrid), None, true),
            Outcome::Unreachable { .. }
        ));
    }

    #[test]
    fn local_displays_have_a_number_and_others_do_not() {
        for (display, number) in [
            (":1", Some("1")),
            (":12.0", Some("12")),
            ("unix:3", Some("3")),
            ("unix:3.1", Some("3")),
            ("localhost:10.0", None),
            ("host:1", None),
            (":", None),
            (":a", None),
            ("unix:/tmp/sock", None),
            ("", None),
        ] {
            assert_eq!(x11_number(display), number, "{display}");
        }
    }

    /// A scratch `/tmp` with a listening socket for display `number`.
    fn x_server(number: u32) -> (tempfile::TempDir, std::os::unix::net::UnixListener) {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join(".X11-unix")).unwrap();
        let listener = std::os::unix::net::UnixListener::bind(
            tmp.path().join(".X11-unix").join(format!("X{number}")),
        )
        .unwrap();
        listener.set_nonblocking(true).unwrap();
        (tmp, listener)
    }

    /// What a dead X server leaves behind: a socket file nothing serves.
    ///
    /// It is bound as a datagram socket, never a listening stream socket. Tests
    /// run in parallel, and a child spawned by another test briefly holds a copy
    /// of every descriptor in the process between `fork` and `exec`, before the
    /// close-on-exec flag takes effect. A copy of a *listening* socket would keep
    /// the dead server answering for that moment; a copy of a datagram socket
    /// cannot accept stream connections whoever holds it. The copy is returned
    /// so the test holds it the way such a child would, on every run.
    fn dead_server(number: u32) -> (tempfile::TempDir, std::os::unix::net::UnixDatagram) {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join(".X11-unix")).unwrap();
        let socket = std::os::unix::net::UnixDatagram::bind(
            tmp.path().join(".X11-unix").join(format!("X{number}")),
        )
        .unwrap();
        let held = socket.try_clone().unwrap();
        drop(socket);
        (tmp, held)
    }

    /// An X server resets itself when its last client leaves, and drops the
    /// connection that arrives meanwhile. So when a live server can be proven
    /// without connecting, nothing may connect.
    #[test]
    fn a_server_with_a_live_lock_is_not_connected_to() {
        let (tmp, listener) = x_server(5);
        std::fs::write(
            tmp.path().join(".X5-lock"),
            format!("{:>10}\n", std::process::id()),
        )
        .unwrap();
        assert!(x11_answers(tmp.path(), ":5"));
        let error = listener.accept().unwrap_err();
        assert_eq!(
            error.kind(),
            io::ErrorKind::WouldBlock,
            "it must not connect"
        );
    }

    /// Without that proof it connects, but never starts the X handshake.
    #[test]
    fn without_a_lock_the_probe_connects_but_never_starts_the_handshake() {
        use std::{io::Read, time::Duration};
        let (tmp, listener) = x_server(7);
        listener.set_nonblocking(false).unwrap();
        let server = std::thread::spawn(move || {
            let (mut client, _) = listener.accept().unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            // A real handshake would send its setup request first.
            let mut received = [0u8; 64];
            client.read(&mut received).unwrap_or(0)
        });
        assert!(x11_answers(tmp.path(), ":7"));
        assert_eq!(server.join().unwrap(), 0, "the probe must send nothing");
    }

    #[test]
    fn leftovers_of_a_dead_server_do_not_answer() {
        // The socket file stays behind when its server goes away, and a copy of
        // the descriptor may still be open elsewhere in the process.
        let (tmp, _held_elsewhere) = dead_server(8);
        assert!(tmp.path().join(".X11-unix/X8").exists());
        assert!(!x11_answers(tmp.path(), ":8"));
        // So does a lock naming a process that is gone (above any real pid).
        std::fs::write(tmp.path().join(".X8-lock"), "4194999\n").unwrap();
        assert!(!x11_lock_is_live(&tmp.path().join(".X8-lock")));
        assert!(!x11_answers(tmp.path(), ":8"));
    }

    #[test]
    fn lock_files_are_read_leniently_and_never_trusted_blindly() {
        let tmp = tempfile::tempdir().unwrap();
        let lock = tmp.path().join("lock");
        let me = std::process::id();
        for (text, live) in [
            (format!("{me}\n"), true),
            (format!("{me:>10}\n"), true),
            ("0\n".to_string(), false),
            ("garbage".to_string(), false),
            (String::new(), false),
        ] {
            std::fs::write(&lock, &text).unwrap();
            assert_eq!(x11_lock_is_live(&lock), live, "{text:?}");
        }
        assert!(!x11_lock_is_live(&tmp.path().join("missing")));
    }
}
