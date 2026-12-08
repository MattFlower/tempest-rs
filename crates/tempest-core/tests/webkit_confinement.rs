//! Real macOS main-thread WebKit integration test for SSH host loopback
//! confinement (`WKContentRuleListStore` + `WKWebView`).
//!
//! Runs with `harness = false` so `main()` executes on the macOS main thread
//! (`MainThreadMarker::new().is_some()`), proving:
//! 1. Both `WEBKIT_DENY_ALL_RULE_LIST_JSON` and `webkit_loopback_rule_list_json`
//!    compile cleanly through real macOS WebKit `URLFilterParser` (no syntax
//!    errors from unsupported regex constructs).
//! 2. An allowed forwarded page ACTUALLY loads in `WKWebView` and executes its
//!    JavaScript (`/ok` and `/done` both reach the allowed listener).
//! 3. Subresources (`<img>`, `<iframe>`, `fetch`) to an unrelated Mac loopback
//!    port AND via a DNS-to-loopback hostname (`localtest.me`) are blocked by
//!    WebKit (`blocked_hits == 0`).
//! 4. Synchronously swapping in `WEBKIT_DENY_ALL_RULE_LIST_JSON` + `stopLoading`
//!    + `about:blank` immediately revokes network access on the live `WKWebView`.

#[cfg(not(target_os = "macos"))]
fn main() {}

#[cfg(target_os = "macos")]
fn main() {
    macos::run();
}

#[cfg(target_os = "macos")]
mod macos {
    use std::cell::RefCell;
    use std::collections::BTreeSet;
    use std::ffi::CString;
    use std::io::{ErrorKind, Read as _, Write as _};
    use std::net::{Ipv4Addr, TcpListener, TcpStream};
    use std::rc::Rc;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use block2::RcBlock;
    use objc2::rc::{Allocated, Retained};
    use objc2::runtime::{AnyObject, Bool};
    use objc2::{MainThreadMarker, class, msg_send, sel};
    use tempest_core::browser::policy::{
        AllowedLoopbackEndpoint, WEBKIT_DENY_ALL_RULE_LIST_JSON, webkit_loopback_rule_list_json,
    };
    use tempest_core::html_preview::{HTML_PREVIEW_BLOCK_RULES_JSON, prepare_sandboxed_html};

    #[link(name = "WebKit", kind = "framework")]
    unsafe extern "C" {}

    #[link(name = "AppKit", kind = "framework")]
    unsafe extern "C" {}

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CgRect {
        x: f64,
        y: f64,
        width: f64,
        height: f64,
    }

    unsafe impl objc2::Encode for CgRect {
        const ENCODING: objc2::Encoding = objc2::Encoding::Struct(
            "CGRect",
            &[
                objc2::Encoding::Struct("CGPoint", &[f64::ENCODING, f64::ENCODING]),
                objc2::Encoding::Struct("CGSize", &[f64::ENCODING, f64::ENCODING]),
            ],
        );
    }

    fn ns_string(s: &str) -> Retained<AnyObject> {
        let c = CString::new(s).expect("non-NUL string");
        unsafe {
            let ptr: *mut AnyObject = msg_send![class!(NSString), stringWithUTF8String: c.as_ptr()];
            Retained::retain(ptr).expect("NSString")
        }
    }

    fn text_of(obj: *mut AnyObject) -> String {
        if obj.is_null() {
            return String::new();
        }
        unsafe {
            let utf8: *const std::ffi::c_char = msg_send![obj, UTF8String];
            if utf8.is_null() {
                String::new()
            } else {
                std::ffi::CStr::from_ptr(utf8).to_string_lossy().into_owned()
            }
        }
    }

    fn pump_runloop(seconds: f64) {
        unsafe {
            let rl: *mut AnyObject = msg_send![class!(NSRunLoop), mainRunLoop];
            let until: *mut AnyObject =
                msg_send![class!(NSDate), dateWithTimeIntervalSinceNow: seconds];
            let _: () = msg_send![rl, runUntilDate: until];
        }
    }

    fn is_loading(web_view: &AnyObject) -> bool {
        unsafe {
            let loading: Bool = msg_send![web_view, isLoading];
            loading.as_bool()
        }
    }

    fn current_url(web_view: &AnyObject) -> String {
        unsafe {
            let url: *mut AnyObject = msg_send![web_view, URL];
            if url.is_null() {
                return String::new();
            }
            let abs: *mut AnyObject = msg_send![url, absoluteString];
            text_of(abs)
        }
    }

    fn pump_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if pred() {
                return true;
            }
            pump_runloop(0.02);
        }
        pred()
    }

    fn remove_rule_list(id: &str) {
        let ns_id = ns_string(id);
        let done = Rc::new(RefCell::new(false));
        let done_cb = done.clone();
        let block = RcBlock::new(move |_err: *mut AnyObject| {
            *done_cb.borrow_mut() = true;
        });
        unsafe {
            let store: *mut AnyObject = msg_send![class!(WKContentRuleListStore), defaultStore];
            if store.is_null() {
                return;
            }
            let _: () = msg_send![
                store,
                removeContentRuleListForIdentifier: &*ns_id,
                completionHandler: &*block
            ];
        }
        let _ = pump_until(Duration::from_secs(5), || *done.borrow());
    }

    fn read_http_request(stream: &mut TcpStream, stop: &AtomicBool) -> Option<String> {
        // On macOS, `accept()` inherits `O_NONBLOCK` from a non-blocking
        // `TcpListener`, which causes `SO_RCVTIMEO` to be ignored and `read()`
        // to fail immediately with `WouldBlock`. Switch the accepted socket
        // back to blocking mode before reading the HTTP request.
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

        let mut buf = Vec::with_capacity(1024);
        let mut chunk = [0u8; 1024];
        let deadline = Instant::now() + Duration::from_secs(5);
        while buf.len() < 8192 && Instant::now() < deadline && !stop.load(Ordering::Acquire) {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    buf.extend_from_slice(&chunk[..n]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n")
                        || buf.windows(2).any(|w| w == b"\n\n")
                    {
                        break;
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        ErrorKind::Interrupted | ErrorKind::WouldBlock | ErrorKind::TimedOut
                    ) => {}
                Err(_) => return None,
            }
        }
        if buf.is_empty() {
            return None;
        }
        Some(String::from_utf8_lossy(&buf).into_owned())
    }

    type CompileSlot = Rc<RefCell<Option<Result<Retained<AnyObject>, String>>>>;

    fn compile_rule_list(id: &str, json: &str) -> Result<Retained<AnyObject>, String> {
        let ns_id = ns_string(id);
        let ns_json = ns_string(json);
        let result: CompileSlot = Rc::new(RefCell::new(None));
        let result_cb = result.clone();
        let block = RcBlock::new(move |rule_list: *mut AnyObject, err: *mut AnyObject| {
            let outcome = if !err.is_null() {
                let desc = unsafe {
                    let d: *mut AnyObject = msg_send![err, localizedDescription];
                    text_of(d)
                };
                Err(desc)
            } else if rule_list.is_null() {
                Err("nil WKContentRuleList".to_owned())
            } else {
                unsafe { Retained::retain(rule_list) }
                    .ok_or_else(|| "retain WKContentRuleList failed".to_owned())
            };
            *result_cb.borrow_mut() = Some(outcome);
        });
        unsafe {
            let store: *mut AnyObject = msg_send![class!(WKContentRuleListStore), defaultStore];
            assert!(!store.is_null(), "WKContentRuleListStore.defaultStore returned nil");
            let _: () = msg_send![
                store,
                compileContentRuleListForIdentifier: &*ns_id,
                encodedContentRuleList: &*ns_json,
                completionHandler: &*block
            ];
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if let Some(res) = result.borrow_mut().take() {
                return res;
            }
            pump_runloop(0.02);
        }
        Err("timed out waiting for WKContentRuleList compilation".to_owned())
    }

    pub fn run() {
        assert!(
            MainThreadMarker::new().is_some(),
            "webkit_confinement test must run on macOS main thread"
        );

        // Bind two real local loopback servers: one unrelated Mac service (blocked),
        // one confirmed active forwarded endpoint (allowed).
        let blocked_listener = match TcpListener::bind((Ipv4Addr::LOCALHOST, 0)) {
            Ok(l) => l,
            Err(err) => {
                eprintln!("skipped webkit_confinement (loopback bind unavailable: {err})");
                return;
            }
        };
        let blocked_port = blocked_listener.local_addr().unwrap().port();
        blocked_listener.set_nonblocking(true).unwrap();

        let allowed_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let allowed_port = allowed_listener.local_addr().unwrap().port();
        allowed_listener.set_nonblocking(true).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let blocked_hits = Arc::new(AtomicUsize::new(0));
        let allowed_root_hits = Arc::new(AtomicUsize::new(0));
        let allowed_ok_hits = Arc::new(AtomicUsize::new(0));
        let allowed_done_hits = Arc::new(AtomicUsize::new(0));
        let allowed_after_revoke_hits = Arc::new(AtomicUsize::new(0));

        let blocked_thread = {
            let stop = Arc::clone(&stop);
            let hits = Arc::clone(&blocked_hits);
            std::thread::spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    match blocked_listener.accept() {
                        Ok((mut s, _)) => {
                            hits.fetch_add(1, Ordering::AcqRel);
                            let _ = s.set_nonblocking(false);
                            let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
                            let _ = s.write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nsecret",
                            );
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
            })
        };

        let html = Arc::new(format!(
            "<!doctype html><html><body><h1>Host App</h1>\
             <img src=\"http://127.0.0.1:{blocked_port}/img.png\">\
             <iframe src=\"http://127.0.0.1:{blocked_port}/frame\"></iframe>\
             <script>\
             (async () => {{\
               const loaded = new Promise(resolve => {{\
                 if (document.readyState === 'complete') resolve();\
                 else window.addEventListener('load', resolve, {{ once: true }});\
               }});\
               await Promise.allSettled([\
                 loaded,\
                 fetch('http://127.0.0.1:{blocked_port}/api'),\
                 fetch('http://localtest.me:{blocked_port}/dns'),\
                 fetch('http://127.0.0.1:{allowed_port}/ok')\
               ]);\
               await fetch('http://127.0.0.1:{allowed_port}/done');\
             }})();\
             </script></body></html>"
        ));
        let allowed_thread = {
            let stop = Arc::clone(&stop);
            let root_hits = Arc::clone(&allowed_root_hits);
            let ok_hits = Arc::clone(&allowed_ok_hits);
            let done_hits = Arc::clone(&allowed_done_hits);
            let after_hits = Arc::clone(&allowed_after_revoke_hits);
            std::thread::spawn(move || {
                let mut handlers = Vec::new();
                while !stop.load(Ordering::Acquire) {
                    match allowed_listener.accept() {
                        Ok((mut s, _)) => {
                            // Handle each connection on its own short-lived thread so
                            // speculative/keep-alive connections from WebKit's
                            // Networking process never head-of-line block `/ok` or `/done`.
                            let stop = Arc::clone(&stop);
                            let root_hits = Arc::clone(&root_hits);
                            let ok_hits = Arc::clone(&ok_hits);
                            let done_hits = Arc::clone(&done_hits);
                            let after_hits = Arc::clone(&after_hits);
                            let html = Arc::clone(&html);
                            handlers.push(std::thread::spawn(move || {
                                let Some(req) = read_http_request(&mut s, &stop) else {
                                    return;
                                };
                                let first_line = req.lines().next().unwrap_or("");
                                let Some(raw_path) = first_line.split_whitespace().nth(1) else {
                                    return;
                                };
                                let path = raw_path.split('?').next().unwrap_or(raw_path);
                                let (status, ctype, body): (&str, &str, &str) = match path {
                                    "/" => {
                                        root_hits.fetch_add(1, Ordering::AcqRel);
                                        ("200 OK", "text/html", html.as_str())
                                    }
                                    "/ok" => {
                                        ok_hits.fetch_add(1, Ordering::AcqRel);
                                        ("200 OK", "text/plain", "ok")
                                    }
                                    "/done" => {
                                        done_hits.fetch_add(1, Ordering::AcqRel);
                                        ("200 OK", "text/plain", "done")
                                    }
                                    "/after-revoke" => {
                                        after_hits.fetch_add(1, Ordering::AcqRel);
                                        ("200 OK", "text/plain", "nope")
                                    }
                                    _ => ("404 Not Found", "text/plain", "not found"),
                                };
                                let resp = format!(
                                    "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                    body.len()
                                );
                                let _ = s.write_all(resp.as_bytes());
                                let _ = s.flush();
                            }));
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
                for h in handlers {
                    let _ = h.join();
                }
            })
        };

        // Initialize NSApplication as prohibited/accessory so WebKit can spin up
        // without stealing focus or showing a Dock icon.
        unsafe {
            let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
            // NSApplicationActivationPolicyProhibited = 2
            let _: Bool = msg_send![app, setActivationPolicy: 2isize];
        }

        // 1. Compile BOTH the static deny-all rule list AND the dynamic
        //    allowed-endpoint rule list through real macOS WebKit.
        let deny_id = format!("tempest-test-deny-{}", uuid::Uuid::new_v4().simple());
        let deny_all = compile_rule_list(&deny_id, WEBKIT_DENY_ALL_RULE_LIST_JSON)
            .expect("WEBKIT_DENY_ALL_RULE_LIST_JSON must compile cleanly in real WebKit");

        let scope = vec![AllowedLoopbackEndpoint::new(allowed_port, true, false)];
        let extra = BTreeSet::from(["https://docs.example.com".to_owned()]);
        let allow_json = webkit_loopback_rule_list_json(&scope, &extra);
        let allow_id = format!("tempest-test-allow-{}", uuid::Uuid::new_v4().simple());
        let allow_list = compile_rule_list(&allow_id, &allow_json)
            .expect("webkit_loopback_rule_list_json must compile cleanly in real WebKit");

        // 2. Attach `allow_list` to a real WKWebView and load the allowed page.
        let web_view: Retained<AnyObject> = unsafe {
            let config: Retained<AnyObject> = msg_send![class!(WKWebViewConfiguration), new];
            let store: *mut AnyObject =
                msg_send![class!(WKWebsiteDataStore), nonPersistentDataStore];
            if !store.is_null() {
                let _: () = msg_send![&*config, setWebsiteDataStore: store];
            }
            let content: *mut AnyObject = msg_send![&*config, userContentController];
            let _: () = msg_send![content, addContentRuleList: &*allow_list];

            let alloc: Allocated<AnyObject> = msg_send![class!(WKWebView), alloc];
            let wv: Retained<AnyObject> = msg_send![
                alloc,
                initWithFrame: CgRect { x: 0.0, y: 0.0, width: 800.0, height: 600.0 },
                configuration: &*config
            ];
            wv
        };

        let load_url = |url: &str| unsafe {
            let s = ns_string(url);
            let u: *mut AnyObject = msg_send![class!(NSURL), URLWithString: &*s];
            let req: *mut AnyObject = msg_send![class!(NSURLRequest), requestWithURL: u];
            let _: *mut AnyObject = msg_send![&*web_view, loadRequest: req];
        };

        let load_started = Instant::now();
        load_url(&format!("http://127.0.0.1:{allowed_port}/"));

        let _ =
            pump_until(Duration::from_secs(30), || allowed_done_hits.load(Ordering::Acquire) >= 1);
        // Let any stray delayed subresources finish settling after `/done`.
        pump_runloop(0.3);

        let elapsed = load_started.elapsed();
        let root_count = allowed_root_hits.load(Ordering::Acquire);
        let ok_count = allowed_ok_hits.load(Ordering::Acquire);
        let done_count = allowed_done_hits.load(Ordering::Acquire);
        let blocked_count = blocked_hits.load(Ordering::Acquire);

        assert!(
            root_count >= 1,
            "allowed page must actually load in real WebKit (root={root_count}, ok={ok_count}, done={done_count}, blocked={blocked_count}, elapsed={elapsed:?})"
        );
        assert!(
            ok_count >= 1,
            "allowed same-origin fetch(/ok) must succeed in real WebKit (root={root_count}, ok={ok_count}, done={done_count}, blocked={blocked_count}, elapsed={elapsed:?})"
        );
        assert!(
            done_count >= 1,
            "allowed page JS must execute to completion (/done) in real WebKit (root={root_count}, ok={ok_count}, done={done_count}, blocked={blocked_count}, elapsed={elapsed:?})"
        );
        assert_eq!(
            blocked_count, 0,
            "unrelated Mac loopback listener on port {blocked_port} must receive ZERO requests (img, iframe, fetch 127.0.0.1, fetch localtest.me)"
        );

        // 3. Synchronously revoke via `deny_all` + `stopLoading` + `about:blank`
        //    and prove a subsequent load to the formerly allowed port is blocked.
        unsafe {
            let config: *mut AnyObject = msg_send![&*web_view, configuration];
            let content: *mut AnyObject = msg_send![config, userContentController];
            let _: () = msg_send![content, removeAllContentRuleLists];
            let _: () = msg_send![content, addContentRuleList: &*deny_all];
            let _: () = msg_send![&*web_view, stopLoading];
        }
        load_url("about:blank");
        let blanked = pump_until(Duration::from_secs(10), || {
            !is_loading(&web_view) && current_url(&web_view) == "about:blank"
        });
        assert!(
            blanked,
            "web view must settle on about:blank after revocation (url={:?}, loading={})",
            current_url(&web_view),
            is_loading(&web_view)
        );
        load_url(&format!("http://127.0.0.1:{allowed_port}/after-revoke"));
        pump_runloop(0.05);
        let _ = pump_until(Duration::from_secs(10), || !is_loading(&web_view));
        // Negative-assertion settle window: give any unblocked request ample time to arrive.
        pump_runloop(0.5);

        assert_eq!(
            allowed_after_revoke_hits.load(Ordering::Acquire),
            0,
            "formerly allowed port must receive ZERO requests after synchronous DENY_ALL revocation"
        );

        // 4. Verify PR Review HTML preview sandboxing on real WebKit:
        //    - `HTML_PREVIEW_BLOCK_RULES_JSON` compiles cleanly.
        //    - `prepare_sandboxed_html` preserves standards mode (`CSS1Compat`),
        //      `<html class="...">` attributes, inline `<style>`, and `data:` images.
        //    - Page `<script>`, `<img>`, `<link>`, and `<iframe>` to loopback make
        //      ZERO network requests and never execute JS.
        let preview_id = format!("tempest-test-html-preview-{}", uuid::Uuid::new_v4().simple());
        let preview_rules = compile_rule_list(&preview_id, HTML_PREVIEW_BLOCK_RULES_JSON)
            .expect("HTML_PREVIEW_BLOCK_RULES_JSON must compile cleanly in real WebKit");
        let preview_wv: Retained<AnyObject> = unsafe {
            let config: Retained<AnyObject> = msg_send![class!(WKWebViewConfiguration), new];
            let store: *mut AnyObject =
                msg_send![class!(WKWebsiteDataStore), nonPersistentDataStore];
            if !store.is_null() {
                let _: () = msg_send![&*config, setWebsiteDataStore: store];
            }
            let prefs: *mut AnyObject = msg_send![&*config, defaultWebpagePreferences];
            if !prefs.is_null() {
                let has_sel: Bool =
                    msg_send![prefs, respondsToSelector: sel!(setAllowsContentJavaScript:)];
                if has_sel.as_bool() {
                    let _: () = msg_send![prefs, setAllowsContentJavaScript: Bool::NO];
                }
            }
            let content: *mut AnyObject = msg_send![&*config, userContentController];
            let _: () = msg_send![content, addContentRuleList: &*preview_rules];
            let alloc: Allocated<AnyObject> = msg_send![class!(WKWebView), alloc];
            msg_send![
                alloc,
                initWithFrame: CgRect { x: 0.0, y: 0.0, width: 800.0, height: 600.0 },
                configuration: &*config
            ]
        };
        let raw_html = format!(
            "<!DOCTYPE html>\n\
             <html lang=\"en\" class=\"dark-mode\" style=\"background-image:url(http://127.0.0.1:{blocked_port}/preview-html-bg)\">\n\
             <head data-theme=\"dark\">\n\
               <title>Safe Preview</title>\n\
               <link rel=\"stylesheet\" href=\"http://127.0.0.1:{blocked_port}/preview-css\">\n\
               <style>head[data-theme=\"dark\"] ~ body {{ color: rgb(1, 2, 3); }}</style>\n\
             </head>\n\
             <body>\n\
               <img src=\"http://127.0.0.1:{blocked_port}/preview-img\">\n\
               <iframe src=\"http://127.0.0.1:{blocked_port}/preview-frame\"></iframe>\n\
               <img id=\"inline-img\" src=\"data:image/gif;base64,R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7\">\n\
               <script>document.title = 'PWNED'; fetch('http://127.0.0.1:{blocked_port}/preview-js');</script>\n\
             </body>\n\
             </html>"
        );
        let sandboxed = prepare_sandboxed_html(&raw_html);
        unsafe {
            let html_ns = ns_string(&sandboxed);
            let nil: *const AnyObject = std::ptr::null();
            let _: *mut AnyObject =
                msg_send![&*preview_wv, loadHTMLString: &*html_ns, baseURL: nil];
        }
        pump_runloop(0.05);
        let settled = pump_until(Duration::from_secs(10), || !is_loading(&preview_wv));
        assert!(settled, "sandboxed HTML preview must finish loading");
        pump_runloop(0.3);

        assert_eq!(
            blocked_hits.load(Ordering::Acquire),
            0,
            "sandboxed HTML preview must make ZERO network requests"
        );

        let eval_result: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
        let eval_slot = eval_result.clone();
        let eval_cb = RcBlock::new(move |val: *mut AnyObject, _err: *mut AnyObject| {
            let s = if val.is_null() { String::new() } else { text_of(val) };
            *eval_slot.borrow_mut() = Some(s);
        });
        unsafe {
            let world_name = ns_string("tempest-test-inspect");
            let world: *mut AnyObject =
                msg_send![class!(WKContentWorld), worldWithName: &*world_name];
            let script = ns_string(
                "JSON.stringify({\
                   title: document.title,\
                   compat: document.compatMode,\
                   htmlClass: document.documentElement.className,\
                   bodyColor: getComputedStyle(document.body).color,\
                   inlineLoaded: document.getElementById('inline-img').complete && document.getElementById('inline-img').naturalWidth === 1\
                 })",
            );
            let nil: *const AnyObject = std::ptr::null();
            let _: () = msg_send![
                &*preview_wv,
                evaluateJavaScript: &*script,
                inFrame: nil,
                inContentWorld: world,
                completionHandler: &*eval_cb
            ];
        }
        let inspected = pump_until(Duration::from_secs(5), || eval_result.borrow().is_some());
        assert!(inspected, "isolated content world inspection must complete");
        let summary = eval_result.borrow().clone().unwrap();
        let json: serde_json::Value = serde_json::from_str(&summary)
            .unwrap_or_else(|e| panic!("invalid JSON from preview inspection ({summary:?}): {e}"));
        assert_eq!(json["title"], "Safe Preview", "page <script> must not execute");
        assert_eq!(
            json["compat"], "CSS1Compat",
            "<!DOCTYPE html> standards mode must be preserved"
        );
        assert_eq!(json["htmlClass"], "dark-mode", "<html class=...> attributes must be preserved");
        assert_eq!(json["bodyColor"], "rgb(1, 2, 3)", "inline <style> must apply");
        assert_eq!(json["inlineLoaded"], true, "data: image must load");

        stop.store(true, Ordering::Release);
        let _ = blocked_thread.join();
        let _ = allowed_thread.join();
        remove_rule_list(&deny_id);
        remove_rule_list(&allow_id);
        remove_rule_list(&preview_id);
        println!("webkit_confinement: ok");
    }
}
