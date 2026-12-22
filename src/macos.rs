//! What Snipdeck asks of macOS itself, where winit and Slint have no call for
//! it: the menu bar icon, the ways back to a hidden window, the Screen
//! Recording permission, the pointer's place and the system colour picker.
//!
//! Everything that touches AppKit runs on the main thread, which is Slint's.

use std::cell::RefCell;

use crossbeam_channel::Sender;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Bool, Imp, NSObject, NSObjectProtocol, Sel};
use objc2::{define_class, msg_send, sel, AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSColor, NSColorSampler, NSColorSpace, NSControlStateValueOff,
    NSControlStateValueOn, NSImage, NSMenu, NSMenuItem, NSStatusBar, NSStatusItem,
    NSVariableStatusItemLength,
};
use objc2_foundation::{
    ns_string, NSData, NSDistributedNotificationCenter, NSNotificationSuspensionBehavior, NSSize,
    NSString,
};

use crate::tray::TrayCommand;

// ---- The menu bar icon, and the ways back to a hidden window --------------

/// The menu's lines, by item tag. The words are the other trays' own, so every
/// language already has them.
const TAG_SHOW: isize = 1;
const TAG_NEW_SNIP: isize = 2;
const TAG_AUTOSTART: isize = 3;
const TAG_EXIT: isize = 4;

fn title_of(tag: isize) -> Option<String> {
    Some(match tag {
        TAG_SHOW => crate::i18n::t("Show Snipdeck"),
        TAG_NEW_SNIP => crate::i18n::t("New Snip"),
        TAG_AUTOSTART => crate::i18n::t("Launch at Login"),
        TAG_EXIT => crate::i18n::t("Exit"),
        _ => return None,
    })
}

define_class!(
    // SAFETY: NSObject asks nothing of its subclasses, and this one has no
    // `Drop`.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "SnipdeckCommandTarget"]
    #[ivars = Sender<TrayCommand>]
    /// Receives the menu's clicks and a second launch's "show yourself", and
    /// passes them on as the tray commands `main` drains.
    struct CommandTarget;

    impl CommandTarget {
        #[unsafe(method(snipdeckShow:))]
        fn show(&self, _sender: Option<&AnyObject>) {
            self.deliver(TrayCommand::Show);
        }

        #[unsafe(method(snipdeckNewSnip:))]
        fn new_snip(&self, _sender: Option<&AnyObject>) {
            self.deliver(TrayCommand::NewSnip);
        }

        #[unsafe(method(snipdeckToggleAutostart:))]
        fn toggle_autostart(&self, _sender: Option<&AnyObject>) {
            self.deliver(TrayCommand::ToggleAutostart);
        }

        #[unsafe(method(snipdeckExit:))]
        fn exit(&self, _sender: Option<&AnyObject>) {
            self.deliver(TrayCommand::Exit);
        }

        /// AppKit asks this of every item each time the menu opens. The check
        /// mark and the words are brought up to date here: launch-at-login is
        /// also switched in the gallery, and the language can change while the
        /// app runs.
        #[unsafe(method(validateMenuItem:))]
        fn validate_menu_item(&self, item: &NSMenuItem) -> bool {
            if let Some(title) = title_of(item.tag()) {
                item.setTitle(&NSString::from_str(&title));
            }
            if item.tag() == TAG_AUTOSTART {
                item.setState(if crate::autostart::is_enabled() {
                    NSControlStateValueOn
                } else {
                    NSControlStateValueOff
                });
            }
            true
        }
    }

    // SAFETY: NSObjectProtocol has no requirements beyond NSObject's.
    unsafe impl NSObjectProtocol for CommandTarget {}
);

impl CommandTarget {
    fn new(mtm: MainThreadMarker, tx: Sender<TrayCommand>) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(tx);
        // SAFETY: `-[NSObject init]` takes nothing and returns the object.
        unsafe { msg_send![super(this), init] }
    }

    fn deliver(&self, command: TrayCommand) {
        let _ = self.ivars().send(command);
        crate::pump::wake();
    }
}

/// Kept for the life of the process: letting go of the status item takes the
/// icon off the menu bar, and neither the menu nor the notification centre
/// holds on to the target.
struct MenuBar {
    target: Retained<CommandTarget>,
    _item: Retained<NSStatusItem>,
}

thread_local! {
    static MENU_BAR: RefCell<Option<MenuBar>> = const { RefCell::new(None) };
}

/// Put the icon on the menu bar, and listen for the Dock and for a second
/// launch. Call on the main thread once the event loop runs: AppKit draws no
/// status item for an application that has not finished launching.
pub fn install_menu_bar(tx: Sender<TrayCommand>) {
    let Some(mtm) = MainThreadMarker::new() else {
        log::warn!("menu bar icon: not on the main thread");
        return;
    };
    let target = CommandTarget::new(mtm, tx);

    let menu = NSMenu::new(mtm);
    let add = |tag: isize, action: Sel| {
        let title = NSString::from_str(&title_of(tag).unwrap_or_default());
        // SAFETY: `action` is one of the target's own methods, each taking the
        // sender as AppKit passes it.
        let item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &title,
                Some(action),
                ns_string!(""),
            )
        };
        item.setTag(tag);
        // SAFETY: the target outlives the item; both live in `MENU_BAR`.
        unsafe { item.setTarget(Some(&target)) };
        menu.addItem(&item);
    };
    add(TAG_SHOW, sel!(snipdeckShow:));
    add(TAG_NEW_SNIP, sel!(snipdeckNewSnip:));
    menu.addItem(&NSMenuItem::separatorItem(mtm));
    add(TAG_AUTOSTART, sel!(snipdeckToggleAutostart:));
    menu.addItem(&NSMenuItem::separatorItem(mtm));
    add(TAG_EXIT, sel!(snipdeckExit:));

    let item = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
    if let Some(button) = item.button(mtm) {
        match menu_bar_image() {
            Some(image) => button.setImage(Some(&image)),
            // Never an empty, invisible item.
            None => button.setTitle(ns_string!("Snipdeck")),
        }
        button.setToolTip(Some(ns_string!("Snipdeck")));
    }
    item.setMenu(Some(&menu));

    listen_for_second_launch(&target);
    MENU_BAR.with(|m| *m.borrow_mut() = Some(MenuBar { target, _item: item }));
    install_reopen_handler(mtm);
    log::info!("menu bar icon installed");
}

/// The tray glyph the other systems use, as a template image: macOS keeps its
/// shape and picks the colour, dark on a light menu bar and light on a dark
/// one. 32 px for 16 points, so it is sharp on a Retina screen.
fn menu_bar_image() -> Option<Retained<NSImage>> {
    const RGBA: &[u8] = include_bytes!("../assets/tray_32.rgba");
    let glyph = image::RgbaImage::from_raw(32, 32, RGBA.to_vec())?;
    let mut png = Vec::new();
    glyph
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .ok()?;
    let image = NSImage::initWithData(NSImage::alloc(), &NSData::with_bytes(&png))?;
    image.setSize(NSSize::new(16.0, 16.0));
    image.setTemplate(true);
    Some(image)
}

/// Whether a closed main window can be brought back: by the menu bar icon, or
/// by the Dock icon beside it.
pub fn menu_bar_ready() -> bool {
    MENU_BAR.with(|m| m.borrow().is_some())
}

/// Answer a click on the Dock icon, and opening an already running Snipdeck
/// from Finder or Spotlight.
///
/// macOS reports both to the application's delegate, which is winit's, and
/// winit does not implement the call: with the window closed, clicking the
/// Dock icon did nothing. The method is added to winit's class rather than the
/// delegate replaced, because winit finds its own state through the delegate.
fn install_reopen_handler(mtm: MainThreadMarker) {
    unsafe extern "C-unwind" fn reopen(
        _this: *mut AnyObject,
        _cmd: Sel,
        _app: *mut AnyObject,
        _has_visible_windows: Bool,
    ) -> Bool {
        // The flag counts a floating snip as a window, so it cannot say
        // whether the gallery is up. Showing a shown gallery only brings it
        // forward, which is what the click asked for.
        MENU_BAR.with(|m| {
            if let Ok(m) = m.try_borrow() {
                if let Some(m) = m.as_ref() {
                    m.target.deliver(TrayCommand::Show);
                }
            }
        });
        Bool::NO // handled here; AppKit has nothing left to open
    }

    let app = NSApplication::sharedApplication(mtm);
    // SAFETY: `delegate` returns the delegate or nil. `reopen` has the
    // signature the encoding declares — BOOL (id self, SEL, id, BOOL) — and
    // `class_addMethod` leaves an existing method alone and says so.
    unsafe {
        let delegate: Option<Retained<AnyObject>> = msg_send![&app, delegate];
        let Some(delegate) = delegate else {
            log::warn!("no application delegate; the Dock icon will not reopen the window");
            return;
        };
        let selector = sel!(applicationShouldHandleReopen:hasVisibleWindows:);
        let class: *const AnyClass = delegate.class();
        let encoding = format!("{0}@:@{0}", <Bool as objc2::Encode>::ENCODING);
        let encoding = std::ffi::CString::new(encoding).expect("no NUL in a type encoding");
        let imp: Imp = std::mem::transmute(
            reopen as unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject, Bool) -> Bool,
        );
        let added = objc2::ffi::class_addMethod(class.cast_mut(), selector, imp, encoding.as_ptr());
        if !added.as_bool() {
            log::info!("the application delegate already handles reopening");
            return;
        }
        // AppKit may have noted at `setDelegate:` which calls the delegate
        // answers; setting it again has it look once more. winit keeps the
        // delegate alive itself.
        let _: () = msg_send![&app, setDelegate: std::ptr::null::<AnyObject>()];
        let _: () = msg_send![&app, setDelegate: &*delegate];
    }
}

/// A second launch's message to the running Snipdeck: "show yourself".
fn show_message() -> &'static NSString {
    ns_string!("com.revisetouch.Snipdeck.ShowRunningInstance")
}

fn listen_for_second_launch(target: &CommandTarget) {
    // SAFETY: the target answers the selector and stays alive in `MENU_BAR`.
    // Delivered at once: by default these wait until the application is
    // active, and a hidden Snipdeck never is.
    unsafe {
        NSDistributedNotificationCenter::defaultCenter()
            .addObserver_selector_name_object_suspensionBehavior(
                target,
                sel!(snipdeckShow:),
                Some(show_message()),
                None,
                NSNotificationSuspensionBehavior::DeliverImmediately,
            );
    }
}

/// Ask the Snipdeck that is already running to show its window — the macOS
/// side of `bus_service::show_running_instance`, for a bare binary started
/// twice. (Opening an app bundle again never gets this far: macOS tells the
/// running one, see [`install_reopen_handler`].)
pub fn show_running_instance() {
    // SAFETY: plain strings and no user info.
    unsafe {
        NSDistributedNotificationCenter::defaultCenter()
            .postNotificationName_object_userInfo_deliverImmediately(
                show_message(),
                None,
                None,
                true,
            );
    }
}

/// Bring the gallery to the front, out of the Dock if it was minimised there.
/// `show()` alone leaves it behind the application in use, and a minimised
/// window minimised.
pub fn focus_main_window() {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let app = NSApplication::sharedApplication(mtm);
    #[allow(deprecated)] // `activate` waits for the active app to yield
    app.activateIgnoringOtherApps(true);
    for window in app.windows().iter() {
        if window.title().to_string() == "Snipdeck" {
            if window.isMiniaturized() {
                window.deminiaturize(None);
            }
            window.makeKeyAndOrderFront(None);
        }
    }
}

// ---- Screen Recording permission ------------------------------------------

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGRequestScreenCaptureAccess() -> bool;
    fn CGEventCreate(source: *const std::ffi::c_void) -> *const std::ffi::c_void;
    fn CGEventGetLocation(event: *const std::ffi::c_void) -> Point;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(object: *const std::ffi::c_void);
}

/// May Snipdeck see other applications' windows? If not, macOS has already
/// been asked to put its question to the user when this returns.
///
/// Without the permission a capture does not fail: macOS hands back the
/// wallpaper and Snipdeck's own windows with everything else left out, so
/// every snip silently came out as a piece of the desktop picture. macOS asks
/// the user once; after a refusal the request does nothing, and only System
/// Settings can change the answer. An answer given while the app runs counts
/// from its next start.
pub fn screen_capture_allowed() -> bool {
    // SAFETY: no arguments, no preconditions.
    if unsafe { CGPreflightScreenCaptureAccess() } {
        return true;
    }
    log::warn!("no Screen Recording permission; asking macOS for it");
    // SAFETY: as above.
    unsafe { CGRequestScreenCaptureAccess() }
}

// ---- The pointer ----------------------------------------------------------

/// CGPoint.
#[repr(C)]
#[derive(Clone, Copy)]
struct Point {
    x: f64,
    y: f64,
}

/// Where the pointer is, in the points macOS lays its displays out in: origin
/// at the main display's top-left corner, y downwards. The space of xcap's
/// monitor rectangles, not of any one screen's pixels.
pub fn cursor_point() -> Option<(i32, i32)> {
    // SAFETY: a null source is allowed and gives an event holding the current
    // pointer position; the event is released once, after its last use.
    unsafe {
        let event = CGEventCreate(std::ptr::null());
        if event.is_null() {
            return None;
        }
        let at = CGEventGetLocation(event);
        CFRelease(event);
        Some((at.x.floor() as i32, at.y.floor() as i32))
    }
}

// ---- The colour picker ----------------------------------------------------

/// macOS' own colour picker: a loupe under the pointer, a click picks, Esc
/// calls it off. `done` gets the colour in sRGB, or `None` when called off, on
/// the main thread. Needs no permission.
pub fn pick_color(done: impl Fn(Option<[u8; 3]>) + 'static) {
    let sampler = NSColorSampler::new();
    // The block holds the sampler, and the sampler the block until it has
    // answered: neither goes away while the loupe is up.
    let keep = sampler.clone();
    let handler = block2::RcBlock::new(move |color: *mut NSColor| {
        let _ = &keep;
        // SAFETY: AppKit passes a live NSColor, or nil when called off.
        done(unsafe { color.as_ref() }.and_then(srgb));
    });
    // SAFETY: the block takes the one nullable NSColor the method documents.
    unsafe { sampler.showSamplerWithSelectionHandler(&handler) };
}

/// A colour's sRGB bytes. The sampler answers in the display's own space, and
/// reading its components as they are would give numbers no other program
/// shows for that pixel.
fn srgb(color: &NSColor) -> Option<[u8; 3]> {
    let color = color.colorUsingColorSpace(&NSColorSpace::sRGBColorSpace())?;
    let byte = |v: f64| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    Some([
        byte(color.redComponent()),
        byte(color.greenComponent()),
        byte(color.blueComponent()),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_menu_bar_glyph_decodes_as_a_template() {
        let image = menu_bar_image().expect("the glyph is a valid image");
        assert!(image.isTemplate());
        assert_eq!(image.size().width, 16.0);
    }

    #[test]
    fn srgb_colours_keep_their_bytes() {
        let color = NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 0.5, 0.0, 1.0);
        assert_eq!(srgb(&color), Some([255, 128, 0]));
    }
}
