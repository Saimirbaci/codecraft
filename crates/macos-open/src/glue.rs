//! Objective-C glue for the open-documents event. **The only `unsafe` code in the workspace.**
//!
//! Why `unsafe` is needed: macOS delivers "Open With", default-app double-clicks and Dock drops
//! as an Apple event that AppKit forwards to the application delegate's
//! `application:openURLs:`. Receiving it means defining Objective-C classes and calling AppKit
//! (`objc2` marks selector-based registration and runtime calls `unsafe`), and, in the running
//! app, adding that one method to winit's application delegate class: winit 0.30 installs its
//! own delegate, panics if it is replaced (`ApplicationDelegate::get` checks the class), and
//! does not implement the method itself.
//!
//! Invariants that keep it sound:
//! - Every entry point checks `MainThreadMarker::new()` first: AppKit is touched only on the
//!   main thread, and the classes are `MainThreadOnly`.
//! - Objects registered weakly with AppKit (the notification observer, a delegate) are kept
//!   alive for as long as AppKit may call them: the observer is leaked on purpose (one small
//!   object for the life of the process); the collector delegate outlives `run()` and is
//!   unregistered before it is dropped.
//! - `class_addMethod` is given a function whose Rust signature matches the type encoding
//!   (`v@:@@`: void, self, _cmd, two objects). Object arguments are taken as `Option<&_>`
//!   (a nullable pointer has the same ABI), so a nil from AppKit is never a null reference.
//!   The method is only added when the delegate does not already respond to the selector
//!   (`class_addMethod` never replaces an existing method).
//! - Nothing here panics; the user callback runs under `catch_unwind` (`crate::deliver`), so no
//!   unwind crosses into Objective-C.

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Imp, NSObject, NSObjectProtocol, ProtocolObject, Sel};
use objc2::{ClassType, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, ffi, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationOptions, NSApplicationDelegate, NSApplicationWillFinishLaunchingNotification,
    NSEvent, NSEventModifierFlags, NSEventType, NSRunningApplication,
};
use objc2_foundation::{NSArray, NSNotification, NSNotificationCenter, NSObjectNSDelayedPerforming, NSPoint, NSURL};

/// The URLs of one event as strings (`absoluteString`), at most `MAX_DOCUMENTS`.
fn url_strings(urls: &NSArray<NSURL>) -> Vec<String> {
    urls.iter().take(crate::MAX_DOCUMENTS).filter_map(|url| url.absoluteString().map(|s| s.to_string())).collect()
}

/// Stop `-[NSApplication run]` and post an event so it notices now rather than at the next one.
fn stop_app(mtm: MainThreadMarker) {
    let app = NSApplication::sharedApplication(mtm);
    app.stop(None);
    if let Some(event) =
        NSEvent::otherEventWithType_location_modifierFlags_timestamp_windowNumber_context_subtype_data1_data2(
            NSEventType::ApplicationDefined,
            NSPoint::new(0.0, 0.0),
            NSEventModifierFlags::empty(),
            0.0,
            0,
            None,
            0,
            0,
            0,
        )
    {
        app.postEvent_atStart(&event, true);
    }
}

// ---------------------------------------------------------------- collecting at launch

pub(crate) struct CollectorIvars {
    urls: RefCell<Vec<String>>,
    stopped: Cell<bool>,
}

define_class!(
    /// The application delegate while a hand-off process waits for its launch event.
    #[unsafe(super(NSObject))]
    #[name = "CodeCraftLaunchDocumentsCollector"]
    #[thread_kind = MainThreadOnly]
    #[ivars = CollectorIvars]
    pub(crate) struct Collector;

    unsafe impl NSObjectProtocol for Collector {}

    unsafe impl NSApplicationDelegate for Collector {
        #[unsafe(method(application:openURLs:))]
        fn application_open_urls(&self, _application: &NSApplication, urls: &NSArray<NSURL>) {
            let mut collected = self.ivars().urls.borrow_mut();
            for url in url_strings(urls) {
                if collected.len() < crate::MAX_DOCUMENTS {
                    collected.push(url);
                }
            }
        }

        // AppKit delivers the launch's open-documents event before this.
        #[unsafe(method(applicationDidFinishLaunching:))]
        fn application_did_finish_launching(&self, _notification: &NSNotification) {
            self.finish();
        }
    }

    impl Collector {
        /// The `max_wait` deadline (a delayed perform), in case launching never finishes.
        #[unsafe(method(codecraftStopCollecting))]
        fn stop_collecting(&self) {
            self.finish();
        }
    }
);

impl Collector {
    fn finish(&self) {
        if !self.ivars().stopped.replace(true) {
            stop_app(self.mtm());
        }
    }

    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this =
            Self::alloc(mtm).set_ivars(CollectorIvars { urls: RefCell::new(Vec::new()), stopped: Cell::new(false) });
        // SAFETY: `NSObject`'s designated initializer on a freshly allocated instance.
        unsafe { msg_send![super(this), init] }
    }
}

/// Run AppKit until it has finished launching (or `max_wait`), returning the URLs the launch
/// event carried. Empty off the main thread or when AppKit already has a delegate (an event
/// loop owns the app: not a hand-off process).
pub(crate) fn collect_launch_urls(max_wait: Duration) -> Vec<String> {
    let Some(mtm) = MainThreadMarker::new() else { return Vec::new() };
    let app = NSApplication::sharedApplication(mtm);
    if app.delegate().is_some() {
        log::warn!("not collecting launch documents: the application already has a delegate");
        return Vec::new();
    }
    let collector = Collector::new(mtm);
    app.setDelegate(Some(ProtocolObject::from_ref(&*collector)));
    // SAFETY: the selector names `Collector::stop_collecting`, which takes no argument; the run
    // loop retains `collector` until the perform fires or is dropped with the process.
    unsafe {
        collector.performSelector_withObject_afterDelay(sel!(codecraftStopCollecting), None, max_wait.as_secs_f64());
    }
    app.run();
    // Stop a deadline that has not fired yet, then let go of the delegate before it is dropped.
    // SAFETY: cancels exactly the request made above (same target, selector and argument).
    unsafe {
        let _: () = msg_send![
            NSObject::class(),
            cancelPreviousPerformRequestsWithTarget: &*collector,
            selector: sel!(codecraftStopCollecting),
            object: Option::<&AnyObject>::None
        ];
    }
    app.setDelegate(None);
    collector.ivars().urls.take()
}

// ---------------------------------------------------------------- bringing an app forward

/// Activate the application with process id `pid`.
pub(crate) fn activate(pid: u32) -> bool {
    let Ok(pid) = i32::try_from(pid) else { return false };
    // SAFETY: `+[NSRunningApplication runningApplicationWithProcessIdentifier:]` takes a `pid_t`
    // (`i32` on macOS) and returns an autoreleased instance or nil, which `Option<Retained<_>>`
    // receives. (The typed binding needs objc2-app-kit's `libc` feature, which would add a
    // dependency to the lock file.)
    let app: Option<Retained<NSRunningApplication>> =
        unsafe { msg_send![NSRunningApplication::class(), runningApplicationWithProcessIdentifier: pid] };
    app.is_some_and(|app| app.activateWithOptions(NSApplicationActivationOptions::ActivateAllWindows))
}

// ---------------------------------------------------------------- the running app

define_class!(
    /// Watches for AppKit finishing its launch, to hook into the delegate the event loop set.
    #[unsafe(super(NSObject))]
    #[name = "CodeCraftOpenDocumentsObserver"]
    #[thread_kind = MainThreadOnly]
    struct Observer;

    unsafe impl NSObjectProtocol for Observer {}

    impl Observer {
        #[unsafe(method(codecraftWillFinishLaunching:))]
        fn will_finish_launching(&self, _notification: Option<&NSNotification>) {
            teach_delegate(self.mtm());
        }
    }
);

static LISTENING: AtomicBool = AtomicBool::new(false);

/// Hook the open-documents event once AppKit is about to finish launching: by then the event
/// loop has installed its delegate, and the launch event has not been delivered yet.
pub(crate) fn listen() -> bool {
    let Some(mtm) = MainThreadMarker::new() else { return false };
    if LISTENING.swap(true, Ordering::SeqCst) {
        return true;
    }
    let observer: Retained<Observer> = {
        let this = Observer::alloc(mtm).set_ivars(());
        // SAFETY: `NSObject`'s designated initializer on a freshly allocated instance.
        unsafe { msg_send![super(this), init] }
    };
    let center = NSNotificationCenter::defaultCenter();
    // SAFETY: the selector names `Observer::will_finish_launching`, which takes the notification;
    // the notification name is AppKit's constant. The center holds observers weakly, so the
    // observer is leaked below to stay alive for the life of the process.
    unsafe {
        center.addObserver_selector_name_object(
            &observer,
            sel!(codecraftWillFinishLaunching:),
            Some(NSApplicationWillFinishLaunchingNotification),
            None,
        );
    }
    std::mem::forget(observer);
    true
}

/// `application:openURLs:` added to the event loop's delegate class.
type OpenUrls = extern "C-unwind" fn(Option<&AnyObject>, Sel, Option<&NSApplication>, Option<&NSArray<NSURL>>);

extern "C-unwind" fn open_urls(
    _this: Option<&AnyObject>,
    _cmd: Sel,
    _app: Option<&NSApplication>,
    urls: Option<&NSArray<NSURL>>,
) {
    if let Some(urls) = urls {
        crate::deliver(url_strings(urls));
    }
}

/// Give the application delegate (winit's) an `application:openURLs:` that calls
/// [`crate::deliver`]. Leaves a delegate that already handles it alone.
fn teach_delegate(mtm: MainThreadMarker) {
    let app = NSApplication::sharedApplication(mtm);
    let Some(delegate) = app.delegate() else {
        log::warn!("cannot receive opened files: the application has no delegate");
        return;
    };
    let selector = sel!(application:openURLs:);
    if delegate.respondsToSelector(selector) {
        log::warn!("the application delegate already handles opened files; not adding ours");
        return;
    }
    let object: &AnyObject = (*delegate).as_ref();
    let class = object.class();
    let function: OpenUrls = open_urls;
    // SAFETY: `OpenUrls` is an `extern "C-unwind"` function taking (self, _cmd, object, object)
    // and returning nothing, which is what the type encoding `v@:@@` states, and an `Imp` is
    // only ever called through that encoding. `class` is a live, registered class (the delegate
    // is an instance of it); adding a method that does not exist yet is what `class_addMethod`
    // is for and never replaces one.
    let added = unsafe {
        let imp = std::mem::transmute::<OpenUrls, Imp>(function);
        ffi::class_addMethod(std::ptr::from_ref(class).cast_mut(), selector, imp, c"v@:@@".as_ptr())
    };
    if !added.as_bool() {
        log::warn!("could not add application:openURLs: to the application delegate");
    }
}
