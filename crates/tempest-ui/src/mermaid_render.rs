//! Offscreen Mermaid diagram rasterizer for inline display inside GPUI views.
//!
//! Renders Mermaid source with the embedded `mermaid.js` inside a hidden,
//! unshown `WKWebView` on macOS, snapshots it at native Retina resolution,
//! and converts it to an in-memory PNG `gpui_kit::Image` off the main thread.
//! This avoids compositing a native `NSView` inside scrollable GPUI containers
//! (which would fight scroll wheels and clip masks).

use std::sync::Arc;

use gpui_kit::{App, Image, Task};

/// A rasterized Mermaid diagram ready for GPUI `img(...)` rendering.
#[derive(Clone)]
pub struct RenderedDiagram {
    pub image: Arc<Image>,
    /// Natural logical width in points.
    pub width: f32,
    /// Natural logical height in points.
    pub height: f32,
}

/// Zoom of a Mermaid diagram shown inline (PR Review's orientation brief,
/// Architecture's dependency graph).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DiagramZoom {
    /// Fit inside the card's width and viewport height.
    Fit,
    /// Explicit scale factor relative to the diagram's natural logical size (`1.0` = 100%).
    Scale(f32),
}

impl Default for DiagramZoom {
    fn default() -> Self {
        Self::Scale(1.)
    }
}

impl DiagramZoom {
    pub const STEPS: &'static [f32] = &[0.25, 0.5, 0.75, 1.0, 1.25, 1.5, 2.0, 2.5, 3.0];
    pub const MIN_SCALE: f32 = 0.25;
    pub const MAX_SCALE: f32 = 3.0;

    /// Next larger zoom step, using the measured `fitted_scale` when in [`Self::Fit`]
    /// so zooming in from Fit always enlarges what is currently on screen.
    pub fn step_in_from(self, fitted_scale: Option<f32>) -> Option<Self> {
        let current = match self {
            Self::Scale(s) => s,
            Self::Fit => fitted_scale.unwrap_or(1.0),
        };
        Self::STEPS.iter().copied().find(|&step| step > current + 0.01).map(Self::Scale)
    }

    /// Next smaller zoom step, using the measured `fitted_scale` when in [`Self::Fit`]
    /// so zooming out from Fit never enlarges a fitted diagram.
    pub fn step_out_from(self, fitted_scale: Option<f32>) -> Option<Self> {
        let current = match self {
            Self::Scale(s) => s,
            Self::Fit => fitted_scale?,
        };
        Self::STEPS.iter().rev().copied().find(|&step| step < current - 0.01).map(Self::Scale)
    }

    pub fn label(self) -> String {
        match self {
            Self::Fit => "Fit".to_owned(),
            Self::Scale(s) => format!("{}%", (s * 100.).round() as u32),
        }
    }
}

/// Render a Mermaid diagram into an inline GPUI `Image`.
///
/// The WebKit layout and snapshot happen asynchronously on the main thread
/// inside an unshown offscreen `WKWebView`; TIFF→PNG transcoding runs on the
/// background executor.
pub fn render_mermaid_inline(
    mermaid: String,
    dark: bool,
    cx: &mut App,
) -> Task<Result<RenderedDiagram, String>> {
    #[cfg(target_os = "macos")]
    {
        macos::render(mermaid, dark, cx)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (mermaid, dark);
        cx.spawn(async move |_| {
            Err("Inline diagram rendering is currently supported on macOS".to_owned())
        })
    }
}

/// Convert raw WebKit TIFF bytes into a compact PNG `gpui_kit::Image`.
#[cfg(target_os = "macos")]
fn tiff_to_png_image(tiff: &[u8]) -> Result<Arc<Image>, String> {
    let decoded = image::load_from_memory_with_format(tiff, image::ImageFormat::Tiff)
        .map_err(|e| format!("Could not decode diagram snapshot: {e}"))?;
    let mut png = Vec::new();
    let mut cursor = std::io::Cursor::new(&mut png);
    decoded
        .write_to(&mut cursor, image::ImageFormat::Png)
        .map_err(|e| format!("Could not encode diagram PNG: {e}"))?;
    Ok(Arc::new(Image::from_bytes(gpui_kit::ImageFormat::Png, png)))
}

#[cfg(target_os = "macos")]
mod macos {
    use std::cell::{Cell, RefCell};
    use std::ffi::{CStr, CString, c_char};
    use std::time::Duration;

    use block2::RcBlock;
    use futures::FutureExt as _;
    use futures::channel::oneshot;
    use gpui_kit::{App, Task};
    use objc2::rc::{Allocated, Retained};
    use objc2::runtime::{AnyObject, Bool};
    use objc2::{
        DefinedClass, Encode, Encoding, MainThreadMarker, MainThreadOnly, class, define_class,
        msg_send,
    };
    use objc2_foundation::NSObject;
    use tempest_core::markdown::build_mermaid_inline_html;

    use super::{RenderedDiagram, tiff_to_png_image};

    const HANDLER_NAME: &str = "tempestMermaid";
    const INITIAL_WIDTH: f64 = 2400.;
    const INITIAL_HEIGHT: f64 = 1600.;
    const MAX_WIDTH: f64 = 4096.;
    const MAX_HEIGHT: f64 = 4096.;
    const MAX_NATURAL_DIM: f64 = 8192.;
    /// Target pixel density so inline diagrams stay sharp when zoomed up to 300%.
    const TARGET_SNAPSHOT_PX_PER_PT: f64 = 3.;
    /// Hard per-axis cap on snapshot pixels (safe for all macOS GPU textures).
    const MAX_SNAPSHOT_DIM_PX: f64 = 8192.;
    /// Total pixel-area budget (~16 MP) to keep rasterization fast and memory bounded
    /// while giving wide flowcharts up to 8,192 px of crisp horizontal resolution.
    const MAX_SNAPSHOT_PIXELS: f64 = 16_000_000.;
    const RENDER_TIMEOUT: Duration = Duration::from_secs(12);

    /// Compute the `WKSnapshotConfiguration.snapshotWidth` (in points) so the
    /// captured bitmap reaches `TARGET_SNAPSHOT_PX_PER_PT` when possible and
    /// respects both `MAX_SNAPSHOT_DIM_PX` and `MAX_SNAPSHOT_PIXELS` on every display.
    pub(super) fn snapshot_width_points(width: f64, height: f64, backing: f64) -> f64 {
        let backing = if backing.is_finite() && backing >= 1. { backing } else { 1. };
        let w = width.max(1.);
        let h = height.max(1.);
        let dim_cap = MAX_SNAPSHOT_DIM_PX / w.max(h);
        let area_cap = (MAX_SNAPSHOT_PIXELS / (w * h)).sqrt();
        let desired_px_per_pt = TARGET_SNAPSHOT_PX_PER_PT.min(dim_cap).min(area_cap);
        width * (desired_px_per_pt / backing)
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CgSize {
        width: f64,
        height: f64,
    }

    unsafe impl Encode for CgSize {
        const ENCODING: Encoding = Encoding::Struct("CGSize", &[f64::ENCODING, f64::ENCODING]);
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

    enum BridgeMessage {
        Measured { width: f64, height: f64, natural_width: f64, natural_height: f64 },
        Ready,
        Error { message: String },
    }

    impl BridgeMessage {
        fn parse(text: &str) -> Option<Self> {
            let value: serde_json::Value = serde_json::from_str(text).ok()?;
            match value.get("kind")?.as_str()? {
                "measured" => {
                    let width = value.get("width")?.as_f64()?;
                    let height = value.get("height")?.as_f64()?;
                    let natural_width = value
                        .get("naturalWidth")
                        .and_then(serde_json::Value::as_f64)
                        .filter(|v| v.is_finite() && *v > 0.)
                        .unwrap_or(width);
                    let natural_height = value
                        .get("naturalHeight")
                        .and_then(serde_json::Value::as_f64)
                        .filter(|v| v.is_finite() && *v > 0.)
                        .unwrap_or(height);
                    Some(Self::Measured { width, height, natural_width, natural_height })
                }
                "ready" => Some(Self::Ready),
                "error" => Some(Self::Error {
                    message: value
                        .get("message")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("unknown error")
                        .to_owned(),
                }),
                _ => None,
            }
        }
    }

    type SnapshotResult = Result<(Vec<u8>, f32, f32), String>;

    struct HandlerIvars {
        sender: RefCell<Option<oneshot::Sender<SnapshotResult>>>,
        /// Non-owning pointers to the live offscreen `WKWebView` and `NSWindow`,
        /// cleared before teardown in `OffscreenWebView::drop`.
        web_view: Cell<*mut AnyObject>,
        window: Cell<*mut AnyObject>,
        /// Capture frame size `(width, height)` in points.
        measured: Cell<(f64, f64)>,
        /// True natural logical size `(width, height)` before capture capping.
        natural: Cell<(f64, f64)>,
    }

    define_class!(
        // SAFETY: NSObject has no subclassing requirements and `MermaidHandler`
        // does not implement `Drop`.
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "TempestMermaidHandler"]
        #[ivars = HandlerIvars]
        struct MermaidHandler;

        impl MermaidHandler {
            #[unsafe(method(userContentController:didReceiveScriptMessage:))]
            fn did_receive_script_message(&self, _: *mut AnyObject, message: *mut AnyObject) {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    if message.is_null() {
                        return;
                    }
                    // SAFETY: `message` is a live `WKScriptMessage` on the main thread.
                    let text = unsafe {
                        let body: *mut AnyObject = msg_send![message, body];
                        if body.is_null() {
                            return;
                        }
                        let is_str: Bool = msg_send![body, isKindOfClass: class!(NSString)];
                        if !is_str.as_bool() {
                            return;
                        }
                        text_of(body)
                    };
                    let Some(parsed) = BridgeMessage::parse(&text) else {
                        return;
                    };
                    match parsed {
                        BridgeMessage::Error { message } => {
                            self.finish(Err(format!("Mermaid render failed: {message}")));
                        }
                        BridgeMessage::Measured { width, height, natural_width, natural_height } => {
                            let width = width.clamp(160., MAX_WIDTH);
                            let height = height.clamp(80., MAX_HEIGHT);
                            let natural_width = natural_width.max(width);
                            let natural_height = natural_height.max(height);
                            let cap_scale =
                                (MAX_NATURAL_DIM / natural_width.max(natural_height).max(1.))
                                    .min(1.);
                            let natural_width = (natural_width * cap_scale).max(width);
                            let natural_height = (natural_height * cap_scale).max(height);
                            self.ivars().measured.set((width, height));
                            self.ivars().natural.set((natural_width, natural_height));
                            let web_view = self.ivars().web_view.get();
                            let ns_window = self.ivars().window.get();
                            if web_view.is_null() || ns_window.is_null() {
                                return;
                            }
                            let size = CgSize { width, height };
                            let frame = CgRect { x: 0., y: 0., width, height };
                            let Some(ping) = ns_string(
                                "setTimeout(() => { \
                                 window.webkit.messageHandlers.tempestMermaid.postMessage(\
                                 JSON.stringify({ kind: 'ready' })); }, 60)",
                            ) else {
                                self.finish(Err("Failed to build ready ping".to_owned()));
                                return;
                            };
                            // SAFETY: live main-thread `NSWindow` and `WKWebView`.
                            unsafe {
                                let _: () = msg_send![ns_window, setContentSize: size];
                                let _: () = msg_send![web_view, setFrame: frame];
                                let none: *const AnyObject = std::ptr::null();
                                let _: () = msg_send![
                                    web_view,
                                    evaluateJavaScript: &*ping,
                                    completionHandler: none
                                ];
                            }
                        }
                        BridgeMessage::Ready => {
                            let web_view = self.ivars().web_view.get();
                            if web_view.is_null() {
                                return;
                            }
                            let (width, height) = self.ivars().measured.get();
                            let (natural_width, natural_height) = self.ivars().natural.get();
                            let Some(tx) = self.ivars().sender.borrow_mut().take() else {
                                return;
                            };
                            let tx = RefCell::new(Some(tx));
                            let block =
                                RcBlock::new(move |image: *mut AnyObject, err: *mut AnyObject| {
                                    let Some(tx) = tx.borrow_mut().take() else {
                                        return;
                                    };
                                    if image.is_null() {
                                        let detail = if err.is_null() {
                                            "WebKit returned an empty diagram snapshot".to_owned()
                                        } else {
                                            // SAFETY: `err` is a live `NSError`.
                                            unsafe {
                                                let desc: *mut AnyObject =
                                                    msg_send![err, localizedDescription];
                                                format!("Diagram snapshot failed: {}", text_of(desc))
                                            }
                                        };
                                        let _ = tx.send(Err(detail));
                                        return;
                                    }
                                    // SAFETY: `image` is a live `NSImage` on the main thread.
                                    let tiff = unsafe {
                                        let data: *mut AnyObject =
                                            msg_send![image, TIFFRepresentation];
                                        if data.is_null() {
                                            None
                                        } else {
                                            let len: usize = msg_send![data, length];
                                            let ptr: *const u8 = msg_send![data, bytes];
                                            (!ptr.is_null() && len > 0).then(|| {
                                                std::slice::from_raw_parts(ptr, len).to_vec()
                                            })
                                        }
                                    };
                                    match tiff {
                                        Some(bytes) => {
                                            let _ = tx.send(Ok((
                                                bytes,
                                                natural_width as f32,
                                                natural_height as f32,
                                            )));
                                        }
                                        None => {
                                            let _ = tx.send(Err(
                                                "Diagram snapshot had no TIFF bytes".to_owned(),
                                            ));
                                        }
                                    }
                                });
                            let area = CgRect { x: 0., y: 0., width, height };
                            let ns_window = self.ivars().window.get();
                            // SAFETY: WebKit snapshot API on the main thread.
                            unsafe {
                                let cfg: Retained<AnyObject> =
                                    msg_send![class!(WKSnapshotConfiguration), new];
                                let _: () = msg_send![&*cfg, setRect: area];
                                let _: () = msg_send![&*cfg, setAfterScreenUpdates: Bool::YES];
                                let backing = if ns_window.is_null() {
                                    1.
                                } else {
                                    let scale: f64 = msg_send![ns_window, backingScaleFactor];
                                    if scale.is_finite() && scale >= 1. { scale } else { 1. }
                                };
                                let snap_w = snapshot_width_points(width, height, backing);
                                let num: Retained<AnyObject> =
                                    msg_send![class!(NSNumber), numberWithDouble: snap_w];
                                let _: () = msg_send![&*cfg, setSnapshotWidth: &*num];
                                let _: () = msg_send![
                                    web_view,
                                    takeSnapshotWithConfiguration: &*cfg,
                                    completionHandler: &*block
                                ];
                            }
                        }
                    }
                }));
            }
        }
    );

    impl MermaidHandler {
        fn new(sender: oneshot::Sender<SnapshotResult>, mtm: MainThreadMarker) -> Retained<Self> {
            let this = mtm.alloc::<Self>().set_ivars(HandlerIvars {
                sender: RefCell::new(Some(sender)),
                web_view: Cell::new(std::ptr::null_mut()),
                window: Cell::new(std::ptr::null_mut()),
                measured: Cell::new((INITIAL_WIDTH, INITIAL_HEIGHT)),
                natural: Cell::new((INITIAL_WIDTH, INITIAL_HEIGHT)),
            });
            // SAFETY: NSObject's `init` initializes the allocated subclass.
            unsafe { msg_send![super(this), init] }
        }

        fn finish(&self, result: SnapshotResult) {
            if let Some(tx) = self.ivars().sender.borrow_mut().take() {
                let _ = tx.send(result);
            }
        }
    }

    struct OffscreenWebView {
        window: Retained<AnyObject>,
        web_view: Retained<AnyObject>,
        handler: Retained<MermaidHandler>,
    }

    impl OffscreenWebView {
        fn start(
            html: &str,
            sender: oneshot::Sender<SnapshotResult>,
            mtm: MainThreadMarker,
        ) -> Option<Self> {
            let handler = MermaidHandler::new(sender, mtm);
            let handler_name = ns_string(HANDLER_NAME)?;
            let html_ns = ns_string(html)?;
            let frame = CgRect { x: 0., y: 0., width: INITIAL_WIDTH, height: INITIAL_HEIGHT };
            let offscreen =
                CgRect { x: -10000., y: -10000., width: INITIAL_WIDTH, height: INITIAL_HEIGHT };
            // SAFETY: AppKit and WebKit creation on the main thread.
            let (window, web_view): (Retained<AnyObject>, Retained<AnyObject>) = unsafe {
                let config: Retained<AnyObject> = msg_send![class!(WKWebViewConfiguration), new];
                let content: *mut AnyObject = msg_send![&*config, userContentController];
                let _: () = msg_send![
                    content,
                    addScriptMessageHandler: &*handler,
                    name: &*handler_name
                ];
                let alloc_wv: Allocated<AnyObject> = msg_send![class!(WKWebView), alloc];
                let web_view: Retained<AnyObject> =
                    msg_send![alloc_wv, initWithFrame: frame, configuration: &*config];

                let alloc_win: Allocated<AnyObject> = msg_send![class!(NSWindow), alloc];
                // styleMask = 0 (borderless), backing = 2 (NSBackingStoreBuffered), defer = NO.
                let window: Retained<AnyObject> = msg_send![
                    alloc_win,
                    initWithContentRect: offscreen,
                    styleMask: 0usize,
                    backing: 2usize,
                    defer: Bool::NO
                ];
                let _: () = msg_send![&*window, setReleasedWhenClosed: Bool::NO];
                let _: () = msg_send![&*window, setContentView: &*web_view];
                (window, web_view)
            };
            handler.ivars().web_view.set(Retained::as_ptr(&web_view).cast_mut());
            handler.ivars().window.set(Retained::as_ptr(&window).cast_mut());
            // SAFETY: WebKit loadHTMLString on the main thread; nil baseURL is valid.
            unsafe {
                let nil: *const AnyObject = std::ptr::null();
                let _: *mut AnyObject =
                    msg_send![&*web_view, loadHTMLString: &*html_ns, baseURL: nil];
            }
            Some(Self { window, web_view, handler })
        }
    }

    impl Drop for OffscreenWebView {
        fn drop(&mut self) {
            self.handler.ivars().web_view.set(std::ptr::null_mut());
            self.handler.ivars().window.set(std::ptr::null_mut());
            // SAFETY: Break WebKit's retain cycle and detach the offscreen window
            // on the main thread.
            unsafe {
                if let Some(name) = ns_string(HANDLER_NAME) {
                    let config: *mut AnyObject = msg_send![&*self.web_view, configuration];
                    if !config.is_null() {
                        let content: *mut AnyObject = msg_send![config, userContentController];
                        if !content.is_null() {
                            let _: () =
                                msg_send![content, removeScriptMessageHandlerForName: &*name];
                        }
                    }
                }
                let _: () = msg_send![&*self.web_view, stopLoading];
                let nil: *const AnyObject = std::ptr::null();
                let _: () = msg_send![&*self.window, setContentView: nil];
                let _: () = msg_send![&*self.window, close];
            }
        }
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

    pub(super) fn render(
        mermaid: String,
        dark: bool,
        cx: &mut App,
    ) -> Task<Result<RenderedDiagram, String>> {
        let Some(mtm) = MainThreadMarker::new() else {
            return cx.spawn(async move |_| {
                Err("Inline diagram rendering requires the main UI thread".to_owned())
            });
        };
        let html = build_mermaid_inline_html(&mermaid, dark);
        let (tx, rx) = oneshot::channel();
        let Some(offscreen) = OffscreenWebView::start(&html, tx, mtm) else {
            return cx.spawn(async move |_| {
                Err("Could not initialize offscreen WebView for diagram".to_owned())
            });
        };
        cx.spawn(async move |cx| {
            // Keep `offscreen` alive on the foreground executor until either the
            // snapshot completes or the timeout fires, then drop it immediately.
            let timer = cx.background_executor().timer(RENDER_TIMEOUT);
            let outcome = futures::select! {
                res = rx.fuse() => res.unwrap_or_else(|_| Err("Diagram render cancelled".to_owned())),
                _ = timer.fuse() => Err("Diagram rendering timed out".to_owned()),
            };
            drop(offscreen);
            let (tiff, width, height) = outcome?;
            let image = cx
                .background_executor()
                .spawn(async move { tiff_to_png_image(&tiff) })
                .await?;
            Ok(RenderedDiagram { image, width, height })
        })
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::macos::snapshot_width_points;

    #[test]
    fn snapshot_width_respects_pixel_and_dimension_caps_on_retina_and_1x() {
        // Typical wide 2400x600 diagram on 2x Retina gets full 3x sharpness (7200x1800 = 12.96 MP).
        let w = snapshot_width_points(2400., 600., 2.);
        let w_px = w * 2.;
        let h_px = w_px * (600. / 2400.);
        assert!((w_px - 7200.).abs() < 1., "got {w_px} px");
        assert!(w_px * h_px <= 16_000_001.);

        // Ultra-wide 4096x640 capture on 2x Retina caps at 8192px wide (~10.5 MP),
        // keeping 6000pt flowcharts sharp instead of stretching a 4096px bitmap.
        let w = snapshot_width_points(4096., 640., 2.);
        assert!((w * 2. - 8192.).abs() < 1., "got {} px", w * 2.);

        // Smaller 800x400 diagram on 2x or 1x captures at 3x (2400px wide).
        assert!((snapshot_width_points(800., 400., 2.) * 2. - 2400.).abs() < 0.5);
        assert!((snapshot_width_points(800., 400., 1.) - 2400.).abs() < 0.5);

        // Giant 4000x4000 square diagram stays within the 16 MP area budget (4000x4000 px).
        let w = snapshot_width_points(4000., 4000., 2.);
        let px = w * 2.;
        assert!((px - 4000.).abs() < 1., "got {px} px");
        assert!(px * px <= 16_000_001.);
    }
}
