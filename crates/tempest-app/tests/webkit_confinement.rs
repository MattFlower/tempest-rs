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
    use std::io::{Read as _, Write as _};
    use std::net::{Ipv4Addr, TcpListener};
    use std::rc::Rc;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use block2::RcBlock;
    use objc2::rc::{Allocated, Retained};
    use objc2::runtime::{AnyObject, Bool};
    use objc2::{MainThreadMarker, class, msg_send};
    use tempest_core::browser::policy::{
        AllowedLoopbackEndpoint, WEBKIT_DENY_ALL_RULE_LIST_JSON, webkit_loopback_rule_list_json,
    };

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
        let deadline = Instant::now() + Duration::from_secs(10);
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
                            let _ = s.write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nsecret",
                            );
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
            })
        };

        let html = format!(
            "<!doctype html><html><body><h1>Host App</h1>\
             <img src=\"http://127.0.0.1:{blocked_port}/img.png\">\
             <iframe src=\"http://127.0.0.1:{blocked_port}/frame\"></iframe>\
             <script>\
             (async () => {{\
               await Promise.allSettled([\
                 fetch('http://127.0.0.1:{blocked_port}/api'),\
                 fetch('http://localtest.me:{blocked_port}/dns'),\
                 fetch('http://127.0.0.1:{allowed_port}/ok')\
               ]);\
               await fetch('http://127.0.0.1:{allowed_port}/done');\
             }})();\
             </script></body></html>"
        );
        let allowed_thread = {
            let stop = Arc::clone(&stop);
            let root_hits = Arc::clone(&allowed_root_hits);
            let ok_hits = Arc::clone(&allowed_ok_hits);
            let done_hits = Arc::clone(&allowed_done_hits);
            let after_hits = Arc::clone(&allowed_after_revoke_hits);
            std::thread::spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    match allowed_listener.accept() {
                        Ok((mut s, _)) => {
                            let _ = s.set_read_timeout(Some(Duration::from_millis(500)));
                            let mut buf = [0u8; 2048];
                            let n = s.read(&mut buf).unwrap_or(0);
                            let req = String::from_utf8_lossy(&buf[..n]);
                            let first_line = req.lines().next().unwrap_or("");
                            let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                            let (ctype, body) = match path {
                                "/ok" => {
                                    ok_hits.fetch_add(1, Ordering::AcqRel);
                                    ("text/plain", "ok".to_owned())
                                }
                                "/done" => {
                                    done_hits.fetch_add(1, Ordering::AcqRel);
                                    ("text/plain", "done".to_owned())
                                }
                                "/after-revoke" => {
                                    after_hits.fetch_add(1, Ordering::AcqRel);
                                    ("text/plain", "nope".to_owned())
                                }
                                _ => {
                                    root_hits.fetch_add(1, Ordering::AcqRel);
                                    ("text/html", html.clone())
                                }
                            };
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = s.write_all(resp.as_bytes());
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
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
        let deny_all = compile_rule_list(
            &format!("tempest-test-deny-{}", uuid::Uuid::new_v4().simple()),
            WEBKIT_DENY_ALL_RULE_LIST_JSON,
        )
        .expect("WEBKIT_DENY_ALL_RULE_LIST_JSON must compile cleanly in real WebKit");

        let scope = vec![AllowedLoopbackEndpoint::new(allowed_port, true, false)];
        let extra = BTreeSet::from(["https://docs.example.com".to_owned()]);
        let allow_json = webkit_loopback_rule_list_json(&scope, &extra);
        let allow_list = compile_rule_list(
            &format!("tempest-test-allow-{}", uuid::Uuid::new_v4().simple()),
            &allow_json,
        )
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

        load_url(&format!("http://127.0.0.1:{allowed_port}/"));

        let deadline = Instant::now() + Duration::from_secs(10);
        while allowed_done_hits.load(Ordering::Acquire) == 0 && Instant::now() < deadline {
            pump_runloop(0.05);
        }
        // Let any stray delayed subresources finish settling.
        pump_runloop(0.2);

        assert!(
            allowed_root_hits.load(Ordering::Acquire) >= 1,
            "allowed page must actually load in real WebKit"
        );
        assert!(
            allowed_ok_hits.load(Ordering::Acquire) >= 1,
            "allowed same-origin fetch(/ok) must succeed in real WebKit"
        );
        assert!(
            allowed_done_hits.load(Ordering::Acquire) >= 1,
            "allowed page JS must execute to completion (/done) in real WebKit"
        );
        assert_eq!(
            blocked_hits.load(Ordering::Acquire),
            0,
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
        pump_runloop(0.1);
        load_url(&format!("http://127.0.0.1:{allowed_port}/after-revoke"));
        pump_runloop(0.5);

        assert_eq!(
            allowed_after_revoke_hits.load(Ordering::Acquire),
            0,
            "formerly allowed port must receive ZERO requests after synchronous DENY_ALL revocation"
        );

        stop.store(true, Ordering::Release);
        let _ = blocked_thread.join();
        let _ = allowed_thread.join();
        println!("webkit_confinement: ok");
    }
}
