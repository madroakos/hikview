//! Main window: scan -> devices -> Connect (login) -> cameras -> Play / Play with audio.

use crate::net::{self, Camera, Device, Login};
use crate::player::{self, Req};
use crate::settings;
use crate::store;
use native_windows_derive::NwgUi;
use native_windows_gui as nwg;
use std::cell::RefCell;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{
    IDNO, IDYES, MB_ICONERROR, MB_ICONQUESTION, MB_OK, MB_SETFOREGROUND, MB_TOPMOST,
    MB_YESNOCANCEL, MESSAGEBOX_RESULT, MESSAGEBOX_STYLE, MessageBoxW,
};
use windows::core::HSTRING;

enum Msg {
    Devices(Vec<Device>),
    Cameras {
        ip: String,
        login: Login,
        save: bool,
        res: Result<Vec<Camera>, String>,
    },
    Status(String),
    Error(String),
    NeedHevc(Req),
}

/// Microsoft Store page of "HEVC Video Extensions".
const HEVC_STORE: &str = "ms-windows-store://pdp/?ProductId=9NMZLZ57R3T7";

#[derive(Default, NwgUi)]
pub struct App {
    #[nwg_resource]
    embed: nwg::EmbedResource,

    #[nwg_resource(source_embed: Some(&data.embed), source_embed_id: 1)]
    icon: nwg::Icon,

    #[nwg_control(size: (560, 520), position: (300, 200), title: "HikView", icon: Some(&data.icon), flags: "MAIN_WINDOW|VISIBLE")]
    #[nwg_events(OnInit: [App::init], OnWindowClose: [App::exit])]
    window: nwg::Window,

    #[nwg_layout(parent: window, spacing: 4, margin: [8, 8, 8, 8])]
    grid: nwg::GridLayout,

    #[nwg_control(text: "Devices on your network")]
    #[nwg_layout_item(layout: grid, row: 0, col: 0, col_span: 4)]
    dev_label: nwg::Label,

    #[nwg_control(list_style: nwg::ListViewStyle::Detailed, focus: true,
        ex_flags: nwg::ListViewExFlags::GRID | nwg::ListViewExFlags::FULL_ROW_SELECT)]
    #[nwg_layout_item(layout: grid, row: 1, col: 0, col_span: 4, row_span: 3)]
    #[nwg_events(OnListViewItemChanged: [App::device_picked], OnListViewDoubleClick: [App::connect])]
    devices: nwg::ListView,

    #[nwg_control(text: "Scan")]
    #[nwg_layout_item(layout: grid, row: 4, col: 0)]
    #[nwg_events(OnButtonClick: [App::scan])]
    scan_btn: nwg::Button,

    #[nwg_control(text: "", placeholder_text: Some("Device IP"))]
    #[nwg_layout_item(layout: grid, row: 4, col: 1, col_span: 2)]
    ip: nwg::TextInput,

    #[nwg_control(text: "Connect…")]
    #[nwg_layout_item(layout: grid, row: 4, col: 3)]
    #[nwg_events(OnButtonClick: [App::connect])]
    connect_btn: nwg::Button,

    #[nwg_control(text: "Cameras")]
    #[nwg_layout_item(layout: grid, row: 5, col: 0, col_span: 4)]
    cam_label: nwg::Label,

    #[nwg_control(list_style: nwg::ListViewStyle::Detailed,
        ex_flags: nwg::ListViewExFlags::GRID | nwg::ListViewExFlags::FULL_ROW_SELECT)]
    #[nwg_layout_item(layout: grid, row: 6, col: 0, col_span: 4, row_span: 4)]
    #[nwg_events(OnListViewDoubleClick: [App::play_video])]
    cameras: nwg::ListView,

    #[nwg_control(text: "HD (main stream)")]
    #[nwg_layout_item(layout: grid, row: 10, col: 0)]
    #[nwg_events(OnButtonClick: [App::save_options])]
    hd: nwg::CheckBox,

    #[nwg_control(text: "Always on top")]
    #[nwg_layout_item(layout: grid, row: 10, col: 1)]
    #[nwg_events(OnButtonClick: [App::save_options])]
    on_top: nwg::CheckBox,

    #[nwg_control(text: "Play")]
    #[nwg_layout_item(layout: grid, row: 10, col: 2)]
    #[nwg_events(OnButtonClick: [App::play_video])]
    play_btn: nwg::Button,

    #[nwg_control(text: "Play with audio")]
    #[nwg_layout_item(layout: grid, row: 10, col: 3)]
    #[nwg_events(OnButtonClick: [App::play_audio])]
    play_audio_btn: nwg::Button,

    #[nwg_control(text: "")]
    #[nwg_layout_item(layout: grid, row: 11, col: 0, col_span: 4)]
    status: nwg::Label,

    #[nwg_control]
    #[nwg_events(OnNotice: [App::on_notice])]
    notice: nwg::Notice,

    // ── login dialog ──
    #[nwg_control(size: (320, 230), position: (420, 300), title: "Connect", icon: Some(&data.icon), flags: "WINDOW")]
    #[nwg_events(OnWindowClose: [App::login_close(SELF, EVT_DATA)])]
    login: nwg::Window,

    #[nwg_layout(parent: login, spacing: 4, margin: [8, 8, 8, 8])]
    lgrid: nwg::GridLayout,

    #[nwg_control(text: "Username")]
    #[nwg_layout_item(layout: lgrid, row: 0, col: 0)]
    user_l: nwg::Label,
    #[nwg_control(text: "admin")]
    #[nwg_layout_item(layout: lgrid, row: 0, col: 1, col_span: 2)]
    user: nwg::TextInput,

    #[nwg_control(text: "Password")]
    #[nwg_layout_item(layout: lgrid, row: 1, col: 0)]
    pass_l: nwg::Label,
    #[nwg_control(text: "", password: Some('•'))]
    #[nwg_layout_item(layout: lgrid, row: 1, col: 1, col_span: 2)]
    #[nwg_events(OnKeyEnter: [App::login_ok])]
    pass: nwg::TextInput,

    #[nwg_control(text: "Verification code")]
    #[nwg_layout_item(layout: lgrid, row: 2, col: 0)]
    code_l: nwg::Label,
    #[nwg_control(text: "", placeholder_text: Some("only if the stream is encrypted"))]
    #[nwg_layout_item(layout: lgrid, row: 2, col: 1, col_span: 2)]
    #[nwg_events(OnKeyEnter: [App::login_ok])]
    code: nwg::TextInput,

    #[nwg_control(text: "Save login on this PC")]
    #[nwg_layout_item(layout: lgrid, row: 3, col: 0, col_span: 3)]
    save: nwg::CheckBox,

    #[nwg_control(text: "Connect")]
    #[nwg_layout_item(layout: lgrid, row: 4, col: 1)]
    #[nwg_events(OnButtonClick: [App::login_ok])]
    ok_btn: nwg::Button,

    #[nwg_control(text: "Cancel")]
    #[nwg_layout_item(layout: lgrid, row: 4, col: 2)]
    #[nwg_events(OnButtonClick: [App::login_cancel])]
    cancel_btn: nwg::Button,

    inbox: Arc<Mutex<Vec<Msg>>>,
    found: RefCell<Vec<Device>>,
    cams: RefCell<Vec<Camera>>,
    session: RefCell<Option<(String, Login)>>,
}

fn col(list: &nwg::ListView, i: usize, w: i32, text: &str) {
    list.insert_column(nwg::InsertListViewColumn {
        index: Some(i as i32),
        fmt: None,
        width: Some(w),
        text: Some(text.into()),
    });
}

impl App {
    fn init(&self) {
        self.devices.set_headers_enabled(true);
        for (i, (w, t)) in [
            (110, "IP"),
            (170, "Model"),
            (180, "Serial"),
            (70, "Channels"),
        ]
        .iter()
        .enumerate()
        {
            col(&self.devices, i, *w, t);
        }
        self.cameras.set_headers_enabled(true);
        for (i, (w, t)) in [(50, "Ch"), (330, "Name"), (130, "Status")]
            .iter()
            .enumerate()
        {
            col(&self.cameras, i, *w, t);
        }
        let state = |on| {
            if on {
                nwg::CheckBoxState::Checked
            } else {
                nwg::CheckBoxState::Unchecked
            }
        };
        self.hd.set_check_state(state(settings::flag("hd", true)));
        self.on_top
            .set_check_state(state(settings::flag("on_top", false)));
        self.scan();
        // reopen the last device if its login was saved
        if let Some(ip) = settings::get("last_ip") {
            self.ip.set_text(&ip);
            if let Some(login) = store::load(&ip) {
                self.connect_btn.set_enabled(false);
                self.spawn(move |send| {
                    let res = net::list_cameras(&ip, 80, &login);
                    send(Msg::Cameras {
                        ip,
                        login,
                        save: true,
                        res,
                    });
                });
            }
        }
    }

    fn save_options(&self) {
        let on = |c: &nwg::CheckBox| {
            if c.check_state() == nwg::CheckBoxState::Checked {
                "1"
            } else {
                "0"
            }
        };
        settings::set("hd", on(&self.hd));
        settings::set("on_top", on(&self.on_top));
    }

    fn exit(&self) {
        nwg::stop_thread_dispatch();
    }

    /// Runs `f` on a worker thread; its messages arrive in `on_notice` on the UI thread.
    fn spawn(&self, f: impl FnOnce(&dyn Fn(Msg)) + Send + 'static) {
        let (inbox, sender) = (self.inbox.clone(), self.notice.sender());
        std::thread::spawn(move || {
            f(&|m| {
                inbox.lock().unwrap().push(m);
                sender.notice();
            })
        });
    }

    fn set_status(&self, s: &str) {
        self.status.set_text(s);
    }

    /// MessageBoxW with MB_TOPMOST: nwg's own modal boxes can open behind an always-on-top
    /// video window, and a hidden modal box locks the main window.
    fn message_box(&self, text: &str, title: &str, flags: MESSAGEBOX_STYLE) -> MESSAGEBOX_RESULT {
        unsafe {
            MessageBoxW(
                self.window.handle.hwnd().map(|h| HWND(h.cast())),
                &HSTRING::from(text),
                &HSTRING::from(title),
                flags | MB_TOPMOST | MB_SETFOREGROUND,
            )
        }
    }

    fn scan(&self) {
        self.scan_btn.set_enabled(false);
        self.set_status("Scanning the network…");
        self.spawn(|send| send(Msg::Devices(net::discover(Duration::from_secs(2)))));
    }

    fn device_picked(&self) {
        if let Some(d) = self
            .devices
            .selected_item()
            .and_then(|i| self.found.borrow().get(i).cloned())
        {
            self.ip.set_text(&d.ip);
        }
    }

    fn port_for(&self, ip: &str) -> u16 {
        self.found
            .borrow()
            .iter()
            .find(|d| d.ip == ip)
            .map_or(80, |d| d.http_port)
    }

    fn connect(&self) {
        let ip = self.ip.text().trim().to_string();
        if ip.is_empty() {
            self.set_status("Pick a device or type its IP address.");
            return;
        }
        let saved = store::load(&ip);
        self.save.set_check_state(if saved.is_some() {
            nwg::CheckBoxState::Checked
        } else {
            nwg::CheckBoxState::Unchecked
        });
        let l = saved.unwrap_or_else(|| Login {
            user: "admin".into(),
            ..Default::default()
        });
        self.user.set_text(&l.user);
        self.pass.set_text(&l.pass);
        self.code.set_text(&l.code);
        self.login.set_text(&format!("Connect to {ip}"));
        self.window.set_enabled(false);
        self.login.set_visible(true);
        self.pass.set_focus();
    }

    fn close_login(&self) {
        self.login.set_visible(false);
        self.window.set_enabled(true);
        self.window.set_focus();
    }

    fn login_close(&self, data: &nwg::EventData) {
        if let nwg::EventData::OnWindowClose(d) = data {
            d.close(false); // keep the dialog for next time
        }
        self.close_login();
    }

    fn login_cancel(&self) {
        self.close_login();
    }

    fn login_ok(&self) {
        let ip = self.ip.text().trim().to_string();
        let login = Login {
            user: self.user.text().trim().into(),
            pass: self.pass.text(),
            code: self.code.text().trim().into(),
        };
        let save = self.save.check_state() == nwg::CheckBoxState::Checked;
        self.close_login();
        self.connect_btn.set_enabled(false);
        self.set_status(&format!("Connecting to {ip}…"));
        let port = self.port_for(&ip);
        self.spawn(move |send| {
            let res = net::list_cameras(&ip, port, &login);
            send(Msg::Cameras {
                ip,
                login,
                save,
                res,
            });
        });
    }

    fn on_notice(&self) {
        let msgs: Vec<Msg> = std::mem::take(&mut *self.inbox.lock().unwrap());
        for m in msgs {
            match m {
                Msg::Devices(list) => {
                    self.scan_btn.set_enabled(true);
                    self.devices.clear();
                    for d in &list {
                        self.devices.insert_items_row(
                            None,
                            &[d.ip.as_str(), &d.model, &d.serial, &d.channels.to_string()],
                        );
                    }
                    // don't overwrite the camera list's status when the last device already reconnected
                    if self.session.borrow().is_none() {
                        self.set_status(&match list.len() {
                        0 => "No Hikvision devices answered. Type the IP address and click Connect.".to_string(),
                        n => format!("Found {n} device(s). Select one and click Connect."),
                    });
                    }
                    if list.len() == 1 && self.ip.text().is_empty() {
                        self.ip.set_text(&list[0].ip);
                    }
                    *self.found.borrow_mut() = list;
                }
                Msg::Cameras {
                    ip,
                    login,
                    save,
                    res,
                } => {
                    self.connect_btn.set_enabled(true);
                    match res {
                        Ok(cams) => {
                            if let Err(e) = store::store(&ip, &login, save) {
                                self.set_status(&format!("Could not save the login: {e}"));
                            } else {
                                self.set_status(&format!(
                                    "{ip}: {} camera(s). Select one and click Play.",
                                    cams.len()
                                ));
                            }
                            self.cameras.clear();
                            for c in &cams {
                                self.cameras.insert_items_row(
                                    None,
                                    &[c.ch.to_string().as_str(), &c.name, &c.status],
                                );
                            }
                            if !cams.is_empty() {
                                self.cameras.select_item(0, true);
                            }
                            *self.cams.borrow_mut() = cams;
                            settings::set("last_ip", &ip);
                            *self.session.borrow_mut() = Some((ip, login));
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
                    self.message_box(&e, "HikView", MB_OK | MB_ICONERROR);
                }
                Msg::NeedHevc(r) => self.offer_h264(r),
            }
        }
    }

    fn play_video(&self) {
        self.play(false)
    }

    fn play_audio(&self) {
        self.play(true)
    }

    fn play(&self, audio: bool) {
        let Some((ip, login)) = self.session.borrow().clone() else {
            self.set_status("Connect to a device first.");
            return;
        };
        let Some(cam) = self
            .cameras
            .selected_item()
            .and_then(|i| self.cams.borrow().get(i).cloned())
        else {
            self.set_status("Select a camera first.");
            return;
        };
        let r = Req {
            title: format!("{} - {}", cam.name, ip),
            ip,
            ch: cam.ch,
            sub: self.hd.check_state() != nwg::CheckBoxState::Checked,
            audio,
            on_top: self.on_top.check_state() == nwg::CheckBoxState::Checked,
            login,
        };
        self.start(r, false);
    }

    /// Plays `r` on a worker thread; with `switch`, first sets that stream to H.264 on the device.
    fn start(&self, r: Req, switch: bool) {
        let port = self.port_for(&r.ip);
        self.set_status(&format!(
            "{} {}…",
            if switch {
                "Switching to H.264 and opening"
            } else {
                "Opening"
            },
            r.title
        ));
        self.spawn(move |send| {
            if switch {
                let stream = r.ch * 100 + if r.sub { 2 } else { 1 };
                match net::set_h264(&r.ip, port, &r.login, stream) {
                    Ok(false) => std::thread::sleep(Duration::from_secs(2)), // let the encoder restart
                    Ok(true) => return send(Msg::Error(format!("{}: switched to H.264; the device needs a restart before it takes effect.", r.title))),
                    Err(e) => return send(Msg::Error(format!("{}: could not switch to H.264: {e}", r.title))),
                }
                player::log(&format!("{}: stream {stream} switched to H.264", r.title));
            }
            let res = player::play(&r, &|n| send(Msg::Status(n)));
            player::log(&format!("{}: ended: {res:?}", r.title));
            match res {
                Ok(()) => send(Msg::Status(format!("{} closed.", r.title))),
                Err(e) if e == player::ERR_NO_HEVC && !switch => send(Msg::NeedHevc(r)),
                Err(e) => send(Msg::Error(format!("{}: {e}", r.title))),
            }
        });
    }

    fn offer_h264(&self, r: Req) {
        let which = if r.sub { "sub stream" } else { "HD stream" };
        let text = format!(
            "{} sends H.265 video, and this PC has no H.265 decoder.\n\n\
             Yes: switch this camera's {which} to H.264 on the device (recommended: plays everywhere, lightest on the PC).\n\n\
             No: open the Microsoft Store page for \"HEVC Video Extensions\" instead.\n\n\
             (Putting ffplay.exe next to hikview.exe also works.)",
            r.title
        );
        match self.message_box(
            &text,
            "HikView: H.265 not supported on this PC",
            MB_YESNOCANCEL | MB_ICONQUESTION,
        ) {
            IDYES => self.start(r, true),
            IDNO => {
                let _ = std::process::Command::new("explorer.exe")
                    .arg(HEVC_STORE)
                    .spawn();
                self.set_status("Install HEVC Video Extensions, then click Play again.");
            }
            _ => self.set_status(&format!("{}: not played (H.265).", r.title)),
        }
    }
}

pub fn run() {
    nwg::init().expect("could not start the Windows UI");
    let _ = nwg::Font::set_global_family("Segoe UI");
    let _app =
        <App as nwg::NativeUi<_>>::build_ui(App::default()).expect("could not build the window");
    nwg::dispatch_thread_events();
}
