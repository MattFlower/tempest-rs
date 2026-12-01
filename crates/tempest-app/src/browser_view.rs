//! The browser pane: a web page in a tab, with a toolbar to move about.
//!
//! The page is a WKWebView composited into the pane by GPUI's
//! `NativeView`, which hides it whenever it is not painted (so a tab that
//! is not in front keeps its page and its state) and draws GPUI popups
//! above it. macOS only for now.

use std::path::{Path, PathBuf};
use std::time::Duration;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::*;
use gpui_kit::{Context, Entity, EventEmitter, Focusable, Window, div, px};
use tempest_core::url_utils::{host_of, is_navigable, resolve_omnibox_input};

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::{Disableable, Sizable};
use tempest_core::bookmarks::{Bookmark, Bookmarks, normalize_url};

use crate::theme;
use crate::vcs_view::button;

/// How often the page is asked where it is and what it is called.
const POLL: Duration = Duration::from_millis(500);

pub enum BrowserViewEvent {
    /// The page went somewhere, or its title changed.
    Changed,
    /// Show this address in the default browser.
    OpenExternally(String),
    /// Open the file a viewer shows in the editor.
    EditFile(String),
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
    /// Set when this is a viewer of a file rather than a browser.
    viewer: Option<Viewer>,
    /// How much larger or smaller than life the page is shown.
    zoom: f64,
    /// The find bar, while it is open.
    find: Option<Entity<InputState>>,
    /// The repository's bookmarks, once read, and where they are kept.
    bookmarks: Vec<Bookmark>,
    bookmark_store: Option<(PathBuf, String)>,
    /// Counts the changes made to the bookmarks.
    bookmark_change: u64,
    /// The bookmark being renamed, and where its new name is typed.
    renaming: Option<(String, Entity<InputState>)>,
}

/// The zoom steps, as browsers have them.
const ZOOM_STEPS: [f64; 13] = [0.25, 0.33, 0.5, 0.67, 0.75, 0.9, 1., 1.1, 1.25, 1.5, 1.75, 2., 3.];

/// A file shown as a page: markdown rendered, or an image as it is.
struct Viewer {
    file: PathBuf,
    markdown: bool,
    /// Where the rendered markdown is kept.
    preview: PathBuf,
    /// The file's modification time and size when it was last shown.
    stamp: Option<(u64, u64)>,
    /// A look at the file is under way.
    checking: bool,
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
        let mut view = Self {
            page,
            address,
            state: PageState::default(),
            refused: None,
            viewer: None,
            zoom: 1.,
            find: None,
            bookmarks: Vec::new(),
            bookmark_store: None,
            bookmark_change: 0,
            renaming: None,
        };
        if !url.is_empty() {
            view.navigate(url, window, cx);
        }
        view
    }

    /// A viewer of a markdown file (rendered) or an image, which follows
    /// the file as it changes. Rendered markdown is kept in `previews`.
    pub fn viewer(
        file: PathBuf,
        markdown: bool,
        previews: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut view = Self::new("", window, cx);
        let name = tempest_core::workspace::stable_id(&file.to_string_lossy());
        let preview = previews.join(format!("{name}.html"));
        view.viewer = Some(Viewer { file, markdown, preview, stamp: None, checking: false });
        view.check_viewer(window, cx);
        view
    }

    /// Look at the viewer's file, off the main thread, and show it again
    /// if it has changed.
    fn check_viewer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(viewer) = self.viewer.as_mut().filter(|viewer| !viewer.checking) else {
            return;
        };
        viewer.checking = true;
        let (file, markdown, preview, known) =
            (viewer.file.clone(), viewer.markdown, viewer.preview.clone(), viewer.stamp);
        cx.spawn_in(window, async move |this, cx| {
            let shown = cx
                .background_executor()
                .spawn(async move {
                    let metadata = std::fs::metadata(&file).ok()?;
                    let modified =
                        metadata.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
                    let stamp = (modified.as_millis() as u64, metadata.len());
                    if known == Some(stamp) {
                        return None;
                    }
                    std::fs::create_dir_all(preview.parent()?).ok()?;
                    if !markdown {
                        // A page around the image: on the app's background,
                        // centred, and no larger than the pane. The stamp
                        // in the address makes a changed image load afresh.
                        let address = tempest_core::url_utils::file_url(&file.to_string_lossy());
                        let html = format!(
                            "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><style>\
                             html,body{{margin:0;height:100%;background:#2e2e2e}}\
                             body{{display:flex;align-items:center;justify-content:center}}\
                             img{{max-width:100%;max-height:100%;object-fit:contain}}\
                             </style></head><body><img src=\"{address}?{}\"></body></html>",
                            stamp.0
                        );
                        std::fs::write(&preview, html).ok()?;
                        return Some((stamp, preview));
                    }
                    let text = String::from_utf8_lossy(&std::fs::read(&file).ok()?).into_owned();
                    let title = file.file_name()?.to_string_lossy().into_owned();
                    let html = tempest_core::markdown::build_markdown_html_in(
                        &text,
                        &title,
                        file.parent(),
                    );
                    std::fs::write(&preview, html).ok()?;
                    Some((stamp, preview))
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                let Some(viewer) = &mut this.viewer else {
                    return;
                };
                viewer.checking = false;
                if let Some((stamp, page)) = shown {
                    viewer.stamp = Some(stamp);
                    this.navigate(
                        &tempest_core::url_utils::file_url(&page.to_string_lossy()),
                        window,
                        cx,
                    );
                }
            });
        })
        .detach();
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

    /// Keep bookmarks for a repository, in a directory. They are read now,
    /// in the background.
    pub fn set_bookmark_store(&mut self, dir: PathBuf, repo_path: String, cx: &mut Context<Self>) {
        self.bookmark_store = Some((dir, repo_path));
        self.with_bookmarks(|_| {}, cx);
    }

    /// Change the bookmarks on disk and show them as they then are.
    fn with_bookmarks(
        &mut self,
        change: impl FnOnce(&mut Bookmarks) + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        let Some((dir, repo_path)) = self.bookmark_store.clone() else {
            return;
        };
        // Two changes may finish in either order; the list shown is the
        // one read after the later of them.
        self.bookmark_change += 1;
        let number = self.bookmark_change;
        cx.spawn(async move |this, cx| {
            let bookmarks = cx
                .background_executor()
                .spawn(async move { tempest_core::bookmarks::change(&dir, &repo_path, change) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.bookmark_change == number {
                    this.bookmarks = bookmarks;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// The bookmark for the page showing, if it has one.
    fn bookmark_here(&self) -> Option<&Bookmark> {
        let here = normalize_url(&self.state.url);
        self.bookmarks.iter().find(|bookmark| normalize_url(&bookmark.url) == here)
    }

    /// Bookmark the page showing, or take its bookmark away.
    fn toggle_bookmark(&mut self, cx: &mut Context<Self>) {
        if self.state.url.is_empty() {
            return;
        }
        match self.bookmark_here().map(|bookmark| bookmark.id.clone()) {
            Some(id) => self.with_bookmarks(move |bookmarks| bookmarks.remove(&id), cx),
            None => {
                let (url, label) = (self.state.url.clone(), self.label());
                self.with_bookmarks(move |bookmarks| bookmarks.add(&url, &label), cx);
            }
        }
    }

    /// Open the bar that renames the bookmark of the page showing.
    fn open_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(bookmark) = self.bookmark_here().cloned() else {
            return;
        };
        let input = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("Bookmark name");
            input.set_value(bookmark.label.clone(), window, cx);
            input
        });
        cx.subscribe(&input, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.finish_rename(cx);
            }
        })
        .detach();
        input.update(cx, |input, cx| input.focus(window, cx));
        self.renaming = Some((bookmark.id, input));
        cx.notify();
    }

    /// Give the bookmark the name typed, unless it is empty.
    fn finish_rename(&mut self, cx: &mut Context<Self>) {
        let Some((id, input)) = self.renaming.take() else {
            return;
        };
        let label = input.read(cx).value().trim().to_owned();
        if !label.is_empty() {
            self.with_bookmarks(move |bookmarks| bookmarks.update(&id, &label, None), cx);
        }
        cx.notify();
    }

    /// Show the page a step larger or smaller, or at its own size.
    fn step_zoom(&mut self, step: i32, cx: &mut Context<Self>) {
        let at = ZOOM_STEPS.iter().position(|level| *level >= self.zoom - 0.001).unwrap_or(6);
        self.zoom = match step {
            0 => 1.,
            step => ZOOM_STEPS[(at as i32 + step).clamp(0, ZOOM_STEPS.len() as i32 - 1) as usize],
        };
        if let Some(page) = &self.page {
            page.set_zoom(self.zoom);
        }
        cx.notify();
    }

    /// Open the find bar, or go back to it.
    fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input = match &self.find {
            Some(input) => input.clone(),
            None => {
                let input = cx.new(|cx| InputState::new(window, cx).placeholder("Find in page"));
                cx.subscribe(&input, |this, input, event: &InputEvent, cx| match event {
                    InputEvent::PressEnter { shift, .. } => this.find_again(&input, !*shift, cx),
                    InputEvent::Change => this.find_again(&input, true, cx),
                    _ => {}
                })
                .detach();
                self.find = Some(input.clone());
                input
            }
        };
        input.update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    /// Ask the page to find the text again, onwards or backwards. The
    /// text is handed over as a JSON string, so it is only ever text.
    fn find_again(&mut self, input: &Entity<InputState>, forward: bool, cx: &mut Context<Self>) {
        let text = input.read(cx).value().to_string();
        let (Some(page), Ok(text)) = (&self.page, serde_json::to_string(&text)) else {
            return;
        };
        page.run_script(&format!("window.find({text}, false, {}, true)", !forward));
    }

    fn close_find(&mut self, cx: &mut Context<Self>) {
        self.find = None;
        if let Some(page) = &self.page {
            page.run_script("window.getSelection().removeAllRanges()");
        }
        cx.notify();
    }

    fn poll(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.check_viewer(window, cx);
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
        let tool = |id: &'static str, icon: IconName, tip: &'static str| {
            Button::new(id).ghost().small().icon(icon).tooltip(tip)
        };
        let bookmarked = self.bookmark_here().is_some();
        let view = cx.entity().downgrade();
        let bookmarks = self.bookmarks.clone();
        let (list_view, more_view) = (view.clone(), view.clone());
        let zoom = self.zoom;
        let toolbar = div()
            .h(px(34.))
            .flex_none()
            .px_2()
            .flex()
            .items_center()
            .gap_1()
            .border_b_1()
            .border_color(theme::surface0())
            .child(
                tool("browser-back", IconName::ArrowLeft, "Back")
                    .disabled(!self.state.can_go_back)
                    .on_click(cx.listener(|this, _, _, _| {
                        if let Some(page) = &this.page {
                            page.go_back();
                        }
                    })),
            )
            .child(
                tool("browser-forward", IconName::ArrowRight, "Forward")
                    .disabled(!self.state.can_go_forward)
                    .on_click(cx.listener(|this, _, _, _| {
                        if let Some(page) = &this.page {
                            page.go_forward();
                        }
                    })),
            )
            .child(
                if self.state.loading {
                    tool("browser-reload", IconName::X, "Stop")
                } else {
                    tool("browser-reload", IconName::RotateCw, "Reload")
                }
                .on_click(cx.listener(|this, _, _, _| {
                    if let Some(page) = &this.page {
                        if this.state.loading { page.stop() } else { page.reload() }
                    }
                })),
            )
            .child(
                div()
                    .flex_1()
                    .rounded_md()
                    .border_1()
                    .border_color(theme::surface1())
                    .child(Input::new(&self.address).appearance(false)),
            )
            .when(self.bookmark_store.is_some(), |toolbar| {
                toolbar
                    .child(
                        tool(
                            "browser-bookmark",
                            if bookmarked { IconName::StarFill } else { IconName::Star },
                            if bookmarked { "Remove Bookmark" } else { "Bookmark This Page" },
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_bookmark(cx))),
                    )
                    .child(
                        tool("browser-bookmarks", IconName::BookOpen, "Bookmarks").dropdown_menu(
                            move |mut menu, _, _| {
                                if bookmarks.is_empty() {
                                    menu = menu.label("No bookmarks in this repository");
                                }
                                for bookmark in &bookmarks {
                                    let (view, url) = (list_view.clone(), bookmark.url.clone());
                                    menu = menu.item(
                                        PopupMenuItem::new(bookmark.label.clone()).on_click(
                                            move |_, window, cx| {
                                                let _ = view.update(cx, |this, cx| {
                                                    this.navigate(&url, window, cx)
                                                });
                                            },
                                        ),
                                    );
                                }
                                menu
                            },
                        ),
                    )
            })
            .child(tool("browser-more", IconName::Ellipsis, "More").dropdown_menu(
                move |menu, _, _| {
                    let act = |label: String,
                               act: fn(
                        &mut BrowserView,
                        &mut Window,
                        &mut Context<BrowserView>,
                    )| {
                        let view = more_view.clone();
                        PopupMenuItem::new(label).on_click(move |_, window, cx| {
                            let view = view.clone();
                            // After the menu has closed and given focus back.
                            window.defer(cx, move |window, cx| {
                                let _ = view.update(cx, |this, cx| act(this, window, cx));
                            });
                        })
                    };
                    menu.item(act("Find in Page…".to_owned(), |this, window, cx| {
                        this.open_find(window, cx)
                    }))
                    .when(bookmarked, |menu| {
                        menu.item(act("Rename Bookmark…".to_owned(), |this, window, cx| {
                            this.open_rename(window, cx)
                        }))
                    })
                    .separator()
                    .item(act("Zoom In".to_owned(), |this, _, cx| this.step_zoom(1, cx)))
                    .item(act("Zoom Out".to_owned(), |this, _, cx| this.step_zoom(-1, cx)))
                    .item(act(format!("Actual Size ({:.0}%)", zoom * 100.), |this, _, cx| {
                        this.step_zoom(0, cx)
                    }))
                    .separator()
                    .item(act(
                        "Open in Default Browser".to_owned(),
                        |this, _, cx| {
                            if !this.state.url.is_empty() {
                                cx.emit(BrowserViewEvent::OpenExternally(this.state.url.clone()));
                            }
                        },
                    ))
                },
            ));
        // The find bar sits under the toolbar while it is open.
        let find_bar =
            self.find.as_ref().map(|input| {
                let (previous, next) = (input.clone(), input.clone());
                div()
                    .h(px(32.))
                    .flex_none()
                    .px_2()
                    .flex()
                    .items_center()
                    .gap_1()
                    .border_b_1()
                    .border_color(theme::surface0())
                    .child(
                        div()
                            .w(px(280.))
                            .rounded_md()
                            .border_1()
                            .border_color(theme::surface1())
                            .child(Input::new(input).appearance(false)),
                    )
                    .child(tool("browser-find-previous", IconName::ChevronUp, "Previous").on_click(
                        cx.listener(move |this, _, _, cx| this.find_again(&previous, false, cx)),
                    ))
                    .child(tool("browser-find-next", IconName::ChevronDown, "Next").on_click(
                        cx.listener(move |this, _, _, cx| this.find_again(&next, true, cx)),
                    ))
                    .child(div().flex_1())
                    .child(
                        tool("browser-find-close", IconName::X, "Close")
                            .on_click(cx.listener(|this, _, _, cx| this.close_find(cx))),
                    )
            });
        // And so does the bar that renames a bookmark.
        let rename_bar = self.renaming.as_ref().map(|(_, input)| {
            div()
                .h(px(32.))
                .flex_none()
                .px_2()
                .flex()
                .items_center()
                .gap_2()
                .border_b_1()
                .border_color(theme::surface0())
                .text_size(px(12.))
                .child(div().text_color(theme::overlay()).child("Bookmark name"))
                .child(
                    div()
                        .w(px(320.))
                        .rounded_md()
                        .border_1()
                        .border_color(theme::surface1())
                        .child(Input::new(input).appearance(false)),
                )
                .child(
                    button("browser-rename-save", "Save")
                        .on_click(cx.listener(|this, _, _, cx| this.finish_rename(cx))),
                )
                .child(div().flex_1())
                .child(tool("browser-rename-close", IconName::X, "Cancel").on_click(cx.listener(
                    |this, _, _, cx| {
                        this.renaming = None;
                        cx.notify();
                    },
                )))
        });
        // A viewer has the file's name where a browser has its toolbar.
        let toolbar = match &self.viewer {
            None => toolbar,
            Some(viewer) => {
                let path = viewer.file.to_string_lossy().into_owned();
                let name = viewer.file.file_name().map(|name| name.to_string_lossy().into_owned());
                div()
                    .h(px(30.))
                    .flex_none()
                    .px_3()
                    .flex()
                    .items_center()
                    .gap_2()
                    .border_b_1()
                    .border_color(theme::surface0())
                    .text_size(px(12.))
                    .child(div().flex_none().child(name.unwrap_or_default()))
                    .child(
                        div().flex_1().truncate().text_color(theme::overlay()).child(path.clone()),
                    )
                    // Larger and smaller, for a document or a picture.
                    .child(
                        tool("viewer-zoom-out", IconName::Minus, "Zoom Out")
                            .on_click(cx.listener(|this, _, _, cx| this.step_zoom(-1, cx))),
                    )
                    .child(
                        div()
                            .flex_none()
                            .w(px(36.))
                            .text_center()
                            .text_color(theme::overlay())
                            .child(format!("{}%", (self.zoom * 100.).round() as i64)),
                    )
                    .child(
                        tool("viewer-zoom-in", IconName::Plus, "Zoom In")
                            .on_click(cx.listener(|this, _, _, cx| this.step_zoom(1, cx))),
                    )
                    .when(viewer.markdown, |bar| {
                        bar.child(
                            tool("viewer-find", IconName::Search, "Find in Document").on_click(
                                cx.listener(|this, _, window, cx| this.open_find(window, cx)),
                            ),
                        )
                    })
                    .when(viewer.markdown, |bar| {
                        bar.child(button("viewer-edit", "Edit").on_click(cx.listener(
                            move |_, _, _, cx| cx.emit(BrowserViewEvent::EditFile(path.clone())),
                        )))
                    })
            }
        };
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
            .children(find_bar)
            .children(rename_bar)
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
            let page = Self { view, web_view };
            page.keep_links_in_the_pane();
            Some(page)
        }

        pub fn element(&self) -> AnyElement {
            self.view.clone().into_any_element()
        }

        /// A link that asks for a new window (`target="_blank"`,
        /// `window.open`) would go nowhere: there is no window to give it.
        /// Every page is told, before its own scripts run, to open such
        /// links where it is. Two fingers swiped sideways go back and
        /// forward, as in Safari.
        fn keep_links_in_the_pane(&self) {
            const SCRIPT: &str = r#"(() => {
  // Only to a web page (or, from a file being viewed, to another file):
  // never a script address or another program's scheme.
  const allowed = (address) => {
    try {
      const scheme = new URL(address, window.location.href).protocol;
      return scheme === 'http:' || scheme === 'https:' ||
        (scheme === 'file:' && window.location.protocol === 'file:');
    } catch (_) { return false; }
  };
  document.addEventListener('click', (event) => {
    const link = event.target && event.target.closest && event.target.closest('a[target]');
    if (!link || ['_self', '_parent', '_top'].includes(link.target)) return;
    if (allowed(link.href)) link.target = '_self'; else event.preventDefault();
  }, true);
  window.open = (address) => {
    if (address && allowed(address)) window.location.href = address;
    return window;
  };
})();"#;
            let Some(source) = ns_string(SCRIPT) else {
                return;
            };
            // SAFETY: WebKit calls on the main thread, on the view just
            // made. `WKUserScript`'s initialiser takes the source, when to
            // run it (0: at the document's start) and whether only in the
            // main frame.
            unsafe {
                let configuration: *mut AnyObject = msg_send![&*self.web_view, configuration];
                let controller: *mut AnyObject = msg_send![configuration, userContentController];
                let allocated: Allocated<AnyObject> = msg_send![class!(WKUserScript), alloc];
                let script: Retained<AnyObject> = msg_send![
                    allocated,
                    initWithSource: &*source,
                    injectionTime: 0isize,
                    forMainFrameOnly: Bool::NO,
                ];
                if !controller.is_null() {
                    let _: () = msg_send![controller, addUserScript: &*script];
                }
                let _: () =
                    msg_send![&*self.web_view, setAllowsBackForwardNavigationGestures: Bool::YES];
            }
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

        /// Show the page larger or smaller: 1 is its own size.
        pub fn set_zoom(&self, zoom: f64) {
            // SAFETY: a WebKit property set on the main thread.
            let _: () = unsafe { msg_send![&*self.web_view, setPageZoom: zoom] };
        }

        /// Run a script in the page, wanting nothing back.
        pub fn run_script(&self, script: &str) {
            let Some(text) = ns_string(script) else {
                return;
            };
            // SAFETY: a WebKit call on the main thread; a nil completion
            // handler is allowed and means the result is not wanted.
            unsafe {
                let none: *const AnyObject = std::ptr::null();
                let _: () =
                    msg_send![&*self.web_view, evaluateJavaScript: &*text, completionHandler: none];
            }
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
        pub fn set_zoom(&self, _: f64) {}
        pub fn run_script(&self, _: &str) {}
        pub fn state(&self) -> PageState {
            PageState::default()
        }
    }
}
