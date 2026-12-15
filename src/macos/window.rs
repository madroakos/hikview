//! macOS camera windows: AppKit objects live on the main thread, the session thread holds a handle.

use super::video::Renderer;
use crate::player::Rect;
use dispatch2::{DispatchQueue, run_on_main};
use objc2::rc::Retained;
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSBackingStoreType, NSEvent, NSFloatingWindowLevel, NSScreen, NSView, NSWindow,
    NSWindowDelegate, NSWindowStyleMask,
};
use objc2_av_foundation::{AVLayerVideoGravityResizeAspect, AVSampleBufferDisplayLayer};
use objc2_core_graphics::CGColor;
use objc2_foundation::{
    NSIntersectsRect, NSNotification, NSObject, NSPoint, NSRect, NSSize, NSString,
};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

struct Shared {
    closed: AtomicBool,
    rect: Mutex<Option<Rect>>,
}

struct Entry {
    window: Retained<NSWindow>,
    _delegate: Retained<Delegate>,
}

thread_local! {
    static WINDOWS: RefCell<HashMap<u64, Entry>> = RefCell::new(HashMap::new());
    static GRAVEYARD: RefCell<Vec<Entry>> = const { RefCell::new(Vec::new()) };
    static NEXT_ID: Cell<u64> = const { Cell::new(1) };
}

/// A window from a session thread; dropping it closes the window.
pub struct Handle {
    id: u64,
    shared: Arc<Shared>,
}

impl Handle {
    pub fn closed(&self) -> bool {
        self.shared.closed.load(Ordering::Relaxed)
    }

    pub fn rect(&self) -> Option<Rect> {
        *self.shared.rect.lock().unwrap()
    }

    pub fn set_title(&self, title: &str) {
        let id = self.id;
        let title = title.to_string();
        DispatchQueue::main().exec_async(move || {
            let window =
                WINDOWS.with(|windows| windows.borrow().get(&id).map(|e| e.window.clone()));
            if let Some(window) = window {
                window.setTitle(&NSString::from_str(&title));
            }
        });
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        let id = self.id;
        DispatchQueue::main().exec_async(move || {
            let entry = WINDOWS.with(|windows| windows.borrow_mut().remove(&id));
            if let Some(entry) = entry {
                entry.window.close();
                GRAVEYARD.with(|graveyard| graveyard.borrow_mut().push(entry));
                clear_graveyard_later();
            }
        });
    }
}

/// Closes every camera window still open.
pub fn close_all() {
    let entries: Vec<Entry> =
        WINDOWS.with(|windows| windows.borrow_mut().drain().map(|(_, e)| e).collect());
    if entries.is_empty() {
        return;
    }
    for entry in entries {
        entry.window.close();
        GRAVEYARD.with(|graveyard| graveyard.borrow_mut().push(entry));
    }
    clear_graveyard_later();
}

pub fn open(
    title: &str,
    size: (i32, i32),
    on_top: bool,
    pos: Option<Rect>,
) -> Result<(Handle, Renderer), String> {
    let title = title.to_string();
    run_on_main(move |mtm| {
        let content = NSRect::new(
            NSPoint::new(0.0, 0.0),
            NSSize::new(size.0.max(1) as f64, size.1.max(1) as f64),
        );
        let style = NSWindowStyleMask::Titled
            | NSWindowStyleMask::Closable
            | NSWindowStyleMask::Miniaturizable
            | NSWindowStyleMask::Resizable;
        // SAFETY: a fresh, fully described window with a valid content rect.
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                content,
                style,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        // SAFETY: we hold the only reference to the window and release it ourselves.
        unsafe { window.setReleasedWhenClosed(false) };
        window.setTitle(&NSString::from_str(&title));
        if on_top {
            window.setLevel(NSFloatingWindowLevel);
        }

        let (view, renderer) = content_view(mtm, content.size);
        window.setContentView(Some(&view));

        let id = NEXT_ID.with(|next| {
            let id = next.get();
            next.set(id + 1);
            id
        });
        let shared = Arc::new(Shared {
            closed: AtomicBool::new(false),
            rect: Mutex::new(None),
        });
        let delegate = Delegate::new(mtm, id, Arc::clone(&shared));
        window.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        WINDOWS.with(|windows| {
            windows.borrow_mut().insert(
                id,
                Entry {
                    window: window.clone(),
                    _delegate: delegate,
                },
            );
        });

        match pos.and_then(|pos| frame_for(mtm, pos)) {
            Some(frame) => window.setFrame_display(frame, false),
            None => window.center(),
        }
        *shared.rect.lock().unwrap() = Some(frame_rect(&window));
        let _ = window.makeFirstResponder(Some(&view));
        window.makeKeyAndOrderFront(None);
        Ok((Handle { id, shared }, renderer))
    })
}

/// The content view and the renderer it hands to the session thread.
fn content_view(mtm: MainThreadMarker, size: NSSize) -> (Retained<VideoView>, Renderer) {
    let view = VideoView::new(mtm, NSRect::new(NSPoint::new(0.0, 0.0), size));
    // SAFETY: layer() returns a fresh display layer.
    let layer = unsafe { AVSampleBufferDisplayLayer::layer() };
    // SAFETY: the constant is the aspect-fit gravity string.
    unsafe {
        layer.setVideoGravity(AVLayerVideoGravityResizeAspect.expect("resizeAspect exists"));
    }
    layer.setBackgroundColor(Some(&CGColor::new_generic_rgb(0.0, 0.0, 0.0, 1.0)));
    view.setLayer(Some(&layer)); // before wantsLayer: that order makes the view host our layer
    view.setWantsLayer(true);
    // SAFETY: the renderer belongs to this main-thread layer and accepts background enqueues.
    let renderer = Renderer::new(unsafe { layer.sampleBufferRenderer() });
    (view, renderer)
}

fn frame_for(mtm: MainThreadMarker, rect: Rect) -> Option<NSRect> {
    let width = rect.right - rect.left;
    let height = rect.bottom - rect.top;
    if width < 160 || height < 120 {
        return None;
    }
    let frame = NSRect::new(
        NSPoint::new(rect.left as f64, rect.top as f64),
        NSSize::new(width as f64, height as f64),
    );
    let screens = NSScreen::screens(mtm);
    (0..screens.count())
        .any(|i| NSIntersectsRect(screens.objectAtIndex(i).frame(), frame))
        .then_some(frame)
}

fn frame_rect(window: &NSWindow) -> Rect {
    let frame = window.frame();
    Rect {
        left: frame.origin.x as i32,
        top: frame.origin.y as i32,
        right: (frame.origin.x + frame.size.width) as i32,
        bottom: (frame.origin.y + frame.size.height) as i32,
    }
}

/// A window's delegate is not retained by the window, so the registry keeps it alive.
struct DelegateIvars {
    id: u64,
    shared: Arc<Shared>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements and Delegate has no Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = DelegateIvars]
    struct Delegate;

    // SAFETY: NSObjectProtocol has no requirements.
    unsafe impl NSObjectProtocol for Delegate {}

    // SAFETY: NSWindowDelegate has no requirements.
    unsafe impl NSWindowDelegate for Delegate {
        #[unsafe(method(windowDidMove:))]
        fn window_did_move(&self, _notification: &NSNotification) {
            self.save_rect();
        }

        #[unsafe(method(windowDidResize:))]
        fn window_did_resize(&self, _notification: &NSNotification) {
            self.save_rect();
        }

        #[unsafe(method(windowWillClose:))]
        fn window_will_close(&self, _notification: &NSNotification) {
            self.ivars().shared.closed.store(true, Ordering::Relaxed);
            let id = self.ivars().id;
            let entry = WINDOWS.with(|windows| windows.borrow_mut().remove(&id));
            if let Some(entry) = entry {
                // this delegate is running the callback, so release it after the callback returns
                GRAVEYARD.with(|graveyard| graveyard.borrow_mut().push(entry));
                clear_graveyard_later();
            }
        }
    }
);

impl Delegate {
    fn new(mtm: MainThreadMarker, id: u64, shared: Arc<Shared>) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(DelegateIvars { id, shared });
        // SAFETY: NSObject's init takes no arguments and returns the same object.
        unsafe { msg_send![super(this), init] }
    }

    fn save_rect(&self) {
        let id = self.ivars().id;
        let rect = WINDOWS.with(|windows| {
            let windows = windows.borrow();
            let window = &windows.get(&id)?.window;
            if window.isZoomed()
                || window.isMiniaturized()
                || window.styleMask().contains(NSWindowStyleMask::FullScreen)
            {
                return None;
            }
            Some(frame_rect(window))
        });
        if let Some(rect) = rect {
            *self.ivars().shared.rect.lock().unwrap() = Some(rect);
        }
    }
}

/// Drops the registry entries of closed windows once this main-queue callback has returned.
fn clear_graveyard_later() {
    DispatchQueue::main().exec_async(|| GRAVEYARD.with(|graveyard| graveyard.borrow_mut().clear()));
}

// A view that shows the display layer and takes Esc (close) and double-click (zoom).
define_class!(
    // SAFETY: NSView has no subclassing requirements and VideoView has no Drop.
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    struct VideoView;

    // SAFETY: NSObjectProtocol has no requirements.
    unsafe impl NSObjectProtocol for VideoView {}

    impl VideoView {
        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder(&self) -> bool {
            true
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            if event.keyCode() == 53
                && let Some(window) = self.window()
            {
                window.close();
            }
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            if event.clickCount() >= 2
                && let Some(window) = self.window()
            {
                window.zoom(None);
            }
        }
    }
);

impl VideoView {
    fn new(mtm: MainThreadMarker, frame: NSRect) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        // SAFETY: NSView's init with a valid frame returns the same object.
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }
}
