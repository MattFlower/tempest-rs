//! The browser pane: a web page in a tab, with a toolbar to move about.
//!
//! The page is a WKWebView composited into the pane by GPUI's
//! `NativeView`, which hides it whenever it is not painted (so a tab that
//! is not in front keeps its page and its state) and draws GPUI popups
//! above it. macOS only for now.

use std::time::Duration;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::*;
use gpui_kit::{Context, Entity, EventEmitter, Focusable, Window, div, px};
use tempest_core::url_utils::{host_of, is_navigable, resolve_omnibox_input};

use crate::theme;
use crate::vcs_view::button;

/// How often the page is asked where it is and what it is called.
const POLL: Duration = Duration::from_millis(500);

pub enum BrowserViewEvent {
    /// The page went somewhere, or its title changed.
    Changed,
    /// Show this address in the default browser.
    OpenExternally(String),
}

/// What the page last said about itself.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct PageState {
    url: String,
    title: String,
    loading: bool,
    can_go_back: bool,
    can_go_forward: bool,
}

pub struct BrowserView {
    page: Option<native::Page>,
    address: Entity<InputState>,
    state: PageState,
    /// An address that was refused, to say so.
    refused: Option<String>,
}

impl EventEmitter<BrowserViewEvent> for BrowserView {}

impl BrowserView {
    pub fn new(url: &str, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let address = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Enter URL…").default_value(url.to_owned())
        });
        cx.subscribe_in(&address, window, |this, input, event: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { .. } = event {
                let typed = input.read(cx).value().to_string();
                this.navigate(&resolve_omnibox_input(&typed), window, cx);
            }
        })
        .detach();
        // The page says nothing when it moves; it is asked.
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(POLL).await;
                if this.update_in(cx, |this, window, cx| this.poll(window, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        let page = native::Page::new(window, cx);
        let mut view = Self { page, address, state: PageState::default(), refused: None };
        if !url.is_empty() {
            view.navigate(url, window, cx);
        }
        view
    }

    /// Where the page is.
    pub fn url(&self) -> &str {
        &self.state.url
    }

    /// What the tab should be called: the page's title, else its host.
    pub fn label(&self) -> String {
        let title = self.state.title.trim();
        if !title.is_empty() {
            return title.chars().take(40).collect();
        }
        host_of(&self.state.url).unwrap_or("Browser").to_owned()
    }

    pub fn navigate(&mut self, url: &str, window: &mut Window, cx: &mut Context<Self>) {
        let url = url.trim();
        if url.is_empty() {
            return;
        }
        // Pages and files only: never a script typed or pasted into the field.
        if !is_navigable(url) {
            self.refused = Some(url.to_owned());
            cx.notify();
            return;
        }
        self.refused = None;
        self.state.url = url.to_owned();
        if let Some(page) = &self.page {
            page.load(url);
        }
        self.address.update(cx, |input, cx| input.set_value(url.to_owned(), window, cx));
        cx.emit(BrowserViewEvent::Changed);
        cx.notify();
    }

    fn poll(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(page) = &self.page else {
            return;
        };
        let now = page.state();
        if now == self.state {
            return;
        }
        let moved = now.url != self.state.url;
        self.state = now;
        // Follow the page in the address field, unless it is being typed in.
        if moved && !self.address.read(cx).focus_handle(cx).is_focused(window) {
            let url = self.state.url.clone();
            self.address.update(cx, |input, cx| input.set_value(url, window, cx));
        }
        cx.emit(BrowserViewEvent::Changed);
        cx.notify();
    }
}

impl Render for BrowserView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let step = |id: &'static str, label: &'static str, enabled: bool| {
            button(id, label).when(!enabled, |button| button.text_color(theme::overlay()))
        };
        let toolbar = div()
            .h(px(34.))
            .flex_none()
            .px_2()
            .flex()
            .items_center()
            .gap_1()
            .border_b_1()
            .border_color(theme::surface0())
            .child(step("browser-back", "←", self.state.can_go_back).on_click(cx.listener(
                |this, _, _, _| {
                    if let Some(page) = &this.page {
                        page.go_back();
                    }
                },
            )))
            .child(step("browser-forward", "→", self.state.can_go_forward).on_click(cx.listener(
                |this, _, _, _| {
                    if let Some(page) = &this.page {
                        page.go_forward();
                    }
                },
            )))
            .child(
                step("browser-reload", if self.state.loading { "✕" } else { "↻" }, true).on_click(
                    cx.listener(|this, _, _, _| {
                        if let Some(page) = &this.page {
                            if this.state.loading { page.stop() } else { page.reload() }
                        }
                    }),
                ),
            )
            .child(
                div()
                    .flex_1()
                    .rounded_md()
                    .border_1()
                    .border_color(theme::surface1())
                    .child(Input::new(&self.address).appearance(false)),
            )
            .child(button("browser-external", "Open in Browser").on_click(cx.listener(
                |this, _, _, cx| {
                    if !this.state.url.is_empty() {
                        cx.emit(BrowserViewEvent::OpenExternally(this.state.url.clone()));
                    }
                },
            )));
        let note = |text: String| {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(12.))
                .text_color(theme::overlay())
                .child(text)
        };
        let body = match (&self.page, &self.refused) {
            (_, Some(refused)) => {
                note(format!("Tempest only opens web pages and files, not “{refused}”."))
                    .into_any_element()
            }
            (None, _) => note("The browser pane is not available on this platform yet.".into())
                .into_any_element(),
            (Some(_), None) if self.state.url.is_empty() => {
                note("Enter an address above.".into()).into_any_element()
            }
            (Some(page), None) => page.element(),
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme::base())
            .child(toolbar)
            .child(div().flex_1().overflow_hidden().child(body))
    }
}

#[cfg(target_os = "macos")]
mod native {
    use std::ffi::{CStr, CString, c_char};
    use std::ptr::NonNull;

    use gpui_kit::prelude::*;
    use gpui_kit::{AnyElement, App, NativeView, Window};
    use objc2::rc::{Allocated, Retained};
    use objc2::runtime::{AnyObject, Bool};
    use objc2::{class, msg_send};

    use super::PageState;
    use crate::theme;

    #[link(name = "WebKit", kind = "framework")]
    unsafe extern "C" {}

    pub(super) struct Page {
        view: NativeView,
        web_view: Retained<AnyObject>,
    }

    fn ns_string(text: &str) -> Option<Retained<AnyObject>> {
        let text = CString::new(text).ok()?;
        // SAFETY: `text` is nul-terminated UTF-8 that outlives the call.
        unsafe { msg_send![class!(NSString), stringWithUTF8String: text.as_ptr()] }
    }

    /// The text of an NSString, or of nil (empty).
    fn text_of(string: *mut AnyObject) -> String {
        if string.is_null() {
            return String::new();
        }
        // SAFETY: `string` is a live NSString; UTF8String is valid until
        // the autorelease pool drains, and is copied here.
        unsafe {
            let utf8: *const c_char = msg_send![string, UTF8String];
            if utf8.is_null() {
                String::new()
            } else {
                CStr::from_ptr(utf8).to_string_lossy().into_owned()
            }
        }
    }

    impl Page {
        /// `None` where GPUI cannot composite a native view.
        pub fn new(window: &mut Window, cx: &mut App) -> Option<Self> {
            // SAFETY: WKWebView is an NSView subclass from the linked WebKit
            // framework, created on the main thread and attached nowhere else.
            let web_view: Retained<AnyObject> = unsafe {
                let allocated: Allocated<AnyObject> = msg_send![class!(WKWebView), alloc];
                msg_send![allocated, init]
            };
            // SAFETY: the pointer is to a live NSView, retained by `web_view`
            // for as long as the `NativeView` made from it.
            let view =
                unsafe { NativeView::new(NonNull::from(&*web_view).cast(), window, cx).ok()? };
            view.set_background(theme::base(), cx);
            Some(Self { view, web_view })
        }

        pub fn element(&self) -> AnyElement {
            self.view.clone().into_any_element()
        }

        pub fn load(&self, url: &str) {
            let Some(text) = ns_string(url) else {
                return;
            };
            // SAFETY: plain WebKit calls on the main thread. `URLWithString:`
            // returns nil for text that is not an address, which is checked.
            unsafe {
                let address: *mut AnyObject = msg_send![class!(NSURL), URLWithString: &*text];
                if address.is_null() {
                    return;
                }
                let request: *mut AnyObject =
                    msg_send![class!(NSURLRequest), requestWithURL: address];
                let _: *mut AnyObject = msg_send![&*self.web_view, loadRequest: request];
            }
        }

        pub fn go_back(&self) {
            // SAFETY: a WebKit call on the main thread; it does nothing when
            // there is nowhere to go.
            let _: *mut AnyObject = unsafe { msg_send![&*self.web_view, goBack] };
        }

        pub fn go_forward(&self) {
            // SAFETY: as `go_back`.
            let _: *mut AnyObject = unsafe { msg_send![&*self.web_view, goForward] };
        }

        pub fn reload(&self) {
            // SAFETY: as `go_back`.
            let _: *mut AnyObject = unsafe { msg_send![&*self.web_view, reload] };
        }

        pub fn stop(&self) {
            // SAFETY: as `go_back`.
            let _: () = unsafe { msg_send![&*self.web_view, stopLoading] };
        }

        pub fn state(&self) -> PageState {
            // SAFETY: property reads on the main thread; `URL` and `title`
            // may be nil, which `text_of` takes as empty.
            unsafe {
                let address: *mut AnyObject = msg_send![&*self.web_view, URL];
                let url = if address.is_null() {
                    String::new()
                } else {
                    let absolute: *mut AnyObject = msg_send![address, absoluteString];
                    text_of(absolute)
                };
                let title: *mut AnyObject = msg_send![&*self.web_view, title];
                let loading: Bool = msg_send![&*self.web_view, isLoading];
                let back: Bool = msg_send![&*self.web_view, canGoBack];
                let forward: Bool = msg_send![&*self.web_view, canGoForward];
                PageState {
                    url,
                    title: text_of(title),
                    loading: loading.as_bool(),
                    can_go_back: back.as_bool(),
                    can_go_forward: forward.as_bool(),
                }
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod native {
    use gpui_kit::{AnyElement, App, Window};

    use super::PageState;

    pub(super) struct Page;

    impl Page {
        pub fn new(_: &mut Window, _: &mut App) -> Option<Self> {
            None
        }
        pub fn element(&self) -> AnyElement {
            gpui_kit::div().into_any_element()
        }
        pub fn load(&self, _: &str) {}
        pub fn go_back(&self) {}
        pub fn go_forward(&self) {}
        pub fn reload(&self) {}
        pub fn stop(&self) {}
        pub fn state(&self) -> PageState {
            PageState::default()
        }
    }
}
