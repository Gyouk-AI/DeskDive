//! Hybrid Linux backend: native Wayland screen capture paired with XWayland
//! (X11) pointer/keyboard injection.
//!
//! On Wayland compositors such as KDE Plasma, XWayland `MIT-SHM` root capture
//! masks native Wayland windows as black, whereas Wayland capture (KWin
//! `ScreenShot2`, `grim`, or the ScreenCast portal) sees the real desktop.
//!
//! Safety boundaries are reported fail-closed:
//! - XWayland XI2 does not reliably receive physical events while a native
//!   Wayland window has focus, so `physical_input_monitoring` is `false` and
//!   `intervention` is `None`.
//! - `active_window()` returns `Ok(None)` so stale XWayland focus never
//!   misleads focus revalidation or `focus_window`.
//! - `capture_exclusion` is `false` because X11 unmap+sync does not guarantee
//!   the Wayland compositor has presented the unmapped frame before capture.
//! - Coordinate spaces are kept distinct: `move_to()` projects Wayland capture
//!   pixels onto `xdg-output` logical coordinates (falling back to X11 RANDR),
//!   while `pointer()` projects X11 `QueryPointer` root coordinates from X11
//!   RANDR back onto Wayland capture coordinates.

use std::sync::Mutex;

use super::wayland::WaylandDesktop;
use super::x11::X11Desktop;
use super::*;

#[derive(Clone)]
pub struct HybridDesktop {
    core: Arc<DesktopCore>,
    wayland: WaylandDesktop,
    x11: X11Desktop,
    layout: Arc<Mutex<MonitorLayout>>,
}

#[derive(Default)]
struct MonitorLayout {
    /// Wayland capture physical pixel layout.
    wayland: Vec<MonitorInfo>,
    /// Target coordinate space for XWayland `XTEST` pointer injection:
    /// compositor `xdg-output` logical rects when available, otherwise X11 RANDR.
    input: Vec<MonitorInfo>,
    /// X11 RANDR root coordinate space returned by `QueryPointer`.
    x11: Vec<MonitorInfo>,
}

pub fn connect() -> Result<Arc<dyn DesktopBackend>, DesktopError> {
    Ok(Arc::new(HybridDesktop::new()?))
}

impl HybridDesktop {
    pub fn new() -> Result<Self, DesktopError> {
        let wayland = WaylandDesktop::new()?;
        let x11 = X11Desktop::new()?;
        let layout = build_layout(&wayland, &x11)?;
        Ok(Self {
            core: Arc::default(),
            wayland,
            x11,
            layout: Arc::new(Mutex::new(layout)),
        })
    }

    fn refresh_layout(&self) -> Result<(), DesktopError> {
        let next = build_layout(&self.wayland, &self.x11)?;
        *self.layout.lock().unwrap() = next;
        Ok(())
    }

    fn wayland_to_input(&self, x: i32, y: i32) -> Result<(i32, i32), DesktopError> {
        let layout = self.layout.lock().unwrap();
        map_point(x, y, &layout.wayland, &layout.input).ok_or_else(|| {
            DesktopError::InvalidInput(format!("cannot map Wayland point ({x}, {y}) to XWayland"))
        })
    }

    fn x11_to_wayland(&self, x: i32, y: i32) -> Option<(i32, i32)> {
        let layout = self.layout.lock().unwrap();
        map_point(x, y, &layout.x11, &layout.wayland)
    }
}

fn build_layout(wayland: &WaylandDesktop, x11: &X11Desktop) -> Result<MonitorLayout, DesktopError> {
    let wayland_monitors = wayland.monitors()?;
    let x11_monitors = x11.monitors()?;
    let input_monitors = match wayland.logical_monitors() {
        Some(logical) if !logical.is_empty() => logical,
        _ => x11_monitors.clone(),
    };
    Ok(MonitorLayout {
        wayland: wayland_monitors,
        input: input_monitors,
        x11: x11_monitors,
    })
}

/// Map a physical pixel coordinate from one monitor layout to another by
/// normalizing within the source monitor and projecting onto the matching
/// destination monitor (matched by connector `id`, or 1-to-1 single-display
/// fallback; unmatched multi-monitor connectors fail closed with `None`).
fn map_point(x: i32, y: i32, from: &[MonitorInfo], to: &[MonitorInfo]) -> Option<(i32, i32)> {
    let src = containing_or_nearest_monitor(from, x, y)?;
    let dst = matching_monitor(src, from, to)?;
    let cx = clamp_axis(x, src.bounds.x, src.bounds.width)?;
    let cy = clamp_axis(y, src.bounds.y, src.bounds.height)?;
    let norm = NormPoint::from_pixel(src.bounds, cx, cy).ok()?;
    norm.to_pixel(dst.bounds).ok()
}

fn clamp_axis(value: i32, start: i32, size: u32) -> Option<i32> {
    if size == 0 {
        return None;
    }
    let end = start.checked_add_unsigned(size - 1)?;
    Some(value.clamp(start, end))
}

fn containing_or_nearest_monitor(monitors: &[MonitorInfo], x: i32, y: i32) -> Option<&MonitorInfo> {
    if let Some(m) = monitors.iter().find(|m| m.bounds.contains(x, y)) {
        return Some(m);
    }
    monitors.iter().min_by_key(|m| {
        let Some(cx) = clamp_axis(x, m.bounds.x, m.bounds.width) else {
            return u128::MAX;
        };
        let Some(cy) = clamp_axis(y, m.bounds.y, m.bounds.height) else {
            return u128::MAX;
        };
        let dx = i128::from(x) - i128::from(cx);
        let dy = i128::from(y) - i128::from(cy);
        (dx * dx + dy * dy) as u128
    })
}

fn matching_monitor<'a>(
    src: &MonitorInfo,
    from: &[MonitorInfo],
    to: &'a [MonitorInfo],
) -> Option<&'a MonitorInfo> {
    if let Some(exact) = to.iter().find(|m| m.id == src.id) {
        return Some(exact);
    }
    // Single-output Wayland capture (e.g. grim/Spectacle/portal) uses a generic
    // id such as "wayland". Only pair implicitly when both layouts have one display;
    // multi-monitor mismatches fail closed rather than routing to the wrong display.
    if from.len() == 1 && to.len() == 1 {
        return to.first();
    }
    None
}

impl Driver for HybridDesktop {
    fn core(&self) -> &DesktopCore {
        &self.core
    }

    fn capture_backend(&self) -> Option<&'static str> {
        Driver::capture_backend(&self.wayland)
    }

    fn monitors(&self) -> Result<Vec<MonitorInfo>, DesktopError> {
        // Return the cached layout without blocking the control owner loop.
        // Layout is refreshed off-loop during `capture()`.
        Ok(self.layout.lock().unwrap().wayland.clone())
    }

    fn capture(&self, bounds: Rect) -> Result<RgbaImage, DesktopError> {
        let _ = self.refresh_layout();
        self.x11.with_hidden_huds(|| self.wayland.capture(bounds))
    }

    fn active_window(&self) -> Result<Option<WindowInfo>, DesktopError> {
        // X11 focus metadata cannot observe native Wayland windows and can
        // return stale XWayland focus; fail closed with None.
        Ok(None)
    }

    fn pointer(&self) -> Result<Option<(i32, i32, bool, bool)>, DesktopError> {
        let Some((x, y, left, right)) = self.x11.pointer()? else {
            return Ok(None);
        };
        Ok(self
            .x11_to_wayland(x, y)
            .map(|(wx, wy)| (wx, wy, left, right)))
    }

    fn move_to(&self, x: i32, y: i32) -> Result<(), DesktopError> {
        let (xx, xy) = self.wayland_to_input(x, y)?;
        self.x11.move_to(xx, xy)
    }

    fn button(&self, button: MouseButton, pressed: bool) -> Result<(), DesktopError> {
        self.x11.button(button, pressed)
    }

    fn wheel(&self, delta: i32) -> Result<(), DesktopError> {
        self.x11.wheel(delta)
    }

    fn key(&self, key: &str, pressed: bool) -> Result<(), DesktopError> {
        self.x11.key(key, pressed)
    }

    async fn type_text(&self, text: &str) -> Result<(), DesktopError> {
        self.x11.type_text(text).await
    }

    fn input_events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        self.x11.input_events()
    }

    fn caps(&self) -> Capabilities {
        let x11_caps = self.x11.caps();
        Capabilities {
            capture: true,
            capture_exclusion: false,
            input_injection: x11_caps.input_injection,
            physical_input_monitoring: x11_caps.physical_input_monitoring,
            keyboard_confirmation: false,
            intervention: x11_caps.intervention,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn monitor(id: &str, x: i32, y: i32, width: u32, height: u32, primary: bool) -> MonitorInfo {
        MonitorInfo {
            id: id.into(),
            bounds: Rect {
                x,
                y,
                width,
                height,
            },
            scale_factor: 1.0,
            primary,
            work_area: None,
        }
    }

    #[test]
    fn maps_mixed_dpi_randr_and_xdg_output_spaces_independently() {
        // Real KDE Plasma mixed-DPI layout (eDP-1 @ 1.0x, DP-2 @ 1.25x):
        // - Wayland capture physical: eDP-1 1920x1080 at (0,0), DP-2 3840x2160 at (2400,0)
        // - xdg-output logical (XTEST): eDP-1 1920x1080 at (0,0), DP-2 3072x1728 at (1920,0)
        // - X11 RANDR root (QueryPointer): eDP-1 2400x1350 at (0,0), DP-2 3840x2160 at (2400,0)
        let wayland = vec![
            monitor("eDP-1", 0, 0, 1920, 1080, true),
            monitor("DP-2", 2400, 0, 3840, 2160, false),
        ];
        let xdg_logical = vec![
            monitor("eDP-1", 0, 0, 1920, 1080, true),
            monitor("DP-2", 1920, 0, 3072, 1728, false),
        ];
        let x11_randr = vec![
            monitor("eDP-1", 0, 0, 2400, 1350, true),
            monitor("DP-2", 2400, 0, 3840, 2160, false),
        ];

        // move_to(): Wayland physical -> xdg-output logical
        assert_eq!(
            map_point(1838, 18, &wayland, &xdg_logical),
            Some((1838, 18))
        );
        assert_eq!(map_point(2400, 0, &wayland, &xdg_logical), Some((1920, 0)));
        let (cx, cy) = map_point(4320, 1080, &wayland, &xdg_logical).unwrap();
        assert!((cx - (1920 + 1536)).abs() <= 1, "expected ~3456, got {cx}");
        assert!((cy - 864).abs() <= 1, "expected ~864, got {cy}");

        // pointer(): X11 RANDR QueryPointer -> Wayland physical.
        // (2100, 675) in X11 RANDR is inside eDP-1 (0..2400), NOT DP-2!
        let (wx, wy) = map_point(2100, 675, &x11_randr, &wayland).unwrap();
        assert!(
            wx < 1920 && (wx - 1680).abs() <= 1,
            "expected ~1680 on eDP-1, got ({wx}, {wy})"
        );
        assert!((wy - 540).abs() <= 1, "expected ~540 on eDP-1, got {wy}");
    }

    #[test]
    fn maps_single_generic_wayland_output_to_single_x11_monitor() {
        let wl = vec![monitor("wayland", 0, 0, 1920, 1080, true)];
        let x11 = vec![monitor("eDP-1", 0, 0, 2400, 1350, true)];

        assert_eq!(map_point(1919, 1079, &wl, &x11), Some((2399, 1349)));
        assert_eq!(map_point(2399, 1349, &x11, &wl), Some((1919, 1079)));
    }

    #[test]
    fn unmatched_multi_monitor_connector_fails_closed() {
        // Portal or mismatched connector id marked primary must never route
        // onto an unrelated X11 primary monitor in a multi-monitor setup.
        let wl = vec![
            monitor("portal-secondary", 0, 0, 1920, 1080, true),
            monitor("DP-2", 2400, 0, 3840, 2160, false),
        ];
        let x11 = vec![
            monitor("eDP-1", 0, 0, 2400, 1350, true),
            monitor("DP-2", 2400, 0, 3840, 2160, false),
        ];

        assert_eq!(map_point(500, 500, &wl, &x11), None);
        assert_eq!(map_point(2400, 0, &wl, &x11), Some((2400, 0)));
    }

    #[test]
    fn clamps_point_in_gap_to_nearest_monitor() {
        let wl = vec![
            monitor("eDP-1", 0, 0, 1920, 1080, true),
            monitor("DP-2", 2400, 0, 3840, 2160, false),
        ];
        let x11 = vec![
            monitor("eDP-1", 0, 0, 2400, 1350, true),
            monitor("DP-2", 2400, 0, 3840, 2160, false),
        ];

        // x=2000 is 81px from eDP-1's right edge (1919) and 400px from DP-2 (2400)
        assert_eq!(map_point(2000, 500, &wl, &x11), Some((2399, 625)));
    }
}
