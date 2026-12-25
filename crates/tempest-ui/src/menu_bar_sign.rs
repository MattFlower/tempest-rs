//! A sign in the Mac's menu bar, among the clock and the battery: for what
//! the user has to see while Tempest is behind other apps. Main thread only.

use futures::channel::mpsc::UnboundedSender;

/// What the sign says. Nothing of AppKit, so that a test can look at it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sign {
    /// An SF Symbol, one that macOS 13 has.
    pub symbol: &'static str,
    /// Next to it; may be empty.
    pub title: String,
    /// The tooltip, and what VoiceOver reads.
    pub help: String,
    pub rows: Vec<Row>,
}

/// A row of the menu a click on the sign opens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Row {
    /// Only to be read.
    Note(String),
    /// To be chosen. The number is told back.
    Choice(isize, String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    Chosen(isize),
    /// The menu closed. What was shown meanwhile waited for this.
    Closed,
}

#[cfg(target_os = "macos")]
pub use mac::MenuBarSign;

#[cfg(target_os = "macos")]
mod mac {
    use std::cell::Cell;

    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, NSObject};
    use objc2::{
        DefinedClass, MainThreadMarker, MainThreadOnly, class, define_class, msg_send, sel,
    };
    use objc2_foundation::NSString;

    use super::{Event, Row, Sign, UnboundedSender};

    /// `NSVariableStatusItemLength`
    const AS_WIDE_AS_IT_IS: f64 = -1.0;
    /// `NSImageLeading`
    const IMAGE_FIRST: usize = 7;

    struct TargetIvars {
        events: UnboundedSender<Event>,
        open: Cell<bool>,
    }

    define_class!(
        // The target of the menu's rows, and the menu's delegate. AppKit asks
        // it what it responds to, so the methods are enough.
        //
        // SAFETY: NSObject has no subclassing requirements and `Target` does
        // not implement `Drop`.
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "TempestMenuBarSignTarget"]
        #[ivars = TargetIvars]
        struct Target;

        impl Target {
            #[unsafe(method(choose:))]
            fn choose(&self, row: *mut AnyObject) {
                if !row.is_null() {
                    // SAFETY: AppKit passes the NSMenuItem that was chosen.
                    let tag: isize = unsafe { msg_send![row, tag] };
                    let _ = self.ivars().events.unbounded_send(Event::Chosen(tag));
                }
            }

            #[unsafe(method(menuWillOpen:))]
            fn will_open(&self, _: *mut AnyObject) {
                self.ivars().open.set(true);
            }

            #[unsafe(method(menuDidClose:))]
            fn did_close(&self, _: *mut AnyObject) {
                self.ivars().open.set(false);
                let _ = self.ivars().events.unbounded_send(Event::Closed);
            }
        }
    );

    /// The sign while it is there. Dropping it takes it away.
    pub struct MenuBarSign {
        item: Retained<AnyObject>,
        menu: Retained<AnyObject>,
        target: Retained<Target>,
        shown: Option<Sign>,
    }

    impl MenuBarSign {
        /// Not yet saying anything. `None` off the main thread.
        pub fn new(events: UnboundedSender<Event>) -> Option<MenuBarSign> {
            let main = MainThreadMarker::new()?;
            let target =
                Target::alloc(main).set_ivars(TargetIvars { events, open: Cell::new(false) });
            // SAFETY: documented AppKit calls on the main thread, with the
            // types they declare. The item, the menu and the target are
            // retained here; the menu's and rows' weak references to the
            // target end with the menu, in `drop`.
            unsafe {
                let target: Retained<Target> = msg_send![super(target), init];
                let bar: Retained<AnyObject> = msg_send![class!(NSStatusBar), systemStatusBar];
                let item: Retained<AnyObject> =
                    msg_send![&*bar, statusItemWithLength: AS_WIDE_AS_IT_IS];
                let menu: Retained<AnyObject> = msg_send![class!(NSMenu), new];
                // Rows are enabled as `set` says, not by who responds.
                let _: () = msg_send![&*menu, setAutoenablesItems: false];
                let _: () = msg_send![&*menu, setDelegate: &*target];
                let _: () = msg_send![&*item, setMenu: &*menu];
                Some(MenuBarSign { item, menu, target, shown: None })
            }
        }

        /// The menu is open. It is left as it is then, so that no row moves
        /// from under the pointer; `Event::Closed` says when to try again.
        pub fn is_open(&self) -> bool {
            self.target.ivars().open.get()
        }

        /// Say `sign`, unless the menu is open.
        pub fn set(&mut self, sign: &Sign) {
            if self.is_open() || self.shown.as_ref() == Some(sign) {
                return;
            }
            let text = NSString::from_str;
            let (title, help) = (text(&sign.title), text(&sign.help));
            // SAFETY: as in `new`. A symbol that macOS does not have gives no
            // image, which `setImage:` takes, and the words then stand in.
            unsafe {
                let button: Option<Retained<AnyObject>> = msg_send![&*self.item, button];
                if let Some(button) = button {
                    let image: Option<Retained<AnyObject>> = msg_send![
                        class!(NSImage),
                        imageWithSystemSymbolName: &*text(sign.symbol),
                        accessibilityDescription: &*help
                    ];
                    let title =
                        if image.is_none() && sign.title.is_empty() { &help } else { &title };
                    let _: () = msg_send![&*button, setImage: image.as_deref()];
                    let _: () = msg_send![&*button, setImagePosition: IMAGE_FIRST];
                    let _: () = msg_send![&*button, setTitle: &**title];
                    let _: () = msg_send![&*button, setToolTip: &*help];
                    let _: () = msg_send![&*button, setAccessibilityLabel: &*help];
                }
                let _: () = msg_send![&*self.menu, removeAllItems];
                for row in &sign.rows {
                    let (words, choice) = match row {
                        Row::Note(words) => (words, None),
                        Row::Choice(tag, words) => (words, Some(*tag)),
                    };
                    let action = choice.map(|_| sel!(choose:));
                    let row: Retained<AnyObject> = msg_send![
                        &*self.menu,
                        addItemWithTitle: &*text(words),
                        action: action,
                        keyEquivalent: &*text("")
                    ];
                    if let Some(tag) = choice {
                        let _: () = msg_send![&*row, setTag: tag];
                        let _: () = msg_send![&*row, setTarget: &*self.target];
                    }
                    let _: () = msg_send![&*row, setEnabled: choice.is_some()];
                }
            }
            self.shown = Some(sign.clone());
        }
    }

    impl Drop for MenuBarSign {
        fn drop(&mut self) {
            // SAFETY: as in `new`; it was made on the main thread, and its
            // Objective-C parts keep it there.
            unsafe {
                let _: () = msg_send![&*self.menu, setDelegate: None::<&AnyObject>];
                let bar: Retained<AnyObject> = msg_send![class!(NSStatusBar), systemStatusBar];
                let _: () = msg_send![&*bar, removeStatusItem: &*self.item];
            }
        }
    }
}

/// Nowhere else than on a Mac is there such a bar.
#[cfg(not(target_os = "macos"))]
pub struct MenuBarSign;

#[cfg(not(target_os = "macos"))]
impl MenuBarSign {
    pub fn new(_events: UnboundedSender<Event>) -> Option<MenuBarSign> {
        None
    }
    pub fn is_open(&self) -> bool {
        false
    }
    pub fn set(&mut self, _sign: &Sign) {}
}
