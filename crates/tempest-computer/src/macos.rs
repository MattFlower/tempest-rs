//! What only macOS can tell.

use std::ffi::c_void;
use std::path::{Path, PathBuf};

use objc2::msg_send;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyClass, AnyObject};
use objc2_foundation::{NSArray, NSString};

use crate::{App, Granted};

#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    static kAXTrustedCheckOptionPrompt: *const c_void;
    fn AXIsProcessTrustedWithOptions(options: *const c_void) -> bool;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGRequestScreenCaptureAccess() -> bool;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFBooleanTrue: *const c_void;
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;
    fn CFDictionaryCreate(
        allocator: *const c_void,
        keys: *const *const c_void,
        values: *const *const c_void,
        count: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> *const c_void;
    fn CFRelease(object: *const c_void);
}

/// What Tempest has been granted. With `ask`, macOS asks the user for what
/// is missing, in Tempest's name.
pub fn granted(ask: bool) -> Granted {
    // SAFETY: plain C calls; the dictionary is made of two constants that
    // live as long as the process, and is released here.
    unsafe {
        let accessibility = if ask {
            let (key, value) = (kAXTrustedCheckOptionPrompt, kCFBooleanTrue);
            let options = CFDictionaryCreate(
                std::ptr::null(),
                &key,
                &value,
                1,
                &raw const kCFTypeDictionaryKeyCallBacks,
                &raw const kCFTypeDictionaryValueCallBacks,
            );
            let trusted = AXIsProcessTrustedWithOptions(options);
            if !options.is_null() {
                CFRelease(options);
            }
            trusted
        } else {
            AXIsProcessTrustedWithOptions(std::ptr::null())
        };
        let screen_recording =
            CGPreflightScreenCaptureAccess() || (ask && CGRequestScreenCaptureAccess());
        Granted { accessibility, screen_recording }
    }
}

/// The processes of the app with this bundle identifier.
pub fn running(bundle_id: &str) -> Vec<i32> {
    autoreleasepool(|_| {
        let Some(class) = AnyClass::get(c"NSRunningApplication") else { return Vec::new() };
        let bundle_id = NSString::from_str(bundle_id);
        // SAFETY: a documented class method that may be called on any
        // thread; it returns an array of NSRunningApplication.
        let apps: Retained<NSArray<AnyObject>> =
            unsafe { msg_send![class, runningApplicationsWithBundleIdentifier: &*bundle_id] };
        apps.iter()
            .map(|app| unsafe { msg_send![&*app, processIdentifier] })
            .filter(|pid: &i32| *pid > 0)
            .collect()
    })
}

/// The app with this bundle identifier, where Launch Services finds it.
pub fn installed(bundle_id: &str) -> Option<App> {
    let path = autoreleasepool(|_| {
        let class = AnyClass::get(c"NSWorkspace")?;
        let bundle_id = NSString::from_str(bundle_id);
        // SAFETY: documented methods with the types they declare; each
        // result is retained, or null and then `None`.
        unsafe {
            let workspace: Retained<AnyObject> = msg_send![class, sharedWorkspace];
            let url: Option<Retained<AnyObject>> =
                msg_send![&*workspace, URLForApplicationWithBundleIdentifier: &*bundle_id];
            let path: Option<Retained<NSString>> = msg_send![&*url?, path];
            path.map(|path| PathBuf::from(path.to_string()))
        }
    })?;
    app_at(&path).filter(|app| app.id.eq_ignore_ascii_case(bundle_id))
}

/// The app whose bundle is at `path`.
pub fn app_at(path: &Path) -> Option<App> {
    let id = autoreleasepool(|_| {
        let class = AnyClass::get(c"NSBundle")?;
        let path = NSString::from_str(path.to_str()?);
        // SAFETY: as in `installed`.
        unsafe {
            let bundle: Option<Retained<AnyObject>> = msg_send![class, bundleWithPath: &*path];
            let id: Option<Retained<NSString>> = msg_send![&*bundle?, bundleIdentifier];
            id.map(|id| id.to_string())
        }
    })?;
    Some(App { id, name: path.file_stem()?.to_str()?.to_owned() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_an_app_by_its_identifier_and_by_its_place() {
        let app = installed("com.apple.textedit").unwrap();
        assert_eq!(app, App { id: "com.apple.TextEdit".into(), name: "TextEdit".into() });
        assert_eq!(app_at(Path::new("/System/Applications/TextEdit.app")), Some(app));
        assert_eq!(installed("org.example.never-installed"), None);
        assert_eq!(app_at(Path::new("/usr/bin")), None);
    }
}
