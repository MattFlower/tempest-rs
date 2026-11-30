//! Phase 0 spike: a live WKWebView inside a GPUI pane.
//!
//! What to check by hand:
//! - The page renders, scrolls and takes typing in its text field.
//! - `cmd-shift-p` opens a GPUI popup that overlaps the page and is drawn
//!   above it; `escape` or a click outside closes it.
//! - "Hide page" removes the page and "Show page" brings it back with its
//!   state (scroll position, typed text) intact: this is the tab-switch case.
//! - Resizing the window keeps the page glued to its pane.

#[cfg(not(target_os = "macos"))]
fn main() {}

#[cfg(target_os = "macos")]
fn main() {
    spike::run();
}

#[cfg(target_os = "macos")]
mod spike {
    use std::ffi::CStr;
    use std::ptr::NonNull;

    use gpui_kit::{
        App, AppContext, Context, FocusHandle, IntoElement, KeyBinding, NativeView, Render, Window,
        WindowOptions, actions, anchored, deferred, div, point, prelude::*, px, rgb,
    };
    use objc2::rc::{Allocated, Retained};
    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send};

    #[link(name = "WebKit", kind = "framework")]
    unsafe extern "C" {}

    actions!(webview_spike, [TogglePopup, ClosePopup]);

    const PAGE: &CStr = cr#"<!doctype html>
<html><body style="font: 15px -apple-system; margin: 24px; background: #fdf6e3; color: #222">
<h2>WKWebView inside GPUI</h2>
<p><input placeholder="Type here" size="40" autofocus></p>
<script>
for (let i = 1; i <= 80; i++) {
  const p = document.createElement("p");
  p.textContent = "Scrollable line " + i;
  document.body.appendChild(p);
}
</script>
</body></html>"#;

    fn ns_string(text: &CStr) -> Retained<AnyObject> {
        // SAFETY: `text` is nul-terminated UTF-8.
        unsafe { msg_send![class!(NSString), stringWithUTF8String: text.as_ptr()] }
    }

    struct Spike {
        page: NativeView,
        _page_object: Retained<AnyObject>,
        page_visible: bool,
        popup_focus: FocusHandle,
        popup_open: bool,
    }

    impl Spike {
        fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
            // SAFETY: WKWebView is an NSView subclass from the linked WebKit
            // framework, created on the main thread and attached nowhere else.
            let (page, object) = unsafe {
                let web_view: Allocated<AnyObject> = msg_send![class!(WKWebView), alloc];
                let web_view: Retained<AnyObject> = msg_send![web_view, init];
                let _: *mut AnyObject = msg_send![
                    &*web_view,
                    loadHTMLString: &*ns_string(PAGE),
                    baseURL: std::ptr::null::<AnyObject>()
                ];
                let page = NativeView::new(NonNull::from(&*web_view).cast(), window, cx)
                    .expect("macOS composites native views");
                page.reserve_action::<TogglePopup>();
                (page, web_view)
            };
            page.set_background(rgb(0xfdf6e3), cx);
            Self {
                page,
                _page_object: object,
                page_visible: true,
                popup_focus: cx.focus_handle(),
                popup_open: false,
            }
        }

        fn toggle_popup(&mut self, _: &TogglePopup, window: &mut Window, cx: &mut Context<Self>) {
            self.popup_open = !self.popup_open;
            if self.popup_open {
                window.focus(&self.popup_focus, cx);
            }
            cx.notify();
        }

        fn close_popup(&mut self, _: &ClosePopup, _: &mut Window, cx: &mut Context<Self>) {
            self.popup_open = false;
            cx.notify();
        }
    }

    impl Render for Spike {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let sidebar = div()
                .flex_none()
                .w(px(220.))
                .p_4()
                .flex()
                .flex_col()
                .gap_3()
                .bg(rgb(0x1e1e1e))
                .text_color(rgb(0xd4d4d4))
                .child("GPUI sidebar")
                .child(
                    div()
                        .id("toggle-page")
                        .p_2()
                        .rounded_md()
                        .bg(rgb(0x3e7bfa))
                        .cursor_pointer()
                        .child(if self.page_visible {
                            "Hide page"
                        } else {
                            "Show page"
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.page_visible = !this.page_visible;
                            cx.notify();
                        })),
                )
                .child("cmd-shift-p: popup over the page");

            let popup = deferred(
                anchored().position(point(px(140.), px(90.))).child(
                    div()
                        .id("popup")
                        .track_focus(&self.popup_focus)
                        .on_mouse_down_out(cx.listener(|this, _, window, cx| {
                            this.close_popup(&ClosePopup, window, cx);
                        }))
                        .occlude()
                        .w(px(360.))
                        .p_4()
                        .rounded_lg()
                        .shadow_xl()
                        .bg(rgb(0x1f2933))
                        .text_color(rgb(0xffffff))
                        .child("A GPUI popup drawn over the web page"),
                ),
            )
            .with_priority(1);

            div()
                .size_full()
                .flex()
                .on_action(cx.listener(Self::toggle_popup))
                .on_action(cx.listener(Self::close_popup))
                .child(sidebar)
                .child(
                    div()
                        .flex_1()
                        .bg(rgb(0x2d2d2d))
                        .when(self.page_visible, |pane| pane.child(self.page.clone())),
                )
                .when(self.popup_open, |root| root.child(popup))
        }
    }

    pub fn run() {
        gpui_kit::application().run(|cx: &mut App| {
            gpui_kit::init(cx);
            cx.bind_keys([
                KeyBinding::new("cmd-shift-p", TogglePopup, None),
                KeyBinding::new("escape", ClosePopup, None),
            ]);
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| Spike::new(window, cx))
            })
            .expect("open window");
            cx.activate(true);
        });
    }
}
