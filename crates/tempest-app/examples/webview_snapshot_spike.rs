//! Phase 0 spike: can Tempest take a picture of a browser tab nobody is
//! looking at? Results are in `docs/phase0-spikes.md`, "Snapshots of web
//! views that are not on screen".
//!
//! ```sh
//! cargo run --release -p tempest-app --example webview_snapshot_spike -- \
//!     VARIANT [--dwell SECONDS] [--out DIR]
//! ```
//!
//! VARIANT says how the agent's tab is kept while it is not selected, and how
//! its `WKWebView` is configured:
//!
//! | variant                | tab not selected                     | scheduling policy | occlusion detection |
//! | ---------------------- | ------------------------------------ | ----------------- | ------------------- |
//! | `selected`             | stays selected (control)             | default           | on                  |
//! | `default`              | not painted: `NativeView` hides it   | default           | on                  |
//! | `behind`               | painted, under an opaque GPUI cover  | default           | on                  |
//! | `behind-nosuspend`     | painted, under an opaque GPUI cover  | none              | on                  |
//! | `behind-noocclusion`   | painted, under an opaque GPUI cover  | default           | off (SPI)           |
//! | `hidden-noocclusion`   | not painted: `NativeView` hides it   | default           | off (SPI)           |
//! | `all`                  | painted, under an opaque GPUI cover  | none              | off (SPI)           |
//! | `host`                 | as `behind-noocclusion`, and in B and E also snapshot in an off-screen host window (approach 4) |
//! | `fidelity`             | pictures for comparing by eye: page scrolled under a fixed banner, light and dark |
//!
//! Each run goes through these cases, in this order, with the tab kept as the
//! variant says from case A on:
//!
//! - `fresh`: the tab kept as the variant says since the page was made: it
//!   has never been on screen (an agent opened it in the background).
//! - `visible`: the window on screen, the tab selected (control).
//! - `A`: the tab not selected.
//! - `C`: the window covered by another window (one of this example's own).
//! - `D1`: the window moved so that 1 pt of it is left on screen, roughly what
//!   AeroSpace does to the windows of a workspace that is not shown.
//! - `D2`: the window moved off every display.
//! - `E`: the app hidden (`-[NSApp hide:]`).
//! - `long`: the tab not selected and the window covered, for `--dwell`
//!   seconds (45 by default), in case WebKit suspends a page only later.
//! - `B`: the window minimised. Last, and never restored, so that nothing is
//!   deminiaturised (which could take the keyboard); the run then quits.
//!
//! In each case the example measures CPU time of its own process and of its
//! web content and GPU processes over two seconds, reads the page's counters
//! (to see whether its JavaScript runs), writes a fresh random "marker" into
//! the page, then takes `takeSnapshotWithConfiguration:` and
//! `createPDFWithConfiguration:` and decodes the bit strips in each picture.
//! A picture is current when its marker strip shows the marker just written.
//!
//! `host` checks itself: it exits with status 1 unless every picture it
//! would hand an agent (the in-place snapshot, or in B and E the one taken in
//! the host window) shows the marker, the rAF write and the finished
//! transition, and occlusion detection could be turned off. Run it after a
//! macOS update; it catches the SPI going away or changing meaning.
//!
//! Only this example's own windows are moved, covered, hidden or minimised.
//! The app is never activated and its windows never become key. The window
//! is not resizable and cannot go full screen, so a tiling window manager
//! floats it instead of re-tiling the user's windows.

#[cfg(not(target_os = "macos"))]
fn main() {}

#[cfg(target_os = "macos")]
fn main() {
    spike::run();
}

#[cfg(target_os = "macos")]
mod spike {
    use std::cell::{Cell, RefCell};
    use std::ffi::{CStr, CString, c_char};
    use std::fmt::Write as _;
    use std::path::{Path, PathBuf};
    use std::ptr::NonNull;
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    use block2::RcBlock;
    use futures::FutureExt as _;
    use futures::channel::oneshot;
    use gpui_kit::{
        App, AppContext, AsyncApp, Bounds, Context, Entity, IntoElement, NativeView, Render,
        Window, WindowBounds, WindowOptions, div, point, prelude::*, px, rgb, size,
    };
    use objc2::encode::{Encode, Encoding};
    use objc2::rc::{Allocated, Retained};
    use objc2::runtime::{AnyObject, Bool};
    use objc2::{class, msg_send, sel};

    #[link(name = "WebKit", kind = "framework")]
    unsafe extern "C" {}

    const WIDTH: f64 = 640.;
    const HEIGHT: f64 = 300.;
    /// Height of the GPUI bar above the page.
    const BAR: f64 = 24.;
    const CELLS: usize = 18;
    const CELL: usize = 12;
    const STRIP_LEFT: usize = 20;
    /// Top of each strip in the page, in CSS pixels.
    const MARKER_ROW: usize = 60;
    const INTERVAL_ROW: usize = 80;
    const RAF_ROW: usize = 100;
    const CANVAS_ROW: usize = 120;
    const VIDEO_ROW: usize = 140;
    const ANIM_ROW: usize = 160;
    const RAF_MARKER_ROW: usize = 180;
    /// The box a CSS transition fades in: its centre.
    const FADE: (usize, usize) = (256, 186);
    const ANIM_TRAVEL: f64 = 204.;
    const ANIM_PERIOD_MS: f64 = 3000.;

    const PAGE: &str = r##"<!doctype html>
<html><head><meta charset="utf-8"><style>
:root { color-scheme: light dark; }
body { margin: 0; background: #ddd; color: #111; font: 13px -apple-system; min-height: 100vh; }
@media (prefers-color-scheme: dark) { body { background: #2b2b2b; color: #eee; } }
.row { position: absolute; left: 20px; height: 12px; display: flex; }
.row i { display: block; width: 12px; height: 12px; background: #fff; }
.row i.on { background: #000; }
.label { position: absolute; left: 250px; font-size: 11px; }
#text { position: absolute; left: 20px; top: 10px; font: 14px Menlo, monospace; }
#text2 { position: absolute; left: 20px; top: 32px; font: 13px Georgia, serif; }
canvas, video { position: absolute; left: 20px; width: 216px; height: 12px; }
#anim { position: absolute; left: 20px; top: 160px; width: 216px; height: 12px; background: #fff; overflow: hidden; }
#anim b { position: absolute; left: 0; top: 0; width: 12px; height: 12px; background: #000;
          animation: slide 3s linear infinite; }
@keyframes slide { from { transform: translateX(0); } to { transform: translateX(204px); } }
#spin { position: absolute; left: 400px; top: 70px; width: 60px; height: 60px; border-radius: 8px;
        background: linear-gradient(135deg, #e44, #44e); animation: spin 2s linear infinite; }
@keyframes spin { to { transform: rotate(360deg); } }
#fixed { position: fixed; left: 0; right: 0; bottom: 0; height: 28px; background: #3e7bfa; color: #fff;
         font: bold 13px -apple-system; padding: 6px 20px; box-sizing: border-box; display: none; }
#fade { position: absolute; left: 250px; top: 180px; width: 12px; height: 12px; background: #000; opacity: 0; }
#fadebox { position: absolute; left: 250px; top: 180px; width: 12px; height: 12px; background: #fff; }
#tall { position: absolute; top: 210px; left: 20px; display: none; }
</style></head><body>
<div id="text">starting</div>
<div id="text2">Georgia serif, ﬁ ligature, emoji 🦀</div>
<canvas id="canvas" width="216" height="12" style="top:120px"></canvas>
<video id="video" muted autoplay playsinline style="top:140px"></video>
<div id="anim"><b></b></div>
<div id="spin"></div>
<div class="label" style="top:60px">marker (DOM, set by the test)</div>
<div class="label" style="top:80px">setInterval 100 ms</div>
<div class="label" style="top:100px">requestAnimationFrame</div>
<div class="label" style="top:120px">canvas (marker)</div>
<div class="label" style="top:140px">video from canvas.captureStream (marker)</div>
<div class="label" style="top:160px">CSS animation</div>
<div id="fadebox"></div><div id="fade"></div>
<div class="label" style="top:180px; left:270px">marker written in rAF; box faded in by a 300 ms CSS transition</div>
<div id="tall"></div>
<div id="fixed">position: fixed banner</div>
<script>
const CELLS = 18;
function makeRow(top) {
  const row = document.createElement("div");
  row.className = "row";
  row.style.top = top + "px";
  for (let i = 0; i < CELLS; i++) row.appendChild(document.createElement("i"));
  document.body.appendChild(row);
  return row;
}
function bits(value) {
  const out = [1];
  for (let b = 15; b >= 0; b--) out.push((value >> b) & 1);
  out.push(0);
  return out;
}
function setRow(row, value) {
  const b = bits(value & 0xffff);
  row.childNodes.forEach((cell, i) => { cell.className = b[i] ? "on" : ""; });
}
function drawBits(ctx, value) {
  const b = bits(value & 0xffff);
  for (let i = 0; i < CELLS; i++) {
    ctx.fillStyle = b[i] ? "#000" : "#fff";
    ctx.fillRect(i * 12, 0, 12, 12);
  }
}
const state = { marker: 0, interval: 0, raf: 0, rafMarker: 0 };
const markerRow = makeRow(60), intervalRow = makeRow(80), rafRow = makeRow(100);
const rafMarkerRow = makeRow(180);
setRow(rafMarkerRow, 0);
const canvasCtx = document.getElementById("canvas").getContext("2d");
const source = document.createElement("canvas");
source.width = 216; source.height = 12;
const sourceCtx = source.getContext("2d");
drawBits(sourceCtx, 0);
const video = document.getElementById("video");
video.srcObject = source.captureStream(30);
video.play().catch(() => {});
setRow(markerRow, 0); drawBits(canvasCtx, 0);
setInterval(() => {
  state.interval++;
  setRow(intervalRow, state.interval);
  drawBits(sourceCtx, state.marker);
  document.getElementById("text").textContent =
    "interval " + state.interval + "  raf " + state.raf + "  marker " + state.marker +
    "  " + new Date().toLocaleTimeString();
}, 100);
function frame() {
  state.raf++;
  setRow(rafRow, state.raf);
  requestAnimationFrame(frame);
}
requestAnimationFrame(frame);
function counters() {
  const anim = document.getAnimations().find(a => a.animationName === "slide");
  return JSON.stringify({
    marker: state.marker, interval: state.interval, raf: state.raf,
    anim: anim ? anim.currentTime : null,
    visibility: document.visibilityState, videoTime: video.currentTime,
    rafMarker: state.rafMarker,
    fade: getComputedStyle(document.getElementById("fade")).opacity,
  });
}
function setMarker(value) {
  state.marker = value;
  setRow(markerRow, value);
  drawBits(canvasCtx, value);
  drawBits(sourceCtx, value);
  requestAnimationFrame(() => { state.rafMarker = value; setRow(rafMarkerRow, value); });
  const fade = document.getElementById("fade");
  fade.style.transition = "none";
  fade.style.opacity = "0";
  void fade.offsetWidth;
  fade.style.transition = "opacity 300ms linear";
  fade.style.opacity = "1";
  return counters();
}
function fidelity() {
  const tall = document.getElementById("tall");
  tall.style.display = "block";
  let html = "";
  for (let i = 1; i <= 60; i++) html += "<p style='margin:4px 0'>Scrolled line " + i + "</p>";
  tall.innerHTML = html;
  document.getElementById("fixed").style.display = "block";
  window.scrollTo(0, 220);
  return counters();
}
</script>
</body></html>"##;

    // ---- small AppKit and Foundation helpers --------------------------------

    #[repr(C)]
    #[derive(Clone, Copy, Debug)]
    struct NsPoint {
        x: f64,
        y: f64,
    }
    #[repr(C)]
    #[derive(Clone, Copy, Debug)]
    struct NsSize {
        width: f64,
        height: f64,
    }
    #[repr(C)]
    #[derive(Clone, Copy, Debug)]
    struct NsRect {
        origin: NsPoint,
        size: NsSize,
    }
    // SAFETY: the layouts match CGPoint, CGSize and CGRect on 64-bit macOS.
    unsafe impl Encode for NsPoint {
        const ENCODING: Encoding = Encoding::Struct("CGPoint", &[f64::ENCODING, f64::ENCODING]);
    }
    // SAFETY: as above.
    unsafe impl Encode for NsSize {
        const ENCODING: Encoding = Encoding::Struct("CGSize", &[f64::ENCODING, f64::ENCODING]);
    }
    // SAFETY: as above.
    unsafe impl Encode for NsRect {
        const ENCODING: Encoding =
            Encoding::Struct("CGRect", &[NsPoint::ENCODING, NsSize::ENCODING]);
    }
    fn rect(x: f64, y: f64, width: f64, height: f64) -> NsRect {
        NsRect { origin: NsPoint { x, y }, size: NsSize { width, height } }
    }

    fn ns_string(text: &str) -> Retained<AnyObject> {
        let text = CString::new(text).expect("no nul");
        // SAFETY: `text` is nul-terminated UTF-8.
        unsafe { msg_send![class!(NSString), stringWithUTF8String: text.as_ptr()] }
    }

    /// The text of an NSString, or of anything's description.
    fn rust_string(object: *mut AnyObject) -> String {
        if object.is_null() {
            return String::new();
        }
        // SAFETY: every object answers `description`, and UTF8String lives
        // as long as the autoreleased string it came from.
        unsafe {
            let is_string: Bool = msg_send![object, isKindOfClass: class!(NSString)];
            let string: *mut AnyObject =
                if is_string.as_bool() { object } else { msg_send![object, description] };
            let utf8: *const c_char = msg_send![string, UTF8String];
            if utf8.is_null() {
                String::new()
            } else {
                CStr::from_ptr(utf8).to_string_lossy().into_owned()
            }
        }
    }

    fn responds(object: &AnyObject, selector: objc2::runtime::Sel) -> bool {
        // SAFETY: plain introspection.
        let answer: Bool = unsafe { msg_send![object, respondsToSelector: selector] };
        answer.as_bool()
    }

    // ---- the variant --------------------------------------------------------

    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Tab {
        /// Painted, nothing over it.
        Shown,
        /// Not painted, so `NativeView` hides its container.
        Unpainted,
        /// Painted, with an opaque GPUI element over it.
        Behind,
    }

    #[derive(Clone, Copy, Debug)]
    struct Variant {
        name: &'static str,
        not_selected: Tab,
        no_suspend: bool,
        no_occlusion: bool,
        fidelity: bool,
        /// In B and E, also move the web view into an off-screen host window
        /// that does not hide with the app, and take the snapshot there.
        host: bool,
    }

    fn variant(name: &str) -> Option<Variant> {
        let (name, not_selected, no_suspend, no_occlusion, fidelity) = match name {
            "selected" => ("selected", Tab::Shown, false, false, false),
            "default" => ("default", Tab::Unpainted, false, false, false),
            "behind" => ("behind", Tab::Behind, false, false, false),
            "behind-nosuspend" => ("behind-nosuspend", Tab::Behind, true, false, false),
            "behind-noocclusion" => ("behind-noocclusion", Tab::Behind, false, true, false),
            "hidden-noocclusion" => ("hidden-noocclusion", Tab::Unpainted, false, true, false),
            "all" => ("all", Tab::Behind, true, true, false),
            "fidelity" => ("fidelity", Tab::Behind, true, true, true),
            "host" => ("host", Tab::Behind, false, true, false),
            _ => return None,
        };
        Some(Variant {
            name,
            not_selected,
            no_suspend,
            no_occlusion,
            fidelity,
            host: name == "host",
        })
    }

    // ---- the GPUI view ------------------------------------------------------

    struct Spike {
        page: NativeView,
        tab: Tab,
    }

    impl Render for Spike {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            let label = match self.tab {
                Tab::Shown => "agent tab selected",
                Tab::Unpainted => "another tab selected (page not painted)",
                Tab::Behind => "another tab selected (page painted behind this cover)",
            };
            div()
                .size_full()
                .flex()
                .flex_col()
                .bg(rgb(0x1e1e1e))
                .child(
                    div()
                        .h(px(BAR as f32))
                        .px_2()
                        .text_color(rgb(0xd4d4d4))
                        .text_sm()
                        .child(format!("snapshot spike: {label}")),
                )
                .child(
                    div()
                        .relative()
                        .flex_1()
                        .bg(rgb(0x2d2d2d))
                        .when(self.tab != Tab::Unpainted, |pane| pane.child(self.page.clone()))
                        .when(self.tab == Tab::Behind, |pane| {
                            pane.child(
                                div()
                                    .absolute()
                                    .inset_0()
                                    .occlude()
                                    .bg(rgb(0x264f78))
                                    .text_color(rgb(0xffffff))
                                    .p_4()
                                    .child("Another tab's content, drawn by GPUI over the page"),
                            )
                        }),
                )
        }
    }

    // ---- the web view -------------------------------------------------------

    struct Web {
        view: Retained<AnyObject>,
        configuration: Retained<AnyObject>,
    }

    fn make_web_view(variant: Variant, out: &Path) -> (Web, String) {
        let mut notes = String::new();
        // SAFETY: WebKit classes from the linked framework, used on the main
        // thread. Selectors that are SPI or newer than macOS 13 are checked
        // with respondsToSelector: first.
        unsafe {
            let configuration: Retained<AnyObject> = msg_send![class!(WKWebViewConfiguration), new];
            // WKAudiovisualMediaTypeNone: the muted <video> may play unasked.
            let _: () =
                msg_send![&*configuration, setMediaTypesRequiringUserActionForPlayback: 0usize];
            let preferences: *mut AnyObject = msg_send![&*configuration, preferences];
            if responds(&*preferences, sel!(inactiveSchedulingPolicy)) {
                let before: isize = msg_send![preferences, inactiveSchedulingPolicy];
                if variant.no_suspend {
                    // WKInactiveSchedulingPolicyNone = 2 (Suspend 0, Throttle 1).
                    let _: () = msg_send![preferences, setInactiveSchedulingPolicy: 2isize];
                }
                let after: isize = msg_send![preferences, inactiveSchedulingPolicy];
                let _ = write!(notes, "inactiveSchedulingPolicy {before} -> {after}; ");
            } else {
                notes.push_str("inactiveSchedulingPolicy unavailable; ");
            }
            let allocated: Allocated<AnyObject> = msg_send![class!(WKWebView), alloc];
            let view: Retained<AnyObject> = msg_send![
                allocated,
                initWithFrame: rect(0., 0., WIDTH, HEIGHT - BAR),
                configuration: &*configuration
            ];
            let setter = sel!(_setWindowOcclusionDetectionEnabled:);
            let getter = sel!(_windowOcclusionDetectionEnabled);
            if responds(&view, setter) && responds(&view, getter) {
                let before: Bool = msg_send![&*view, _windowOcclusionDetectionEnabled];
                if variant.no_occlusion {
                    let _: () = msg_send![&*view, _setWindowOcclusionDetectionEnabled: Bool::NO];
                }
                let after: Bool = msg_send![&*view, _windowOcclusionDetectionEnabled];
                let _ = write!(
                    notes,
                    "_windowOcclusionDetectionEnabled {} -> {}; ",
                    before.as_bool(),
                    after.as_bool()
                );
            } else {
                notes.push_str("_windowOcclusionDetectionEnabled SPI missing; ");
            }
            let page = out.join("page.html");
            std::fs::write(&page, PAGE).expect("write the page");
            let file: *mut AnyObject = msg_send![
                class!(NSURL),
                fileURLWithPath: &*ns_string(&page.to_string_lossy())
            ];
            let folder: *mut AnyObject =
                msg_send![class!(NSURL), fileURLWithPath: &*ns_string(&out.to_string_lossy())];
            let _: *mut AnyObject =
                msg_send![&*view, loadFileURL: file, allowingReadAccessToURL: folder];
            (Web { view, configuration }, notes)
        }
    }

    impl Web {
        fn window(&self) -> *mut AnyObject {
            // SAFETY: NSView's window, on the main thread.
            unsafe { msg_send![&*self.view, window] }
        }

        /// The pids of the web content process and the GPU process, if WebKit
        /// says (both are SPI, so checked first).
        fn helper_pids(&self) -> (Option<i32>, Option<i32>) {
            // SAFETY: checked with respondsToSelector:, main thread.
            unsafe {
                let web = responds(&self.view, sel!(_webProcessIdentifier))
                    .then(|| msg_send![&*self.view, _webProcessIdentifier])
                    .filter(|pid: &i32| *pid > 0);
                let pool: *mut AnyObject = msg_send![&*self.configuration, processPool];
                let gpu = (!pool.is_null() && responds(&*pool, sel!(_gpuProcessIdentifier)))
                    .then(|| msg_send![pool, _gpuProcessIdentifier])
                    .filter(|pid: &i32| *pid > 0);
                (web, gpu)
            }
        }
    }

    async fn wait(cx: &AsyncApp, duration: Duration) {
        cx.background_executor().timer(duration).await;
    }

    /// Waits for `receiver` up to `limit`.
    async fn within<T>(
        cx: &AsyncApp,
        limit: Duration,
        receiver: oneshot::Receiver<T>,
    ) -> Option<T> {
        let timer = cx.background_executor().timer(limit);
        futures::select! {
            value = receiver.fuse() => value.ok(),
            () = timer.fuse() => None,
        }
    }

    async fn evaluate(cx: &AsyncApp, web: &Web, script: &str) -> (Option<String>, Duration) {
        let (sender, receiver) = oneshot::channel::<String>();
        let sender = Cell::new(Some(sender));
        let handler = RcBlock::new(move |result: *mut AnyObject, error: *mut AnyObject| {
            let text = if error.is_null() {
                rust_string(result)
            } else {
                format!("error: {}", rust_string(error))
            };
            if let Some(sender) = sender.take() {
                let _ = sender.send(text);
            }
        });
        let start = Instant::now();
        // SAFETY: the block matches `void (^)(id, NSError *)` and WebKit
        // copies it; main thread.
        unsafe {
            let _: () = msg_send![
                &*web.view,
                evaluateJavaScript: &*ns_string(script),
                completionHandler: &*handler
            ];
        }
        let value = within(cx, Duration::from_secs(5), receiver).await;
        (value, start.elapsed())
    }

    /// An RGBA picture, top row first.
    struct Picture {
        width: usize,
        height: usize,
        rgba: Vec<u8>,
        bitmap: Retained<AnyObject>,
    }

    /// Draws an NSImage (a snapshot, or a PDF) into an RGBA bitmap at 1x.
    fn rasterise(image: &AnyObject) -> Option<Picture> {
        // SAFETY: AppKit drawing into a bitmap we made, main thread.
        unsafe {
            let size: NsSize = msg_send![image, size];
            let (width, height) = (size.width.round() as usize, size.height.round() as usize);
            if width == 0 || height == 0 {
                return None;
            }
            let allocated: Allocated<AnyObject> = msg_send![class!(NSBitmapImageRep), alloc];
            let bitmap: Option<Retained<AnyObject>> = msg_send![
                allocated,
                initWithBitmapDataPlanes: std::ptr::null_mut::<*mut u8>(),
                pixelsWide: width as isize,
                pixelsHigh: height as isize,
                bitsPerSample: 8isize,
                samplesPerPixel: 4isize,
                hasAlpha: Bool::YES,
                isPlanar: Bool::NO,
                colorSpaceName: &*ns_string("NSDeviceRGBColorSpace"),
                bytesPerRow: (width * 4) as isize,
                bitsPerPixel: 32isize
            ];
            let bitmap = bitmap?;
            let context: *mut AnyObject = msg_send![
                class!(NSGraphicsContext),
                graphicsContextWithBitmapImageRep: &*bitmap
            ];
            let _: () = msg_send![class!(NSGraphicsContext), saveGraphicsState];
            let _: () = msg_send![class!(NSGraphicsContext), setCurrentContext: context];
            let zero = rect(0., 0., 0., 0.);
            // NSCompositingOperationCopy = 1.
            let _: () = msg_send![
                image,
                drawInRect: rect(0., 0., width as f64, height as f64),
                fromRect: zero,
                operation: 1usize,
                fraction: 1.0f64
            ];
            let _: () = msg_send![context, flushGraphics];
            let _: () = msg_send![class!(NSGraphicsContext), restoreGraphicsState];
            let data: *const u8 = msg_send![&*bitmap, bitmapData];
            let rgba = std::slice::from_raw_parts(data, width * height * 4).to_vec();
            Some(Picture { width, height, rgba, bitmap })
        }
    }

    impl Picture {
        fn save(&self, path: &Path) {
            // SAFETY: Foundation calls on our own bitmap; main thread.
            unsafe {
                let properties: Retained<AnyObject> = msg_send![class!(NSDictionary), new];
                // NSBitmapImageFileTypePNG = 4.
                let png: *mut AnyObject = msg_send![
                    &*self.bitmap,
                    representationUsingType: 4usize,
                    properties: &*properties
                ];
                if !png.is_null() {
                    let _: Bool = msg_send![
                        png,
                        writeToFile: &*ns_string(&path.to_string_lossy()),
                        atomically: Bool::YES
                    ];
                }
            }
        }

        /// 0 for white, 1 for black, None for anything else (or transparent).
        fn bit(&self, x: usize, y: usize) -> Option<u8> {
            if x >= self.width || y >= self.height {
                return None;
            }
            let i = (y * self.width + x) * 4;
            let [r, g, b, a] = [self.rgba[i], self.rgba[i + 1], self.rgba[i + 2], self.rgba[i + 3]];
            if a < 200 {
                return None;
            }
            let light = (u32::from(r) + u32::from(g) + u32::from(b)) / 3;
            match light {
                0..=70 => Some(1),
                185..=255 => Some(0),
                _ => None,
            }
        }

        /// The value a strip at `top` shows, if it is framed (1 … 0) and clean.
        fn strip(&self, top: usize) -> Option<u16> {
            let y = top + CELL / 2;
            let cells: Option<Vec<u8>> =
                (0..CELLS).map(|i| self.bit(STRIP_LEFT + i * CELL + CELL / 2, y)).collect();
            let cells = cells?;
            if cells[0] != 1 || cells[CELLS - 1] != 0 {
                return None;
            }
            Some(cells[1..CELLS - 1].iter().fold(0u16, |value, bit| (value << 1) | u16::from(*bit)))
        }

        /// Where the animated box's left edge is, in CSS pixels from the strip's left.
        fn anim_x(&self) -> Option<usize> {
            let y = ANIM_ROW + CELL / 2;
            (STRIP_LEFT..STRIP_LEFT + 216)
                .find(|x| self.bit(*x, y) == Some(1))
                .map(|x| x - STRIP_LEFT)
        }

        /// How many distinct colours there are, roughly: 1 means blank.
        fn colours(&self) -> usize {
            let mut seen = std::collections::HashSet::new();
            for pixel in self.rgba.as_chunks::<4>().0.iter().step_by(7) {
                seen.insert([pixel[0] >> 4, pixel[1] >> 4, pixel[2] >> 4, pixel[3] >> 4]);
                if seen.len() > 50 {
                    break;
                }
            }
            seen.len()
        }
    }

    struct Capture {
        picture: Option<Picture>,
        took: Duration,
        raster: Duration,
        error: Option<String>,
    }

    async fn snapshot(cx: &AsyncApp, web: &Web) -> Capture {
        let (sender, receiver) = oneshot::channel::<Result<Retained<AnyObject>, String>>();
        let sender = Cell::new(Some(sender));
        let handler = RcBlock::new(move |image: *mut AnyObject, error: *mut AnyObject| {
            // SAFETY: WebKit hands us an NSImage or null.
            let answer = match unsafe { Retained::retain(image) } {
                Some(image) => Ok(image),
                None => Err(rust_string(error)),
            };
            if let Some(sender) = sender.take() {
                let _ = sender.send(answer);
            }
        });
        let start = Instant::now();
        // SAFETY: the block matches `void (^)(NSImage *, NSError *)`; main thread.
        unsafe {
            let configuration: Retained<AnyObject> =
                msg_send![class!(WKSnapshotConfiguration), new];
            let _: () = msg_send![&*configuration, setAfterScreenUpdates: Bool::YES];
            let _: () = msg_send![
                &*web.view,
                takeSnapshotWithConfiguration: &*configuration,
                completionHandler: &*handler
            ];
        }
        finish(cx, start, receiver, Some).await
    }

    async fn pdf(cx: &AsyncApp, web: &Web) -> Capture {
        let (sender, receiver) = oneshot::channel::<Result<Retained<AnyObject>, String>>();
        let sender = Cell::new(Some(sender));
        let handler = RcBlock::new(move |data: *mut AnyObject, error: *mut AnyObject| {
            // SAFETY: WebKit hands us an NSData or null.
            let answer = match unsafe { Retained::retain(data) } {
                Some(data) => Ok(data),
                None => Err(rust_string(error)),
            };
            if let Some(sender) = sender.take() {
                let _ = sender.send(answer);
            }
        });
        let start = Instant::now();
        // SAFETY: the block matches `void (^)(NSData *, NSError *)`; main thread.
        unsafe {
            let configuration: Retained<AnyObject> = msg_send![class!(WKPDFConfiguration), new];
            let _: () = msg_send![
                &*web.view,
                createPDFWithConfiguration: &*configuration,
                completionHandler: &*handler
            ];
        }
        finish(cx, start, receiver, |data| {
            // SAFETY: NSImage reads PDF data; main thread.
            unsafe {
                let allocated: Allocated<AnyObject> = msg_send![class!(NSImage), alloc];
                msg_send![allocated, initWithData: &*data]
            }
        })
        .await
    }

    async fn finish(
        cx: &AsyncApp,
        start: Instant,
        receiver: oneshot::Receiver<Result<Retained<AnyObject>, String>>,
        to_image: impl FnOnce(Retained<AnyObject>) -> Option<Retained<AnyObject>>,
    ) -> Capture {
        match within(cx, Duration::from_secs(5), receiver).await {
            None => Capture {
                picture: None,
                took: start.elapsed(),
                raster: Duration::ZERO,
                error: Some("timed out after 5 s".into()),
            },
            Some(Err(error)) => Capture {
                picture: None,
                took: start.elapsed(),
                raster: Duration::ZERO,
                error: Some(error),
            },
            Some(Ok(object)) => {
                let took = start.elapsed();
                let raster_start = Instant::now();
                let picture = to_image(object).and_then(|image| rasterise(&image));
                Capture {
                    error: picture.is_none().then(|| "could not rasterise".into()),
                    picture,
                    took,
                    raster: raster_start.elapsed(),
                }
            }
        }
    }

    // ---- CPU ----------------------------------------------------------------

    /// Seconds of CPU time `ps` reports for `pid`.
    fn cpu_seconds(pid: i32) -> Option<f64> {
        let output = std::process::Command::new("ps")
            .args(["-o", "time=", "-p", &pid.to_string()])
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&output.stdout);
        let text = text.trim();
        let mut seconds = 0.;
        for part in text.split(':') {
            seconds = seconds * 60. + part.parse::<f64>().ok()?;
        }
        Some(seconds)
    }

    async fn cpu_sample(cx: &AsyncApp, pids: Vec<i32>) -> Vec<Option<f64>> {
        cx.background_executor()
            .spawn(async move { pids.iter().map(|pid| cpu_seconds(*pid)).collect() })
            .await
    }

    // ---- the cases ----------------------------------------------------------

    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Case {
        /// The tab kept as the variant says from the start: the page has never
        /// been on screen.
        Fresh,
        Visible,
        A,
        C,
        D1,
        D2,
        E,
        /// Tab not selected and window covered, for `--dwell` seconds.
        Long,
        B,
    }

    impl Case {
        fn name(self) -> &'static str {
            match self {
                Case::Fresh => "never shown since load",
                Case::Visible => "visible",
                Case::A => "A tab not selected",
                Case::C => "C covered",
                Case::D1 => "D1 1pt on screen",
                Case::D2 => "D2 off every display",
                Case::E => "E app hidden",
                Case::Long => "C+A for the dwell time",
                Case::B => "B minimised",
            }
        }
        fn file(self) -> &'static str {
            match self {
                Case::Fresh => "fresh",
                Case::Visible => "visible",
                Case::A => "A",
                Case::C => "C",
                Case::D1 => "D1",
                Case::D2 => "D2",
                Case::E => "E",
                Case::Long => "long",
                Case::B => "B",
            }
        }
    }

    struct Run {
        variant: Variant,
        out: PathBuf,
        web: Web,
        spike: Entity<Spike>,
        cover: RefCell<Option<Retained<AnyObject>>>,
        host: RefCell<Option<Retained<AnyObject>>>,
        failures: RefCell<Vec<String>>,
        home: Cell<Option<NsRect>>,
        log: RefCell<String>,
        dwell: Duration,
    }

    fn app() -> *mut AnyObject {
        // SAFETY: the shared application, main thread.
        unsafe { msg_send![class!(NSApplication), sharedApplication] }
    }

    impl Run {
        fn note(&self, line: &str) {
            println!("{line}");
            let mut log = self.log.borrow_mut();
            log.push_str(line);
            log.push('\n');
        }

        fn window_state(&self) -> String {
            let window = self.web.window();
            if window.is_null() {
                return "no window".into();
            }
            // SAFETY: AppKit getters on our own window, main thread.
            unsafe {
                let occlusion: usize = msg_send![window, occlusionState];
                let visible: Bool = msg_send![window, isVisible];
                let mini: Bool = msg_send![window, isMiniaturized];
                let key: Bool = msg_send![window, isKeyWindow];
                let hidden: Bool = msg_send![app(), isHidden];
                let active: Bool = msg_send![app(), isActive];
                let view_hidden: Bool = msg_send![&*self.web.view, isHiddenOrHasHiddenAncestor];
                let frame: NsRect = msg_send![window, frame];
                format!(
                    "frame=({:.0},{:.0} {:.0}x{:.0}) occlusionVisible={} isVisible={} miniaturized={} key={} appHidden={} appActive={} viewHidden={}",
                    frame.origin.x,
                    frame.origin.y,
                    frame.size.width,
                    frame.size.height,
                    occlusion & 2 != 0,
                    visible.as_bool(),
                    mini.as_bool(),
                    key.as_bool(),
                    hidden.as_bool(),
                    active.as_bool(),
                    view_hidden.as_bool()
                )
            }
        }

        async fn set_tab(&self, cx: &mut AsyncApp, tab: Tab) {
            self.spike.update(cx, |spike, cx| {
                spike.tab = tab;
                cx.notify();
            });
            // A few frames for GPUI to draw and NativeView to apply the layout.
            wait(cx, Duration::from_millis(300)).await;
        }

        fn enter(&self, case: Case) {
            let window = self.web.window();
            // SAFETY: AppKit calls on this example's own windows, main thread.
            unsafe {
                match case {
                    Case::Fresh | Case::Visible | Case::A => {}
                    Case::C | Case::Long => {
                        let frame: NsRect = msg_send![window, frame];
                        let cover_frame = rect(
                            frame.origin.x - 60.,
                            frame.origin.y - 60.,
                            frame.size.width + 120.,
                            frame.size.height + 120.,
                        );
                        let allocated: Allocated<AnyObject> = msg_send![class!(NSWindow), alloc];
                        // NSWindowStyleMaskBorderless = 0, NSBackingStoreBuffered = 2.
                        let cover: Retained<AnyObject> = msg_send![
                            allocated,
                            initWithContentRect: cover_frame,
                            styleMask: 0usize,
                            backing: 2usize,
                            defer: Bool::NO
                        ];
                        let _: () = msg_send![&*cover, setReleasedWhenClosed: Bool::NO];
                        let _: () = msg_send![&*cover, setOpaque: Bool::YES];
                        let _: () = msg_send![&*cover, setIgnoresMouseEvents: Bool::YES];
                        let colour: *mut AnyObject = msg_send![class!(NSColor), darkGrayColor];
                        let _: () = msg_send![&*cover, setBackgroundColor: colour];
                        let number: isize = msg_send![window, windowNumber];
                        // NSWindowAbove = 1. Ordering a window does not activate the app.
                        let _: () = msg_send![&*cover, orderWindow: 1isize, relativeTo: number];
                        *self.cover.borrow_mut() = Some(cover);
                    }
                    Case::D1 | Case::D2 => {
                        let frame: NsRect = msg_send![window, frame];
                        self.home.set(Some(frame));
                        let screens: *mut AnyObject = msg_send![class!(NSScreen), screens];
                        let count: usize = msg_send![screens, count];
                        let (mut max_x, mut min_y) = (f64::MIN, f64::MAX);
                        let main: *mut AnyObject = msg_send![class!(NSScreen), mainScreen];
                        let main_frame: NsRect = msg_send![main, frame];
                        for index in 0..count {
                            let screen: *mut AnyObject = msg_send![screens, objectAtIndex: index];
                            let f: NsRect = msg_send![screen, frame];
                            max_x = max_x.max(f.origin.x + f.size.width);
                            min_y = min_y.min(f.origin.y);
                        }
                        let origin = if case == Case::D1 {
                            // Bottom-right corner of the main display, 1 pt showing.
                            NsPoint {
                                x: main_frame.origin.x + main_frame.size.width - 1.,
                                y: main_frame.origin.y - frame.size.height + 1.,
                            }
                        } else {
                            NsPoint { x: max_x + 2000., y: min_y - frame.size.height - 2000. }
                        };
                        let _: () = msg_send![window, setFrameOrigin: origin];
                    }
                    Case::E => {
                        let _: () = msg_send![app(), hide: std::ptr::null_mut::<AnyObject>()];
                    }
                    Case::B => {
                        let _: () =
                            msg_send![window, miniaturize: std::ptr::null_mut::<AnyObject>()];
                    }
                }
            }
        }

        fn leave(&self, case: Case) {
            let window = self.web.window();
            // SAFETY: AppKit calls on this example's own windows, main thread.
            unsafe {
                match case {
                    Case::Fresh | Case::Visible | Case::A | Case::B => {}
                    Case::C | Case::Long => {
                        if let Some(cover) = self.cover.borrow_mut().take() {
                            let _: () =
                                msg_send![&*cover, orderOut: std::ptr::null_mut::<AnyObject>()];
                        }
                    }
                    Case::D1 | Case::D2 => {
                        if let Some(home) = self.home.take() {
                            let _: () = msg_send![window, setFrameOrigin: home.origin];
                        }
                    }
                    Case::E => {
                        let _: () = msg_send![app(), unhideWithoutActivation];
                        let _: () = msg_send![window, orderFrontRegardless];
                    }
                }
            }
        }

        async fn case(&self, cx: &mut AsyncApp, case: Case) {
            let tab = if case == Case::Visible { Tab::Shown } else { self.variant.not_selected };
            if case != Case::Fresh {
                self.set_tab(cx, tab).await;
            }
            let (before, _) = evaluate(cx, &self.web, "counters()").await;
            self.enter(case);
            wait(cx, Duration::from_millis(500)).await;
            if case == Case::Long {
                wait(cx, self.dwell).await;
            }
            let (web_pid, gpu_pid) = self.web.helper_pids();
            let pids: Vec<i32> =
                [Some(std::process::id() as i32), web_pid, gpu_pid].into_iter().flatten().collect();
            let cpu0 = cpu_sample(cx, pids.clone()).await;
            let sampled = Instant::now();
            wait(cx, Duration::from_secs(2)).await;
            let cpu1 = cpu_sample(cx, pids.clone()).await;
            let span = sampled.elapsed().as_secs_f64();
            let cpu: Vec<String> = cpu0
                .iter()
                .zip(&cpu1)
                .map(|(a, b)| match (a, b) {
                    (Some(a), Some(b)) => format!("{:.0}%", (b - a) / span * 100.),
                    _ => "?".into(),
                })
                .collect();
            let state = self.window_state();
            let (during, during_took) = evaluate(cx, &self.web, "counters()").await;
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |time| time.subsec_nanos());
            // Never 0, which a blank strip would also read as.
            let marker = (nanos >> 8) as u16 | 0x0101;
            let (set, set_took) = evaluate(cx, &self.web, &format!("setMarker({marker})")).await;
            // What an agent does: act, then look a moment later. The rAF write
            // and the 300 ms transition have had time to finish on a visible page.
            wait(cx, Duration::from_secs(1)).await;
            let (before_shot, _) = evaluate(cx, &self.web, "counters()").await;
            let shot = snapshot(cx, &self.web).await;
            let (after_shot, _) = evaluate(cx, &self.web, "counters()").await;
            let page = pdf(cx, &self.web).await;
            let state_after = self.window_state();
            let hosted = if self.variant.host && matches!(case, Case::B | Case::E) {
                Some(self.snapshot_in_host(cx, marker).await)
            } else {
                None
            };
            self.leave(case);

            self.note(&format!(
                "\n## {} / {}\nwindow: {state}\n  after captures: {state_after}\ncpu (app, web content {web_pid:?}, gpu {gpu_pid:?}): {}\nJS before entering: {}\nJS after 2.5 s in case: {} ({} ms)\nsetMarker({marker}): {} ({} ms)\nJS 1 s later, before captures: {}\nJS after snapshot: {}",
                self.variant.name,
                case.name(),
                cpu.join(" "),
                before.unwrap_or_else(|| "timeout".into()),
                during.unwrap_or_else(|| "timeout".into()),
                during_took.as_millis(),
                set.unwrap_or_else(|| "timeout".into()),
                set_took.as_millis(),
                before_shot.as_deref().unwrap_or("timeout"),
                after_shot.as_deref().unwrap_or("timeout"),
            ));
            let anim_now = after_shot
                .as_deref()
                .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
                .and_then(|value| value["anim"].as_f64());
            for (kind, capture) in [("snapshot", &shot), ("pdf", &page)] {
                self.describe(case, kind, capture, marker, anim_now);
            }
            if let Some((capture, ready)) = hosted {
                self.note(&format!("host window: {ready}"));
                self.describe(case, "host-snapshot", &capture, marker, None);
            }
        }

        /// Approach 4: moves the web view into the host window, waits until
        /// the page has run its rAF callback and finished its transition,
        /// takes a snapshot there, and puts the view back where it was.
        async fn snapshot_in_host(&self, cx: &AsyncApp, marker: u16) -> (Capture, String) {
            let Some(host) = self.host.borrow().clone() else {
                return (
                    Capture {
                        picture: None,
                        took: Duration::ZERO,
                        raster: Duration::ZERO,
                        error: Some("no host window".into()),
                    },
                    String::new(),
                );
            };
            let view = &*self.web.view;
            // SAFETY: AppKit view moves between this example's own windows,
            // main thread. The view is retained by `self.web` throughout.
            let (superview, frame) = unsafe {
                let superview: *mut AnyObject = msg_send![view, superview];
                let superview = Retained::retain(superview);
                let frame: NsRect = msg_send![view, frame];
                let content: *mut AnyObject = msg_send![&*host, contentView];
                let _: () = msg_send![view, removeFromSuperview];
                let _: () = msg_send![content, addSubview: view];
                let _: () = msg_send![
                    view,
                    setFrame: rect(0., 0., frame.size.width, frame.size.height)
                ];
                (superview, frame)
            };
            let moved = Instant::now();
            let mut ready = None;
            let mut last = String::new();
            while moved.elapsed() < Duration::from_secs(3) {
                let (state, _) = evaluate(cx, &self.web, "counters()").await;
                last = state.unwrap_or_default();
                let value: serde_json::Value = serde_json::from_str(&last).unwrap_or_default();
                if value["rafMarker"].as_u64() == Some(u64::from(marker))
                    && value["fade"].as_str() == Some("1")
                {
                    ready = Some(moved.elapsed());
                    break;
                }
                wait(cx, Duration::from_millis(20)).await;
            }
            let capture = snapshot(cx, &self.web).await;
            // SAFETY: as above.
            unsafe {
                let _: () = msg_send![view, removeFromSuperview];
                if let Some(superview) = superview {
                    let _: () = msg_send![&*superview, addSubview: view];
                }
                let _: () = msg_send![view, setFrame: frame];
            }
            let ready = match ready {
                Some(ready) => format!("page caught up {} ms after the move", ready.as_millis()),
                None => format!("page had not caught up after 3 s: {last}"),
            };
            (capture, ready)
        }

        /// An off-screen borderless window that stays ordered in when the
        /// app hides. Made at the start, while the app is not hidden.
        fn make_host(&self) {
            // SAFETY: AppKit calls on a window this example owns, main thread.
            // A borderless window cannot become key.
            unsafe {
                let allocated: Allocated<AnyObject> = msg_send![class!(NSWindow), alloc];
                let host: Retained<AnyObject> = msg_send![
                    allocated,
                    initWithContentRect: rect(-30000., -30000., WIDTH, HEIGHT - BAR),
                    styleMask: 0usize,
                    backing: 2usize,
                    defer: Bool::NO
                ];
                let _: () = msg_send![&*host, setReleasedWhenClosed: Bool::NO];
                let _: () = msg_send![&*host, setIgnoresMouseEvents: Bool::YES];
                let _: () = msg_send![&*host, setCanHide: Bool::NO];
                let _: () = msg_send![&*host, setExcludedFromWindowsMenu: Bool::YES];
                let _: () = msg_send![&*host, orderFrontRegardless];
                let frame: NsRect = msg_send![&*host, frame];
                self.note(&format!("host window at ({:.0},{:.0})", frame.origin.x, frame.origin.y));
                *self.host.borrow_mut() = Some(host);
            }
        }

        fn fail(&self, failure: String) {
            self.failures.borrow_mut().push(failure);
        }

        fn describe(
            &self,
            case: Case,
            kind: &str,
            capture: &Capture,
            marker: u16,
            anim_now: Option<f64>,
        ) {
            // The `host` variant is the recommended combination: the picture
            // it would hand an agent must be fully current in every case.
            let counts = self.variant.host
                && match case {
                    Case::B | Case::E => kind == "host-snapshot",
                    _ => kind == "snapshot",
                };
            let Some(picture) = &capture.picture else {
                if counts {
                    self.fail(format!("{}: {kind} failed", case.name()));
                }
                self.note(&format!(
                    "{kind}: ERROR {} after {} ms",
                    capture.error.as_deref().unwrap_or("?"),
                    capture.took.as_millis()
                ));
                return;
            };
            let file = self.out.join(format!("{}-{}-{kind}.png", self.variant.name, case.file()));
            picture.save(&file);
            let strips = [
                ("marker", MARKER_ROW),
                ("interval", INTERVAL_ROW),
                ("raf", RAF_ROW),
                ("canvas", CANVAS_ROW),
                ("video", VIDEO_ROW),
                ("rafMarker", RAF_MARKER_ROW),
            ]
            .map(|(name, row)| (name, picture.strip(row)));
            let shown = |value: Option<u16>| value.map_or("-".to_string(), |v| v.to_string());
            let verdict = match strips[0].1 {
                Some(value) if value == marker => "CURRENT",
                Some(_) => "STALE",
                None if picture.colours() <= 2 => "BLANK",
                None => "UNREADABLE",
            };
            let fade_done = picture.bit(FADE.0, FADE.1) == Some(1);
            if counts && (verdict != "CURRENT" || strips[5].1 != Some(marker) || !fade_done) {
                self.fail(format!(
                    "{}: {kind} {verdict}, rAF write {}, transition {}",
                    case.name(),
                    if strips[5].1 == Some(marker) { "shown" } else { "missing" },
                    if fade_done { "done" } else { "not done" }
                ));
            }
            let expected_anim =
                anim_now.map(|t| (t % ANIM_PERIOD_MS) / ANIM_PERIOD_MS * ANIM_TRAVEL);
            self.note(&format!(
                "{kind}: {verdict} in {} ms (+{} ms to rasterise), {}x{}, {} colours; {}; fade={}; anim x={} (now ~{}) -> {}",
                capture.took.as_millis(),
                capture.raster.as_millis(),
                picture.width,
                picture.height,
                picture.colours(),
                strips
                    .iter()
                    .map(|(name, value)| format!("{name}={}", shown(*value)))
                    .collect::<Vec<_>>()
                    .join(" "),
                match picture.bit(FADE.0, FADE.1) {
                    Some(1) => "done",
                    Some(_) => "not started",
                    None => "part way",
                },
                picture.anim_x().map_or("-".into(), |x| x.to_string()),
                expected_anim.map_or("-".into(), |x| format!("{x:.0}")),
                file.display()
            ));
        }

        async fn fidelity(&self, cx: &mut AsyncApp) {
            self.set_tab(cx, Tab::Shown).await;
            let (state, _) = evaluate(cx, &self.web, "fidelity()").await;
            self.note(&format!("fidelity page: {state:?}"));
            wait(cx, Duration::from_millis(500)).await;
            for (appearance, label) in
                [("NSAppearanceNameAqua", "light"), ("NSAppearanceNameDarkAqua", "dark")]
            {
                // SAFETY: AppKit appearance on our own view, main thread.
                unsafe {
                    let named: *mut AnyObject =
                        msg_send![class!(NSAppearance), appearanceNamed: &*ns_string(appearance)];
                    let _: () = msg_send![&*self.web.view, setAppearance: named];
                }
                for tab in [Tab::Shown, Tab::Behind] {
                    self.set_tab(cx, tab).await;
                    wait(cx, Duration::from_millis(500)).await;
                    let shot = snapshot(cx, &self.web).await;
                    let page = pdf(cx, &self.web).await;
                    for (kind, capture) in [("snapshot", shot), ("pdf", page)] {
                        let name = format!("fidelity-{label}-{tab:?}-{kind}");
                        match capture.picture {
                            Some(picture) => {
                                picture.save(&self.out.join(format!("{name}.png")));
                                self.note(&format!(
                                    "{name}: {}x{} in {} ms (+{} ms raster)",
                                    picture.width,
                                    picture.height,
                                    capture.took.as_millis(),
                                    capture.raster.as_millis()
                                ));
                            }
                            None => self.note(&format!("{name}: ERROR {:?}", capture.error)),
                        }
                    }
                }
            }
        }

        async fn go(&self, cx: &mut AsyncApp, notes: String) {
            self.note(&format!("# variant {} ({:?})\n{notes}", self.variant.name, self.variant));
            if self.variant.host {
                if !notes.contains("_windowOcclusionDetectionEnabled true -> false") {
                    self.fail(format!("occlusion detection was not turned off: {notes}"));
                }
                self.make_host();
            }
            // Let the page load and the video start.
            wait(cx, Duration::from_secs(2)).await;
            if self.variant.fidelity {
                self.fidelity(cx).await;
            } else {
                for case in [
                    Case::Fresh,
                    Case::Visible,
                    Case::A,
                    Case::C,
                    Case::D1,
                    Case::D2,
                    Case::E,
                    Case::Long,
                    Case::B,
                ] {
                    self.case(cx, case).await;
                }
            }
            let log = self.out.join(format!("{}.log", self.variant.name));
            let _ = std::fs::write(&log, self.log.borrow().as_bytes());
            println!("\nlog: {}", log.display());
            if self.variant.host {
                let failures = self.failures.borrow();
                if failures.is_empty() {
                    println!("CHECK PASSED: every snapshot was fully current");
                } else {
                    println!("CHECK FAILED:\n  {}", failures.join("\n  "));
                }
            }
        }
    }

    pub fn run() {
        let mut args = std::env::args().skip(1);
        let mut variant_name = None;
        let mut out = std::env::temp_dir().join("webview-snapshot-spike");
        let mut dwell = Duration::from_secs(45);
        while let Some(arg) = args.next() {
            if arg == "--dwell" {
                let seconds = args.next().and_then(|s| s.parse().ok()).expect("--dwell SECONDS");
                dwell = Duration::from_secs(seconds);
            } else if arg == "--out" {
                out = PathBuf::from(args.next().expect("--out DIR"));
            } else {
                variant_name = Some(arg);
            }
        }
        let Some(variant) = variant_name.as_deref().and_then(variant) else {
            eprintln!(
                "usage: webview_snapshot_spike selected|default|behind|behind-nosuspend|behind-noocclusion|hidden-noocclusion|all|host|fidelity [--dwell SECONDS] [--out DIR]"
            );
            std::process::exit(2);
        };
        std::fs::create_dir_all(&out).expect("make the output folder");

        gpui_kit::application().run(move |cx: &mut App| {
            gpui_kit::init(cx);
            // Bottom-right of the main display, out of the way.
            let origin = cx
                .primary_display()
                .map(|display| {
                    let bounds = display.bounds();
                    point(
                        bounds.origin.x + bounds.size.width - px(WIDTH as f32 + 40.),
                        bounds.origin.y + bounds.size.height - px(HEIGHT as f32 + 80.),
                    )
                })
                .unwrap_or(point(px(100.), px(100.)));
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin,
                    size: size(px(WIDTH as f32), px(HEIGHT as f32)),
                })),
                focus: false,
                show: false,
                is_resizable: false,
                is_minimizable: true,
                ..Default::default()
            };
            let (web, notes) = make_web_view(variant, &out);
            let web_view = web.view.clone();
            let (_, spike) = gpui_kit::open_window(options, cx, move |window, cx| {
                // SAFETY: a WKWebView, alive as long as `Run` holds it, which
                // is the whole run; attached nowhere else.
                let page = unsafe {
                    NativeView::new(NonNull::from(&*web_view).cast(), window, cx)
                        .expect("macOS composites native views")
                };
                page.set_background(rgb(0xdddddd), cx);
                cx.new(|_| Spike {
                    page,
                    tab: if variant.fidelity { Tab::Shown } else { variant.not_selected },
                })
            })
            .expect("open window");
            // Show it without activating the app or making the window key,
            // and without a full-screen button, so that a tiling window
            // manager floats it.
            // SAFETY: our own window, main thread.
            unsafe {
                let window = web.window();
                // NSWindowCollectionBehaviorFullScreenNone = 1 << 9.
                let _: () = msg_send![window, setCollectionBehavior: 1usize << 9];
                let _: () = msg_send![window, orderFrontRegardless];
            }
            let run = Rc::new(Run {
                variant,
                out,
                web,
                spike,
                cover: RefCell::new(None),
                host: RefCell::new(None),
                failures: RefCell::new(Vec::new()),
                home: Cell::new(None),
                log: RefCell::new(String::new()),
                dwell,
            });
            cx.spawn(async move |cx| {
                run.go(cx, notes).await;
                let failed = !run.failures.borrow().is_empty();
                cx.update(|cx| cx.quit());
                if failed {
                    std::process::exit(1);
                }
            })
            .detach();
        });
    }
}
