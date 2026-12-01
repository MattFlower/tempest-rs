//! The parts of the desktop that GPUI does not reach: the Dock badge,
//! notifications and sounds.
//!
//! Notifications go through `osascript` for now. The real notification
//! centre only serves an app with a bundle identifier, which this is not
//! until it is packaged; with it come banners that can be withdrawn and
//! that bring the right tab forward when clicked.

use std::process::{Command, Stdio};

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

/// Show a notification banner.
pub fn post_notification(title: &str, body: &str) {
    if !cfg!(target_os = "macos") {
        return;
    }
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

/// Play a system sound by name, such as "Glass".
pub fn play_sound(name: &str) {
    if let Some(file) = sound_file(name) {
        let mut command = Command::new("/usr/bin/afplay");
        command.arg(file);
        run_detached(command);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
