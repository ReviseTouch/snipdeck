//! Monitor geometry, with the units written down.
//!
//! This module exists because one unstated assumption caused three separate
//! bugs. `xcap` reports monitor extents in LOGICAL pixels on a scaled Wayland
//! session — 1920x1200 on a 3200x2000 panel at 166% — while `Monitor::capture_image`
//! hands back a PHYSICAL-pixel buffer. Nothing in its API says which is which,
//! so every call site guessed, and they did not all guess the same way:
//!
//!   - the snip overlay was sized from the logical rect and filled with the
//!     physical image, so it covered a third of the screen;
//!   - the context-menu surface was sized as if the logical extent were
//!     physical, and covered 60% of it;
//!   - the snip-host surface repeated the same mistake a third time.
//!
//! So: `xcap`'s monitor rects are LOGICAL, always, and every helper here says
//! so in its name. Anything that needs physical pixels derives them from the
//! captured image (see `capture::normalise_to_image`) rather than guessing a
//! scale factor.

/// Logical size of the monitor the app should cover, in xcap's coordinate
/// space.
///
/// Prefers the primary monitor, falls back to the first one, and answers `None`
/// only when there are no monitors at all — in which case callers should leave
/// a window at its natural size rather than invent numbers.
///
/// Enumerating monitors does not capture anything, so this is cheap enough to
/// call whenever a surface is opened.
#[cfg_attr(target_os = "windows", allow(dead_code))] // the menu covers the screen only off Windows
pub fn primary_logical_size() -> Option<(u32, u32)> {
    let monitors = xcap::Monitor::all().ok()?;
    let m = monitors
        .iter()
        .find(|m| m.is_primary())
        .or_else(|| monitors.first())?;
    Some((m.width(), m.height()))
}

/// Scale factor of the monitor under a physical screen point, as Windows
/// reports it to a per-monitor-aware process. `None` when the lookup fails,
/// and on Linux.
///
/// The app's own scale factor is the main window's — that of the monitor the
/// main window is on. A window opened on a monitor of another scale and sized
/// with that number came out the ratio of the two too big or too small, once
/// Windows moved it over and rescaled it: the snip overlay covering part of
/// the screen or spilling off it, a floating snip no longer pixel for pixel.
/// Elsewhere there is nothing to ask: the overlay is fullscreen and adopts
/// whatever scale the compositor gives it (`SlintOverlayManager::sync_to_window`).
#[cfg(target_os = "windows")]
pub fn scale_at(x: i32, y: i32) -> Option<f32> {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::{MonitorFromPoint, MONITOR_DEFAULTTONEAREST};
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    let (mut dpi_x, mut dpi_y) = (0u32, 0u32);
    unsafe {
        let monitor = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
        GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y).ok()?;
    }
    (dpi_x > 0).then(|| dpi_x as f32 / 96.0)
}

/// Work area (the monitor minus the taskbar) of the monitor nearest a
/// physical screen point, as `(left, top, right, bottom)` in physical pixels.
/// Windows only — the one platform where the app places its own windows.
#[cfg(target_os = "windows")]
pub fn work_area_at(x: i32, y: i32) -> Option<(i32, i32, i32, i32)> {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    unsafe {
        let monitor = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return None;
        }
    }
    let r = info.rcWork;
    Some((r.left, r.top, r.right, r.bottom))
}

/// Top-left (physical px) that centres a window of the given LOGICAL size on
/// the work area of the monitor under the cursor, sized in that monitor's own
/// scale. `None` off Windows, where the compositor places new windows.
#[cfg(target_os = "windows")]
pub fn centre_on_cursor_monitor(logical_w: f32, logical_h: f32) -> Option<(i32, i32)> {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
    let mut p = POINT::default();
    unsafe { GetCursorPos(&mut p).ok()? };
    let (left, top, right, bottom) = work_area_at(p.x, p.y)?;
    let sf = scale_at(p.x, p.y).unwrap_or(1.0);
    let (w, h) = ((logical_w * sf) as i32, (logical_h * sf) as i32);
    Some(((left + right - w) / 2, ((top + bottom - h) / 2).max(top)))
}

#[cfg(not(target_os = "windows"))]
pub fn centre_on_cursor_monitor(_logical_w: f32, _logical_h: f32) -> Option<(i32, i32)> {
    None
}

#[cfg(not(target_os = "windows"))]
pub fn work_area_at(_x: i32, _y: i32) -> Option<(i32, i32, i32, i32)> {
    None
}

/// Top-left for a `w`×`h` popup opened at a click, kept inside `work`
/// (`left, top, right, bottom`), all physical pixels. It opens toward the room
/// there is, as a native menu does: up from a click near the bottom, to the
/// left from one near the right-hand edge; and where it fits neither way it is
/// pushed inside, the work area's top-left edge winning.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn fit_popup(click: (i32, i32), size: (i32, i32), work: (i32, i32, i32, i32)) -> (i32, i32) {
    let (left, top, right, bottom) = work;
    let axis = |at: i32, len: i32, lo: i32, hi: i32| {
        let start = if at + len > hi { at - len } else { at };
        start.min(hi - len).max(lo)
    };
    (
        axis(click.0, size.0, left, right),
        axis(click.1, size.1, top, bottom),
    )
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
pub fn scale_at(_x: i32, _y: i32) -> Option<f32> {
    None
}

/// macOS: the scale of the display a point in the app's pixels is on.
///
/// macOS lays displays out in points, one plane for all of them. The app's
/// screen coordinates are pixels: a display's points times its own scale, the
/// grid `capture::normalise_to_image` puts a capture on and winit reports
/// window positions in. This is the way back.
#[cfg(target_os = "macos")]
pub fn scale_at(x: i32, y: i32) -> Option<f32> {
    scale_among(&displays(), (x, y), crate::macos::cursor_point())
}

/// A display in points, and its pixels per point.
#[cfg(target_os = "macos")]
#[derive(Clone, Copy, Debug)]
struct Display {
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    scale: f32,
}

#[cfg(target_os = "macos")]
impl Display {
    /// Is a point in points on it?
    fn has(&self, (x, y): (i32, i32)) -> bool {
        x >= self.x && x < self.x + self.w as i32 && y >= self.y && y < self.y + self.h as i32
    }

    /// Is a point in its own pixels on it? A border's width outside still
    /// counts: a floating snip's frame starts 3 px before the snip does.
    fn has_px(&self, (x, y): (i32, i32)) -> bool {
        const FRAME: f32 = 3.0;
        let at = |v: i32| v as f32 * self.scale;
        let (x, y) = (x as f32, y as f32);
        x >= at(self.x) - FRAME
            && x < at(self.x + self.w as i32)
            && y >= at(self.y) - FRAME
            && y < at(self.y + self.h as i32)
    }
}

#[cfg(target_os = "macos")]
fn displays() -> Vec<Display> {
    xcap::Monitor::all()
        .unwrap_or_default()
        .iter()
        .map(|m| Display {
            x: m.x(),
            y: m.y(),
            w: m.width(),
            h: m.height(),
            scale: m.scale_factor(),
        })
        .collect()
}

/// [`scale_at`], on a given layout. With displays of different scales the
/// pixel grids overlap — a 2x laptop screen's right half and the 1x monitor
/// beside it share their numbers — so where two displays claim the point, the
/// one with the pointer on it wins: a snip opens where its drag just ended.
#[cfg(target_os = "macos")]
fn scale_among(
    displays: &[Display],
    at: (i32, i32),
    pointer: Option<(i32, i32)>,
) -> Option<f32> {
    let claims: Vec<&Display> = displays.iter().filter(|d| d.has_px(at)).collect();
    claims
        .iter()
        .find(|d| pointer.is_some_and(|p| d.has(p)))
        .or(claims.first())
        .map(|d| d.scale)
        .filter(|s| *s > 0.001)
}

/// The pointer in the app's pixels, on the display it is on. Answers on macOS
/// only: Wayland tells nobody, and Windows has its own lookup in `loupe`.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn cursor_px() -> Option<(i32, i32)> {
    #[cfg(target_os = "macos")]
    {
        let at = crate::macos::cursor_point()?;
        let scale = displays().iter().find(|d| d.has(at)).map_or(1.0, |d| d.scale);
        let px = |v: i32| (v as f32 * scale).round() as i32;
        Some((px(at.0), px(at.1)))
    }
    #[cfg(target_os = "linux")]
    {
        None
    }
}

/// Put a window that is about to be shown at a point in the app's pixels.
/// `scale` is that of the monitor the point is on, where the caller knows it.
///
/// Everywhere but on macOS this is `set_position`. There winit turns pixels
/// into points with the scale of the display the window is on *now* — for a
/// new window the main one — so one meant for a display of another scale was
/// put half or twice as far out, often on the wrong display. Handed over in
/// points, the place needs no scale.
pub fn place(window: &slint::Window, at: (i32, i32), scale: Option<f32>) {
    #[cfg(target_os = "macos")]
    if let Some(scale) = scale.or_else(|| scale_at(at.0, at.1)) {
        window.set_position(slint::LogicalPosition::new(
            at.0 as f32 / scale,
            at.1 as f32 / scale,
        ));
        return;
    }
    let _ = scale;
    window.set_position(slint::PhysicalPosition::new(at.0, at.1));
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORK: (i32, i32, i32, i32) = (0, 0, 1920, 1040);

    #[test]
    fn popup_opens_at_the_click_when_it_fits() {
        assert_eq!(fit_popup((100, 200), (300, 400), WORK), (100, 200));
    }

    #[test]
    fn popup_flips_away_from_the_right_and_bottom_edges() {
        assert_eq!(fit_popup((1800, 900), (300, 400), WORK), (1500, 500));
    }

    #[test]
    fn popup_taller_than_the_room_either_way_is_pushed_inside() {
        // 690 px tall from a click at 600 on a 1040 px work area: neither
        // below (to 1290) nor above (from -90) fits.
        assert_eq!(fit_popup((10, 600), (300, 690), WORK), (10, 0));
        // A second monitor to the left, at negative coordinates.
        assert_eq!(
            fit_popup((-50, 10), (300, 400), (-1920, 0, 0, 1080)),
            (-350, 10)
        );
    }

    /// A 2x laptop screen with a 1x monitor to its right.
    #[cfg(target_os = "macos")]
    const MIXED: [Display; 2] = [
        Display { x: 0, y: 0, w: 1512, h: 982, scale: 2.0 },
        Display { x: 1512, y: 0, w: 1920, h: 1080, scale: 1.0 },
    ];

    #[cfg(target_os = "macos")]
    #[test]
    fn a_point_only_one_display_has_gets_its_scale() {
        assert_eq!(scale_among(&MIXED, (100, 100), None), Some(2.0));
        assert_eq!(scale_among(&MIXED, (3300, 500), None), Some(1.0));
        // The pointer being elsewhere does not change that.
        assert_eq!(scale_among(&MIXED, (100, 100), Some((2000, 500))), Some(2.0));
        assert_eq!(scale_among(&MIXED, (9000, 9000), None), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn where_two_pixel_grids_overlap_the_pointer_decides() {
        // 2000 px is the laptop's point 1000 and the monitor's point 2000.
        assert_eq!(scale_among(&MIXED, (2000, 500), Some((1000, 250))), Some(2.0));
        assert_eq!(scale_among(&MIXED, (2000, 500), Some((2000, 500))), Some(1.0));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_snip_from_the_very_corner_keeps_its_display() {
        // Its frame starts 3 px outside the screen.
        assert_eq!(scale_among(&MIXED[1..], (1509, -3), None), Some(1.0));
    }

    /// Not an assertion about this machine — just that the helper answers
    /// something coherent wherever it runs, including headless CI with no
    /// monitors at all.
    #[test]
    fn primary_size_is_either_absent_or_non_degenerate() {
        if let Some((w, h)) = primary_logical_size() {
            assert!(w > 0 && h > 0, "a monitor with no extent makes no sense");
        }
    }
}
