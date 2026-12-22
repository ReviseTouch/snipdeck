use serde::{Deserialize, Serialize};

use crate::snip::ScreenRect;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowInfo {
    pub platform: String,
    pub window_id: String,
    pub title: Option<String>,
    pub app_name: Option<String>,
    pub process_name: Option<String>,
    pub pid: Option<u32>,
    pub exe_path: Option<String>,
    pub bounds: ScreenRect,
    pub confidence: f32,
}

pub fn capture_at_point(x: i32, y: i32) -> Option<WindowInfo> {
    #[cfg(target_os = "windows")]
    {
        imp_windows::capture_at_point(x, y).or_else(|| capture_with_xcap(x, y))
    }
    #[cfg(target_os = "macos")]
    {
        imp_macos::capture_at_point(x, y)
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        capture_with_xcap(x, y)
    }
}

pub fn with_selection_confidence(mut info: WindowInfo, selection: ScreenRect) -> WindowInfo {
    info.confidence = selection_confidence(info.bounds, selection);
    info
}

pub fn selection_confidence(window: ScreenRect, selection: ScreenRect) -> f32 {
    let overlap = overlap_area(window, selection) as f32;
    if overlap <= 0.0 {
        return 0.25;
    }

    let selection_area = rect_area(selection).max(1) as f32;
    let window_area = rect_area(window).max(1) as f32;
    let selection_inside_window = overlap / selection_area;
    let window_covered = (overlap / window_area).min(0.35);

    (0.30 + selection_inside_window * 0.55 + window_covered * 0.45).min(1.0)
}

/// The window under a point, from xcap's window list — the fallback where no
/// native lookup answered. Better no name than a wrong one: a snip's window
/// details are searchable and shown, and a wrong title files the snip under
/// the wrong thing.
///
/// - On Windows the list is in z-order, topmost first, so the first window
///   under the point is the one on top — once Snipdeck's own windows (the
///   overlay above all) are left out, which is exactly when this fallback
///   runs: the native lookup declines our own windows.
/// - On X11 it is `_NET_CLIENT_LIST`, in the order windows were mapped, not
///   stacked; with more than one window under the point there is no telling
///   which is on top, and the first was simply the oldest.
/// - On Wayland it holds only XWayland windows, and the window actually
///   under the point may not be in it at all.
#[cfg(not(target_os = "macos"))]
fn capture_with_xcap(x: i32, y: i32) -> Option<WindowInfo> {
    #[cfg(target_os = "linux")]
    if crate::window_env::caps().backend == crate::window_env::Backend::Wayland {
        return None;
    }
    let mut hits = xcap::Window::all()
        .ok()?
        .into_iter()
        .filter(|window| !window.is_minimized())
        .filter(|window| window.width() > 0 && window.height() > 0)
        .filter(|window| {
            rect_contains(
                window.x(),
                window.y(),
                window.width(),
                window.height(),
                x,
                y,
            )
        });
    #[cfg(target_os = "windows")]
    {
        hits.find(|window| window.process_id() != std::process::id())
            .map(window_from_xcap)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let only = hits.next()?;
        if hits.next().is_some() {
            return None;
        }
        Some(window_from_xcap(only))
    }
}

#[cfg(not(target_os = "macos"))]
fn window_from_xcap(window: xcap::Window) -> WindowInfo {
    #[cfg(target_os = "windows")]
    let pid = Some(window.process_id());
    #[cfg(not(target_os = "windows"))]
    let pid = None;

    WindowInfo {
        platform: std::env::consts::OS.to_string(),
        window_id: window.id().to_string(),
        title: non_empty(window.title()),
        app_name: non_empty(window.app_name()),
        process_name: None,
        pid,
        exe_path: None,
        bounds: ScreenRect::new(window.x(), window.y(), window.width(), window.height()),
        confidence: 0.55,
    }
}

fn rect_contains(x: i32, y: i32, w: u32, h: u32, px: i32, py: i32) -> bool {
    let right = x.saturating_add(w as i32);
    let bottom = y.saturating_add(h as i32);
    px >= x && px < right && py >= y && py < bottom
}

fn overlap_area(a: ScreenRect, b: ScreenRect) -> u64 {
    let left = a.x.max(b.x);
    let top = a.y.max(b.y);
    let right = rect_right(a).min(rect_right(b));
    let bottom = rect_bottom(a).min(rect_bottom(b));
    if right <= left || bottom <= top {
        return 0;
    }
    (right - left) as u64 * (bottom - top) as u64
}

fn rect_area(rect: ScreenRect) -> u64 {
    rect.w as u64 * rect.h as u64
}

fn rect_right(rect: ScreenRect) -> i32 {
    rect.x.saturating_add(rect.w as i32)
}

fn rect_bottom(rect: ScreenRect) -> i32 {
    rect.y.saturating_add(rect.h as i32)
}

fn non_empty(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    }
}

/// The window under a point, from the window server's own list.
///
/// Not through xcap: it leaves out the owner's process id, so Snipdeck's own
/// overlay, which is over everything by the time this is asked, could not be
/// told apart. Snips were filed under "SnipdeckOverlay", or — with a second
/// window under the point — under nothing at all.
#[cfg(target_os = "macos")]
mod imp_macos {
    use objc2::rc::{autoreleasepool, Retained};
    use objc2::runtime::AnyObject;
    use objc2_foundation::{ns_string, NSArray, NSDictionary, NSNumber, NSString};

    use super::{non_empty, rect_contains, WindowInfo};
    use crate::snip::ScreenRect;

    type Entry = NSDictionary<NSString, AnyObject>;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGWindowListCopyWindowInfo(option: u32, relative_to: u32) -> *mut NSArray<Entry>;
    }

    /// kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements.
    const ON_SCREEN: u32 = (1 << 0) | (1 << 4);

    pub fn capture_at_point(x: i32, y: i32) -> Option<WindowInfo> {
        // The point is in the app's pixels, the list in points: apart by the
        // display's scale (see `screen::scale_at`).
        let scale = crate::screen::scale_at(x, y).unwrap_or(1.0);
        let at = ((x as f32 / scale) as i32, (y as f32 / scale) as i32);
        autoreleasepool(|_| {
            // SAFETY: a "Copy" function: the array is ours to release, which
            // `Retained` does. CFArray, CFDictionary and CFString are NSArray,
            // NSDictionary and NSString, toll-free bridged.
            let list = unsafe { Retained::from_raw(CGWindowListCopyWindowInfo(ON_SCREEN, 0)) }?;
            // Front to back, so the first hit is the window on top.
            list.iter().find_map(|w| window_at(&w, at, scale))
        })
    }

    /// `w` as a [`WindowInfo`], if it is an ordinary window of another
    /// application with the point on it.
    fn window_at(w: &Entry, at: (i32, i32), scale: f32) -> Option<WindowInfo> {
        // Layer 0 is where application windows live; the menu bar, the Dock
        // and every kind of overlay are above it.
        if number(w, ns_string!("kCGWindowLayer"))?.as_i64() != 0 {
            return None;
        }
        let pid = number(w, ns_string!("kCGWindowOwnerPID"))?.as_u32();
        if pid == std::process::id() {
            return None;
        }
        if number(w, ns_string!("kCGWindowAlpha")).is_some_and(|a| a.as_f64() <= 0.0) {
            return None;
        }
        let bounds = w.objectForKey(ns_string!("kCGWindowBounds"))?;
        // SAFETY: the window server's documented type for this key: a
        // dictionary of numbers keyed by strings.
        let bounds = unsafe { &*(Retained::as_ptr(&bounds).cast::<Entry>()) };
        let side = |key: &NSString| number(bounds, key).map(|n| n.as_f64() as f32);
        let (left, top) = (side(ns_string!("X"))?, side(ns_string!("Y"))?);
        let (w_pt, h_pt) = (side(ns_string!("Width"))?, side(ns_string!("Height"))?);
        if !rect_contains(left as i32, top as i32, w_pt as u32, h_pt as u32, at.0, at.1) {
            return None;
        }

        let exe_path = exe_path(pid);
        let process_name = exe_path
            .as_deref()
            .and_then(|p| std::path::Path::new(p).file_name())
            .map(|n| n.to_string_lossy().into_owned());
        let text = |key: &NSString| {
            let value = w.objectForKey(key)?;
            non_empty(&value.downcast_ref::<NSString>()?.to_string())
        };
        // Back in the app's pixels, to be compared with the selection.
        let px = |v: f32| (v * scale).round();
        Some(WindowInfo {
            platform: std::env::consts::OS.to_string(),
            window_id: number(w, ns_string!("kCGWindowNumber"))?.to_string(),
            // Only with the Screen Recording permission; the application's
            // name comes either way.
            title: text(ns_string!("kCGWindowName")),
            app_name: text(ns_string!("kCGWindowOwnerName")),
            process_name,
            pid: Some(pid),
            exe_path,
            bounds: ScreenRect::new(
                px(left) as i32,
                px(top) as i32,
                px(w_pt) as u32,
                px(h_pt) as u32,
            ),
            confidence: 0.55,
        })
    }

    fn number(w: &Entry, key: &NSString) -> Option<Retained<NSNumber>> {
        w.objectForKey(key)?.downcast::<NSNumber>().ok()
    }

    fn exe_path(pid: u32) -> Option<String> {
        let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        // SAFETY: writes at most the given length into the buffer and returns
        // how much of it is the path, or 0 and below on failure.
        let len = unsafe { libc::proc_pidpath(pid as i32, buf.as_mut_ptr().cast(), buf.len() as u32) };
        buf.truncate(usize::try_from(len).ok().filter(|n| *n > 0)?);
        String::from_utf8(buf).ok()
    }

    #[cfg(test)]
    mod tests {
        /// Whatever is on this screen, or nothing on a CI runner: the lookup
        /// must read the list without tripping over an entry.
        #[test]
        fn the_window_list_reads_everywhere_on_the_screen() {
            for (x, y) in [(0, 0), (300, 300), (800, 500), (-5000, -5000)] {
                if let Some(w) = super::capture_at_point(x, y) {
                    assert_ne!(w.pid, Some(std::process::id()));
                    assert!(w.bounds.w > 0 && w.bounds.h > 0);
                }
            }
        }

        #[test]
        fn a_process_names_its_own_executable() {
            let path = super::exe_path(std::process::id()).expect("our own path");
            assert!(std::path::Path::new(&path).exists());
        }
    }
}

#[cfg(target_os = "windows")]
mod imp_windows {
    use std::path::Path;

    use windows::core::PWSTR;
    use windows::Win32::Foundation::{CloseHandle, HWND, POINT, RECT};
    use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
    use windows::Win32::System::Threading::{
        GetCurrentProcessId, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetAncestor, GetWindowRect, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId,
        IsWindowVisible, WindowFromPoint, GA_ROOT,
    };

    use super::{non_empty, WindowInfo};
    use crate::snip::ScreenRect;

    pub fn capture_at_point(x: i32, y: i32) -> Option<WindowInfo> {
        unsafe {
            let hwnd = root_window(WindowFromPoint(POINT { x, y }))?;
            if !IsWindowVisible(hwnd).as_bool() {
                return None;
            }

            let mut pid = 0;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == 0 || pid == GetCurrentProcessId() {
                return None;
            }

            let bounds = window_bounds(hwnd)?;
            let exe_path = process_exe_path(pid);
            let process_name = exe_path
                .as_deref()
                .and_then(|path| Path::new(path).file_name())
                .and_then(|name| name.to_str())
                .map(|name| name.to_string());

            Some(WindowInfo {
                platform: "windows".to_string(),
                window_id: format!("{:p}", hwnd.0),
                title: non_empty(&window_title(hwnd)),
                app_name: process_name.clone(),
                process_name,
                pid: Some(pid),
                exe_path,
                bounds,
                confidence: 0.70,
            })
        }
    }

    unsafe fn root_window(hwnd: HWND) -> Option<HWND> {
        if hwnd.0.is_null() {
            return None;
        }
        let root = GetAncestor(hwnd, GA_ROOT);
        if root.0.is_null() {
            Some(hwnd)
        } else {
            Some(root)
        }
    }

    unsafe fn window_bounds(hwnd: HWND) -> Option<ScreenRect> {
        let mut rect = RECT::default();
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut rect as *mut _ as *mut _,
            std::mem::size_of::<RECT>() as u32,
        )
        .is_err()
        {
            GetWindowRect(hwnd, &mut rect).ok()?;
        }
        rect_to_screen_rect(rect)
    }

    fn rect_to_screen_rect(rect: RECT) -> Option<ScreenRect> {
        let w = rect.right - rect.left;
        let h = rect.bottom - rect.top;
        if w <= 0 || h <= 0 {
            return None;
        }
        Some(ScreenRect::new(rect.left, rect.top, w as u32, h as u32))
    }

    unsafe fn window_title(hwnd: HWND) -> String {
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; len as usize + 1];
        let n = GetWindowTextW(hwnd, &mut buf);
        String::from_utf16_lossy(&buf[..n as usize])
    }

    unsafe fn process_exe_path(pid: u32) -> Option<String> {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = vec![0u16; 32768];
        let mut len = buf.len() as u32;
        let result = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        );
        let _ = CloseHandle(handle);
        result
            .ok()
            .map(|_| String::from_utf16_lossy(&buf[..len as usize]))
            .and_then(|path| non_empty(&path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_inside_window_scores_high() {
        let window = ScreenRect::new(0, 0, 1000, 800);
        let selection = ScreenRect::new(100, 100, 200, 150);
        assert!(selection_confidence(window, selection) > 0.85);
    }

    #[test]
    fn non_overlapping_selection_keeps_low_confidence() {
        let window = ScreenRect::new(0, 0, 100, 100);
        let selection = ScreenRect::new(200, 200, 20, 20);
        assert_eq!(selection_confidence(window, selection), 0.25);
    }
}
