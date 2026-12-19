//! Linux X11 backend. The capture connection never selects global events.
//! Each event subscriber has its own XI2 connection and lifetime.

mod capture;
mod events;
pub(crate) mod keyboard;

use std::{ffi::OsString, sync::Mutex};

use x11rb::{
    connection::Connection,
    protocol::{
        randr::ConnectionExt as _,
        xproto::{self, AtomEnum, ConnectionExt as _, KeyButMask, Window},
        xtest::ConnectionExt as _,
    },
    rust_connection::RustConnection,
};

use super::*;

pub(crate) use events::PILL_ATOM;
pub use events::XInputSources;

type XResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn backend(error: impl std::fmt::Display) -> DesktopError {
    DesktopError::Backend(error.to_string())
}

/// Acknowledged by the HUD thread after hiding (true) or restoring (false).
pub(crate) type HideHook = Arc<dyn Fn(bool) -> Result<(), String> + Send + Sync>;

#[derive(Clone, PartialEq, Eq)]
struct ScreenKey {
    display: OsString,
    screen: usize,
    root: Window,
}

impl ScreenKey {
    fn new(screen: usize, root: Window) -> Self {
        Self {
            display: std::env::var_os("DISPLAY").unwrap_or_default(),
            screen,
            root,
        }
    }

    // Never hold the registry lock across X requests or a callback to the HUD.
    fn huds(&self) -> HudSnapshot {
        let registry = HUD.lock().unwrap();
        HudSnapshot {
            latest_id: registry.latest_id,
            windows: registry
                .windows
                .iter()
                .filter(|w| w.screen.key == *self)
                .cloned()
                .collect(),
        }
    }
}

struct HudScreen {
    key: ScreenKey,
    stack: Mutex<HudStack>,
}

#[derive(Default)]
struct HudStack {
    hidden: Vec<u64>,
    order: Vec<(u64, Window)>,
}

impl HudStack {
    fn release(&mut self, id: u64) {
        self.hidden.retain(|&owner| owner != id);
        if self.hidden.is_empty() {
            self.order.clear();
        }
    }
}

#[derive(Clone)]
struct HudWindows {
    screen: Arc<HudScreen>,
    id: u64,
    epoch: u64,
    canvas: Window,
    pill: Window,
    panel: Option<Window>,
    visible: bool,
    composited: bool,
    hook: HideHook,
}

impl HudWindows {
    // Registration covers the entire lifetime of each XID, including the
    // intervals when the Quick Panel is closed or being mapped.
    fn surfaces(&self) -> impl Iterator<Item = Window> {
        [self.canvas, self.pill].into_iter().chain(self.panel)
    }
}

struct HudSnapshot {
    latest_id: u64,
    windows: Vec<HudWindows>,
}

impl HudSnapshot {
    fn owner(&self, window: Window) -> Option<u64> {
        self.windows
            .iter()
            .find(|h| h.visible && h.surfaces().any(|w| w == window))
            .map(|h| h.id)
    }

    fn same_registrations(&self, other: &Self) -> bool {
        // Also catch a registration created and dropped within a single frame.
        self.latest_id == other.latest_id
            && self
                .windows
                .iter()
                .map(|w| w.id)
                .eq(other.windows.iter().map(|w| w.id))
    }

    fn matches(&self, other: &Self) -> bool {
        self.same_registrations(other)
            && self
                .windows
                .iter()
                .zip(&other.windows)
                .all(|(a, b)| a.epoch == b.epoch)
    }
}

static HUD: Mutex<HudSnapshot> = Mutex::new(HudSnapshot {
    latest_id: 0,
    windows: Vec::new(),
});

/// Dropping an old surface must never unregister its replacement.
pub(crate) struct HudRegistration {
    id: u64,
    screen: Arc<HudScreen>,
}

impl HudRegistration {
    pub(crate) fn new(
        screen: usize,
        root: Window,
        canvas: Window,
        pill: Window,
        panel: Option<Window>,
        compositor: bool,
        hook: HideHook,
    ) -> Self {
        let key = ScreenKey::new(screen, root);
        let mut registry = HUD.lock().unwrap();
        registry.latest_id += 1;
        let id = registry.latest_id;
        let screen = registry
            .windows
            .iter()
            .find(|w| w.screen.key == key)
            .map(|w| w.screen.clone())
            .unwrap_or_else(|| {
                Arc::new(HudScreen {
                    key,
                    stack: Mutex::default(),
                })
            });
        registry.windows.push(HudWindows {
            screen: screen.clone(),
            id,
            epoch: 0,
            canvas,
            pill,
            panel,
            visible: false,
            composited: compositor,
            hook,
        });
        Self { id, screen }
    }

    // Work can hide one HUD before capture asks the other workers to hide.
    // Only the first physical unmap still has the complete server stack.
    pub(crate) fn before_unmap(&self, conn: &RustConnection) -> XResult<()> {
        let mut stack = self.screen.stack.lock().unwrap();
        if stack.hidden.is_empty() {
            let huds = self.screen.key.huds();
            stack.order = conn
                .query_tree(self.screen.key.root)?
                .reply()?
                .children
                .into_iter()
                .filter_map(|w| huds.owner(w).map(|id| (id, w)))
                .collect();
        }
        if !stack.hidden.contains(&self.id) {
            stack.hidden.push(self.id);
        }
        Ok(())
    }

    pub(crate) fn after_remap(&self, conn: &RustConnection) -> XResult<()> {
        let mut stack = self.screen.stack.lock().unwrap();
        if stack.hidden.is_empty() {
            return Ok(());
        }
        let huds = self.screen.key.huds();
        if !stack.hidden.contains(&self.id) {
            if !stack.order.iter().any(|(owner, _)| *owner == self.id) {
                // A newly mapped HUD belongs above the original snapshot.
                if let Some(hud) = huds.windows.iter().find(|h| h.id == self.id) {
                    stack.order.extend(hud.surfaces().map(|w| (self.id, w)));
                }
            }
        } else if stack.hidden.as_slice() == [self.id] {
            for &(id, window) in &stack.order {
                // A retired worker's XIDs may already belong to a replacement.
                if huds.owner(window) == Some(id) {
                    conn.configure_window(
                        window,
                        &xproto::ConfigureWindowAux::new().stack_mode(xproto::StackMode::ABOVE),
                    )?
                    .check()?;
                }
            }
        }
        stack.release(self.id);
        Ok(())
    }

    fn update(&self, apply: impl FnOnce(&mut HudWindows)) {
        if let Some(hud) = HUD
            .lock()
            .unwrap()
            .windows
            .iter_mut()
            .find(|h| h.id == self.id)
        {
            apply(hud);
            hud.epoch += 1;
        }
    }

    pub(crate) fn visible(&self, visible: bool) {
        self.update(|h| h.visible = visible);
    }

    pub(crate) fn changed(&self) {
        self.update(|_| {});
    }

    pub(crate) fn compositor(&self, present: bool) {
        // Losing the compositor after a guarded Hide must force a real hide.
        self.update(|h| h.composited |= present);
    }
}

impl Drop for HudRegistration {
    fn drop(&mut self) {
        self.screen.stack.lock().unwrap().release(self.id);
        HUD.lock().unwrap().windows.retain(|w| w.id != self.id);
    }
}

#[derive(Clone)]
pub struct X11Desktop {
    core: Arc<DesktopCore>,
    conn: Arc<RustConnection>,
    root: Window,
    screen: usize,
    capture: Arc<Mutex<capture::Capture>>,
    capabilities: Capabilities,
}

impl X11Desktop {
    pub fn new() -> Result<Self, DesktopError> {
        let (conn, screen) =
            x11rb::connect(None).map_err(|e| DesktopError::Unavailable(e.to_string()))?;
        let conn = Arc::new(conn);
        let root = conn.setup().roots[screen].root;
        let capture = capture::Capture::new(&conn, screen).map_err(backend)?;
        let monitoring = events::XInputSources::query(&conn).is_ok();
        let capabilities = Capabilities {
            capture: true,
            capture_exclusion: true, // redirected sources or a synchronized hide
            input_injection: conn
                .xtest_get_version(2, 2)
                .is_ok_and(|v| v.reply().is_ok()),
            physical_input_monitoring: monitoring,
            keyboard_confirmation: false,
            intervention: monitoring.then_some(crate::desktop::InterventionCapability {
                source: crate::desktop::InterventionSource::XInput2,
                relinquishment_bound: std::time::Duration::from_millis(100),
            }),
        };
        Ok(Self {
            core: Arc::default(),
            conn,
            root,
            screen,
            capture: Arc::new(Mutex::new(capture)),
            capabilities,
        })
    }

    /// Reports the effective transport, including fallback after an SHM failure.
    pub fn uses_shm(&self) -> bool {
        self.capture.lock().unwrap().uses_shm()
    }

    /// Hide any visible X11 HUD windows registered on this screen while an
    /// external capture runs (e.g. Wayland capture in the hybrid backend), and
    /// restore them in reverse order even on error or panic.
    #[cfg(feature = "wayland")]
    pub(super) fn with_hidden_huds<T>(
        &self,
        mut capture: impl FnMut() -> Result<T, DesktopError>,
    ) -> Result<T, DesktopError> {
        struct RestoreGuard {
            hooks: Vec<HideHook>,
        }
        impl Drop for RestoreGuard {
            fn drop(&mut self) {
                for hook in self.hooks.drain(..).rev() {
                    let _ = hook(false);
                }
            }
        }

        let key = ScreenKey::new(self.screen, self.root);
        for _ in 0..3 {
            let huds = key.huds();
            let mut guard = RestoreGuard { hooks: Vec::new() };
            let attempt = (|| -> Result<Option<T>, DesktopError> {
                for hud in huds.windows.iter().filter(|h| h.visible) {
                    guard.hooks.push(hud.hook.clone());
                    (hud.hook)(true).map_err(backend)?;
                }
                let hidden = key.huds();
                if hidden.windows.iter().any(|h| h.visible) {
                    return Ok(None);
                }
                let frame = capture()?;
                Ok(hidden.matches(&key.huds()).then_some(frame))
            })();
            let mut restore_err = None;
            for hook in guard.hooks.drain(..).rev() {
                if let Err(error) = hook(false)
                    && restore_err.is_none()
                {
                    restore_err = Some(backend(error));
                }
            }
            match (attempt, restore_err) {
                (Ok(Some(frame)), None) => return Ok(frame),
                (Ok(Some(_)), Some(err)) => return Err(err),
                (Ok(None), None) => continue,
                (Ok(None), Some(err)) => return Err(err),
                (Err(err), _) => return Err(err),
            }
        }
        Err(backend("HUD kept changing during capture"))
    }

    fn displays(&self) -> XResult<Vec<MonitorInfo>> {
        let conn = &*self.conn;
        let mut monitors = Vec::new();
        if let Ok(cookie) = conn.randr_get_monitors(self.root, true)
            && let Ok(reply) = cookie.reply()
        {
            for m in reply.monitors {
                let name = conn.get_atom_name(m.name)?.reply()?.name;
                monitors.push(MonitorInfo {
                    id: String::from_utf8_lossy(&name).into_owned(),
                    bounds: Rect {
                        x: m.x.into(),
                        y: m.y.into(),
                        width: m.width.into(),
                        height: m.height.into(),
                    },
                    scale_factor: scale(
                        m.width,
                        m.width_in_millimeters,
                        m.height,
                        m.height_in_millimeters,
                    ),
                    primary: m.primary,
                    work_area: None,
                });
            }
        }
        if monitors.is_empty() {
            let geom = conn.get_geometry(self.root)?.reply()?;
            let s = &conn.setup().roots[self.screen];
            monitors.push(MonitorInfo {
                id: self.root.to_string(),
                bounds: Rect {
                    x: 0,
                    y: 0,
                    width: geom.width.into(),
                    height: geom.height.into(),
                },
                scale_factor: scale(
                    geom.width,
                    s.width_in_millimeters.into(),
                    geom.height,
                    s.height_in_millimeters.into(),
                ),
                primary: true,
                work_area: None,
            });
        }
        if !monitors.iter().any(|m| m.primary) {
            monitors[0].primary = true;
        }
        Ok(monitors)
    }

    fn focused(&self) -> XResult<Option<WindowInfo>> {
        let conn = &*self.conn;
        let atom =
            |name: &[u8]| -> XResult<u32> { Ok(conn.intern_atom(true, name)?.reply()?.atom) };
        let property = |id, name: u32| -> XResult<Vec<u8>> {
            if name == x11rb::NONE {
                return Ok(Vec::new());
            }
            Ok(conn
                .get_property(false, id, name, AtomEnum::ANY, 0, 4096)?
                .reply()?
                .value)
        };
        let mut id = conn.get_input_focus()?.reply()?.focus;
        if id <= 1 || id == self.root {
            let value = property(self.root, atom(b"_NET_ACTIVE_WINDOW")?)?;
            let Ok(bytes) = value.try_into() else {
                return Ok(None);
            };
            id = u32::from_ne_bytes(bytes);
        }
        let net_name = atom(b"_NET_WM_NAME")?;
        while id > 1 && id != self.root {
            // Child widgets often own keyboard focus. Walk up to their client.
            let mut title = property(id, net_name)?;
            if title.is_empty() {
                title = property(id, AtomEnum::WM_NAME.into())?;
            }
            let class = property(id, AtomEnum::WM_CLASS.into())?;
            if title.is_empty() && class.is_empty() {
                let parent = conn.query_tree(id)?.reply()?.parent;
                if parent > 1 && parent != self.root {
                    id = parent;
                    continue;
                }
            }
            let geom = conn.get_geometry(id)?.reply()?;
            let pos = conn.translate_coordinates(id, self.root, 0, 0)?.reply()?;
            return Ok(Some(WindowInfo {
                editable: None, // WM_CLASS identifies the client, not its focused widget.
                id: id.to_string(),
                title: String::from_utf8_lossy(&title)
                    .trim_end_matches('\0')
                    .into(),
                app: class
                    .rsplit(|&c| c == 0)
                    .find(|part| !part.is_empty())
                    .map(|v| String::from_utf8_lossy(v).into_owned()),
                bounds: Some(Rect {
                    x: pos.dst_x.into(),
                    y: pos.dst_y.into(),
                    width: geom.width.into(),
                    height: geom.height.into(),
                }),
            }));
        }
        Ok(None)
    }

    fn send_button(&self, detail: u8, pressed: bool) -> Result<(), DesktopError> {
        let event = if pressed {
            xproto::BUTTON_PRESS_EVENT
        } else {
            xproto::BUTTON_RELEASE_EVENT
        };
        self.conn
            .xtest_fake_input(event, detail, 0, self.root, 0, 0, 0)
            .map_err(backend)?
            .check()
            .map_err(backend)
    }
}

fn scale(w: u16, mm_w: u32, h: u16, mm_h: u32) -> f64 {
    match (mm_w, mm_h) {
        (0, 0) => 1.0,
        (0, _) => f64::from(h) * 25.4 / (f64::from(mm_h) * 96.0),
        (_, _) => f64::from(w) * 25.4 / (f64::from(mm_w) * 96.0),
    }
}

impl Driver for X11Desktop {
    fn core(&self) -> &DesktopCore {
        &self.core
    }
    fn monitors(&self) -> Result<Vec<MonitorInfo>, DesktopError> {
        self.displays().map_err(backend)
    }
    fn capture(&self, bounds: Rect) -> Result<RgbaImage, DesktopError> {
        self.capture
            .lock()
            .unwrap()
            .grab(&self.conn, bounds)
            .map_err(backend)
    }
    fn active_window(&self) -> Result<Option<WindowInfo>, DesktopError> {
        // A focused client can disappear between GetInputFocus and GetProperty.
        self.focused().or_else(|e| {
            if matches!(e.downcast_ref::<x11rb::errors::ReplyError>(),
                Some(x11rb::errors::ReplyError::X11Error(x)) if x.error_kind == x11rb::protocol::ErrorKind::Window)
            { Ok(None) } else { Err(backend(e)) }
        })
    }
    fn pointer(&self) -> Result<Option<(i32, i32, bool, bool)>, DesktopError> {
        let p = self
            .conn
            .query_pointer(self.root)
            .map_err(backend)?
            .reply()
            .map_err(backend)?;
        Ok(p.same_screen.then_some((
            p.root_x.into(),
            p.root_y.into(),
            p.mask.contains(KeyButMask::BUTTON1),
            p.mask.contains(KeyButMask::BUTTON3),
        )))
    }
    fn move_to(&self, x: i32, y: i32) -> Result<(), DesktopError> {
        let pixel =
            |v| i16::try_from(v).map_err(|_| DesktopError::InvalidInput(format!("XTest {v}")));
        self.conn
            .xtest_fake_input(
                xproto::MOTION_NOTIFY_EVENT,
                0,
                0,
                self.root,
                pixel(x)?,
                pixel(y)?,
                0,
            )
            .map_err(backend)?
            .check()
            .map_err(backend)
    }
    fn button(&self, button: MouseButton, pressed: bool) -> Result<(), DesktopError> {
        self.send_button(
            match button {
                MouseButton::Left => 1,
                MouseButton::Middle => 2,
                MouseButton::Right => 3,
            },
            pressed,
        )
    }
    fn wheel(&self, delta: i32) -> Result<(), DesktopError> {
        let button = if delta > 0 { 4 } else { 5 };
        self.send_button(button, true)?;
        self.send_button(button, false)
    }
    fn key(&self, key: &str, pressed: bool) -> Result<(), DesktopError> {
        keyboard::key(&self.conn, key, pressed)
    }
    async fn type_text(&self, text: &str) -> Result<(), DesktopError> {
        keyboard::type_text(&self.conn, self.root, text)
            .await
            .map_err(backend)
    }
    fn input_events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        events::subscribe()
    }
    fn caps(&self) -> Capabilities {
        self.capabilities
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overlay::{Overlay, OverlayShape, PillState, Scene, X11Overlay};
    use x11rb::{
        protocol::{
            Event,
            composite::{ConnectionExt as _, Redirect},
            shape::{ConnectionExt as _, SK, SO},
            xproto::{
                ChangeWindowAttributesAux, ClipOrdering, ColormapAlloc, ConfigureWindowAux,
                CreateGCAux, CreateWindowAux, EventMask, MapState, PropMode, Rectangle,
                WindowClass,
            },
        },
        wrapper::ConnectionExt as _,
    };

    #[test]
    fn registration_follows_its_screen_and_epoch() {
        let key = ScreenKey::new(17, 42);
        let register =
            |canvas| HudRegistration::new(17, 42, canvas, 4, None, false, Arc::new(|_| Ok(())));
        let old = register(1);
        old.visible(true);
        let active = register(2);
        let both = key.huds();
        assert_eq!(both.windows.len(), 2);
        assert!(both.windows[0].visible && !both.windows[1].visible);
        drop(old);
        let before = key.huds();
        assert!(!both.same_registrations(&before));
        assert_eq!(before.windows[0].canvas, 2);
        assert!(ScreenKey::new(18, 42).huds().windows.is_empty());
        active.visible(true);
        active.compositor(true);
        active.compositor(false);
        let current = key.huds();
        assert!(current.windows[0].visible && current.windows[0].composited);
        assert!(before.same_registrations(&current));
        assert!(!before.matches(&current));
        // A short-lived replacement may map and close within one readback.
        drop(register(3));
        assert!(!current.same_registrations(&key.huds()));
        drop(active);
        assert!(key.huds().windows.is_empty());
    }

    const CHILD: &str = "DESKDIVE_XVFB_COMPOSITE_CHILD";

    // Never claim a compositor selection or redirect windows on the user's display.
    fn run_xvfb(test: &str, mode: &str, options: &str) -> XResult<()> {
        let status = std::process::Command::new("xvfb-run")
            .args([
                "-a",
                "-n",
                "152",
                "-s",
                &format!("-screen 0 640x240x24 {options}"),
            ])
            .arg(std::env::current_exe()?)
            .args([
                "--exact",
                &format!("desktop::x11::tests::{test}"),
                "--nocapture",
            ])
            .env(CHILD, mode)
            .status();
        if matches!(&status, Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
            eprintln!("Skipping X11 capture test because xvfb-run is unavailable.");
            return Ok(());
        }
        assert!(status?.success(), "X11 capture with {mode}");
        Ok(())
    }

    #[tokio::test]
    async fn isolated_xvfb_composite_capture() -> XResult<()> {
        if let Ok(mode) = std::env::var(CHILD) {
            return composited_session(mode == "shm").await;
        }
        let test = "isolated_xvfb_composite_capture";
        run_xvfb(test, "shm", "+extension MIT-SHM")?;
        run_xvfb(test, "get-image", "-extension MIT-SHM")
    }

    const BOUNDS: Rect = Rect {
        x: 0,
        y: 0,
        width: 640,
        height: 240,
    };
    const BLUE: [u8; 4] = [0, 0, 255, 255];
    const RED: [u8; 4] = [255, 0, 0, 255];
    const GREEN: [u8; 4] = [0, 255, 0, 255];

    #[test]
    fn gnome_blank_capture_distinguishes_portal_capture_from_visible_desktop_control() {
        let frame = RgbaImage::new(1, 1);
        let hint = X11Desktop::blank_capture_diagnostic(&frame, true).unwrap();
        assert!(hint.contains("capture only") && hint.contains("zwlr_layer_shell_v1"));
        assert!(hint.contains("terminal") && hint.contains("--session x11"));
    }

    #[tokio::test]
    async fn isolated_xvfb_plain_capture() -> XResult<()> {
        if std::env::var_os(CHILD).is_none() {
            return run_xvfb("isolated_xvfb_plain_capture", "plain", "");
        }
        let (c, _) = x11rb::connect(None)?;
        let desktop = X11Desktop::new()?;
        let clean = desktop.capture(BOUNDS)?;
        let lower = X11Overlay::new()?;
        let first = watch_hud(&c, &desktop, &lower).await?;
        verify_failed_hide(&c, &desktop, &first)?;
        let upper = X11Overlay::new()?;
        let huds = [first, watch_hud(&c, &desktop, &upper).await?];
        let before = hud_stack(&c, desktop.root, &huds)?;
        assert_eq!(before.last().copied(), huds[1].panel);

        lower.hide_for_capture().await?;
        for (hud, state) in huds.iter().zip([MapState::UNMAPPED, MapState::VIEWABLE]) {
            for window in hud.surfaces() {
                assert_eq!(c.get_window_attributes(window)?.reply()?.map_state, state);
            }
        }
        let observation = desktop.observe(CaptureRequest::default()).await?;
        lower.restore_after_capture().await?;
        assert_eq!(*observation.frame, clean);
        check_windows(&c, &huds, true)?;
        let after = hud_stack(&c, desktop.root, &huds)?;
        assert_eq!(after.last().copied(), huds[1].panel);
        assert_eq!(after, before);

        // A new HUD first shown during the hide belongs above both existing HUDs.
        lower.hide_for_capture().await?;
        let newest = X11Overlay::new()?;
        let third = watch_hud(&c, &desktop, &newest).await?;
        lower.restore_after_capture().await?;
        let mut expected = before;
        expected.extend([third.canvas, third.pill, third.panel.unwrap()]);
        let [first, second] = huds;
        assert_eq!(
            hud_stack(&c, desktop.root, &[first, second, third])?,
            expected
        );
        Ok(())
    }

    fn verify_failed_hide(
        c: &RustConnection,
        desktop: &X11Desktop,
        first: &HudWindows,
    ) -> XResult<()> {
        let (other, screen) = x11rb::connect(None)?;
        let root = desktop.root;
        let canvas = shaped_popup(&other, root)?;
        let pill = shaped_popup(&other, root)?;
        let panel = shaped_popup(&other, root)?;
        // The second owner fails while disarming input, before it can join
        // the shared unmap stack. Recovery restores input and raises its HUD.
        let transition = move |hide| -> XResult<()> {
            if hide {
                for window in [panel, x11rb::NONE] {
                    other
                        .shape_rectangles(
                            SO::SET,
                            SK::INPUT,
                            ClipOrdering::UNSORTED,
                            window,
                            0,
                            0,
                            &[],
                        )?
                        .check()?;
                }
            } else {
                other
                    .shape_mask(SO::SET, SK::INPUT, panel, 0, 0, x11rb::NONE)?
                    .check()?;
                other
                    .configure_window(
                        panel,
                        &ConfigureWindowAux::new().stack_mode(xproto::StackMode::ABOVE),
                    )?
                    .check()?;
            }
            Ok(())
        };
        let hook = Arc::new(move |hide| transition(hide).map_err(|e| e.to_string()));
        let second = HudRegistration::new(screen, root, canvas, pill, Some(panel), false, hook);
        second.visible(true);
        c.configure_window(
            first.pill,
            &ConfigureWindowAux::new().stack_mode(xproto::StackMode::ABOVE),
        )?
        .check()?;
        let before = c.query_tree(root)?.reply()?.children;
        assert!(desktop.capture(BOUNDS).is_err());
        // Preserve snapshot stack order when an existing owner failed before before_unmap.
        let lower_reg = HudRegistration {
            id: first.id,
            screen: HUD.lock().unwrap().windows[0].screen.clone(),
        };
        let second_clone = HudRegistration {
            id: second.id,
            screen: HUD.lock().unwrap().windows[1].screen.clone(),
        };
        lower_reg.before_unmap(c)?;
        second_clone.after_remap(c)?;
        lower_reg.after_remap(c)?;
        std::mem::forget((lower_reg, second_clone));
        check_windows(c, std::slice::from_ref(first), true)?;
        assert!(
            !c.shape_get_rectangles(panel, SK::INPUT)?
                .reply()?
                .rectangles
                .is_empty()
        );
        assert_eq!(c.query_tree(root)?.reply()?.children, before);
        Ok(())
    }

    async fn composited_session(shm: bool) -> XResult<()> {
        let (c, screen) = x11rb::connect(None)?;
        let root = c.setup().roots[screen].root;
        let (app, cm) = redirected_app(&c, root)?;
        let desktop = X11Desktop::new()?;
        assert_eq!(desktop.uses_shm(), shm);
        let overlay = X11Overlay::new()?;
        let first = watch_hud(&c, &desktop, &overlay).await?;
        overlay.hide_for_capture().await?;
        // A new worker registers its hidden surfaces before its first scene.
        // The previous HUD remains mapped throughout this handover.
        let next = X11Overlay::new()?;
        verify_direct(&c, &desktop, app)?;
        check_windows(&c, std::slice::from_ref(&first), false)?;
        let huds = [first, watch_hud(&c, &desktop, &next).await?];
        assert!(desktop.capture(BOUNDS)?.pixels().all(|p| p.0 == RED));
        verify_mixed(&c, &desktop)?;
        check_windows(&c, &huds, false)?;
        verify_fallback(&c, &desktop, &huds, app, cm)?;
        overlay.restore_after_capture().await?;
        Ok(())
    }

    fn redirected_app(c: &RustConnection, root: Window) -> XResult<(Window, xproto::Atom)> {
        let cm = c.intern_atom(false, b"_NET_WM_CM_S0")?.reply()?.atom;
        c.composite_query_version(0, 4)?.reply()?;
        c.composite_redirect_subwindows(root, Redirect::AUTOMATIC)?
            .check()?;
        let app = c.generate_id()?;
        c.create_window(
            0,
            app,
            root,
            0,
            0,
            640,
            240,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new().background_pixel(0x0000ff),
        )?
        .check()?;
        c.map_window(app)?.check()?;
        c.set_selection_owner(app, cm, x11rb::CURRENT_TIME)?
            .check()?;
        Ok((app, cm))
    }

    async fn watch_hud(
        c: &RustConnection,
        desktop: &X11Desktop,
        overlay: &X11Overlay,
    ) -> XResult<HudWindows> {
        let key = ScreenKey::new(desktop.screen, desktop.root);
        let hud = key.huds().windows.pop().unwrap();
        assert!(!hud.visible);
        let scene = Scene {
            revision: 1,
            bounds: BOUNDS,
            shapes: vec![OverlayShape::Box {
                bounds: Rect {
                    x: 40,
                    y: 50,
                    width: 120,
                    height: 85,
                },
            }],
            pill: PillState::Ready,
        };
        let panel = hud
            .panel
            .expect("the Quick Panel must be registered before mapping");
        for window in [hud.canvas, hud.pill, panel] {
            c.change_window_attributes(
                window,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
            )?
            .check()?;
        }
        overlay
            .present_hud(scene.clone(), Default::default())
            .await?;
        assert_eq!(
            c.get_window_attributes(panel)?.reply()?.map_state,
            MapState::UNMAPPED
        );
        let closed = hud
            .composited
            .then(|| desktop.capture(BOUNDS))
            .transpose()?;
        overlay.toggle_quick_panel();
        overlay.present_hud(scene, Default::default()).await?;
        assert_eq!(
            c.get_window_attributes(panel)?.reply()?.map_state,
            MapState::VIEWABLE
        );
        if let Some(closed) = closed {
            assert!(
                desktop.capture(BOUNDS)? == closed,
                "Quick Panel leaked into capture"
            );
        }
        Ok(hud)
    }

    fn hud_stack(c: &RustConnection, root: Window, huds: &[HudWindows]) -> XResult<Vec<Window>> {
        Ok(c.query_tree(root)?
            .reply()?
            .children
            .into_iter()
            .filter(|w| huds.iter().any(|h| h.surfaces().any(|id| id == *w)))
            .collect())
    }

    fn check_windows(c: &RustConnection, huds: &[HudWindows], hidden: bool) -> XResult<()> {
        let mut expected = Vec::new();
        for window in huds.iter().flat_map(HudWindows::surfaces) {
            assert_eq!(
                c.get_window_attributes(window)?.reply()?.map_state,
                MapState::VIEWABLE
            );
            if hidden {
                expected.push(window);
            }
        }
        let mut seen = Vec::new();
        while let Some(event) = c.poll_for_event()? {
            if let Event::UnmapNotify(e) = event {
                seen.push(e.window);
            }
        }
        expected.sort_unstable();
        seen.sort_unstable();
        assert_eq!(seen, expected, "HUD unmaps");
        Ok(())
    }

    fn verify_direct(c: &RustConnection, desktop: &X11Desktop, app: Window) -> XResult<()> {
        // The HUD is mapped and visibly changes the unfiltered root.
        let raw = x11rb::image::Image::get(c, desktop.root, 0, 0, 640, 240)?.0;
        assert!((18..74).any(|y| (80..560).any(|x| raw.get_pixel(x, y) & 0xffffff != 0xff)));
        let image = desktop.capture(BOUNDS)?;
        assert!(image.pixels().all(|p| p.0 == BLUE));
        c.change_window_attributes(
            app,
            &ChangeWindowAttributesAux::new().background_pixel(0xff0000),
        )?
        .check()?;
        c.clear_area(false, app, 0, 0, 0, 0)?.check()?;
        assert!(desktop.capture(BOUNDS)?.pixels().all(|p| p.0 == RED));
        Ok(())
    }

    fn shaped_popup(c: &RustConnection, root: Window) -> XResult<Window> {
        let popup = c.generate_id()?;
        c.create_window(
            0,
            popup,
            root,
            40,
            20,
            100,
            80,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new()
                .background_pixel(0x00ff00)
                .override_redirect(1),
        )?
        .check()?;
        c.shape_rectangles(
            SO::SET,
            SK::BOUNDING,
            ClipOrdering::UNSORTED,
            popup,
            0,
            0,
            &[Rectangle {
                x: 7,
                y: 8,
                width: 31,
                height: 12,
            }],
        )?
        .check()?;
        c.map_window(popup)?.check()?;
        Ok(popup)
    }

    fn translucent_window(c: &RustConnection, s: &xproto::Screen) -> XResult<Window> {
        let root = s.root;
        let alpha = c.generate_id()?;
        let visual = s
            .allowed_depths
            .iter()
            .find(|d| d.depth == 32)
            .unwrap()
            .visuals[0]
            .visual_id;
        let map = c.generate_id()?;
        c.create_colormap(ColormapAlloc::NONE, map, root, visual)?
            .check()?;
        c.create_window(
            32,
            alpha,
            root,
            120,
            20,
            60,
            30,
            0,
            WindowClass::INPUT_OUTPUT,
            visual,
            &CreateWindowAux::new()
                .background_pixel(0x80000080)
                .border_pixel(0)
                .colormap(map),
        )?
        .check()?;
        c.map_window(alpha)?.check()?;
        Ok(alpha)
    }

    fn verify_mixed(c: &RustConnection, desktop: &X11Desktop) -> XResult<()> {
        // A shaped popup and an alpha source force clipped server-side composition.
        let popup = shaped_popup(c, desktop.root)?;
        let alpha = translucent_window(c, &c.setup().roots[desktop.screen])?;
        let crop = Rect {
            x: 50,
            y: 25,
            width: 128,
            height: 50,
        };
        for _ in 0..2 {
            for (x, y, p) in desktop.capture(crop)?.enumerate_pixels() {
                let expected = if x < 28 && (3..15).contains(&y) {
                    GREEN
                } else if x >= 70 && y < 25 {
                    [127, 0, 128, 255]
                } else {
                    RED
                };
                assert_eq!(p.0, expected, "at {x},{y}");
            }
        }
        c.destroy_window(alpha)?.check()?;
        c.destroy_window(popup)?.check()?;
        Ok(())
    }

    fn green_tile(c: &RustConnection, s: &xproto::Screen) -> XResult<xproto::Pixmap> {
        let root = s.root;
        let tile = c.generate_id()?;
        c.create_pixmap(s.root_depth, tile, root, 640, 240)?
            .check()?;
        let gc = c.generate_id()?;
        c.create_gc(gc, tile, &CreateGCAux::new().foreground(0x00ff00))?
            .check()?;
        c.poly_fill_rectangle(
            tile,
            gc,
            &[Rectangle {
                x: 0,
                y: 0,
                width: 640,
                height: 240,
            }],
        )?
        .check()?;
        Ok(tile)
    }

    fn verify_fallback(
        c: &RustConnection,
        desktop: &X11Desktop,
        huds: &[HudWindows],
        app: Window,
        cm: xproto::Atom,
    ) -> XResult<()> {
        let root = desktop.root;
        // Resizing leaves an unproven gap. The real worker must hide, capture
        // a clean root, and remap every HUD window for this single frame.
        c.change_window_attributes(
            root,
            &ChangeWindowAttributesAux::new().background_pixel(0x0000ff),
        )?
        .check()?;
        c.configure_window(app, &ConfigureWindowAux::new().width(300))?
            .check()?;
        for hud in huds {
            (hud.hook)(true)?;
        }
        let clean_root = desktop.capture(BOUNDS)?;
        for hud in huds {
            (hud.hook)(false)?;
        }
        for (x, y, p) in clean_root.enumerate_pixels() {
            assert_eq!(p.0, if x < 300 { RED } else { BLUE }, "at {x},{y}");
        }
        check_windows(c, huds, true)?;
        let split = || -> XResult<()> {
            let before = hud_stack(c, root, huds)?;
            assert_eq!(before.len(), 3 * huds.len());
            assert_eq!(desktop.capture(BOUNDS)?, clean_root);
            let after = hud_stack(c, root, huds)?;
            assert_eq!(
                before.last(),
                after.last(),
                "fallback changed topmost HUD window"
            );
            assert_eq!(before, after);
            check_windows(c, huds, true)
        };
        split()?;
        // The earlier worker can have the topmost Pill, with interleaved
        // Canvases. Restoration must follow server order, not creation order.
        c.configure_window(
            huds[0].pill,
            &ConfigureWindowAux::new().stack_mode(xproto::StackMode::ABOVE),
        )?
        .check()?;
        split()?;

        // An advertised pixmap can be unrelated to what is actually visible.
        let wallpaper = c.intern_atom(false, b"_XROOTPMAP_ID")?.reply()?.atom;
        let advertise = |id| -> XResult<()> {
            c.change_property32(PropMode::REPLACE, root, wallpaper, AtomEnum::PIXMAP, &[id])?
                .check()?;
            Ok(())
        };
        advertise(root)?;
        split()?;

        let tile = green_tile(c, &c.setup().roots[desktop.screen])?;
        advertise(tile)?;
        split()?;

        c.set_selection_owner(x11rb::NONE, cm, x11rb::CURRENT_TIME)?
            .check()?;
        split()?;
        assert!(desktop.capture(Rect { x: -1, ..BOUNDS }).is_err());
        check_windows(c, huds, true)?;

        // Full coverage alone is insufficient when the manager has stopped
        // redirecting fullscreen clients. A bare desktop needs the same path.
        c.set_selection_owner(app, cm, x11rb::CURRENT_TIME)?
            .check()?;
        c.configure_window(app, &ConfigureWindowAux::new().width(640))?
            .check()?;
        c.composite_unredirect_subwindows(root, Redirect::AUTOMATIC)?
            .check()?;
        assert!(desktop.capture(BOUNDS)?.pixels().all(|p| p.0 == RED));
        check_windows(c, huds, true)?;
        c.unmap_window(app)?.check()?;
        assert!(desktop.capture(BOUNDS)?.pixels().all(|p| p.0 == BLUE));
        check_windows(c, huds, true)?;
        Ok(())
    }
}
