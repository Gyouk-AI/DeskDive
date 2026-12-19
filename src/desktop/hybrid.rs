//! Hybrid Linux backend: native Wayland screen capture paired with XWayland
//! (X11) input injection and XI2 physical input monitoring.
//!
//! On Wayland compositors such as KDE Plasma, XWayland `MIT-SHM` root capture
//! masks native Wayland windows as black, whereas Wayland capture (KWin
//! `ScreenShot2`, `grim`, or the ScreenCast portal) sees the real desktop.
//! Pairing Wayland capture with XWayland input requires per-monitor normalized
//! coordinate mapping because XWayland and Wayland can report different pixel
//! scales for the same display (for example, `1920x1080` at `1.00x` on Wayland
//! vs `2400x1350` on XWayland under fractional scaling).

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
    wayland: Vec<MonitorInfo>,
    /// Target coordinate space for XWayland `XTEST` pointer injection:
    /// compositor logical output rects when available (KWin's XWayland XTEST
    /// expects global logical coordinates), otherwise X11 RANDR monitor rects.
    input: Vec<MonitorInfo>,
}

pub fn connect() -> Result<Arc<dyn DesktopBackend>, DesktopError> {
    Ok(Arc::new(HybridDesktop::new()?))
}

impl HybridDesktop {
    pub fn new() -> Result<Self, DesktopError> {
        let wayland = WaylandDesktop::new()?;
        let x11 = X11Desktop::new()?;
        let wayland_monitors = wayland.monitors()?;
        let input_monitors = match wayland.logical_monitors() {
            Some(logical) if !logical.is_empty() => logical,
            _ => x11.monitors()?,
        };
        Ok(Self {
            core: Arc::default(),
            wayland,
            x11,
            layout: Arc::new(Mutex::new(MonitorLayout {
                wayland: wayland_monitors,
                input: input_monitors,
            })),
        })
    }

    fn refresh_layout(&self) -> Result<Vec<MonitorInfo>, DesktopError> {
        let wayland_monitors = self.wayland.monitors()?;
        let input_monitors = match self.wayland.logical_monitors() {
            Some(logical) if !logical.is_empty() => logical,
            _ => self.x11.monitors()?,
        };
        let mut layout = self.layout.lock().unwrap();
        layout.wayland = wayland_monitors.clone();
        layout.input = input_monitors;
        Ok(wayland_monitors)
    }

    fn wayland_to_input(&self, x: i32, y: i32) -> Result<(i32, i32), DesktopError> {
        let layout = self.layout.lock().unwrap();
        map_point(x, y, &layout.wayland, &layout.input).ok_or_else(|| {
            DesktopError::InvalidInput(format!("cannot map Wayland point ({x}, {y}) to XWayland"))
        })
    }

    fn input_to_wayland(&self, x: i32, y: i32) -> Option<(i32, i32)> {
        let layout = self.layout.lock().unwrap();
        map_point(x, y, &layout.input, &layout.wayland)
    }
}

/// Map a physical pixel coordinate from one monitor layout to another by
/// normalizing within the source monitor and projecting onto the matching
/// destination monitor (matched by connector `id`, or single-display fallback).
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
    // id such as "wayland". When both layouts have one display, pair them.
    if from.len() == 1 && to.len() == 1 {
        return to.first();
    }
    if src.primary
        && let Some(primary) = to.iter().find(|m| m.primary)
    {
        return Some(primary);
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
        self.refresh_layout()
    }

    fn capture(&self, bounds: Rect) -> Result<RgbaImage, DesktopError> {
        self.x11.with_hidden_huds(|| self.wayland.capture(bounds))
    }

    fn active_window(&self) -> Result<Option<WindowInfo>, DesktopError> {
        self.x11.active_window()
    }

    fn pointer(&self) -> Result<Option<(i32, i32, bool, bool)>, DesktopError> {
        let Some((x, y, left, right)) = self.x11.pointer()? else {
            return Ok(None);
        };
        Ok(self
            .input_to_wayland(x, y)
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
        self.x11.caps()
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
    fn maps_mixed_dpi_wayland_and_xwayland_monitors() {
        // Real KDE Plasma mixed-DPI layout:
        // Wayland: eDP-1 1920x1080 at (0,0), DP-2 3840x2160 at (2400,0)
        // XWayland: eDP-1 2400x1350 at (0,0), DP-2 3840x2160 at (2400,0)
        let wl = vec![
            monitor("eDP-1", 0, 0, 1920, 1080, true),
            monitor("DP-2", 2400, 0, 3840, 2160, false),
        ];
        let x11 = vec![
            monitor("eDP-1", 0, 0, 2400, 1350, true),
            monitor("DP-2", 2400, 0, 3840, 2160, false),
        ];

        // Origin and bottom-right corner on scaled eDP-1
        assert_eq!(map_point(0, 0, &wl, &x11), Some((0, 0)));
        assert_eq!(map_point(1919, 1079, &wl, &x11), Some((2399, 1349)));

        // Center of eDP-1 maps proportionally to center of XWayland eDP-1
        let (cx, cy) = map_point(960, 540, &wl, &x11).unwrap();
        assert!((cx - 1200).abs() <= 1, "expected ~1200, got {cx}");
        assert!((cy - 675).abs() <= 1, "expected ~675, got {cy}");

        // Round-trip back from XWayland to Wayland
        let (rx, ry) = map_point(cx, cy, &x11, &wl).unwrap();
        assert!((rx - 960).abs() <= 1, "expected ~960, got {rx}");
        assert!((ry - 540).abs() <= 1, "expected ~540, got {ry}");

        // Unscaled DP-2 is 1:1
        assert_eq!(map_point(2400, 0, &wl, &x11), Some((2400, 0)));
        assert_eq!(map_point(4320, 1080, &wl, &x11), Some((4320, 1080)));
        assert_eq!(map_point(6239, 2159, &wl, &x11), Some((6239, 2159)));
    }

    #[test]
    fn maps_single_generic_wayland_output_to_single_x11_monitor() {
        let wl = vec![monitor("wayland", 0, 0, 1920, 1080, true)];
        let x11 = vec![monitor("eDP-1", 0, 0, 2400, 1350, true)];

        assert_eq!(map_point(1919, 1079, &wl, &x11), Some((2399, 1349)));
        assert_eq!(map_point(2399, 1349, &x11, &wl), Some((1919, 1079)));
    }

    #[test]
    fn maps_wayland_physical_to_xdg_output_logical_coords() {
        // Real KDE Plasma mixed-DPI layout (eDP-1 @ 1.0x, DP-2 @ 1.25x):
        // Wayland physical: eDP-1 1920x1080 at (0,0), DP-2 3840x2160 at (2400,0)
        // xdg-output logical: eDP-1 1920x1080 at (0,0), DP-2 3072x1728 at (1920,0)
        let physical = vec![
            monitor("eDP-1", 0, 0, 1920, 1080, true),
            monitor("DP-2", 2400, 0, 3840, 2160, false),
        ];
        let logical = vec![
            monitor("eDP-1", 0, 0, 1920, 1080, true),
            monitor("DP-2", 1920, 0, 3072, 1728, false),
        ];

        // Top-right of eDP-1 stays at 1838 (does not overshoot into DP-2 at 1920)
        assert_eq!(map_point(1838, 18, &physical, &logical), Some((1838, 18)));

        // DP-2 origin, center, and bottom-right map into logical (1920..4991, 0..1727)
        assert_eq!(map_point(2400, 0, &physical, &logical), Some((1920, 0)));
        let (cx, cy) = map_point(4320, 1080, &physical, &logical).unwrap();
        assert!((cx - (1920 + 1536)).abs() <= 1, "expected ~3456, got {cx}");
        assert!((cy - 864).abs() <= 1, "expected ~864, got {cy}");
        assert_eq!(
            map_point(6239, 2159, &physical, &logical),
            Some((1920 + 3071, 1727))
        );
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
