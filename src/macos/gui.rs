//! Main window: scan -> devices -> Connect (login) -> cameras -> Play / Play with audio.

use super::{store, window};
use crate::net::{self, Camera, Device, Login};
use crate::player::{self, Req};
use crate::retry::retry;
use crate::settings;
use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchTime};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObjectProtocol, ProtocolObject, Sel};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSAccessibility, NSAlert, NSApplication, NSApplicationActivationPolicy, NSApplicationDelegate,
    NSApplicationTerminateReply, NSAutoresizingMaskOptions, NSBackingStoreType, NSBorderType,
    NSButton, NSButtonType, NSControlStateValueOff, NSControlStateValueOn,
    NSControlTextEditingDelegate, NSEventModifierFlags, NSLayoutAttribute,
    NSLayoutConstraintOrientation, NSLayoutPriorityDefaultHigh, NSLayoutPriorityDefaultLow,
    NSLineBreakMode, NSMenu, NSMenuItem, NSModalResponse, NSModalResponseCancel, NSModalResponseOK,
    NSScrollView, NSSecureTextField, NSStackView, NSStackViewDistribution, NSStackViewGravity,
    NSTableCellView, NSTableColumn, NSTableColumnResizingOptions, NSTableHeaderView, NSTableView,
    NSTableViewColumnAutoresizingStyle, NSTableViewDataSource, NSTableViewDelegate, NSTextField,
    NSUserInterfaceLayoutOrientation, NSView, NSWindow, NSWindowDelegate, NSWindowStyleMask,
};
use objc2_foundation::{
    NSEdgeInsets, NSIndexSet, NSInteger, NSNotification, NSObject, NSPoint, NSRect, NSSize,
    NSString,
};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const SCAN_FIRST: &str =
    "Scanning the network. If macOS asks, allow HikView to find devices on your local network.";
const SCAN_NEXT: &str = "Scanning the network…";
const MARGIN: f64 = 20.0;
const NO_DEVICES: &str = "No Hikvision devices answered. Allow HikView under System Settings > Privacy & Security > Local Network, or type the IP address and click Connect.";

enum Msg {
    Devices(Vec<Device>),
    Cameras {
        attempt: u32,
        ip: String,
        login: Login,
        save: bool,
        res: Result<Vec<Camera>, String>,
    },
    Status(String),
    Error(String),
    SessionEnded,
}

/// `Stopping`: AppKit waits for the camera sessions to end. `Stopped`: it may quit.
#[derive(PartialEq)]
enum Lifecycle {
    Running,
    Stopping,
    Stopped,
}

struct LoginSheet {
    ip: String,
    window: Retained<NSWindow>,
    user: Retained<NSTextField>,
    pass: Retained<NSSecureTextField>,
    code: Retained<NSTextField>,
    save: Retained<NSButton>,
}

struct State {
    devices: Vec<Device>,
    cameras: Vec<Camera>,
    session: Option<(String, Login)>,
    /// The latest connection attempt; answers to older ones are dropped.
    attempt: u32,
    inbox: Arc<Mutex<Vec<Msg>>>,
    login: Option<LoginSheet>,
    pending_login: Option<String>,
    alerts: VecDeque<String>,
    active_alert: Option<Retained<NSAlert>>,
    sessions: u32,
    life: Lifecycle,
    scanned_once: bool,
}

struct Ivars {
    window: Retained<NSWindow>,
    devices_table: Retained<NSTableView>,
    cameras_table: Retained<NSTableView>,
    scan_btn: Retained<NSButton>,
    ip_field: Retained<NSTextField>,
    connect_btn: Retained<NSButton>,
    hd_check: Retained<NSButton>,
    on_top_check: Retained<NSButton>,
    play_btn: Retained<NSButton>,
    play_audio_btn: Retained<NSButton>,
    status_label: Retained<NSTextField>,
    state: RefCell<State>,
}

thread_local! {
    static CONTROLLER: RefCell<Option<Retained<Controller>>> = const { RefCell::new(None) };
}

fn with_controller(f: impl FnOnce(&Controller)) {
    let controller = CONTROLLER.with(|slot| slot.borrow().clone());
    if let Some(controller) = controller {
        f(&controller);
    }
}

fn button(mtm: MainThreadMarker, title: &str) -> Retained<NSButton> {
    let button = NSButton::new(mtm);
    button.setTitle(&NSString::from_str(title));
    button.setButtonType(NSButtonType::MomentaryPushIn);
    button
}

fn checkbox(mtm: MainThreadMarker, title: &str, on: bool) -> Retained<NSButton> {
    let check = button(mtm, title);
    check.setButtonType(NSButtonType::Switch);
    check.setState(if on {
        NSControlStateValueOn
    } else {
        NSControlStateValueOff
    });
    check
}

fn label(mtm: MainThreadMarker, text: &str) -> Retained<NSTextField> {
    NSTextField::labelWithString(&NSString::from_str(text), mtm)
}

fn text_field(mtm: MainThreadMarker, placeholder: Option<&str>) -> Retained<NSTextField> {
    let field = NSTextField::textFieldWithString(&NSString::from_str(""), mtm);
    if let Some(placeholder) = placeholder {
        field.setPlaceholderString(Some(&NSString::from_str(placeholder)));
    }
    field
}

fn add_column(table: &NSTableView, mtm: MainThreadMarker, id: &str, title: &str, width: f64) {
    let column =
        NSTableColumn::initWithIdentifier(NSTableColumn::alloc(mtm), &NSString::from_str(id));
    column.setTitle(&NSString::from_str(title));
    column.setWidth(width);
    column.setMinWidth(40.0);
    column.setResizingMask(
        NSTableColumnResizingOptions::AutoresizingMask
            | NSTableColumnResizingOptions::UserResizingMask,
    );
    table.addTableColumn(&column);
}

fn make_table(
    mtm: MainThreadMarker,
    columns: &[(&str, &str, f64)],
    label: &str,
) -> (Retained<NSScrollView>, Retained<NSTableView>) {
    let table = NSTableView::new(mtm);
    table.setFrame(NSRect::new(
        NSPoint::new(0.0, 0.0),
        NSSize::new(560.0, 160.0),
    ));
    table.setHeaderView(Some(&NSTableHeaderView::new(mtm)));
    table.setAllowsMultipleSelection(false);
    table.setAutoresizingMask(
        NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable,
    );
    table.setColumnAutoresizingStyle(
        NSTableViewColumnAutoresizingStyle::LastColumnOnlyAutoresizingStyle,
    );
    for &(id, title, width) in columns {
        add_column(&table, mtm, id, title, width);
    }
    table.setAccessibilityLabel(Some(&NSString::from_str(label)));

    let scroll = NSScrollView::new(mtm);
    scroll.setBorderType(NSBorderType::BezelBorder);
    scroll.setHasVerticalScroller(true);
    scroll.setHasHorizontalScroller(false);
    scroll.setAutohidesScrollers(true);
    scroll.setDocumentView(Some(&table));
    (scroll, table)
}

fn row_stack(mtm: MainThreadMarker) -> Retained<NSStackView> {
    let row = NSStackView::new(mtm);
    row.setOrientation(NSUserInterfaceLayoutOrientation::Horizontal);
    row.setSpacing(8.0);
    row.setAlignment(NSLayoutAttribute::CenterY);
    row
}

fn root_stack(mtm: MainThreadMarker) -> Retained<NSStackView> {
    let stack = NSStackView::new(mtm);
    stack.setOrientation(NSUserInterfaceLayoutOrientation::Vertical);
    stack.setAlignment(NSLayoutAttribute::Leading);
    stack.setDistribution(NSStackViewDistribution::Fill);
    stack.setSpacing(8.0);
    stack.setEdgeInsets(NSEdgeInsets {
        top: MARGIN,
        left: MARGIN,
        bottom: MARGIN,
        right: MARGIN,
    });
    stack
}

/// Adds `view` as a row that spans the stack between its margins.
fn add_wide(stack: &NSStackView, view: &NSView) {
    stack.addArrangedSubview(view);
    stack.addConstraint(
        &view
            .widthAnchor()
            .constraintEqualToAnchor_constant(&stack.widthAnchor(), -2.0 * MARGIN),
    );
}

impl Controller {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(620.0, 580.0)),
                NSWindowStyleMask::Titled
                    | NSWindowStyleMask::Closable
                    | NSWindowStyleMask::Miniaturizable
                    | NSWindowStyleMask::Resizable,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        unsafe { window.setReleasedWhenClosed(false) };
        window.setTitle(&NSString::from_str("HikView"));
        window.setContentMinSize(NSSize::new(520.0, 480.0));
        let stack = root_stack(mtm);

        let devices_label = label(mtm, "Devices on your network");
        let (devices_scroll, devices_table) = make_table(
            mtm,
            &[
                ("ip", "IP", 110.0),
                ("model", "Model", 170.0),
                ("serial", "Serial", 180.0),
                ("channels", "Channels", 70.0),
            ],
            "Devices",
        );
        stack.addArrangedSubview(&devices_label);
        add_wide(&stack, &devices_scroll);

        let scan_btn = button(mtm, "Scan");
        let ip_field = text_field(mtm, Some("Device IP"));
        if let Some(cell) = ip_field.cell() {
            cell.setSendsActionOnEndEditing(false);
        }
        ip_field.setAccessibilityLabel(Some(&NSString::from_str("Device IP")));
        ip_field.setContentHuggingPriority_forOrientation(
            NSLayoutPriorityDefaultLow,
            NSLayoutConstraintOrientation::Horizontal,
        );
        scan_btn.setContentHuggingPriority_forOrientation(
            NSLayoutPriorityDefaultHigh,
            NSLayoutConstraintOrientation::Horizontal,
        );
        let connect_btn = button(mtm, "Connect…");
        connect_btn.setContentHuggingPriority_forOrientation(
            NSLayoutPriorityDefaultHigh,
            NSLayoutConstraintOrientation::Horizontal,
        );
        let search_row = row_stack(mtm);
        search_row.setDistribution(NSStackViewDistribution::Fill);
        search_row.addArrangedSubview(&scan_btn);
        search_row.addArrangedSubview(&ip_field);
        search_row.addArrangedSubview(&connect_btn);
        add_wide(&stack, &search_row);

        let cameras_label = label(mtm, "Cameras");
        let (cameras_scroll, cameras_table) = make_table(
            mtm,
            &[
                ("ch", "Ch", 50.0),
                ("name", "Name", 330.0),
                ("status", "Status", 130.0),
            ],
            "Cameras",
        );
        stack.addArrangedSubview(&cameras_label);
        add_wide(&stack, &cameras_scroll);
        devices_scroll.addConstraint(
            &devices_scroll
                .heightAnchor()
                .constraintGreaterThanOrEqualToConstant(120.0),
        );
        cameras_scroll.addConstraint(
            &cameras_scroll
                .heightAnchor()
                .constraintGreaterThanOrEqualToConstant(120.0),
        );
        stack.addConstraint(
            &devices_scroll
                .heightAnchor()
                .constraintEqualToAnchor(&cameras_scroll.heightAnchor()),
        );

        let hd_check = checkbox(mtm, "HD (main stream)", settings::flag("hd", true));
        let on_top_check = checkbox(mtm, "Always on top", settings::flag("on_top", false));
        let play_btn = button(mtm, "Play");
        play_btn.setKeyEquivalent(&NSString::from_str("\r"));
        play_btn.setKeyEquivalentModifierMask(NSEventModifierFlags::empty());
        let play_audio_btn = button(mtm, "Play with audio");

        let play_row = row_stack(mtm);
        play_row.addView_inGravity(&hd_check, NSStackViewGravity::Leading);
        play_row.addView_inGravity(&on_top_check, NSStackViewGravity::Leading);
        play_row.addView_inGravity(&play_btn, NSStackViewGravity::Trailing);
        play_row.addView_inGravity(&play_audio_btn, NSStackViewGravity::Trailing);
        add_wide(&stack, &play_row);

        let status_label = NSTextField::wrappingLabelWithString(&NSString::from_str(""), mtm);
        status_label.setLineBreakMode(NSLineBreakMode::ByWordWrapping);
        status_label.setMaximumNumberOfLines(0);
        add_wide(&stack, &status_label);

        window.setContentView(Some(&stack));
        // after the content view, which would resize a restored frame
        let autosave = NSString::from_str("HikViewMainWindow");
        if !window.setFrameUsingName(&autosave) {
            window.setContentSize(NSSize::new(620.0, 580.0));
            window.center();
        }
        let _ = window.setFrameAutosaveName(&autosave);

        let ivars = Ivars {
            window,
            devices_table,
            cameras_table,
            scan_btn,
            ip_field,
            connect_btn,
            hd_check,
            on_top_check,
            play_btn,
            play_audio_btn,
            status_label,
            state: RefCell::new(State {
                devices: Vec::new(),
                cameras: Vec::new(),
                session: None,
                attempt: 0,
                inbox: Arc::new(Mutex::new(Vec::new())),
                login: None,
                pending_login: None,
                alerts: VecDeque::new(),
                active_alert: None,
                sessions: 0,
                life: Lifecycle::Running,
                scanned_once: false,
            }),
        };
        let this = Self::alloc(mtm).set_ivars(ivars);
        let this: Retained<Self> = unsafe { msg_send![super(this), init] };
        this.wire();
        this
    }

    fn wire(&self) {
        let target: &AnyObject = ProtocolObject::<dyn NSObjectProtocol>::from_ref(self).as_ref();
        let table_source: &ProtocolObject<dyn NSTableViewDataSource> =
            ProtocolObject::from_ref(self);
        let table_delegate: &ProtocolObject<dyn NSTableViewDelegate> =
            ProtocolObject::from_ref(self);
        let window_delegate: &ProtocolObject<dyn NSWindowDelegate> = ProtocolObject::from_ref(self);
        let ivars = self.ivars();
        unsafe {
            ivars.window.setDelegate(Some(window_delegate));

            ivars.scan_btn.setTarget(Some(target));
            ivars.scan_btn.setAction(Some(sel!(scan:)));
            ivars.connect_btn.setTarget(Some(target));
            ivars.connect_btn.setAction(Some(sel!(connect:)));
            // Return in the IP field connects; without an action it would press Play.
            ivars.ip_field.setTarget(Some(target));
            ivars.ip_field.setAction(Some(sel!(connect:)));
            ivars.play_btn.setTarget(Some(target));
            ivars.play_btn.setAction(Some(sel!(play:)));
            ivars.play_audio_btn.setTarget(Some(target));
            ivars.play_audio_btn.setAction(Some(sel!(play_audio:)));
            ivars.hd_check.setTarget(Some(target));
            ivars.hd_check.setAction(Some(sel!(options_changed:)));
            ivars.on_top_check.setTarget(Some(target));
            ivars.on_top_check.setAction(Some(sel!(options_changed:)));

            for (table, double_action) in [
                (&ivars.devices_table, sel!(connect:)),
                (&ivars.cameras_table, sel!(play:)),
            ] {
                table.setDataSource(Some(table_source));
                table.setDelegate(Some(table_delegate));
                table.setTarget(Some(target));
                table.setDoubleAction(Some(double_action));
            }
        }
    }

    fn start(&self) {
        self.ivars().window.makeKeyAndOrderFront(None);
        self.scan();
        if let Some(ip) = settings::get("last_ip") {
            self.ivars()
                .ip_field
                .setStringValue(&NSString::from_str(&ip));
            if let Some(login) = store::load(&ip) {
                let attempt = self.next_attempt();
                self.spawn(move |send| {
                    let mut last = String::new();
                    let result = retry(
                        || match net::list_cameras(&ip, 80, &login) {
                            Ok(cams) => Some(Ok(cams)),
                            Err(e) if e == net::ERR_BAD_LOGIN => Some(Err(e)),
                            Err(e) => {
                                last = e;
                                None
                            }
                        },
                        Duration::from_secs(2),
                        Duration::from_secs(20),
                    );
                    let res = result.unwrap_or(Err(last));
                    send(Msg::Cameras {
                        attempt,
                        ip,
                        login,
                        save: true,
                        res,
                    });
                });
            }
        }
    }

    fn set_status(&self, text: &str) {
        self.ivars()
            .status_label
            .setStringValue(&NSString::from_str(text));
    }

    fn spawn(&self, f: impl FnOnce(&dyn Fn(Msg)) + Send + 'static) {
        let inbox = self.ivars().state.borrow().inbox.clone();
        std::thread::spawn(move || {
            let send = |msg: Msg| {
                inbox.lock().unwrap().push(msg);
                DispatchQueue::main().exec_async(|| with_controller(Controller::pump));
            };
            f(&send);
        });
    }

    fn pump(&self) {
        let inbox = self.ivars().state.borrow().inbox.clone();
        let msgs = std::mem::take(&mut *inbox.lock().unwrap());
        for msg in msgs {
            self.handle(msg);
        }
    }

    fn handle(&self, msg: Msg) {
        let ivars = self.ivars();
        match msg {
            Msg::Devices(list) => {
                ivars.scan_btn.setEnabled(true);
                let status = {
                    let mut state = ivars.state.borrow_mut();
                    state.devices = list.clone();
                    state.session.is_none().then(|| match list.len() {
                        0 => NO_DEVICES.to_string(),
                        n => format!("Found {n} device(s). Select one and click Connect."),
                    })
                };
                // SAFETY: a nil sender is allowed.
                unsafe { ivars.devices_table.deselectAll(None) };
                ivars.devices_table.reloadData();
                if let Some(status) = status {
                    self.set_status(&status);
                }
                if list.len() == 1 && ivars.ip_field.stringValue().is_empty() {
                    ivars
                        .ip_field
                        .setStringValue(&NSString::from_str(&list[0].ip));
                }
            }
            Msg::Cameras { attempt, .. } if attempt != ivars.state.borrow().attempt => {}
            Msg::Cameras {
                ip,
                login,
                save,
                res,
                ..
            } => {
                ivars.connect_btn.setEnabled(true);
                match res {
                    Ok(cams) => {
                        let status = match store::store(&ip, &login, save) {
                            Err(e) => format!("Could not save the login: {e}"),
                            Ok(()) => format!(
                                "{ip}: {} camera(s). Select one and click Play.",
                                cams.len()
                            ),
                        };
                        {
                            let mut state = ivars.state.borrow_mut();
                            state.cameras = cams.clone();
                            state.session = Some((ip.clone(), login));
                        }
                        self.set_status(&status);
                        // SAFETY: a nil sender is allowed.
                        unsafe { ivars.cameras_table.deselectAll(None) };
                        ivars.cameras_table.reloadData();
                        if !cams.is_empty() {
                            let first = NSIndexSet::indexSetWithIndex(0);
                            ivars
                                .cameras_table
                                .selectRowIndexes_byExtendingSelection(&first, false);
                        }
                        settings::set("last_ip", &ip);
                    }
                    Err(e) => {
                        self.set_status(&e);
                        if e == net::ERR_BAD_LOGIN {
                            self.connect();
                        }
                    }
                }
            }
            Msg::Status(s) => self.set_status(&s),
            Msg::Error(e) => {
                self.set_status(&e);
                self.queue_alert(e);
            }
            Msg::SessionEnded => {
                let left = {
                    let mut state = ivars.state.borrow_mut();
                    state.sessions -= 1;
                    state.sessions
                };
                if left == 0 {
                    self.end_stopping();
                }
            }
        }
    }

    fn next_attempt(&self) -> u32 {
        let mut state = self.ivars().state.borrow_mut();
        state.attempt += 1;
        state.attempt
    }

    fn port_for(&self, ip: &str) -> u16 {
        let state = self.ivars().state.borrow();
        state
            .devices
            .iter()
            .find(|d| d.ip == ip)
            .map_or(80, |d| d.http_port)
    }

    fn scan(&self) {
        self.ivars().scan_btn.setEnabled(false);
        let first = {
            let mut state = self.ivars().state.borrow_mut();
            let first = !state.scanned_once;
            state.scanned_once = true;
            first
        };
        self.set_status(if first { SCAN_FIRST } else { SCAN_NEXT });
        self.spawn(|send| {
            let found = retry(
                || {
                    let list = net::discover(Duration::from_secs(2));
                    (!list.is_empty()).then_some(list)
                },
                Duration::ZERO,
                Duration::from_secs(10),
            )
            .unwrap_or_default();
            send(Msg::Devices(found));
        });
    }

    fn connect(&self) {
        let ip = self.ivars().ip_field.stringValue().to_string();
        let ip = ip.trim().to_string();
        if ip.is_empty() {
            self.set_status("Pick a device or type its IP address.");
            return;
        }
        {
            let mut state = self.ivars().state.borrow_mut();
            state.pending_login = Some(ip);
        }
        self.present_next_sheet();
    }

    fn present_next_sheet(&self) {
        enum Next {
            Alert(String),
            Login(String),
        }
        let next = {
            let mut state = self.ivars().state.borrow_mut();
            if state.life != Lifecycle::Running
                || state.active_alert.is_some()
                || state.login.is_some()
            {
                return;
            }
            if let Some(message) = state.alerts.pop_front() {
                Next::Alert(message)
            } else if let Some(ip) = state.pending_login.take() {
                Next::Login(ip)
            } else {
                return;
            }
        };
        match next {
            Next::Alert(message) => self.show_alert(message),
            Next::Login(ip) => self.show_login(&ip),
        }
    }

    fn queue_alert(&self, message: String) {
        {
            let mut state = self.ivars().state.borrow_mut();
            state.alerts.push_back(message);
        }
        self.present_next_sheet();
    }

    fn show_alert(&self, message: String) {
        let mtm = self.mtm();
        let alert = NSAlert::new(mtm);
        alert.setMessageText(&NSString::from_str("HikView"));
        alert.setInformativeText(&NSString::from_str(&message));
        let _ = alert.addButtonWithTitle(&NSString::from_str("OK"));
        {
            let mut state = self.ivars().state.borrow_mut();
            state.active_alert = Some(alert.clone());
        }
        let block = RcBlock::new(|_: NSModalResponse| with_controller(Controller::alert_ended));
        let window = self.ivars().window.clone();
        alert.beginSheetModalForWindow_completionHandler(&window, Some(&*block));
    }

    fn alert_ended(&self) {
        {
            let mut state = self.ivars().state.borrow_mut();
            state.active_alert = None;
        }
        self.present_next_sheet();
    }

    fn show_login(&self, ip: &str) {
        let sheet = self.build_login_sheet(ip);
        let window = sheet.window.clone();
        {
            let mut state = self.ivars().state.borrow_mut();
            state.login = Some(sheet);
        }
        let block = RcBlock::new(|_: NSModalResponse| with_controller(Controller::login_ended));
        let main = self.ivars().window.clone();
        main.beginSheet_completionHandler(&window, Some(&*block));
    }

    fn add_login_row(
        &self,
        stack: &NSStackView,
        mtm: MainThreadMarker,
        title: &str,
        field: &NSView,
    ) {
        let name = label(mtm, title);
        name.addConstraint(&name.widthAnchor().constraintEqualToConstant(130.0));
        field.setContentHuggingPriority_forOrientation(
            NSLayoutPriorityDefaultLow,
            NSLayoutConstraintOrientation::Horizontal,
        );
        let row = row_stack(mtm);
        row.setDistribution(NSStackViewDistribution::Fill);
        row.addArrangedSubview(&name);
        row.addArrangedSubview(field);
        add_wide(stack, &row);
    }

    fn build_login_sheet(&self, ip: &str) -> LoginSheet {
        let mtm = self.mtm();
        let (initial, save_on) = match store::load(ip) {
            Some(login) => (login, true),
            None => (
                Login {
                    user: "admin".into(),
                    ..Default::default()
                },
                false,
            ),
        };

        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(460.0, 220.0)),
                NSWindowStyleMask::Titled,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        unsafe { window.setReleasedWhenClosed(false) };

        let stack = root_stack(mtm);

        stack.addArrangedSubview(&label(mtm, &format!("Connect to {ip}")));

        let user = text_field(mtm, None);
        user.setStringValue(&NSString::from_str(&initial.user));
        let pass = NSSecureTextField::new(mtm);
        pass.setStringValue(&NSString::from_str(&initial.pass));
        let code = text_field(mtm, Some("only if the stream is encrypted"));
        code.setStringValue(&NSString::from_str(&initial.code));

        self.add_login_row(&stack, mtm, "Username", &user);
        self.add_login_row(&stack, mtm, "Password", &pass);
        self.add_login_row(&stack, mtm, "Verification code", &code);

        let save = checkbox(mtm, "Save login in Keychain", save_on);
        self.add_login_row(&stack, mtm, "", &save);

        let cancel = button(mtm, "Cancel");
        cancel.setKeyEquivalent(&NSString::from_str("\u{1b}"));
        cancel.setKeyEquivalentModifierMask(NSEventModifierFlags::empty());
        let connect = button(mtm, "Connect");
        connect.setKeyEquivalent(&NSString::from_str("\r"));
        connect.setKeyEquivalentModifierMask(NSEventModifierFlags::empty());

        let target: &AnyObject = ProtocolObject::<dyn NSObjectProtocol>::from_ref(self).as_ref();
        unsafe {
            cancel.setTarget(Some(target));
            cancel.setAction(Some(sel!(login_cancel:)));
            connect.setTarget(Some(target));
            connect.setAction(Some(sel!(login_ok:)));
        }

        let buttons = row_stack(mtm);
        buttons.addView_inGravity(&cancel, NSStackViewGravity::Trailing);
        buttons.addView_inGravity(&connect, NSStackViewGravity::Trailing);
        add_wide(&stack, &buttons);

        window.setContentSize(NSSize::new(460.0, stack.fittingSize().height));
        window.setContentView(Some(&stack));
        window.setInitialFirstResponder(Some(&pass));

        LoginSheet {
            ip: ip.to_string(),
            window,
            user,
            pass,
            code,
            save,
        }
    }

    fn login_ended(&self) {
        {
            let mut state = self.ivars().state.borrow_mut();
            state.login = None;
        }
        self.present_next_sheet();
    }

    fn login_ok(&self) {
        let form = {
            let state = self.ivars().state.borrow();
            state.login.as_ref().map(|sheet| {
                (
                    sheet.ip.clone(),
                    sheet.window.clone(),
                    sheet.user.clone(),
                    sheet.pass.clone(),
                    sheet.code.clone(),
                    sheet.save.clone(),
                )
            })
        };
        let Some((ip, sheet_window, user, pass, code, save)) = form else {
            return;
        };
        let login = Login {
            user: user.stringValue().to_string().trim().to_string(),
            pass: pass.stringValue().to_string(),
            code: code.stringValue().to_string().trim().to_string(),
        };
        let save_on = save.state() == NSControlStateValueOn;
        let main = self.ivars().window.clone();
        main.endSheet_returnCode(&sheet_window, NSModalResponseOK);

        self.ivars().connect_btn.setEnabled(false);
        self.set_status(&format!("Connecting to {ip}…"));
        let port = self.port_for(&ip);
        let attempt = self.next_attempt();
        self.spawn(move |send| {
            let res = net::list_cameras(&ip, port, &login);
            send(Msg::Cameras {
                attempt,
                ip,
                login,
                save: save_on,
                res,
            });
        });
    }

    fn login_cancel(&self) {
        let window = {
            let state = self.ivars().state.borrow();
            state.login.as_ref().map(|sheet| sheet.window.clone())
        };
        if let Some(window) = window {
            let main = self.ivars().window.clone();
            main.endSheet_returnCode(&window, NSModalResponseCancel);
        }
    }

    fn save_options(&self) {
        let on = |check: &NSButton| {
            if check.state() == NSControlStateValueOn {
                "1"
            } else {
                "0"
            }
        };
        settings::set("hd", on(&self.ivars().hd_check));
        settings::set("on_top", on(&self.ivars().on_top_check));
    }

    fn play(&self, audio: bool) {
        let ivars = self.ivars();
        let session = ivars.state.borrow().session.clone();
        let Some((ip, login)) = session else {
            self.set_status("Connect to a device first.");
            return;
        };
        let row = ivars.cameras_table.selectedRow();
        let cam = if row >= 0 {
            ivars.state.borrow().cameras.get(row as usize).cloned()
        } else {
            None
        };
        let Some(cam) = cam else {
            self.set_status("Select a camera first.");
            return;
        };
        let hd = ivars.hd_check.state() == NSControlStateValueOn;
        let on_top = ivars.on_top_check.state() == NSControlStateValueOn;
        let req = Req {
            title: format!("{} - {}", cam.name, ip),
            ip,
            ch: cam.ch,
            sub: !hd,
            audio,
            on_top,
            login,
        };
        self.start_session(req);
    }

    fn start_session(&self, req: Req) {
        self.set_status(&format!("Opening {}…", req.title));
        {
            let mut state = self.ivars().state.borrow_mut();
            state.sessions += 1;
        }
        self.spawn(move |send| {
            let res = player::play(&req, &|note| send(Msg::Status(note)));
            player::log(&format!("{}: ended: {res:?}", req.title));
            match res {
                Ok(()) => send(Msg::Status(format!("{} closed.", req.title))),
                Err(e) => send(Msg::Error(format!("{}: {e}", req.title))),
            }
            send(Msg::SessionEnded);
        });
    }

    /// Lets AppKit quit, once: after the last session ended or after 2 s, whichever comes first.
    fn end_stopping(&self) {
        let mut state = self.ivars().state.borrow_mut();
        if state.life != Lifecycle::Stopping {
            return;
        }
        state.life = Lifecycle::Stopped;
        drop(state);
        NSApplication::sharedApplication(self.mtm()).replyToApplicationShouldTerminate(true);
    }

    fn should_terminate(&self) -> NSApplicationTerminateReply {
        let mut state = self.ivars().state.borrow_mut();
        if state.life == Lifecycle::Stopping {
            return NSApplicationTerminateReply::TerminateLater;
        }
        if state.sessions == 0 {
            state.life = Lifecycle::Stopped;
            return NSApplicationTerminateReply::TerminateNow;
        }
        state.life = Lifecycle::Stopping;
        drop(state);
        window::close_all();
        if let Ok(when) = DispatchTime::try_from(Duration::from_secs(2)) {
            let _ = DispatchQueue::main().after(when, || with_controller(Controller::end_stopping));
        }
        NSApplicationTerminateReply::TerminateLater
    }

    fn table_view(
        &self,
        table: &NSTableView,
        column: Option<&NSTableColumn>,
        row: NSInteger,
    ) -> Option<Retained<NSView>> {
        let column = column?;
        let text = self.table_text(table, row, column)?;
        let mtm = self.mtm();
        let cell = NSTableCellView::new(mtm);
        let field = NSTextField::labelWithString(&NSString::from_str(&text), mtm);
        field.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
        field.setTranslatesAutoresizingMaskIntoConstraints(false);
        cell.addSubview(&field);
        cell.addConstraint(
            &field
                .leadingAnchor()
                .constraintEqualToAnchor_constant(&cell.leadingAnchor(), 2.0),
        );
        cell.addConstraint(
            &field
                .trailingAnchor()
                .constraintEqualToAnchor_constant(&cell.trailingAnchor(), -2.0),
        );
        cell.addConstraint(
            &field
                .centerYAnchor()
                .constraintEqualToAnchor(&cell.centerYAnchor()),
        );
        unsafe { cell.setTextField(Some(&field)) };
        Some(Retained::into_super(cell))
    }

    fn table_text(
        &self,
        table: &NSTableView,
        row: NSInteger,
        column: &NSTableColumn,
    ) -> Option<String> {
        if row < 0 {
            return None;
        }
        let identifier = column.identifier().to_string();
        let state = self.ivars().state.borrow();
        if std::ptr::eq(table, &*self.ivars().devices_table) {
            let device = state.devices.get(row as usize)?;
            match identifier.as_str() {
                "ip" => Some(device.ip.clone()),
                "model" => Some(device.model.clone()),
                "serial" => Some(device.serial.clone()),
                "channels" => Some(device.channels.to_string()),
                _ => None,
            }
        } else {
            let camera = state.cameras.get(row as usize)?;
            match identifier.as_str() {
                "ch" => Some(camera.ch.to_string()),
                "name" => Some(camera.name.clone()),
                "status" => Some(camera.status.clone()),
                _ => None,
            }
        }
    }
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements and Controller has no Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = Ivars]
    struct Controller;

    // SAFETY: NSObjectProtocol has no requirements.
    unsafe impl NSObjectProtocol for Controller {}

    // SAFETY: NSApplicationDelegate has only optional methods.
    unsafe impl NSApplicationDelegate for Controller {
        #[unsafe(method(applicationShouldTerminate:))]
        fn application_should_terminate(
            &self,
            _sender: &NSApplication,
        ) -> NSApplicationTerminateReply {
            self.should_terminate()
        }
    }

    // SAFETY: NSWindowDelegate has only optional methods.
    unsafe impl NSWindowDelegate for Controller {
        #[unsafe(method(windowWillClose:))]
        fn window_will_close(&self, _notification: &NSNotification) {
            let running = self.ivars().state.borrow().life == Lifecycle::Running;
            if running {
                NSApplication::sharedApplication(self.mtm()).terminate(None);
            }
        }
    }

    // SAFETY: NSControlTextEditingDelegate has only optional methods.
    unsafe impl NSControlTextEditingDelegate for Controller {}

    // SAFETY: NSTableViewDataSource has only optional methods.
    unsafe impl NSTableViewDataSource for Controller {
        #[unsafe(method(numberOfRowsInTableView:))]
        fn number_of_rows(&self, table: &NSTableView) -> NSInteger {
            let state = self.ivars().state.borrow();
            if std::ptr::eq(table, &*self.ivars().devices_table) {
                state.devices.len() as NSInteger
            } else {
                state.cameras.len() as NSInteger
            }
        }
    }

    // SAFETY: NSTableViewDelegate has only optional methods.
    unsafe impl NSTableViewDelegate for Controller {
        #[unsafe(method_id(tableView:viewForTableColumn:row:))]
        fn table_view_for_row(
            &self,
            table: &NSTableView,
            column: Option<&NSTableColumn>,
            row: NSInteger,
        ) -> Option<Retained<NSView>> {
            self.table_view(table, column, row)
        }

        #[unsafe(method(tableViewSelectionDidChange:))]
        fn table_selection_changed(&self, notification: &NSNotification) {
            let ivars = self.ivars();
            let is_devices = notification.object().is_some_and(|object| {
                object
                    .downcast_ref::<NSTableView>()
                    .is_some_and(|table| std::ptr::eq(table, &*ivars.devices_table))
            });
            if !is_devices {
                return;
            }
            let row = ivars.devices_table.selectedRow();
            if row < 0 {
                return;
            }
            let ip = {
                let state = ivars.state.borrow();
                state.devices.get(row as usize).map(|d| d.ip.clone())
            };
            if let Some(ip) = ip {
                ivars.ip_field.setStringValue(&NSString::from_str(&ip));
            }
        }
    }

    impl Controller {
        #[unsafe(method(scan:))]
        fn action_scan(&self, _sender: Option<&AnyObject>) {
            self.scan();
        }

        #[unsafe(method(connect:))]
        fn action_connect(&self, _sender: Option<&AnyObject>) {
            self.connect();
        }

        #[unsafe(method(play:))]
        fn action_play(&self, _sender: Option<&AnyObject>) {
            self.play(false);
        }

        #[unsafe(method(play_audio:))]
        fn action_play_audio(&self, _sender: Option<&AnyObject>) {
            self.play(true);
        }

        #[unsafe(method(options_changed:))]
        fn action_options_changed(&self, _sender: Option<&AnyObject>) {
            self.save_options();
        }

        #[unsafe(method(login_ok:))]
        fn action_login_ok(&self, _sender: Option<&AnyObject>) {
            self.login_ok();
        }

        #[unsafe(method(login_cancel:))]
        fn action_login_cancel(&self, _sender: Option<&AnyObject>) {
            self.login_cancel();
        }
    }
);

/// A menu row: title, action, shortcut key and its modifiers.
enum Row {
    Item(&'static str, Sel, &'static str, NSEventModifierFlags),
    Separator,
}

fn submenu(mtm: MainThreadMarker, rows: &[Row]) -> Retained<NSMenuItem> {
    let menu = NSMenu::new(mtm);
    for row in rows {
        let item = match *row {
            Row::Separator => NSMenuItem::separatorItem(mtm),
            Row::Item(title, action, key, modifiers) => {
                // SAFETY: the actions are AppKit's own, sent to whichever responder has them.
                let item = unsafe {
                    NSMenuItem::initWithTitle_action_keyEquivalent(
                        NSMenuItem::alloc(mtm),
                        &NSString::from_str(title),
                        Some(action),
                        &NSString::from_str(key),
                    )
                };
                item.setKeyEquivalentModifierMask(modifiers);
                item
            }
        };
        menu.addItem(&item);
    }
    let item = NSMenuItem::new(mtm);
    item.setSubmenu(Some(&menu));
    item
}

fn build_menu(mtm: MainThreadMarker) -> Retained<NSMenu> {
    use Row::{Item, Separator};
    let none = NSEventModifierFlags::empty();
    let cmd = NSEventModifierFlags::Command;
    let shift_cmd = cmd | NSEventModifierFlags::Shift;
    let opt_cmd = cmd | NSEventModifierFlags::Option;
    let app = [
        Item(
            "About HikView",
            sel!(orderFrontStandardAboutPanel:),
            "",
            none,
        ),
        Separator,
        Item("Hide HikView", sel!(hide:), "h", cmd),
        Item("Hide Others", sel!(hideOtherApplications:), "h", opt_cmd),
        Item("Show All", sel!(unhideAllApplications:), "", none),
        Separator,
        Item("Quit HikView", sel!(terminate:), "q", cmd),
    ];
    let edit = [
        Item("Undo", sel!(undo:), "z", cmd),
        Item("Redo", sel!(redo:), "z", shift_cmd),
        Separator,
        Item("Cut", sel!(cut:), "x", cmd),
        Item("Copy", sel!(copy:), "c", cmd),
        Item("Paste", sel!(paste:), "v", cmd),
        Item("Select All", sel!(selectAll:), "a", cmd),
    ];
    let window = [
        Item("Minimize", sel!(performMiniaturize:), "m", cmd),
        Item("Zoom", sel!(performZoom:), "", none),
        Separator,
        Item("Close", sel!(performClose:), "w", cmd),
    ];
    let main = NSMenu::new(mtm);
    for (title, rows) in [("HikView", &app[..]), ("Edit", &edit), ("Window", &window)] {
        let item = submenu(mtm, rows);
        item.setTitle(&NSString::from_str(title));
        main.addItem(&item);
    }
    main
}

pub fn run() {
    let mtm = MainThreadMarker::new().expect("the window must be created on the main thread");
    let app = NSApplication::sharedApplication(mtm);
    let _ = app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    let controller = Controller::new(mtm);
    let delegate: &ProtocolObject<dyn NSApplicationDelegate> =
        ProtocolObject::from_ref(&*controller);
    app.setDelegate(Some(delegate));
    let menu = build_menu(mtm);
    app.setMainMenu(Some(&menu));
    CONTROLLER.with(|slot| *slot.borrow_mut() = Some(controller.clone()));
    controller.start();
    app.activate();
    app.run();
    CONTROLLER.with(|slot| slot.borrow_mut().take());
}
