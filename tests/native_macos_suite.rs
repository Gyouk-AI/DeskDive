use deskdive::desktop::Rect;
#[path = "../src/overlay/macos/viewport.rs"]
mod viewport;
use viewport::clamp_viewport;
fn r(x: i32, y: i32, width: u32, height: u32) -> Rect {
    Rect {
        x,
        y,
        width,
        height,
    }
}
#[test]
fn clipped_bitmap_preserves_source_coordinates() {
    let visible = r(-100, 10, 100, 80);
    assert_eq!(
        clamp_viewport(r(-120, 5, 40, 20), visible),
        Some((r(-100, 10, 20, 15), r(20, 5, 20, 15)))
    );
}
#[test]
fn viewport_edges_are_half_open() {
    let v = r(-100, 10, 100, 80);
    for b in [
        r(0, 10, 1, 1),
        r(-101, 9, 1, 1),
        r(-1, 90, 2, 1),
        r(-50, 20, 0, 5),
        r(-50, 20, 1, 0),
    ] {
        assert_eq!(clamp_viewport(b, v), None);
    }
    assert_eq!(
        clamp_viewport(r(-1, 89, 20, 20), v),
        Some((r(-1, 89, 1, 1), r(0, 0, 1, 1)))
    );
    assert_eq!(
        clamp_viewport(r(-101, 0, 200, 200), v),
        Some((v, r(1, 10, 100, 80)))
    );
    assert_eq!(clamp_viewport(v, v), Some((v, r(0, 0, 100, 80))));
    let edge = r(i32::MAX, 0, 1, 1);
    assert_eq!(clamp_viewport(edge, edge), Some((edge, r(0, 0, 1, 1))));
}

#[path = "../src/desktop/macos/protected.rs"]
mod protected;
#[test]
fn protected_input_requires_positive_focus_evidence() {
    use protected::{ProtectedEntryReason::*, ax_attribute, evaluate_protected_entry as check};
    let role = Some("AXTextField");
    let sub = ax_attribute(0, Some("AXSearchField"));
    let secure = Some("AXSecureTextField");
    assert_eq!(check(false, true, role, sub), Ok(()));
    assert_eq!(check(true, false, None, Ok(None)), Err(SecureInput));
    assert_eq!(check(false, false, role, Ok(None)), Err(Untrusted));
    assert_eq!(check(false, true, secure, Ok(None)), Err(SecureField));
    assert_eq!(check(false, true, role, Ok(secure)), Err(SecureField));
    assert_eq!(check(false, true, None, Ok(secure)), Err(SecureField));
    assert_eq!(
        check(false, true, secure, Err(UnknownFocus)),
        Err(SecureField)
    );
    for status in [-25212, -25205] {
        for control in ["AXTextField", "AXTextArea"] {
            assert_eq!(
                check(false, true, Some(control), ax_attribute(status, None)),
                Ok(())
            );
        }
    }
    for missing in [None, Some("")] {
        assert_eq!(check(false, true, missing, Ok(None)), Err(UnknownFocus));
        assert_eq!(
            check(false, true, missing, Ok(Some("AXSearchField"))),
            Err(UnknownFocus)
        );
    }
    for invalid in [
        ax_attribute(-25204, None),
        ax_attribute(0, None),
        Ok(Some("")),
    ] {
        assert_eq!(check(false, true, role, invalid), Err(UnknownFocus));
    }
}
#[path = "../src/desktop/macos/filter.rs"]
mod filter;
#[test]
fn filters_survive_only_unchanged_or_shrinking_visibility() {
    use filter::FilterCacheState;
    let key = |display, generation, ids| FilterCacheState {
        display,
        generation,
        ids,
    };
    let all = key(1, 1, [9, 2, 4]);
    let pair = key(1, 1, [2, 9, 0]);
    let hidden = key(1, 1, [0; 3]);
    assert!(all.covers(key(1, 1, [4, 9, 2])));
    assert!(all.covers(pair));
    assert!(pair.covers(hidden));
    assert!(!hidden.covers(pair));
    assert!(!pair.covers(all));
    assert!(!pair.covers(key(1, 1, [9, 7, 0])));
    assert!(!pair.covers(key(2, 1, [9, 0, 0])));
    assert!(!pair.covers(key(1, 2, [9, 2, 0])));
    assert!(!pair.covers(key(1, 2, [9, 0, 0])));
    assert!(!pair.covers(key(1, 0, [9, 0, 0])));
}
#[path = "../src/overlay/macos/wake.rs"]
mod wake;
#[test]
fn wake_before_wait_is_not_lost() {
    use std::{sync::Arc, time::Duration};
    let signal = Arc::new(wake::Signal::default());
    signal.notify();
    assert!(signal.wait(Some(Duration::ZERO)));
    assert!(!signal.wait(Some(Duration::ZERO)));
    let other = signal.clone();
    let t = std::thread::spawn(move || other.notify());
    assert!(signal.wait(None));
    t.join().unwrap();
}
#[test]
fn retina_visible_frame_rounds_inward_on_negative_display() {
    let screen = r(-2000, -200, 2000, 1600);
    assert_eq!(
        viewport::visible_pixels(
            screen,
            (-1000., 100., 800.),
            (-980.25, 110., 980.25, 765.75),
            2.
        ),
        r(-1960, -151, 1960, 1531)
    );
}
#[test]
fn clipped_pointer_uses_full_bitmap_for_hit_testing() {
    let v = viewport::Viewport {
        screen: r(100, 20, 20, 50),
        crop_offset: (10, 5),
    };
    assert_eq!(v.coordinates((2, 3)), ((102, 23), (12, 8)));
    assert_eq!(v.coordinates((-5, 60)), ((95, 80), (5, 65)));
}
#[test]
fn pointer_rejects_unproven_clicks_and_keeps_drag_outside_region() {
    use viewport::Pointer;
    let mut p = Pointer::default();
    assert!(!p.accepts(1, (2, 2), true));
    p.region = Some(r(1, 1, 4, 4));
    assert!(!p.accepts(1, (2, 2), false));
    assert!(!p.accepts(1, (5, 2), true));
    assert!(!p.accepts(4, (2, 2), false));
    assert!(p.accepts(1, (2, 2), true));
    assert!(p.accepts(6, (10, 20), true));
    assert!(!p.accepts(2, (10, 20), false));
    assert!(p.accepts(2, (10, 20), true));
    assert!(!p.accepts(6, (10, 20), true));
    assert!(p.accepts(4, (2, 2), true));
    assert!(p.accepts(9, (10, 20), false));
}
#[test]
fn damage_across_displays_maps_both_source_and_destination() {
    let patch = r(90, 30, 25, 30);
    assert_eq!(
        viewport::damage_region(patch, r(100, 40, 80, 60)),
        Some((r(10, 10, 15, 20), r(0, 0, 15, 20)))
    );
    assert_eq!(
        viewport::damage_region(patch, r(0, 0, 100, 80)),
        Some((r(0, 0, 10, 30), r(90, 30, 10, 30)))
    );
    assert_eq!(viewport::damage_region(patch, r(115, 0, 100, 80)), None);
}
#[cfg(not(target_os = "macos"))]
#[path = "../src/tray/macos.rs"]
mod tray_macos;

#[test]
fn ordered_out_ids_are_omitted_but_missing_live_ids_fail_closed() {
    use filter::{active_ids, valid_hud};
    assert_eq!(active_ids([0; 3]), ([0; 3], 0));
    assert_eq!(active_ids([6, 0, 2]), ([2, 6, 0], 2));
    assert_eq!(active_ids([3, 9, 1]), ([1, 3, 9], 3));
    for (pill_surface, hit_region) in [(true, true), (false, false), (true, false)] {
        for panel in [false, true] {
            let ids = [
                3,
                if pill_surface { 9 } else { 0 },
                if panel { 1 } else { 0 },
            ];
            assert!(valid_hud(ids, pill_surface, panel));
            assert_eq!(
                active_ids(ids).1,
                1 + usize::from(pill_surface) + usize::from(panel)
            );
            assert_eq!(filter::on_overlay(ids, 0, hit_region), hit_region);
            for index in 0..3 {
                let mut invalid = ids;
                invalid[index] = if ids[index] == 0 { 7 } else { 0 };
                assert!(!valid_hud(invalid, pill_surface, panel));
            }
        }
    }
}

#[test]
fn monitor_falls_back_to_geometry_only_for_unknown_targets() {
    use filter::on_overlay;
    let shown = [1, 2, 3];
    assert!(on_overlay(shown, 2, false));
    assert!(on_overlay(shown, 3, false));
    assert!(!on_overlay([1, 2, 0], 3, true));
    assert!(!on_overlay(shown, 1, true));
    assert!(on_overlay(shown, 0, true));
    assert!(!on_overlay(shown, 0, false));
}

#[test]
fn panel_only_accepts_physical_down_within_visible_crop() {
    let v = viewport::Viewport {
        screen: r(200, -100, 12, 6),
        crop_offset: (4, 10),
    };
    assert!(v.panel_click(1, true, (201, -99)));
    assert!(!v.panel_click(1, false, (201, -99)));
    assert!(!v.panel_click(2, true, (201, -99)));
    assert!(!v.panel_click(1, true, (212, -99)));
}

#[test]
fn protected_key_down_guards_text_and_cmd_v_without_blocking_releases_or_controls() {
    assert!(protected::is_protected_key_down("a", false));
    assert!(protected::is_protected_key_down(" ", false));
    assert!(protected::is_protected_key_down("space", false));
    assert!(protected::is_protected_key_down("v", true));
    assert!(protected::is_protected_key_down("V", true));
    assert!(!protected::is_protected_key_down("a", true));
    assert!(!protected::is_protected_key_down("Escape", false));
    assert!(!protected::is_protected_key_down("Return", false));
    assert!(!protected::is_protected_key_down("Backspace", false));
    assert!(!protected::is_protected_key_down("Shift", false));
    assert!(!protected::is_protected_key_down("Left", false));
}

#[test]
fn companion_pass_through_ignores_painted_halo_margin_and_maps_interactive_points() {
    let region = Some(r(20, 20, 56, 56));
    let mut pointer = viewport::Pointer::default();
    pointer.region = region;
    assert!(viewport::should_ignore_mouse(
        pointer.region,
        Some((13, 48)),
        pointer.dragging()
    ));
    assert!(pointer.accepts(1, (40, 40), true));
    assert!(!viewport::should_ignore_mouse(
        pointer.region,
        Some((13, 48)),
        pointer.dragging()
    ));
    assert!(pointer.accepts(2, (13, 48), true));
    assert!(viewport::should_ignore_mouse(
        pointer.region,
        Some((13, 48)),
        pointer.dragging()
    ));
    assert!(!viewport::should_ignore_mouse(
        region,
        Some((40, 40)),
        false
    ));
    assert!(viewport::should_ignore_mouse(None, Some((40, 40)), false));
    let vp = viewport::Viewport {
        screen: r(0, 0, 76, 96),
        crop_offset: (20, 0),
    };
    assert_eq!(
        viewport::hit_rect_in_points(Some(r(20, 20, 56, 56)), vp, (100., 50.), 2.0),
        Some((100., 60., 28., 28.))
    );
    assert_eq!(
        viewport::hit_rect_in_points(Some(r(0, 20, 18, 56)), vp, (100., 50.), 2.0),
        None
    );
}
