//! What the windowing environment actually lets us do.
//!
//! Snipdeck's floating snips lean on window management the way a Win32 app can
//! take for granted: put this window exactly here, keep it above everything,
//! hide it from the taskbar, tell me where it ended up. X11 grants most of
//! that; Wayland grants almost none of it, and *which* Wayland compositor is
//! running changes the answer again.
//!
//! Scattering `cfg!(target_os = ...)` and `WAYLAND_DISPLAY` probes across the
//! call sites made that impossible to reason about — the overlay, the context
//! menu and the floating windows each grew their own slightly different guess.
//! This module is the single place that decides, and it answers in terms of
//! *capabilities* rather than platform names, so call sites read as "can I
//! place this window?" instead of "am I on Wayland?".
//!
//! Detected once, at first use: a session does not change its display server
//! underneath a running process.

use std::sync::OnceLock;

/// Which display server the process is actually talking to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
// A Windows build only ever detects `Windows`; the rest are compared against.
#[cfg_attr(target_os = "windows", allow(dead_code))]
pub enum Backend {
    Windows,
    /// X11, including XWayland — from the client's side they behave the same,
    /// which is precisely why running under XWayland restores window placement.
    X11,
    Wayland,
    /// Something we could not identify. Treated as the most permissive case so
    /// an unknown environment degrades to "try it and see" rather than
    /// pre-emptively disabling features.
    Unknown,
}

/// The compositor behind a Wayland session, where it changes what is possible.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(target_os = "windows", allow(dead_code))]
pub enum Compositor {
    /// Mutter: where the Snipdeck shell extension can do what a client may
    /// not, and where Super+Alt+drag is the capture gesture.
    Gnome,
    Other,
    /// Not a Wayland session.
    NotApplicable,
}

/// Capabilities the current environment grants.
///
/// Every field is a thing Snipdeck genuinely needs somewhere, and every `false`
/// below corresponds to a behaviour that had to be redesigned rather than
/// fixed.
#[derive(Debug, Clone, Copy)]
pub struct Caps {
    pub backend: Backend,
    pub compositor: Compositor,

    /// Can a window be placed at chosen screen coordinates?
    ///
    /// Wayland: no. `Window::set_position` is silently ignored, which is why
    /// floating snips cannot be pinned where they were captured.
    pub absolute_position: bool,

    /// Can a window ask where it currently is?
    ///
    /// Wayland: no — `position()` answers 0,0. Without this a click inside a
    /// floating snip cannot be turned into a screen coordinate, which is what
    /// stopped the context menu opening at the cursor.
    pub query_own_position: bool,



    /// Can a drag be handed to the compositor to run?
    ///
    /// The one piece of window movement Wayland *does* allow
    /// (`xdg_toplevel.move`), and how floating snips stay draggable.
    pub interactive_move: bool,


    /// Is the *session* driven by a Wayland compositor, regardless of how this
    /// client happens to be connected?
    ///
    /// Deliberately different from `backend == Wayland`, and the difference
    /// matters: a client started with `WAYLAND_DISPLAY` unset inside a Wayland
    /// session talks X11 through XWayland and gets X11 window management — but
    /// the compositor is still Mutter or KWin, and global shortcuts still have
    /// to go through the portal, because GNOME does not route them to XWayland
    /// clients. Keying the shortcut backend off `backend` silently disabled
    /// every shortcut the moment the app was run under XWayland.
    ///
    /// So: window management follows how the client connects; global shortcuts
    /// follow what the compositor is.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub session_is_wayland: bool,

}

/// Detect once; a session cannot swap display servers under a running process.
pub fn caps() -> &'static Caps {
    static CACHE: OnceLock<Caps> = OnceLock::new();
    CACHE.get_or_init(|| {
        let caps = detect();
        log::info!(
            "window environment: {:?}/{:?} — position={} query_pos={} interactive_move={}",
            caps.backend,
            caps.compositor,
            caps.absolute_position,
            caps.query_own_position,
            caps.interactive_move,
        );
        caps
    })
}

#[cfg(target_os = "windows")]
fn detect() -> Caps {
    Caps {
        backend: Backend::Windows,
        compositor: Compositor::NotApplicable,
        absolute_position: true,
        query_own_position: true,
        // Windows drives moves by repositioning on pointer deltas; it has no
        // need to hand the drag over, and winit's `drag_window` is not the path
        // the rest of the Win32 floating-window behaviour is built around.
        interactive_move: false,
        session_is_wayland: false,
    }
}

#[cfg(not(target_os = "windows"))]
fn detect() -> Caps {
    let backend = detect_backend();
    // XDG_SESSION_TYPE describes the SESSION, which is exactly what is wanted
    // here and exactly what must not be used for `backend`.
    let session_is_wayland = std::env::var("XDG_SESSION_TYPE")
        .is_ok_and(|v| v.eq_ignore_ascii_case("wayland"))
        || backend == Backend::Wayland;
    let compositor = if backend == Backend::Wayland {
        detect_compositor()
    } else {
        Compositor::NotApplicable
    };

    match backend {
        Backend::Wayland => Caps {
            backend,
            compositor,
            // Neither exists in the core protocol for a plain toplevel,
            // whatever the compositor.
            absolute_position: false,
            query_own_position: false,
            interactive_move: true,
            session_is_wayland,
        },
        // X11 and XWayland: the classic EWMH world, where windows are placed
        // and located as asked.
        Backend::X11 | Backend::Unknown => Caps {
            backend,
            compositor,
            absolute_position: true,
            query_own_position: true,
            interactive_move: true,
            session_is_wayland,
        },
        Backend::Windows => unreachable!("handled by the windows cfg"),
    }
}

#[cfg(not(target_os = "windows"))]
fn detect_backend() -> Backend {
    // A Mac has neither, whatever the environment says: XQuartz sets DISPLAY
    // for every program in the session, and Snipdeck took itself for an X11
    // client there.
    if cfg!(target_os = "macos") {
        return Backend::Unknown;
    }
    // WAYLAND_DISPLAY is the deciding signal, not XDG_SESSION_TYPE: a client
    // launched with WAYLAND_DISPLAY unset inside a Wayland session talks X11
    // through XWayland and gets X11 semantics, which is exactly what we must
    // report. XDG_SESSION_TYPE would still say "wayland" and mislead.
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    if wayland {
        return Backend::Wayland;
    }
    if std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty()) {
        return Backend::X11;
    }
    Backend::Unknown
}

#[cfg(not(target_os = "windows"))]
fn detect_compositor() -> Compositor {
    let desktop = std::env::var("XDG_CURRENT_DESKTOP")
        .or_else(|_| std::env::var("XDG_SESSION_DESKTOP"))
        .unwrap_or_default();
    compositor_for(&desktop)
}

/// `XDG_CURRENT_DESKTOP` can be a list ("ubuntu:GNOME", "pop:GNOME").
#[cfg(not(target_os = "windows"))]
fn compositor_for(desktop: &str) -> Compositor {
    if desktop.to_ascii_lowercase().contains("gnome") {
        Compositor::Gnome
    } else {
        Compositor::Other
    }
}

#[cfg(all(test, not(target_os = "windows")))]
mod tests {
    use super::*;

    #[test]
    fn gnome_is_recognised_inside_a_desktop_list() {
        assert_eq!(compositor_for("ubuntu:GNOME"), Compositor::Gnome);
        assert_eq!(compositor_for("GNOME"), Compositor::Gnome);
        assert_eq!(compositor_for("KDE"), Compositor::Other);
        assert_eq!(compositor_for(""), Compositor::Other);
    }
}

/// Give a framed window a dark or light title bar.
///
/// Slint takes the frame's colours from the desktop's light/dark preference,
/// not from the window it frames: the annotation and collage editors, dark
/// whatever the desktop says, wore a white title bar on a light desktop. Call
/// after every `show()` — on Wayland a hidden window is destroyed and the next
/// show builds a new one. A window shown during this turn of the event loop
/// has no native window until the next turn, so it is tried again then.
///
/// On macOS it also paints the frame at all: see [`opaque_frame`].
pub fn set_frame_theme<C: slint::ComponentHandle + 'static>(c: &C, dark: bool) {
    use i_slint_backend_winit::winit::window::Theme;
    use i_slint_backend_winit::WinitWindowAccessor;
    let want = if dark { Theme::Dark } else { Theme::Light };
    let apply = move |w: &slint::Window| {
        w.with_winit_window(|native| {
            opaque_frame(native);
            if native.theme() != Some(want) {
                native.set_theme(Some(want));
            }
        })
        .is_some()
    };
    if !apply(c.window()) {
        let weak = c.as_weak();
        slint::Timer::single_shot(std::time::Duration::ZERO, move || {
            if let Some(c) = weak.upgrade() {
                apply(c.window());
            }
        });
    }
}

/// Give a framed window back its title bar on macOS.
///
/// Slint 1.16 creates every window transparent, for the frameless ones that
/// need it (the overlay, the menus). On macOS winit makes a window transparent
/// by clearing the NSWindow's background colour, and AppKit then leaves the
/// whole frame unpainted, the native title bar included: the gallery's traffic
/// lights hung over whatever was behind the window. `set_transparent(false)`
/// puts the background colour back. Slint 1.19 does this itself, asking for
/// transparency only for a translucent or frameless window. Framed windows
/// only; nothing to do on other systems, where the frame is the system's.
pub fn opaque_frame(native: &i_slint_backend_winit::winit::window::Window) {
    #[cfg(target_os = "macos")]
    native.set_transparent(false);
    #[cfg(not(target_os = "macos"))]
    let _ = native;
}

/// Spread the snip overlay over the whole screen it is on, the menu bar and
/// the Dock included, on the Space in front, and give it the keyboard.
///
/// Instead of fullscreen, on macOS: winit's fullscreen is the system's own,
/// which moves the window to a Space of its own, so every snip slid the whole
/// screen sideways to a new desktop and back again when it ended. A
/// borderless window the size of the screen does without it. AlwaysOnTop
/// (winit's "floating" level, 3) would leave the menu bar (24) and the Dock
/// (20) over it, live over the frozen picture and taking the clicks along
/// the edges, so the window goes to the pop-up menu level, 101, above both.
/// It joins every Space, so it comes up on the one in front, over a
/// fullscreen app too, rather than calling the user back to the Space it was
/// first shown on.
///
/// Call after every `show()`; nothing else may set the level afterwards
/// (`keep_above` would put it back to 3). The frame does not stay put by
/// itself: see [`keep_covering`].
#[cfg(target_os = "macos")]
pub fn cover_screen(native: &i_slint_backend_winit::winit::window::Window) {
    use objc2::msg_send;
    /// NSPopUpMenuWindowLevel.
    const LEVEL: isize = 101;
    /// NSWindowCollectionBehavior: CanJoinAllSpaces | Stationary |
    /// IgnoresCycle | FullScreenAuxiliary.
    const BEHAVIOUR: usize = (1 << 0) | (1 << 4) | (1 << 6) | (1 << 8);

    // Esc reaches the overlay before any click, as when fullscreen brought
    // Snipdeck to the front.
    native.focus_window();
    let Some(window) = appkit::ns_window(native) else {
        return;
    };
    // SAFETY: NSWindow's own selectors with AppKit's argument types, on the
    // main thread (winit hands its window out nowhere else).
    unsafe {
        let _: () = msg_send![window, setLevel: LEVEL];
        let _: () = msg_send![window, setCollectionBehavior: BEHAVIOUR];
    }
    appkit::fill_screen(window);
}

/// Put the overlay back over its whole screen if it has moved. Every tick
/// while it is up.
///
/// The frame `cover_screen` sets is moved 62 px down soon after, on a 1440 px
/// screen with a 30 px menu bar, so the frozen picture sat that much below
/// the real screen and the pointer. A bare AppKit window given the same
/// level, frame and behaviour stays where it is put, so the move comes from
/// the window's own toolkit, after the window is shown. Checking costs two
/// frame queries; nothing is set while the frame is right.
#[cfg(target_os = "macos")]
pub fn keep_covering(native: &i_slint_backend_winit::winit::window::Window) {
    if let Some(window) = appkit::ns_window(native) {
        appkit::fill_screen(window);
    }
}

/// Milliseconds since the first call, for ordering the overlay's debug lines
/// (the log's own timestamps are whole seconds).
#[cfg(target_os = "macos")]
pub fn since_start_ms() -> u128 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_millis()
}

/// The few AppKit calls the overlay needs, which winit does not make.
#[cfg(target_os = "macos")]
mod appkit {
    use objc2::encode::{Encode, Encoding};
    use objc2::msg_send;
    use objc2::runtime::AnyObject;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    /// CGRect: origin x and y, then width and height. AppKit's frames have a
    /// bottom-left origin.
    #[repr(C)]
    #[derive(Clone, Copy, PartialEq, Debug)]
    struct CgRect(f64, f64, f64, f64);
    // SAFETY: the layout of CGRect { CGPoint origin; CGSize size; } with
    // 64-bit CGFloat, under AppKit's own type names.
    unsafe impl Encode for CgRect {
        const ENCODING: Encoding = Encoding::Struct(
            "CGRect",
            &[
                Encoding::Struct("CGPoint", &[f64::ENCODING, f64::ENCODING]),
                Encoding::Struct("CGSize", &[f64::ENCODING, f64::ENCODING]),
            ],
        );
    }

    /// The NSWindow behind a winit window.
    pub(super) fn ns_window(
        native: &i_slint_backend_winit::winit::window::Window,
    ) -> Option<*mut AnyObject> {
        let handle = native.window_handle().ok()?;
        let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
            return None;
        };
        let view = appkit.ns_view.as_ptr().cast::<AnyObject>();
        // SAFETY: `ns_view` is this window's live NSView, handed out on the
        // main thread; `-[NSView window]` takes nothing and returns the window.
        let window: *mut AnyObject = unsafe { msg_send![view, window] };
        (!window.is_null()).then_some(window)
    }

    /// Give `window` its screen's frame if it does not have it already.
    pub(super) fn fill_screen(window: *mut AnyObject) {
        // SAFETY: NSWindow's and NSScreen's own selectors with AppKit's
        // argument and return types, on the main thread.
        unsafe {
            let screen: *mut AnyObject = msg_send![window, screen];
            if screen.is_null() {
                return;
            }
            let want: CgRect = msg_send![screen, frame];
            let have: CgRect = msg_send![window, frame];
            if have != want {
                let mask: usize = msg_send![window, styleMask];
                let visible: bool = msg_send![window, isVisible];
                let _: () = msg_send![window, setFrame: want, display: true];
                log::debug!(
                    "overlay: frame {have:?} put back on its screen's, {want:?} \
                     (style mask {mask:#x}, visible {visible}, t+{} ms)",
                    super::since_start_ms()
                );
            }
        }
    }
}

/// Put a just-shown always-on-top window above the others on X11. Call after
/// every `show()` of a window whose `.slint` says `always-on-top`.
///
/// winit asks for `_NET_WM_STATE_ABOVE` once, when it creates the window — and
/// Slint creates windows hidden, so the request reaches the window manager
/// before the window is mapped, and EWMH has the window manager ignore a state
/// message for a window it does not manage yet. Mutter does: the snips came up
/// as ordinary windows and went behind whatever was clicked next. Slint only
/// repeats the request when `always-on-top` changes, which it never does. A
/// window hidden and shown again is withdrawn and loses the state as well.
///
/// Sent after the map request, so the window manager reads them in that order.
/// Again on the next turn, for a window whose native window is created there.
/// Nothing to do on Wayland, where the level travels with the surface, or on
/// Windows, where it is a window style.
pub fn keep_above<C: slint::ComponentHandle + 'static>(c: &C) {
    if !matches!(caps().backend, Backend::X11 | Backend::Unknown) {
        return;
    }
    use i_slint_backend_winit::winit::window::WindowLevel;
    use i_slint_backend_winit::WinitWindowAccessor;
    let apply = |w: &slint::Window| {
        w.with_winit_window(|native| native.set_window_level(WindowLevel::AlwaysOnTop));
    };
    apply(c.window());
    let weak = c.as_weak();
    slint::Timer::single_shot(std::time::Duration::from_millis(50), move || {
        if let Some(c) = weak.upgrade() {
            apply(c.window());
        }
    });
}

/// Keep a just-shown snip out of the taskbar and the pager on X11, unless the
/// user asked for snips to be listed. Call after `show()`, as `keep_above`.
///
/// winit sets no `_NET_WM_STATE_SKIP_TASKBAR` on X11, so every snip was a
/// taskbar button on Xfce and on GNOME's X11 session. The state is asked for
/// the way EWMH says: a client message to the root window, once the window is
/// mapped. Snipdeck's own connection sends it — winit's is not reachable.
#[cfg(target_os = "linux")]
pub fn x11_skip_taskbar<C: slint::ComponentHandle + 'static>(c: &C) {
    if !matches!(caps().backend, Backend::X11 | Backend::Unknown) {
        return;
    }
    let apply = |w: &slint::Window| {
        if let Some(xid) = x11_window_id(w) {
            if let Err(e) = x11::skip_taskbar(xid) {
                log::debug!("could not keep window {xid:#x} out of the taskbar: {e}");
            }
        }
    };
    apply(c.window());
    let weak = c.as_weak();
    slint::Timer::single_shot(std::time::Duration::from_millis(50), move || {
        if let Some(c) = weak.upgrade() {
            apply(c.window());
        }
    });
}

#[cfg(target_os = "linux")]
fn x11_window_id(w: &slint::Window) -> Option<u32> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let handle = w.window_handle();
    match handle.window_handle().ok()?.as_raw() {
        RawWindowHandle::Xlib(h) => u32::try_from(h.window).ok(),
        RawWindowHandle::Xcb(h) => Some(h.window.get()),
        _ => None,
    }
}

#[cfg(target_os = "linux")]
mod x11 {
    use std::sync::OnceLock;
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{
        ClientMessageEvent, ConnectionExt, EventMask, Window,
    };
    use x11rb::rust_connection::RustConnection;

    struct Conn {
        conn: RustConnection,
        root: Window,
        state: u32,
        skip_taskbar: u32,
        skip_pager: u32,
    }

    /// One connection for the life of the process, opened on first use.
    fn conn() -> Option<&'static Conn> {
        static CONN: OnceLock<Option<Conn>> = OnceLock::new();
        CONN.get_or_init(|| {
            let open = || -> Result<Conn, Box<dyn std::error::Error>> {
                let (conn, screen) = x11rb::connect(None)?;
                let root = conn.setup().roots[screen].root;
                let atom = |name: &str| -> Result<u32, Box<dyn std::error::Error>> {
                    Ok(conn.intern_atom(false, name.as_bytes())?.reply()?.atom)
                };
                Ok(Conn {
                    state: atom("_NET_WM_STATE")?,
                    skip_taskbar: atom("_NET_WM_STATE_SKIP_TASKBAR")?,
                    skip_pager: atom("_NET_WM_STATE_SKIP_PAGER")?,
                    root,
                    conn,
                })
            };
            open().map_err(|e| log::debug!("no X11 connection of our own: {e}")).ok()
        })
        .as_ref()
    }

    pub fn skip_taskbar(window: Window) -> Result<(), Box<dyn std::error::Error>> {
        let Some(c) = conn() else { return Ok(()) };
        // _NET_WM_STATE_ADD, two properties, source indication "application".
        let event = ClientMessageEvent::new(
            32,
            window,
            c.state,
            [1, c.skip_taskbar, c.skip_pager, 1, 0],
        );
        c.conn.send_event(
            false,
            c.root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            event,
        )?;
        c.conn.flush()?;
        Ok(())
    }
}
