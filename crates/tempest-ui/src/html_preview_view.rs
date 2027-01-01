//! Sandboxed rendered HTML preview surface for PR Review.
//!
//! On macOS, hosts a `WKWebView` composited into GPUI through [`NativeView`],
//! configured with:
//! - an ephemeral `WKWebsiteDataStore` (no cookies, storage, or cache shared
//!   with browser tabs),
//! - JavaScript disabled at the WebKit engine level (`allowsContentJavaScript = NO`),
//! - an opaque origin (`loadHTMLString:baseURL: nil`, no `file://` access),
//! - a default-deny `WKContentRuleList` blocking external network schemes,
//! - a strict `WKNavigationDelegate` / `WKUIDelegate` allowing only the single
//!   expected initial document load and same-document `#fragment` jumps, while
//!   opening clicked safe `http://`/`https://` links externally.
//!
//! Documents loaded into this view should also be prepared with
//! [`tempest_core::html_preview::prepare_sandboxed_html`] so a strict Content
//! Security Policy applies from the first byte parsed.

use futures::channel::mpsc::UnboundedSender;
use gpui_kit::prelude::*;
#[cfg(not(target_os = "macos"))]
use gpui_kit::px;
use gpui_kit::{AnyElement, AnyWindowHandle, App, Window, div};
use tempest_core::html_preview;

#[cfg(not(target_os = "macos"))]
use crate::theme;
#[cfg(any(target_os = "macos", test))]
use crate::widgets::safe_http_url;

/// Whether a rendered HTML toggle belongs on a file: rendered HTML preview is
/// supported on macOS, and the file must be non-binary HTML.
pub fn offers_rendered(path: &str, binary: bool) -> bool {
    cfg!(target_os = "macos") && !binary && html_preview::is_html_path(path)
}

/// Identifies which HTML document is currently loaded into a preview surface so
/// repaints never trigger redundant WebView reloads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HtmlSurfaceKey {
    pub diff_request: u64,
    pub file_index: usize,
    pub is_after: bool,
}

/// Navigation decision computed from a WebKit navigation action.
#[cfg(any(target_os = "macos", test))]
#[derive(Clone, Debug, PartialEq, Eq)]
enum PolicyDecision {
    AllowInitial,
    AllowFragment,
    Cancel,
    CancelAndOpenExternal(String),
}

#[cfg(any(target_os = "macos", test))]
const WK_NAV_LINK_ACTIVATED: isize = 0;
#[cfg(any(target_os = "macos", test))]
const WK_NAV_OTHER: isize = -1;

#[cfg(any(target_os = "macos", test))]
fn is_about_blank(address: &str) -> bool {
    address.is_empty() || address.eq_ignore_ascii_case("about:blank")
}

#[cfg(any(target_os = "macos", test))]
fn is_about_blank_fragment(address: &str) -> bool {
    address.get(..12).is_some_and(|prefix| prefix.eq_ignore_ascii_case("about:blank#"))
}

#[cfg(any(target_os = "macos", test))]
fn decide_navigation_policy(
    is_main_frame: bool,
    nav_type: isize,
    address: &str,
    expecting_initial_load: bool,
) -> PolicyDecision {
    if is_main_frame
        && nav_type == WK_NAV_OTHER
        && expecting_initial_load
        && is_about_blank(address)
    {
        return PolicyDecision::AllowInitial;
    }
    if is_main_frame && nav_type == WK_NAV_LINK_ACTIVATED && is_about_blank_fragment(address) {
        return PolicyDecision::AllowFragment;
    }
    if nav_type == WK_NAV_LINK_ACTIVATED {
        if let Some(safe) = safe_http_url(address) {
            return PolicyDecision::CancelAndOpenExternal(safe.to_owned());
        }
        return PolicyDecision::Cancel;
    }
    PolicyDecision::Cancel
}

/// One sandboxed HTML preview pane (either "Before" or "After").
pub struct HtmlWebSurface {
    loaded_key: Option<HtmlSurfaceKey>,
    loaded_html: Option<String>,
    attached_window: Option<AnyWindowHandle>,
    #[cfg(target_os = "macos")]
    native: Option<macos::SandboxedWebView>,
}

impl HtmlWebSurface {
    /// Create a preview surface attached to `window`.
    ///
    /// In headless GPUI tests (where `NativeView` is unavailable) or on
    /// non-macOS platforms, the surface still tracks loaded HTML cleanly so
    /// view state and mode switching remain fully testable.
    pub fn new(on_open_url: UnboundedSender<String>, window: &mut Window, cx: &mut App) -> Self {
        #[cfg(target_os = "macos")]
        let native = macos::SandboxedWebView::new(on_open_url, window, cx);
        #[cfg(not(target_os = "macos"))]
        let _ = (on_open_url, cx);
        Self {
            loaded_key: None,
            loaded_html: None,
            attached_window: Some(window.window_handle()),
            #[cfg(target_os = "macos")]
            native,
        }
    }

    /// Reattach the underlying native view if rendered inside a different window.
    pub fn ensure_window(&mut self, window: &mut Window, cx: &mut App) {
        let handle = window.window_handle();
        if self.attached_window == Some(handle) {
            return;
        }
        self.attached_window = Some(handle);
        #[cfg(target_os = "macos")]
        if let Some(native) = &mut self.native {
            native.reattach(window, cx);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = cx;
    }

    /// Load `sandboxed_html` if `key` differs from what is already loaded.
    pub fn load_if_needed(&mut self, key: HtmlSurfaceKey, sandboxed_html: &str) {
        if self.loaded_key.as_ref() == Some(&key) {
            return;
        }
        self.loaded_key = Some(key);
        self.loaded_html = Some(sandboxed_html.to_owned());
        #[cfg(target_os = "macos")]
        if let Some(native) = &self.native {
            native.load_html(sandboxed_html);
        }
    }

    /// The last sandboxed HTML loaded into this surface.
    pub fn loaded_html(&self) -> Option<&str> {
        self.loaded_html.as_deref()
    }

    /// Render the preview surface as a GPUI element.
    pub fn element(&self, selector: &'static str) -> AnyElement {
        #[cfg(target_os = "macos")]
        if let Some(native) = &self.native {
            return div()
                .size_full()
                .min_h_0()
                .debug_selector(move || selector.to_owned())
                .child(native.element())
                .into_any_element();
        }

        // In headless tests on macOS, `NativeView` is unavailable; render an
        // empty tracked container. On non-macOS, explain platform support.
        #[cfg(target_os = "macos")]
        {
            div()
                .size_full()
                .min_h_0()
                .debug_selector(move || selector.to_owned())
                .into_any_element()
        }
        #[cfg(not(target_os = "macos"))]
        {
            div()
                .size_full()
                .min_h_0()
                .debug_selector(move || selector.to_owned())
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(12.))
                .text_color(theme::overlay())
                .child("Rendered HTML preview is currently supported on macOS.")
                .into_any_element()
        }
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::cell::{Cell, RefCell};
    use std::ffi::{CStr, CString, c_char};
    use std::ptr::NonNull;
    use std::rc::Rc;

    use block2::{Block, RcBlock};
    use futures::channel::mpsc::UnboundedSender;
    use gpui_kit::prelude::*;
    use gpui_kit::{AnyElement, App, NativeView, Window};
    use objc2::rc::{Allocated, Retained};
    use objc2::runtime::{AnyObject, Bool};
    use objc2::{
        DefinedClass, Encode, Encoding, MainThreadMarker, MainThreadOnly, class, define_class,
        msg_send, sel,
    };
    use objc2_foundation::NSObject;
    use tempest_core::html_preview::HTML_PREVIEW_BLOCK_RULES_JSON;

    use super::{PolicyDecision, WK_NAV_LINK_ACTIVATED, decide_navigation_policy};
    use crate::theme;
    use crate::widgets::safe_http_url;

    #[link(name = "WebKit", kind = "framework")]
    unsafe extern "C" {}

    const ALLOW: isize = 1;
    const CANCEL: isize = 0;

    /// Static fallback rendered if WebKit's `WKContentRuleList` fails to
    /// compile, ensuring untrusted PR HTML is never loaded without request-level
    /// blocking attached.
    const SANDBOX_UNAVAILABLE_HTML: &str = "<!DOCTYPE html><html><body style=\"font-family:-apple-system,sans-serif;font-size:13px;padding:24px;color:#888\">Could not initialize sandboxed HTML preview rules.</body></html>";

    type RuleListWaiter = Box<dyn FnOnce(Option<Retained<AnyObject>>)>;

    thread_local! {
        static BLOCK_RULE_LIST: RefCell<Option<Retained<AnyObject>>> = const { RefCell::new(None) };
        static BLOCK_COMPILE_IN_FLIGHT: Cell<bool> = const { Cell::new(false) };
        static BLOCK_WAITERS: RefCell<Vec<RuleListWaiter>> = const { RefCell::new(Vec::new()) };
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CgRect {
        x: f64,
        y: f64,
        width: f64,
        height: f64,
    }

    unsafe impl Encode for CgRect {
        const ENCODING: Encoding = Encoding::Struct(
            "CGRect",
            &[
                Encoding::Struct("CGPoint", &[f64::ENCODING, f64::ENCODING]),
                Encoding::Struct("CGSize", &[f64::ENCODING, f64::ENCODING]),
            ],
        );
    }

    fn ns_string(text: &str) -> Option<Retained<AnyObject>> {
        let cstr = CString::new(text).ok()?;
        // SAFETY: `cstr` is NUL-terminated UTF-8 that outlives the call.
        unsafe { msg_send![class!(NSString), stringWithUTF8String: cstr.as_ptr()] }
    }

    fn text_of(string: *mut AnyObject) -> String {
        if string.is_null() {
            return String::new();
        }
        // SAFETY: `string` is a live `NSString`.
        unsafe {
            let utf8: *const c_char = msg_send![string, UTF8String];
            if utf8.is_null() {
                String::new()
            } else {
                CStr::from_ptr(utf8).to_string_lossy().into_owned()
            }
        }
    }

    fn address_of(url: *mut AnyObject) -> String {
        if url.is_null() {
            return String::new();
        }
        // SAFETY: `url` is a live `NSURL`.
        unsafe {
            let abs: *mut AnyObject = msg_send![url, absoluteString];
            text_of(abs)
        }
    }

    fn responds(object: &AnyObject, selector: objc2::runtime::Sel) -> bool {
        // SAFETY: plain ObjC introspection.
        let answer: Bool = unsafe { msg_send![object, respondsToSelector: selector] };
        answer.as_bool()
    }

    fn notify_block_waiters(compiled: Option<Retained<AnyObject>>) {
        let waiters: Vec<RuleListWaiter> =
            BLOCK_WAITERS.with(|slot| std::mem::take(&mut *slot.borrow_mut()));
        for waiter in waiters {
            waiter(compiled.clone());
        }
    }

    fn ensure_block_rule_list() {
        if let Some(existing) = BLOCK_RULE_LIST.with(|slot| slot.borrow().clone()) {
            notify_block_waiters(Some(existing));
            return;
        }
        let already_in_flight = BLOCK_COMPILE_IN_FLIGHT.with(|flag| {
            let busy = flag.get();
            flag.set(true);
            busy
        });
        if already_in_flight {
            return;
        }
        let (Some(ns_id), Some(ns_json)) =
            (ns_string("tempest-html-preview-block"), ns_string(HTML_PREVIEW_BLOCK_RULES_JSON))
        else {
            BLOCK_COMPILE_IN_FLIGHT.with(|flag| flag.set(false));
            notify_block_waiters(None);
            return;
        };
        let block = RcBlock::new(move |rule_list: *mut AnyObject, _err: *mut AnyObject| {
            BLOCK_COMPILE_IN_FLIGHT.with(|flag| flag.set(false));
            let compiled = if !rule_list.is_null() {
                // SAFETY: WebKit invokes the completion handler on the main thread
                // with a live `WKContentRuleList`.
                unsafe { Retained::retain(rule_list) }
            } else {
                None
            };
            if let Some(retained) = &compiled {
                BLOCK_RULE_LIST.with(|slot| {
                    *slot.borrow_mut() = Some(retained.clone());
                });
            }
            notify_block_waiters(compiled);
        });
        // SAFETY: `WKContentRuleListStore.defaultStore` runs on the main thread.
        unsafe {
            let store: *mut AnyObject = msg_send![class!(WKContentRuleListStore), defaultStore];
            if !store.is_null() {
                let _: () = msg_send![
                    store,
                    compileContentRuleListForIdentifier: &*ns_id,
                    encodedContentRuleList: &*ns_json,
                    completionHandler: &*block
                ];
            } else {
                BLOCK_COMPILE_IN_FLIGHT.with(|flag| flag.set(false));
                notify_block_waiters(None);
            }
        }
    }

    fn attach_rule_list(web_view: &AnyObject, rule_list: &AnyObject) {
        // SAFETY: live main-thread `WKWebView` configuration and compiled `WKContentRuleList`.
        unsafe {
            let config: *mut AnyObject = msg_send![web_view, configuration];
            if !config.is_null() {
                let content: *mut AnyObject = msg_send![config, userContentController];
                if !content.is_null() {
                    let _: () = msg_send![content, addContentRuleList: rule_list];
                }
            }
        }
    }

    fn load_html_immediate(
        web_view: &AnyObject,
        delegate: &HtmlPreviewDelegate,
        sandboxed_html: &str,
    ) {
        let Some(html_ns) = ns_string(sandboxed_html) else {
            return;
        };
        // SAFETY: WebKit main-thread call with opaque `baseURL: nil`.
        unsafe {
            let _: () = msg_send![web_view, stopLoading];
            delegate.ivars().expecting_initial_load.set(true);
            let nil: *const AnyObject = std::ptr::null();
            let _: *mut AnyObject = msg_send![web_view, loadHTMLString: &*html_ns, baseURL: nil];
        }
    }

    struct DelegateIvars {
        expecting_initial_load: Cell<bool>,
        on_open_url: UnboundedSender<String>,
    }

    define_class!(
        // SAFETY: `NSObject` has no subclassing requirements and
        // `HtmlPreviewDelegate` does not implement `Drop`.
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "TempestHtmlPreviewDelegate"]
        #[ivars = DelegateIvars]
        struct HtmlPreviewDelegate;

        impl HtmlPreviewDelegate {
            #[unsafe(method(webView:decidePolicyForNavigationAction:decisionHandler:))]
            fn decide_action(
                &self,
                _: *mut AnyObject,
                action: *mut AnyObject,
                decide: &Block<dyn Fn(isize)>,
            ) {
                let decision = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    if action.is_null() {
                        return PolicyDecision::Cancel;
                    }
                    // SAFETY: `action` is a live `WKNavigationAction` on the main thread.
                    let (is_main_frame, nav_type, address) = unsafe {
                        let request: *mut AnyObject = msg_send![action, request];
                        let url: *mut AnyObject = if request.is_null() {
                            std::ptr::null_mut()
                        } else {
                            msg_send![request, URL]
                        };
                        let address = address_of(url);
                        let target_frame: *mut AnyObject = msg_send![action, targetFrame];
                        let is_main_frame = !target_frame.is_null() && {
                            let main: Bool = msg_send![target_frame, isMainFrame];
                            main.as_bool()
                        };
                        let nav_type: isize = msg_send![action, navigationType];
                        (is_main_frame, nav_type, address)
                    };
                    decide_navigation_policy(
                        is_main_frame,
                        nav_type,
                        &address,
                        self.ivars().expecting_initial_load.get(),
                    )
                }))
                .unwrap_or(PolicyDecision::Cancel);

                match decision {
                    PolicyDecision::AllowInitial => {
                        self.ivars().expecting_initial_load.set(false);
                        decide.call((ALLOW,));
                    }
                    PolicyDecision::AllowFragment => {
                        decide.call((ALLOW,));
                    }
                    PolicyDecision::Cancel => {
                        decide.call((CANCEL,));
                    }
                    PolicyDecision::CancelAndOpenExternal(url) => {
                        decide.call((CANCEL,));
                        let _ = self.ivars().on_open_url.unbounded_send(url);
                    }
                }
            }

            #[unsafe(method(webView:createWebViewWithConfiguration:forNavigationAction:windowFeatures:))]
            fn create_web_view(
                &self,
                _: *mut AnyObject,
                _: *mut AnyObject,
                action: *mut AnyObject,
                _: *mut AnyObject,
            ) -> *mut AnyObject {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    if action.is_null() {
                        return;
                    }
                    // SAFETY: `action` is a live `WKNavigationAction` on the main thread.
                    let (nav_type, address) = unsafe {
                        let nav_type: isize = msg_send![action, navigationType];
                        let request: *mut AnyObject = msg_send![action, request];
                        let url: *mut AnyObject = if request.is_null() {
                            std::ptr::null_mut()
                        } else {
                            msg_send![request, URL]
                        };
                        (nav_type, address_of(url))
                    };
                    if nav_type == WK_NAV_LINK_ACTIVATED
                        && let Some(safe) = safe_http_url(&address)
                    {
                        let _ = self.ivars().on_open_url.unbounded_send(safe.to_owned());
                    }
                }));
                std::ptr::null_mut()
            }
        }
    );

    impl HtmlPreviewDelegate {
        fn new(on_open_url: UnboundedSender<String>, mtm: MainThreadMarker) -> Retained<Self> {
            let this = mtm
                .alloc::<Self>()
                .set_ivars(DelegateIvars { expecting_initial_load: Cell::new(false), on_open_url });
            // SAFETY: NSObject's `init` initializes the allocated subclass.
            unsafe { msg_send![super(this), init] }
        }
    }

    pub(super) struct SandboxedWebView {
        // Field drop order matters: `view` drops before `web_view` so GPUI
        // detaches the `NSView` while `web_view` is still retained.
        view: Option<NativeView>,
        web_view: Retained<AnyObject>,
        delegate: Retained<HtmlPreviewDelegate>,
        alive: Rc<Cell<bool>>,
        rule_list_attached: Rc<Cell<bool>>,
        waiter_registered: Rc<Cell<bool>>,
        pending_html: Rc<RefCell<Option<String>>>,
    }

    impl SandboxedWebView {
        pub(super) fn new(
            on_open_url: UnboundedSender<String>,
            window: &mut Window,
            cx: &mut App,
        ) -> Option<Self> {
            let mtm = MainThreadMarker::new()?;
            ensure_block_rule_list();
            let delegate = HtmlPreviewDelegate::new(on_open_url, mtm);
            let mut rule_list_attached = false;

            // SAFETY: WebKit classes from the linked framework, constructed on
            // the main thread.
            let web_view: Retained<AnyObject> = unsafe {
                let config: Retained<AnyObject> = msg_send![class!(WKWebViewConfiguration), new];
                let ephemeral: *mut AnyObject =
                    msg_send![class!(WKWebsiteDataStore), nonPersistentDataStore];
                if !ephemeral.is_null() {
                    let _: () = msg_send![&*config, setWebsiteDataStore: ephemeral];
                }
                if responds(&config, sel!(defaultWebpagePreferences)) {
                    let prefs: *mut AnyObject = msg_send![&*config, defaultWebpagePreferences];
                    if !prefs.is_null() && responds(&*prefs, sel!(setAllowsContentJavaScript:)) {
                        let _: () = msg_send![prefs, setAllowsContentJavaScript: Bool::NO];
                    }
                }
                if let Some(rule_list) = BLOCK_RULE_LIST.with(|slot| slot.borrow().clone()) {
                    let content: *mut AnyObject = msg_send![&*config, userContentController];
                    if !content.is_null() {
                        let _: () = msg_send![content, addContentRuleList: &*rule_list];
                        rule_list_attached = true;
                    }
                }
                let allocated: Allocated<AnyObject> = msg_send![class!(WKWebView), alloc];
                let frame = CgRect { x: 0., y: 0., width: 0., height: 0. };
                let web_view: Retained<AnyObject> =
                    msg_send![allocated, initWithFrame: frame, configuration: &*config];
                let _: () = msg_send![&*web_view, setNavigationDelegate: &*delegate];
                let _: () = msg_send![&*web_view, setUIDelegate: &*delegate];
                let _: () = msg_send![&*web_view, setAllowsBackForwardNavigationGestures: Bool::NO];
                web_view
            };

            // SAFETY: `web_view` is a live `WKWebView` (`NSView`) retained by
            // `Self` for the full lifetime of `NativeView`.
            let view =
                unsafe { NativeView::new(NonNull::from(&*web_view).cast(), window, cx).ok()? };
            view.set_background(theme::base(), cx);

            Some(Self {
                view: Some(view),
                web_view,
                delegate,
                alive: Rc::new(Cell::new(true)),
                rule_list_attached: Rc::new(Cell::new(rule_list_attached)),
                waiter_registered: Rc::new(Cell::new(false)),
                pending_html: Rc::new(RefCell::new(None)),
            })
        }

        pub(super) fn reattach(&mut self, window: &mut Window, cx: &mut App) {
            self.view = None;
            // SAFETY: `self.web_view` is a live `WKWebView` retained by `self`,
            // detached from its previous superview when `self.view` was dropped.
            if let Ok(view) =
                unsafe { NativeView::new(NonNull::from(&*self.web_view).cast(), window, cx) }
            {
                view.set_background(theme::base(), cx);
                self.view = Some(view);
            }
        }

        pub(super) fn load_html(&self, sandboxed_html: &str) {
            if self.rule_list_attached.get() {
                load_html_immediate(&self.web_view, &self.delegate, sandboxed_html);
                return;
            }
            if let Some(rule_list) = BLOCK_RULE_LIST.with(|slot| slot.borrow().clone()) {
                attach_rule_list(&self.web_view, &rule_list);
                self.rule_list_attached.set(true);
                load_html_immediate(&self.web_view, &self.delegate, sandboxed_html);
                return;
            }
            // Wait until the content-blocking rule list finishes compiling
            // before loading untrusted HTML; latest call wins if switched
            // while compiling.
            *self.pending_html.borrow_mut() = Some(sandboxed_html.to_owned());
            if !self.waiter_registered.replace(true) {
                let alive = self.alive.clone();
                let rule_list_attached = self.rule_list_attached.clone();
                let waiter_registered = self.waiter_registered.clone();
                let pending_html = self.pending_html.clone();
                let web_view = self.web_view.clone();
                let delegate = self.delegate.clone();
                BLOCK_WAITERS.with(|slot| {
                    slot.borrow_mut().push(Box::new(move |compiled| {
                        waiter_registered.set(false);
                        if !alive.get() {
                            return;
                        }
                        if let Some(rule_list) = compiled {
                            attach_rule_list(&web_view, &rule_list);
                            rule_list_attached.set(true);
                            if let Some(html) = pending_html.borrow_mut().take() {
                                load_html_immediate(&web_view, &delegate, &html);
                            }
                        } else {
                            // Fail closed: do not render untrusted HTML without
                            // request-level blocking attached.
                            pending_html.borrow_mut().take();
                            load_html_immediate(&web_view, &delegate, SANDBOX_UNAVAILABLE_HTML);
                        }
                    }));
                });
                ensure_block_rule_list();
            }
        }

        pub(super) fn element(&self) -> AnyElement {
            match &self.view {
                Some(view) => view.clone().into_any_element(),
                None => gpui_kit::div().into_any_element(),
            }
        }
    }

    impl Drop for SandboxedWebView {
        fn drop(&mut self) {
            self.alive.set(false);
            self.pending_html.borrow_mut().take();
            self.delegate.ivars().expecting_initial_load.set(false);
            // Detach `NativeView` before tearing down the `WKWebView`.
            self.view = None;
            // SAFETY: WebKit teardown on the main thread.
            unsafe {
                let nil: *const AnyObject = std::ptr::null();
                let _: () = msg_send![&*self.web_view, setNavigationDelegate: nil];
                let _: () = msg_send![&*self.web_view, setUIDelegate: nil];
                let _: () = msg_send![&*self.web_view, stopLoading];
                if let Some(empty) = ns_string("") {
                    let _: *mut AnyObject =
                        msg_send![&*self.web_view, loadHTMLString: &*empty, baseURL: nil];
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offers_rendered_matches_non_binary_html_only() {
        assert_eq!(offers_rendered("website/index.html", false), cfg!(target_os = "macos"));
        assert_eq!(offers_rendered("page.htm", false), cfg!(target_os = "macos"));
        assert!(!offers_rendered("doc.xhtml", false));
        assert!(!offers_rendered("website/index.html", true));
        assert!(!offers_rendered("README.md", false));
        assert!(!offers_rendered("src/main.rs", false));
    }

    #[test]
    fn navigation_policy_allows_only_expected_initial_load_and_fragments() {
        // Initial `loadHTMLString` to opaque `about:blank` is allowed once.
        assert_eq!(
            decide_navigation_policy(true, WK_NAV_OTHER, "about:blank", true),
            PolicyDecision::AllowInitial
        );
        // Once consumed, another `about:blank` load (e.g. meta refresh) is blocked.
        assert_eq!(
            decide_navigation_policy(true, WK_NAV_OTHER, "about:blank", false),
            PolicyDecision::Cancel
        );
        // Same-document `#section` anchor clicks stay inside the preview.
        assert_eq!(
            decide_navigation_policy(true, WK_NAV_LINK_ACTIVATED, "about:blank#install", false),
            PolicyDecision::AllowFragment
        );
        // Safe HTTP(S) link clicks cancel preview navigation and open externally.
        assert_eq!(
            decide_navigation_policy(
                true,
                WK_NAV_LINK_ACTIVATED,
                "https://example.com/docs",
                false
            ),
            PolicyDecision::CancelAndOpenExternal("https://example.com/docs".to_owned())
        );
        // `target="_blank"` safe link (targetFrame == nil -> is_main_frame == false) also opens externally.
        assert_eq!(
            decide_navigation_policy(
                false,
                WK_NAV_LINK_ACTIVATED,
                "https://example.com/new",
                false
            ),
            PolicyDecision::CancelAndOpenExternal("https://example.com/new".to_owned())
        );
        // Unsafe link schemes are cancelled without opening anything.
        assert_eq!(
            decide_navigation_policy(true, WK_NAV_LINK_ACTIVATED, "javascript:alert(1)", false),
            PolicyDecision::Cancel
        );
        assert_eq!(
            decide_navigation_policy(true, WK_NAV_LINK_ACTIVATED, "file:///etc/passwd", false),
            PolicyDecision::Cancel
        );
        assert_eq!(
            decide_navigation_policy(true, WK_NAV_LINK_ACTIVATED, "data:text/html,hi", false),
            PolicyDecision::Cancel
        );
        // Subframe loads, form submits, meta refreshes to remote URLs are cancelled.
        assert_eq!(
            decide_navigation_policy(false, WK_NAV_OTHER, "about:blank", true),
            PolicyDecision::Cancel
        );
        assert_eq!(
            decide_navigation_policy(true, WK_NAV_OTHER, "https://evil.example/", true),
            PolicyDecision::Cancel
        );
        assert_eq!(
            decide_navigation_policy(true, 1, "https://evil.example/post", false),
            PolicyDecision::Cancel
        );
    }
}
