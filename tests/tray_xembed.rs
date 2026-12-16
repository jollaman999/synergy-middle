//! The XEmbed tray against a private Xvfb, with this test as the system
//! tray: docking, the drawn icon, updates and clicks. Skipped when Xvfb is
//! not installed.

#![cfg(target_os = "linux")]

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use synergy_middle::config::Mode;
use synergy_middle::i18n::Lang;
use synergy_middle::tray::{State, TrayAction, TrayStatus, xembed};
use x11rb::connection::Connection;
use x11rb::properties::WmSizeHints;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    AtomEnum, ButtonPressEvent, ConfigureWindowAux, ConnectionExt, CreateWindowAux, EventMask,
    ImageFormat, PropMode, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::{COPY_DEPTH_FROM_PARENT, COPY_FROM_PARENT, CURRENT_TIME};

const PANEL_BG: u32 = 0x404040;
const AMBER: u32 = 0xd29922;
const GRAY: u32 = 0x8c959f;
const LIME: u32 = 0x8fd14f;
const WHITE: u32 = 0xffffff;
const ICON_X: i16 = 8;
const ICON_Y: i16 = 8;
const ICON_SIZE: u16 = 32;

struct Xvfb {
    child: Child,
    display: String,
}

impl Drop for Xvfb {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn xvfb() -> Option<Xvfb> {
    let mut child = match Command::new("Xvfb")
        .args([
            "-displayfd",
            "1",
            "-nolisten",
            "tcp",
            "-screen",
            "0",
            "320x240x24",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("skipped: cannot start Xvfb: {e}");
            return None;
        }
    };
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let display = format!(":{}", line.trim());
    Some(Xvfb { child, display })
}

fn status(state: State) -> TrayStatus {
    TrayStatus {
        state,
        polling_rate_hz: 1000,
        mode: Mode::Adaptive,
        adaptive_signal: None,
        last_error: None,
        trace: None,
        clipboard: None,
        lang: Lang::En,
        update: Default::default(),
        installed: false,
    }
}

fn atom(conn: &RustConnection, name: &str) -> u32 {
    conn.intern_atom(false, name.as_bytes())
        .unwrap()
        .reply()
        .unwrap()
        .atom
}

/// A fake system tray: owns the selection and has a grey panel to embed
/// icons into.
struct Tray {
    conn: RustConnection,
    manager: Window,
    panel: Window,
    opcode: u32,
}

fn tray(display: &str, visual: Option<u32>) -> Tray {
    let (conn, screen_num) = x11rb::connect(Some(display)).unwrap();
    let screen = conn.setup().roots[screen_num].clone();
    let manager = conn.generate_id().unwrap();
    conn.create_window(
        COPY_DEPTH_FROM_PARENT,
        manager,
        screen.root,
        0,
        0,
        1,
        1,
        0,
        WindowClass::INPUT_ONLY,
        COPY_FROM_PARENT,
        &CreateWindowAux::new(),
    )
    .unwrap();
    let panel = conn.generate_id().unwrap();
    conn.create_window(
        COPY_DEPTH_FROM_PARENT,
        panel,
        screen.root,
        0,
        0,
        64,
        48,
        0,
        WindowClass::INPUT_OUTPUT,
        COPY_FROM_PARENT,
        &CreateWindowAux::new().background_pixel(PANEL_BG),
    )
    .unwrap();
    conn.map_window(panel).unwrap();
    if let Some(v) = visual {
        let prop = atom(&conn, "_NET_SYSTEM_TRAY_VISUAL");
        conn.change_property32(PropMode::REPLACE, manager, prop, AtomEnum::VISUALID, &[v])
            .unwrap();
    }
    let selection = atom(&conn, &format!("_NET_SYSTEM_TRAY_S{screen_num}"));
    conn.set_selection_owner(manager, selection, CURRENT_TIME)
        .unwrap();
    let opcode = atom(&conn, "_NET_SYSTEM_TRAY_OPCODE");
    conn.sync().unwrap();
    Tray {
        conn,
        manager,
        panel,
        opcode,
    }
}

impl Tray {
    /// Waits for SYSTEM_TRAY_REQUEST_DOCK and returns the icon window.
    fn dock_request(&self) -> Window {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            match self.conn.poll_for_event().unwrap() {
                Some(Event::ClientMessage(e)) if e.window == self.manager => {
                    let data = e.data.as_data32();
                    assert_eq!(e.type_, self.opcode);
                    assert_eq!(data[1], 0, "SYSTEM_TRAY_REQUEST_DOCK");
                    return data[2];
                }
                Some(_) => {}
                None => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        panic!("no dock request");
    }

    fn embed(&self, icon: Window) {
        self.conn
            .reparent_window(icon, self.panel, ICON_X, ICON_Y)
            .unwrap();
        let size = ConfigureWindowAux::new()
            .width(ICON_SIZE as u32)
            .height(ICON_SIZE as u32);
        self.conn.configure_window(icon, &size).unwrap();
        self.conn.map_window(icon).unwrap();
        self.conn.sync().unwrap();
    }

    /// One pixel of `window` as 0xRRGGBB, or with alpha for depth 32.
    fn pixel(&self, window: Window, x: i16, y: i16) -> u32 {
        let reply = self
            .conn
            .get_image(ImageFormat::Z_PIXMAP, window, x, y, 1, 1, !0)
            .unwrap()
            .reply()
            .unwrap();
        let v = u32::from_le_bytes(reply.data[..4].try_into().unwrap());
        if reply.depth == 32 { v } else { v & 0xffffff }
    }

    /// Polls until the pixel has the wanted value; returns the last value.
    fn wait_pixel(&self, window: Window, x: i16, y: i16, want: u32) -> u32 {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let got = self.pixel(window, x, y);
            if got == want || Instant::now() > deadline {
                return got;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[test]
fn docks_draws_updates_and_reports_clicks() {
    let Some(x) = xvfb() else { return };
    let t = tray(&x.display, None);
    let (tx, rx) = mpsc::channel();
    let handle = xembed::spawn(Some(&x.display), status(State::WaitingForClient), tx).unwrap();

    let icon = t.dock_request();
    assert_eq!(icon, handle.window());
    let info = atom(&t.conn, "_XEMBED_INFO");
    let reply = t
        .conn
        .get_property(false, icon, info, info, 0, 2)
        .unwrap()
        .reply()
        .unwrap();
    assert_eq!(reply.value32().unwrap().collect::<Vec<_>>(), [0, 1]);
    let hints = WmSizeHints::get_normal_hints(&t.conn, icon)
        .unwrap()
        .reply()
        .unwrap()
        .expect("WM_NORMAL_HINTS on the icon window");
    assert_eq!(hints.min_size, Some((32, 32)));
    assert_eq!(hints.base_size, Some((32, 32)));

    t.embed(icon);
    // Pixel (12, 17) of the icon is in the pointer, (26, 26) the state dot
    // at the lower right, (0, 0) clear where the panel shows through.
    let px = |dx: i16, dy: i16, want: u32| t.wait_pixel(t.panel, ICON_X + dx, ICON_Y + dy, want);
    assert_eq!(px(26, 26, GRAY), GRAY);
    assert_eq!(px(12, 17, WHITE), WHITE);
    assert_eq!(px(0, 0, PANEL_BG), PANEL_BG);

    handle.update(status(State::UpstreamUnreachable));
    assert_eq!(px(26, 26, AMBER), AMBER);
    handle.update(status(State::Connected));
    assert_eq!(px(26, 26, LIME), LIME, "light green once connected");
    assert_eq!(px(12, 17, WHITE), WHITE);

    if let Ok(out) = std::env::var("TRAY_XWD_OUT") {
        let ok = Command::new("xwd")
            .args(["-root", "-silent", "-display", &x.display, "-out", &out])
            .status()
            .unwrap();
        assert!(ok.success());
    }

    for (button, action) in [
        (1u8, TrayAction::OpenSettings),
        (3, TrayAction::OpenSettings),
        (2, TrayAction::ToggleTrace),
    ] {
        let ev = ButtonPressEvent {
            response_type: x11rb::protocol::xproto::BUTTON_PRESS_EVENT,
            detail: button,
            sequence: 0,
            time: CURRENT_TIME,
            root: 0,
            event: icon,
            child: 0,
            root_x: 0,
            root_y: 0,
            event_x: 4,
            event_y: 4,
            state: 0u16.into(),
            same_screen: true,
        };
        t.conn
            .send_event(false, icon, EventMask::BUTTON_PRESS, ev)
            .unwrap();
        t.conn.flush().unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)),
            Ok(action),
            "button {button}"
        );
    }

    drop(handle);
    let deadline = Instant::now() + Duration::from_secs(3);
    while t.conn.get_window_attributes(icon).unwrap().reply().is_ok() {
        assert!(Instant::now() < deadline, "icon window not destroyed");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The icon window's `prop` and its type, once its text contains `want`.
fn wait_name(t: &Tray, icon: Window, prop: u32, want: &str) -> (String, u32) {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let reply = t
            .conn
            .get_property(false, icon, prop, AtomEnum::ANY, 0, 1024)
            .unwrap()
            .reply()
            .unwrap();
        let text = String::from_utf8_lossy(&reply.value).into_owned();
        if text.contains(want) || Instant::now() > deadline {
            return (text, reply.type_);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn the_name_follows_the_language() {
    let Some(x) = xvfb() else { return };
    let t = tray(&x.display, None);
    let (tx, _rx) = mpsc::channel();
    let handle = xembed::spawn(Some(&x.display), status(State::Connected), tx).unwrap();
    let icon = t.dock_request();
    t.embed(icon);
    let net_wm_name = atom(&t.conn, "_NET_WM_NAME");
    let utf8 = atom(&t.conn, "UTF8_STRING");
    let wm_name: u32 = AtomEnum::WM_NAME.into();

    let english = "synergy-middle - Connected - 1000 Hz adaptive";
    assert_eq!(
        wait_name(&t, icon, wm_name, english),
        (english.to_string(), AtomEnum::STRING.into())
    );

    handle.update(TrayStatus {
        lang: Lang::Ko,
        ..status(State::Connected)
    });
    let korean = "synergy-middle - 연결됨 - 1000 Hz adaptive";
    assert_eq!(
        wait_name(&t, icon, net_wm_name, korean),
        (korean.to_string(), utf8)
    );
    assert_eq!(
        wait_name(&t, icon, wm_name, korean),
        (korean.to_string(), utf8),
        "WM_NAME of type STRING is Latin-1"
    );

    handle.update(TrayStatus {
        lang: Lang::De,
        ..status(State::WaitingForClient)
    });
    let german = "synergy-middle - Warte auf Client - 1000 Hz adaptive";
    assert_eq!(wait_name(&t, icon, net_wm_name, german).0, german);
}

#[test]
fn uses_the_argb_visual_the_tray_asks_for() {
    let Some(x) = xvfb() else { return };
    let (conn, screen_num) = x11rb::connect(Some(&x.display)).unwrap();
    let screen = &conn.setup().roots[screen_num];
    let Some(argb) = screen
        .allowed_depths
        .iter()
        .find(|d| d.depth == 32)
        .and_then(|d| d.visuals.first())
        .map(|v| v.visual_id)
    else {
        eprintln!("skipped: this Xvfb has no depth 32 visual");
        return;
    };
    let t = tray(&x.display, Some(argb));
    let (tx, _rx) = mpsc::channel();
    let handle = xembed::spawn(Some(&x.display), status(State::ConfigError), tx).unwrap();
    let icon = t.dock_request();
    let geometry = t.conn.get_geometry(icon).unwrap().reply().unwrap();
    assert_eq!(geometry.depth, 32);
    t.embed(icon);
    // Premultiplied ARGB: opaque red dot and white pointer, clear corner.
    assert_eq!(t.wait_pixel(icon, 26, 26, 0xffcf222e), 0xffcf222e);
    assert_eq!(t.pixel(icon, 12, 17), 0xffffffff);
    assert_eq!(t.pixel(icon, 0, 0), 0);
    drop(handle);
}

#[test]
fn fails_without_a_tray() {
    let Some(x) = xvfb() else { return };
    let (tx, _rx) = mpsc::channel();
    let err = xembed::spawn(Some(&x.display), status(State::Connected), tx)
        .err()
        .expect("no tray runs on this display");
    assert_eq!(
        err,
        "no system tray owns _NET_SYSTEM_TRAY_S0 on the X display"
    );
}
