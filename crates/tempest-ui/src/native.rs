//! The parts of the desktop that GPUI does not reach: the Dock badge,
//! notifications, sounds, and the phone daemon's login item.
//!
//! Notifications go to the notification centre (UNUserNotificationCenter,
//! through GPUI) when the app runs from its bundle: the banners are
//! Tempest's, can be withdrawn, and bring their tab forward when clicked
//! (see `main.rs`). Permission is asked for at startup, as tempest2 did:
//! a banner posted while the question is still open is never shown, so
//! asking with the first one would lose it. If it is refused, nothing is
//! shown. An unbundled run (`cargo run`,
//! `target/release/tempest-app`) has no bundle identifier, and the centre
//! aborts such a process, so those fall back to `osascript`, whose banners
//! macOS credits to Script Editor: clicking one opens Script Editor.

use std::process::{Command, Stdio};

use gpui_kit::{App, SystemNotification};

/// Run a short helper program without waiting on the calling thread.
fn run_detached(mut command: Command) {
    command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    std::thread::spawn(move || {
        let _ = command.status();
    });
}

/// Set the Dock icon's badge; empty clears it. Main thread only.
#[cfg(target_os = "macos")]
pub fn set_dock_badge(label: &str) {
    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send};

    let Ok(text) = std::ffi::CString::new(label) else {
        return;
    };
    // SAFETY: plain AppKit calls on the main thread, with a valid C string
    // that outlives the call. `setBadgeLabel:` accepts nil.
    unsafe {
        let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        let tile: *mut AnyObject = msg_send![app, dockTile];
        let badge: *mut AnyObject = if label.is_empty() {
            std::ptr::null_mut()
        } else {
            msg_send![class!(NSString), stringWithUTF8String: text.as_ptr()]
        };
        let _: () = msg_send![tile, setBadgeLabel: badge];
    }
}

#[cfg(not(target_os = "macos"))]
pub fn set_dock_badge(_label: &str) {}

/// Put the app's windows in front of other apps' without making the app
/// active, so that they are drawn and nothing typed goes to them. For
/// smoke runs. Main thread only.
#[cfg(target_os = "macos")]
pub fn show_windows_without_focus() {
    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send};

    // SAFETY: plain AppKit calls on the main thread; `windows` is an
    // NSArray whose objects are NSWindows.
    unsafe {
        let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        let windows: *mut AnyObject = msg_send![app, windows];
        let count: usize = msg_send![windows, count];
        for index in 0..count {
            let window: *mut AnyObject = msg_send![windows, objectAtIndex: index];
            let _: () = msg_send![window, orderFrontRegardless];
        }
    }
}

#[cfg(not(target_os = "macos"))]
pub fn show_windows_without_focus() {}

/// Press each of the app's windows' close buttons, as a person would: the
/// window is asked whether it should close. For smoke runs. Main thread only.
#[cfg(target_os = "macos")]
pub fn press_close_buttons() {
    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send};

    // SAFETY: plain AppKit calls on the main thread; `windows` is an
    // NSArray whose objects are NSWindows. The array is copied first, as
    // closing a window changes the app's own.
    unsafe {
        let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        let windows: *mut AnyObject = msg_send![app, windows];
        let windows: *mut AnyObject = msg_send![windows, copy];
        let count: usize = msg_send![windows, count];
        for index in 0..count {
            let window: *mut AnyObject = msg_send![windows, objectAtIndex: index];
            let _: () = msg_send![window, performClose: std::ptr::null_mut::<AnyObject>()];
        }
        let _: () = msg_send![windows, release];
    }
}

#[cfg(not(target_os = "macos"))]
pub fn press_close_buttons() {}

/// The phone daemon's registration with launchd, through `SMAppService`
/// (macOS 13+). The agent's plist is in the bundle's
/// `Contents/Library/LaunchAgents` (`scripts/bundle.sh`). These calls may
/// wait on a system service: never on the main thread.
#[cfg(target_os = "macos")]
pub mod login_item {
    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send};
    use tempest_core::companion::Registration;

    #[link(name = "ServiceManagement", kind = "framework")]
    unsafe extern "C" {}

    /// `SMAppService.agent(plistName:)`, autoreleased.
    fn service(plist: &str) -> Option<*mut AnyObject> {
        let name = std::ffi::CString::new(plist).ok()?;
        // SAFETY: plain Foundation and ServiceManagement calls with a valid
        // C string; the objects returned are autoreleased and used inside
        // the caller's autorelease pool.
        unsafe {
            let name: *mut AnyObject =
                msg_send![class!(NSString), stringWithUTF8String: name.as_ptr()];
            let service: *mut AnyObject =
                msg_send![class!(SMAppService), agentServiceWithPlistName: name];
            (!service.is_null()).then_some(service)
        }
    }

    fn registration_of(service: *mut AnyObject) -> Registration {
        // SAFETY: `service` is a live SMAppService; `status` is an NSInteger.
        let status: isize = unsafe { msg_send![service, status] };
        match status {
            0 => Registration::NotRegistered,
            1 => Registration::Enabled,
            2 => Registration::RequiresApproval,
            _ => Registration::NotFound,
        }
    }

    /// An NSError's description.
    fn describe(error: *mut AnyObject) -> String {
        if error.is_null() {
            return "macOS gave no reason".into();
        }
        // SAFETY: `error` is a live NSError; `UTF8String` points into the
        // description, which lives as long as the autorelease pool.
        unsafe {
            let text: *mut AnyObject = msg_send![error, localizedDescription];
            let utf8: *const std::ffi::c_char = msg_send![text, UTF8String];
            if utf8.is_null() {
                return "macOS gave no reason".into();
            }
            std::ffi::CStr::from_ptr(utf8).to_string_lossy().into_owned()
        }
    }

    pub fn status(plist: &str) -> Registration {
        objc2::rc::autoreleasepool(|_| {
            service(plist).map_or(Registration::NotFound, registration_of)
        })
    }

    /// Register the agent, which starts it (it is `RunAtLoad`). Returns the
    /// registration afterwards, which may be "requires approval".
    pub fn register(plist: &str) -> Result<Registration, String> {
        objc2::rc::autoreleasepool(|_| {
            let service = service(plist).ok_or("Could not ask macOS for the login item")?;
            let mut error: *mut AnyObject = std::ptr::null_mut();
            // SAFETY: `registerAndReturnError:` takes an out-pointer to an
            // autoreleased NSError.
            let ok: bool = unsafe { msg_send![service, registerAndReturnError: &mut error] };
            let now = registration_of(service);
            // Registered but waiting for the user's approval is reported as
            // an error too; it is a state, not a failure.
            if ok || now == Registration::RequiresApproval || now == Registration::Enabled {
                Ok(now)
            } else {
                Err(describe(error))
            }
        })
    }

    /// Unregister it, which stops it.
    pub fn unregister(plist: &str) -> Result<(), String> {
        objc2::rc::autoreleasepool(|_| {
            let service = service(plist).ok_or("Could not ask macOS for the login item")?;
            let mut error: *mut AnyObject = std::ptr::null_mut();
            // SAFETY: as in `register`.
            let ok: bool = unsafe { msg_send![service, unregisterAndReturnError: &mut error] };
            if ok || registration_of(service) == Registration::NotRegistered {
                Ok(())
            } else {
                Err(describe(error))
            }
        })
    }

    /// System Settings → General → Login Items, where the user allows it.
    pub fn open_login_items_settings() {
        // SAFETY: a class method with no arguments.
        unsafe {
            let _: () = msg_send![class!(SMAppService), openSystemSettingsLoginItems];
        }
    }
}

#[cfg(not(target_os = "macos"))]
pub mod login_item {
    use tempest_core::companion::Registration;

    pub fn status(_plist: &str) -> Registration {
        Registration::NotFound
    }

    pub fn register(_plist: &str) -> Result<Registration, String> {
        Err("The phone daemon runs only on macOS".into())
    }

    pub fn unregister(_plist: &str) -> Result<(), String> {
        Ok(())
    }

    pub fn open_login_items_settings() {}
}

/// How notifications reach the screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Route {
    /// The notification centre, as the app whose bundle this is.
    Centre,
    /// `osascript`, for a run outside a bundle.
    Osascript,
    /// Nowhere: not macOS.
    None,
}

fn route_for(macos: bool, bundle_identifier: Option<&str>) -> Route {
    match (macos, bundle_identifier) {
        (false, _) => Route::None,
        (true, Some(identifier)) if !identifier.is_empty() => Route::Centre,
        (true, _) => Route::Osascript,
    }
}

/// The main bundle's identifier, if the app runs from a bundle.
#[cfg(target_os = "macos")]
fn bundle_identifier() -> Option<String> {
    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send};

    // SAFETY: NSBundle is safe from any thread; `UTF8String` points into
    // the NSString, which the bundle keeps for the life of the process.
    unsafe {
        let bundle: *mut AnyObject = msg_send![class!(NSBundle), mainBundle];
        if bundle.is_null() {
            return None;
        }
        let identifier: *mut AnyObject = msg_send![bundle, bundleIdentifier];
        if identifier.is_null() {
            return None;
        }
        let text: *const std::ffi::c_char = msg_send![identifier, UTF8String];
        (!text.is_null()).then(|| std::ffi::CStr::from_ptr(text).to_string_lossy().into_owned())
    }
}

#[cfg(not(target_os = "macos"))]
fn bundle_identifier() -> Option<String> {
    None
}

fn route() -> Route {
    static ROUTE: std::sync::OnceLock<Route> = std::sync::OnceLock::new();
    *ROUTE.get_or_init(|| route_for(cfg!(target_os = "macos"), bundle_identifier().as_deref()))
}

/// The banner, posted on quitting, that says sessions were left running.
/// Withdrawn when Tempest opens again.
pub const SESSIONS_KEPT_NOTIFICATION: &str = "tempest-sessions-kept";

/// Ask macOS, once per install, whether Tempest may show notifications,
/// so that the answer is in by the time the first one is posted. From a
/// bundle only; off the main thread, as the centre may wait on its service.
#[cfg(target_os = "macos")]
pub fn request_notification_permission() {
    use block2::RcBlock;
    use objc2::runtime::Bool;
    use objc2_foundation::NSError;
    use objc2_user_notifications::{UNAuthorizationOptions, UNUserNotificationCenter};

    if route() != Route::Centre {
        return;
    }
    let spawned = std::thread::Builder::new().name("notification-permission".into()).spawn(|| {
        objc2::rc::autoreleasepool(|_| {
            let completion = RcBlock::new(|granted: Bool, error: *mut NSError| {
                // SAFETY: when not null, `error` is a valid NSError for the
                // length of the call.
                if let Some(error) = unsafe { error.as_ref() } {
                    eprintln!(
                        "tempest: notifications are not available: {}",
                        error.localizedDescription()
                    );
                } else if !granted.as_bool() {
                    eprintln!(
                        "tempest: notifications are turned off for Tempest in System Settings"
                    );
                }
            });
            UNUserNotificationCenter::currentNotificationCenter()
                .requestAuthorizationWithOptions_completionHandler(
                    UNAuthorizationOptions::Alert
                        | UNAuthorizationOptions::Sound
                        | UNAuthorizationOptions::Badge,
                    &completion,
                );
        });
    });
    if let Err(error) = spawned {
        eprintln!("tempest: could not ask for notification permission: {error}");
    }
}

#[cfg(not(target_os = "macos"))]
pub fn request_notification_permission() {}

/// The banners currently sitting in macOS Notification Center (pending, then
/// delivered), so startup can adopt or withdraw banners left over from an
/// earlier run. Pending requests are queried and awaited before delivered
/// notifications so a request transitioning from pending to delivered cannot
/// slip between the two snapshots. Runs off the main thread; returns empty
/// outside an app bundle or on other platforms.
#[cfg(target_os = "macos")]
pub async fn delivered_notifications() -> Vec<tempest_core::attention::DeliveredBanner> {
    use std::collections::HashSet;
    use std::ptr::NonNull;
    use std::sync::Mutex;

    use block2::RcBlock;
    use futures::channel::oneshot;
    use objc2_foundation::NSArray;
    use objc2_user_notifications::{
        UNNotification, UNNotificationRequest, UNUserNotificationCenter,
    };
    use tempest_core::attention::DeliveredBanner;

    if route() != Route::Centre {
        return Vec::new();
    }

    let request_banner = |request: &UNNotificationRequest| {
        let body = request.content().body().to_string();
        DeliveredBanner::new(request.identifier().to_string(), (!body.is_empty()).then_some(body))
    };

    let (pending_tx, pending_rx) = oneshot::channel::<Vec<DeliveredBanner>>();
    let spawned =
        std::thread::Builder::new().name("notification-pending".into()).spawn(move || {
            objc2::rc::autoreleasepool(|_| {
                let center = UNUserNotificationCenter::currentNotificationCenter();
                let tx = Mutex::new(Some(pending_tx));
                let pending_block =
                    RcBlock::new(move |requests: NonNull<NSArray<UNNotificationRequest>>| {
                        // SAFETY: macOS passes a valid NSArray<UNNotificationRequest> for the
                        // length of the completion handler.
                        let array = unsafe { requests.as_ref() };
                        let banners: Vec<DeliveredBanner> =
                            array.iter().map(|request| request_banner(&request)).collect();
                        if let Some(tx) = tx.lock().ok().and_then(|mut slot| slot.take()) {
                            let _ = tx.send(banners);
                        }
                    });
                center.getPendingNotificationRequestsWithCompletionHandler(&pending_block);
            });
        });
    let pending = match spawned {
        Ok(_) => pending_rx.await.unwrap_or_default(),
        Err(error) => {
            eprintln!("tempest: could not inspect pending notifications: {error}");
            Vec::new()
        }
    };

    let (delivered_tx, delivered_rx) = oneshot::channel::<Vec<DeliveredBanner>>();
    let spawned =
        std::thread::Builder::new().name("notification-delivered".into()).spawn(move || {
            objc2::rc::autoreleasepool(|_| {
                let center = UNUserNotificationCenter::currentNotificationCenter();
                let tx = Mutex::new(Some(delivered_tx));
                let delivered_block =
                    RcBlock::new(move |notifications: NonNull<NSArray<UNNotification>>| {
                        // SAFETY: macOS passes a valid NSArray<UNNotification> for the
                        // length of the completion handler.
                        let array = unsafe { notifications.as_ref() };
                        let banners: Vec<DeliveredBanner> = array
                            .iter()
                            .map(|notification| request_banner(&notification.request()))
                            .collect();
                        if let Some(tx) = tx.lock().ok().and_then(|mut slot| slot.take()) {
                            let _ = tx.send(banners);
                        }
                    });
                center.getDeliveredNotificationsWithCompletionHandler(&delivered_block);
            });
        });
    let delivered = match spawned {
        Ok(_) => delivered_rx.await.unwrap_or_default(),
        Err(error) => {
            eprintln!("tempest: could not inspect delivered notifications: {error}");
            Vec::new()
        }
    };

    let mut seen = HashSet::new();
    let mut combined = Vec::with_capacity(delivered.len() + pending.len());
    for banner in delivered.into_iter().chain(pending) {
        if seen.insert(banner.identifier.clone()) {
            combined.push(banner);
        }
    }
    combined
}

#[cfg(not(target_os = "macos"))]
pub async fn delivered_notifications() -> Vec<tempest_core::attention::DeliveredBanner> {
    Vec::new()
}

/// Show a notification banner. `identifier` names it: a newer one with
/// the same identifier replaces it, [`withdraw_notification`] takes it
/// back, and a click on it is reported with it.
pub fn post_notification(identifier: &str, title: &str, body: &str, cx: &App) {
    match route() {
        Route::Centre => cx.show_system_notification(SystemNotification {
            tag: identifier.to_owned().into(),
            title: title.to_owned().into(),
            body: body.to_owned().into(),
            actions: Vec::new(),
        }),
        Route::Osascript => post_with_osascript(title, body),
        Route::None => {}
    }
}

/// Take back a banner, delivered or not yet shown. Banners posted through
/// `osascript` cannot be taken back.
pub fn withdraw_notification(identifier: &str, cx: &App) {
    if route() == Route::Centre {
        cx.dismiss_system_notification(identifier).detach();
    }
}

/// Wait until the notifications posted so far have been handed to the
/// notification centre, for at most `limit`: quitting straight after
/// posting would lose the banner.
pub async fn notifications_posted(cx: &gpui_kit::AsyncApp, limit: std::time::Duration) {
    if route() != Route::Centre {
        return;
    }
    // Requests are carried out in order, so once this one is done the
    // earlier ones are too. Nothing is posted under this identifier.
    let done = cx.update(|cx| cx.dismiss_system_notification("tempest-flush"));
    let timer = cx.background_executor().timer(limit);
    futures::future::select(std::pin::pin!(done), std::pin::pin!(timer)).await;
}

fn post_with_osascript(title: &str, body: &str) {
    // The text travels as arguments, never as script source.
    let mut command = Command::new("/usr/bin/osascript");
    command.args([
        "-e",
        "on run argv",
        "-e",
        "display notification (item 2 of argv) with title (item 1 of argv)",
        "-e",
        "end run",
        title,
        body,
    ]);
    run_detached(command);
}

/// Where a named system sound lives, if there is one by that name.
fn sound_file(name: &str) -> Option<std::path::PathBuf> {
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == ' ') {
        return None;
    }
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let folders = [
        home.map(|home| home.join("Library/Sounds")),
        Some("/Library/Sounds".into()),
        Some("/System/Library/Sounds".into()),
    ];
    folders
        .into_iter()
        .flatten()
        .map(|folder| folder.join(format!("{name}.aiff")))
        .find(|file| file.is_file())
}

/// Play a system sound by name, such as "Glass". Both the file lookup and
/// `afplay` run off the main thread.
pub fn play_sound(name: &str) {
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == ' ') {
        return;
    }
    let name = name.to_owned();
    std::thread::spawn(move || {
        if let Some(file) = sound_file(&name) {
            let mut command = Command::new("/usr/bin/afplay");
            command.arg(file).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
            let _ = command.status();
        }
    });
}

/// Global top-left display rectangles `(x, y, width, height)` keyed by display
/// UUID (lowercase hyphenated, matching GPUI's `PlatformDisplay::uuid()`).
///
/// Pinned `gpui-pre-macos 0.3.15` zeros `Display::bounds().origin`, so cross-window
/// drag hit-testing and tear-off positioning query CoreGraphics directly to get
/// each monitor's actual global origin.
#[cfg(target_os = "macos")]
pub fn global_display_bounds() -> std::collections::HashMap<String, (f32, f32, f32, f32)> {
    use std::collections::HashMap;
    use std::ffi::c_void;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGPoint {
        x: f64,
        y: f64,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGSize {
        width: f64,
        height: f64,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGRect {
        origin: CGPoint,
        size: CGSize,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CFUUIDBytes {
        bytes: [u8; 16],
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGGetActiveDisplayList(
            max_displays: u32,
            active_displays: *mut u32,
            display_count: *mut u32,
        ) -> i32;
        fn CGDisplayBounds(display: u32) -> CGRect;
    }
    #[link(name = "ColorSync", kind = "framework")]
    unsafe extern "C" {
        fn CGDisplayCreateUUIDFromDisplayID(display: u32) -> *const c_void;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFUUIDGetUUIDBytes(uuid: *const c_void) -> CFUUIDBytes;
        fn CFRelease(cf: *const c_void);
    }

    let mut out = HashMap::new();
    // SAFETY: CoreGraphics/ColorSync/CoreFoundation C calls with stack buffers
    // and immediate CFRelease on every non-null CFUUIDRef.
    unsafe {
        let mut count: u32 = 0;
        if CGGetActiveDisplayList(0, std::ptr::null_mut(), &mut count) != 0 || count == 0 {
            return out;
        }
        let mut ids = vec![0u32; count as usize];
        let mut actual: u32 = 0;
        if CGGetActiveDisplayList(count, ids.as_mut_ptr(), &mut actual) != 0 {
            return out;
        }
        ids.truncate(actual as usize);
        for id in ids {
            let cf_uuid = CGDisplayCreateUUIDFromDisplayID(id);
            if cf_uuid.is_null() {
                continue;
            }
            let raw = CFUUIDGetUUIDBytes(cf_uuid);
            CFRelease(cf_uuid);
            let key = uuid::Uuid::from_bytes(raw.bytes).to_string();
            let rect = CGDisplayBounds(id);
            out.insert(
                key,
                (
                    rect.origin.x as f32,
                    rect.origin.y as f32,
                    rect.size.width as f32,
                    rect.size.height as f32,
                ),
            );
        }
    }
    out
}

#[cfg(not(target_os = "macos"))]
pub fn global_display_bounds() -> std::collections::HashMap<String, (f32, f32, f32, f32)> {
    std::collections::HashMap::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_notification_centre_is_used_only_from_a_bundle() {
        assert_eq!(route_for(true, Some("com.tempest.app")), Route::Centre);
        assert_eq!(route_for(true, Some("com.tempest.app.dev")), Route::Centre);
        assert_eq!(route_for(true, None), Route::Osascript);
        assert_eq!(route_for(true, Some("")), Route::Osascript);
        assert_eq!(route_for(false, Some("com.tempest.app")), Route::None);
        // `cargo test` runs outside any bundle.
        if cfg!(target_os = "macos") {
            assert_eq!(route(), Route::Osascript);
        }
        assert!(futures::executor::block_on(delivered_notifications()).is_empty());
    }

    #[test]
    fn sounds_are_found_by_name_only() {
        if cfg!(target_os = "macos") {
            assert!(sound_file("Glass").is_some());
        }
        assert_eq!(sound_file("../../etc/passwd"), None);
        assert_eq!(sound_file(""), None);
        assert_eq!(sound_file("No Such Sound Anywhere"), None);
    }
}
