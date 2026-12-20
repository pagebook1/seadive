//! Offer the running application bundle as a native file drag from onboarding.

use objc2::{
    define_class, msg_send, rc::Retained, runtime::ProtocolObject, AnyThread, DefinedClass,
    MainThreadMarker, MainThreadOnly,
};
use objc2_app_kit::{
    NSDragOperation, NSDraggingContext, NSDraggingItem, NSDraggingSession, NSDraggingSource,
    NSEvent, NSResponder, NSView, NSWindow, NSWorkspace,
};
use objc2_foundation::{NSArray, NSBundle, NSObject, NSObjectProtocol, NSPoint, NSRect, NSSize};
use tauri::{Emitter, Manager};

struct DragState {
    app: tauri::AppHandle,
    armed: std::cell::Cell<bool>,
    active: std::cell::Cell<bool>,
}

define_class!(
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = DragState]
    #[name = "SeadiveBundleDragSource"]
    struct BundleDragSource;

    impl BundleDragSource {
        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool { true }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, _event: &NSEvent) {
            self.ivars().armed.set(!self.ivars().active.get());
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) {
            // AppKit may deliver many drag events for a single press. Starting
            // a second session while one is active raises an AppKit exception.
            let state = self.ivars();
            if !state.armed.replace(false) || state.active.replace(true) { return; }
            let result = begin_drag(self, event);
            if result.is_err() { state.active.set(false); }
            let _ = state.app.emit_to("onboarding", "bundle-drag", result.err());
        }
    }

    unsafe impl NSObjectProtocol for BundleDragSource {}

    unsafe impl NSDraggingSource for BundleDragSource {
        #[unsafe(method(draggingSession:endedAtPoint:operation:))]
        fn ended(&self, _session: &NSDraggingSession, _point: NSPoint, _operation: NSDragOperation) {
            self.ivars().active.set(false);
        }

        #[unsafe(method(draggingSession:sourceOperationMaskForDraggingContext:))]
        fn operation(
            &self,
            _session: &NSDraggingSession,
            _context: NSDraggingContext,
        ) -> NSDragOperation {
            NSDragOperation::Copy
        }
    }
);

pub(crate) fn bundle_path() -> Result<std::path::PathBuf, String> {
    NSBundle::mainBundle()
        .bundleURL()
        .to_file_path()
        .filter(|path| path.extension().is_some_and(|ext| ext == "app") && path.is_dir())
        .ok_or_else(|| "Open Seadive.app to drag it into System Settings.".into())
}

// Position a transparent NSView over the rendered icon. AppKit receives
// the original drag synchronously, even when System Settings is in front.
#[tauri::command]
pub async fn position_drag_icon(
    window: tauri::WebviewWindow,
    rect: [f64; 4],
) -> Result<(), String> {
    if window.label() != "onboarding"
        || rect.iter().any(|n| !n.is_finite())
        || !(1.0..=128.0).contains(&rect[2])
        || !(1.0..=128.0).contains(&rect[3])
    {
        return Err("Invalid setup icon position.".into());
    }
    let (send, receive) = tokio::sync::oneshot::channel();
    let target = window.clone();
    window
        .run_on_main_thread(move || {
            let _ = send.send(place_view(&target, rect));
        })
        .map_err(|e| e.to_string())?;
    receive.await.map_err(|e| e.to_string())?
}

fn place_view(
    target: &tauri::WebviewWindow,
    [x, top, width, height]: [f64; 4],
) -> Result<(), String> {
    let mtm = MainThreadMarker::new().ok_or("AppKit requires the main thread.")?;
    let ptr = target.ns_window().map_err(|e| e.to_string())?;
    // SAFETY: Tauri owns this NSWindow and we only borrow it on the main thread.
    let window = unsafe { ptr.cast::<NSWindow>().as_ref() }.ok_or("Onboarding closed.")?;
    let view = window.contentView().ok_or("Onboarding closed.")?;
    let y = if view.isFlipped() {
        top
    } else {
        view.bounds().size.height - top - height
    };
    let frame = NSRect::new(NSPoint::new(x, y), NSSize::new(width, height));
    thread_local! {
        static ICON: std::cell::OnceCell<Retained<BundleDragSource>> = const { std::cell::OnceCell::new() };
    }
    ICON.with(|cell| {
        let icon = cell.get_or_init(|| {
            let allocated = BundleDragSource::alloc(mtm).set_ivars(DragState {
                app: target.app_handle().clone(),
                armed: Default::default(),
                active: Default::default(),
            });
            // SAFETY: NSView's designated initializer receives a valid frame.
            let icon: Retained<BundleDragSource> =
                unsafe { msg_send![super(allocated), initWithFrame: frame] };
            view.addSubview(&icon);
            icon
        });
        icon.setFrame(frame);
    });
    Ok(())
}

fn begin_drag(view: &BundleDragSource, event: &NSEvent) -> Result<(), String> {
    let url = objc2_foundation::NSURL::from_directory_path(bundle_path()?)
        .ok_or("Could not locate Seadive.app.")?;
    let path = url.path().ok_or("Could not locate Seadive.app.")?;
    let item = NSDraggingItem::initWithPasteboardWriter(
        NSDraggingItem::alloc(),
        ProtocolObject::from_ref(&*url),
    );
    let icon = NSWorkspace::sharedWorkspace().iconForFile(&path);
    let size = icon.size();
    let point = view.convertPoint_fromView(event.locationInWindow(), None);
    let origin = NSPoint::new(point.x - size.width / 2., point.y - size.height / 2.);
    // SAFETY: NSImage is a supported drag image content type.
    unsafe { item.setDraggingFrame_contents(NSRect::new(origin, size), Some(&icon)) };

    view.beginDraggingSessionWithItems_event_source(
        &NSArray::from_slice(&[&*item]),
        event,
        ProtocolObject::from_ref(view),
    );
    Ok(())
}
