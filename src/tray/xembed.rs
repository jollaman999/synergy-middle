//! The freedesktop System Tray (XEmbed) for X11 panels without a
//! StatusNotifierItem host. There is no menu here: a left or right click
//! asks for the settings window, a middle click starts or stops the trace.

use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use x11rb::connection::Connection;
use x11rb::properties::WmSizeHints;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    AtomEnum, BackPixmap, ChangeWindowAttributesAux, ClientMessageEvent, ColormapAlloc,
    ConnectionExt as _, CreateGCAux, CreateWindowAux, EventMask, Gcontext, ImageFormat, ImageOrder,
    PropMode, Screen, Visualid, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::{COPY_DEPTH_FROM_PARENT, CURRENT_TIME, NONE};

use super::{APP_NAME, TrayAction, TrayStatus, icon};

const SYSTEM_TRAY_REQUEST_DOCK: u32 = 0;
const XEMBED_VERSION: u32 = 0;
const XEMBED_MAPPED: u32 = 1;
const INITIAL_SIZE: u16 = 32;
const BUTTON_LEFT: u8 = 1;
const BUTTON_MIDDLE: u8 = 2;
const BUTTON_RIGHT: u8 = 3;

struct Atoms {
    selection: u32,
    opcode: u32,
    manager: u32,
    visual: u32,
    xembed_info: u32,
    net_wm_name: u32,
    utf8_string: u32,
    wake: u32,
}

impl Atoms {
    fn get(conn: &RustConnection, screen: usize) -> Result<Self, String> {
        let atom = |name: &str| -> Result<u32, String> {
            conn.intern_atom(false, name.as_bytes())
                .map_err(|e| e.to_string())?
                .reply()
                .map(|r| r.atom)
                .map_err(|e| format!("intern {name}: {e}"))
        };
        Ok(Atoms {
            selection: atom(&format!("_NET_SYSTEM_TRAY_S{screen}"))?,
            opcode: atom("_NET_SYSTEM_TRAY_OPCODE")?,
            manager: atom("MANAGER")?,
            visual: atom("_NET_SYSTEM_TRAY_VISUAL")?,
            xembed_info: atom("_XEMBED_INFO")?,
            net_wm_name: atom("_NET_WM_NAME")?,
            utf8_string: atom("UTF8_STRING")?,
            wake: atom("_SYNERGY_MIDDLE_TRAY_WAKE")?,
        })
    }
}

/// How to turn RGBA into the pixels of the icon window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PixelFormat {
    pub depth: u8,
    pub red_mask: u32,
    pub green_mask: u32,
    pub blue_mask: u32,
    /// Depth 32 with an alpha channel: pixels are premultiplied ARGB and the
    /// tray composites them. Otherwise half-transparent pixels are dropped
    /// and the panel background shows through.
    pub alpha: bool,
    pub lsb_first: bool,
}

fn channel(value: u8, mask: u32) -> u32 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let bits = (mask >> shift).count_ones().min(8);
    ((value as u32) >> (8 - bits)) << shift
}

impl PixelFormat {
    pub fn alpha_mask(&self) -> u32 {
        !(self.red_mask | self.green_mask | self.blue_mask)
    }

    pub fn encode(&self, [r, g, b, a]: [u8; 4]) -> u32 {
        let (r, g, b) = if self.alpha {
            let pm = |c: u8| ((c as u32 * a as u32 + 127) / 255) as u8;
            (pm(r), pm(g), pm(b))
        } else {
            (r, g, b)
        };
        let mut px =
            channel(r, self.red_mask) | channel(g, self.green_mask) | channel(b, self.blue_mask);
        if self.alpha {
            px |= channel(a, self.alpha_mask());
        }
        px
    }

    fn bytes(&self, pixels: &[[u8; 4]]) -> Vec<u8> {
        pixels
            .iter()
            .flat_map(|&p| {
                let v = self.encode(p);
                if self.lsb_first {
                    v.to_le_bytes()
                } else {
                    v.to_be_bytes()
                }
            })
            .collect()
    }
}

struct Chosen {
    visual: Visualid,
    format: PixelFormat,
}

/// The tray's preferred visual if it names one, else the screen default.
fn choose_visual(
    conn: &RustConnection,
    screen: &Screen,
    manager: Window,
    atoms: &Atoms,
) -> Result<Chosen, String> {
    let mut wanted = screen.root_visual;
    if let Ok(cookie) = conn.get_property(false, manager, atoms.visual, AtomEnum::VISUALID, 0, 1)
        && let Ok(reply) = cookie.reply()
        && let Some(id) = reply.value32().and_then(|mut v| v.next())
    {
        wanted = id;
    }
    let lsb_first = conn.setup().image_byte_order == ImageOrder::LSB_FIRST;
    for depth in &screen.allowed_depths {
        for v in &depth.visuals {
            if v.visual_id != wanted {
                continue;
            }
            let bpp = conn
                .setup()
                .pixmap_formats
                .iter()
                .find(|f| f.depth == depth.depth)
                .map(|f| f.bits_per_pixel);
            if bpp != Some(32) {
                return Err(format!(
                    "unsupported pixel format: depth {} with {:?} bits per pixel",
                    depth.depth, bpp
                ));
            }
            return Ok(Chosen {
                visual: v.visual_id,
                format: PixelFormat {
                    depth: depth.depth,
                    red_mask: v.red_mask,
                    green_mask: v.green_mask,
                    blue_mask: v.blue_mask,
                    alpha: depth.depth == 32,
                    lsb_first,
                },
            });
        }
    }
    Err(format!("visual {wanted:#x} not found on the screen"))
}

struct Shared {
    status: TrayStatus,
}

pub struct Handle {
    conn: Arc<RustConnection>,
    window: Window,
    wake: u32,
    shared: Arc<Mutex<Shared>>,
}

impl Handle {
    /// The icon window, for tests that act as the tray.
    pub fn window(&self) -> Window {
        self.window
    }

    pub fn update(&self, status: TrayStatus) {
        self.shared.lock().unwrap().status = status;
        let ev = ClientMessageEvent::new(32, self.window, self.wake, [0u32; 5]);
        let _ = self
            .conn
            .send_event(false, self.window, EventMask::NO_EVENT, ev);
        let _ = self.conn.flush();
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        let _ = self.conn.destroy_window(self.window);
        let _ = self.conn.flush();
    }
}

fn dock(conn: &RustConnection, atoms: &Atoms, manager: Window, window: Window) {
    let ev = ClientMessageEvent::new(
        32,
        manager,
        atoms.opcode,
        [CURRENT_TIME, SYSTEM_TRAY_REQUEST_DOCK, window, 0, 0],
    );
    let _ = conn.send_event(false, manager, EventMask::NO_EVENT, ev);
    let _ = conn.flush();
}

fn watch_manager(conn: &RustConnection, manager: Window) {
    let aux = ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY);
    let _ = conn.change_window_attributes(manager, &aux);
}

/// Sets the name trays show as the tooltip. WM_NAME of type STRING is
/// Latin-1, so a name in another script goes there as UTF8_STRING.
fn set_name(conn: &RustConnection, atoms: &Atoms, window: Window, name: &str) {
    let kind = if name.is_ascii() {
        AtomEnum::STRING.into()
    } else {
        atoms.utf8_string
    };
    let _ = conn.change_property8(
        PropMode::REPLACE,
        window,
        AtomEnum::WM_NAME,
        kind,
        name.as_bytes(),
    );
    let _ = conn.change_property8(
        PropMode::REPLACE,
        window,
        atoms.net_wm_name,
        atoms.utf8_string,
        name.as_bytes(),
    );
}

fn draw(
    conn: &RustConnection,
    window: Window,
    gc: Gcontext,
    format: &PixelFormat,
    (w, h): (u16, u16),
    status: &TrayStatus,
) {
    let size = w.min(h).max(1);
    let image = icon::cached(size as u32, icon::dot(status.state));
    let (x0, y0) = (((w - size) / 2) as i16, ((h - size) / 2) as i16);
    let _ = conn.clear_area(false, window, 0, 0, 0, 0);
    for y in 0..size {
        let row = &image.rgba[(y as usize * size as usize)..((y as usize + 1) * size as usize)];
        if format.alpha {
            let data = format.bytes(row);
            let _ = conn.put_image(
                ImageFormat::Z_PIXMAP,
                window,
                gc,
                size,
                1,
                x0,
                y0 + y as i16,
                0,
                format.depth,
                &data,
            );
            continue;
        }
        let mut x = 0;
        while x < row.len() {
            if row[x][3] < 128 {
                x += 1;
                continue;
            }
            let start = x;
            while x < row.len() && row[x][3] >= 128 {
                x += 1;
            }
            let data = format.bytes(&row[start..x]);
            let _ = conn.put_image(
                ImageFormat::Z_PIXMAP,
                window,
                gc,
                (x - start) as u16,
                1,
                x0 + start as i16,
                y0 + y as i16,
                0,
                format.depth,
                &data,
            );
        }
    }
    let _ = conn.flush();
}

struct Loop {
    conn: Arc<RustConnection>,
    atoms: Atoms,
    root: Window,
    window: Window,
    gc: Gcontext,
    format: PixelFormat,
    size: (u16, u16),
    manager: Window,
    parent: Window,
    shared: Arc<Mutex<Shared>>,
    actions: Sender<TrayAction>,
}

impl Loop {
    fn redraw(&self) {
        let status = self.shared.lock().unwrap().status.clone();
        set_name(&self.conn, &self.atoms, self.window, &status.tooltip());
        draw(
            &self.conn,
            self.window,
            self.gc,
            &self.format,
            self.size,
            &status,
        );
    }

    /// Returns false when the icon window is gone.
    fn handle(&mut self, event: Event) -> bool {
        match event {
            Event::Expose(e) if e.window == self.window && e.count == 0 => self.redraw(),
            Event::ConfigureNotify(e) if e.window == self.window => {
                if (e.width, e.height) != self.size {
                    self.size = (e.width, e.height);
                    self.redraw();
                }
            }
            Event::ButtonPress(e)
                if e.event == self.window
                    && (e.detail == BUTTON_LEFT || e.detail == BUTTON_RIGHT) =>
            {
                let _ = self.actions.send(TrayAction::OpenSettings);
            }
            Event::ButtonPress(e) if e.event == self.window && e.detail == BUTTON_MIDDLE => {
                let _ = self.actions.send(TrayAction::ToggleTrace);
            }
            Event::ClientMessage(e) if e.window == self.window && e.type_ == self.atoms.wake => {
                self.redraw()
            }
            Event::ClientMessage(e) if e.window == self.root && e.type_ == self.atoms.manager => {
                let data = e.data.as_data32();
                if data[1] == self.atoms.selection {
                    self.manager = data[2];
                    watch_manager(&self.conn, self.manager);
                    dock(&self.conn, &self.atoms, self.manager, self.window);
                }
            }
            Event::DestroyNotify(e) if e.window == self.window => return false,
            Event::DestroyNotify(e) if e.window == self.manager => {
                // A new tray announces itself with MANAGER on the root window.
                self.manager = NONE;
            }
            Event::ReparentNotify(e) if e.window == self.window => {
                self.parent = e.parent;
                if self.parent == self.root {
                    // The tray went away and the server handed the icon back
                    // to the root window; keep it off the desktop.
                    let _ = self.conn.unmap_window(self.window);
                    let _ = self.conn.flush();
                }
            }
            Event::MapNotify(e) if e.window == self.window && self.parent == self.root => {
                let _ = self.conn.unmap_window(self.window);
                let _ = self.conn.flush();
            }
            _ => {}
        }
        true
    }

    fn run(mut self) {
        loop {
            match self.conn.wait_for_event() {
                Ok(event) => {
                    if !self.handle(event) {
                        return;
                    }
                }
                Err(e) => {
                    eprintln!("tray: X connection lost: {e}");
                    return;
                }
            }
        }
    }
}

/// Asks the owner of `_NET_SYSTEM_TRAY_S<screen>` on `display` to embed an
/// icon window. Fails when the display cannot be opened or no tray runs.
pub fn spawn(
    display: Option<&str>,
    status: TrayStatus,
    actions: Sender<TrayAction>,
) -> Result<Handle, String> {
    let (conn, screen_num) =
        x11rb::connect(display).map_err(|e| format!("cannot open X display: {e}"))?;
    let conn = Arc::new(conn);
    let screen = conn.setup().roots[screen_num].clone();
    let atoms = Atoms::get(&conn, screen_num)?;
    let err = |e: &dyn std::fmt::Display| e.to_string();

    // Watch the root first so a tray that starts later is not missed.
    let aux = ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY);
    conn.change_window_attributes(screen.root, &aux)
        .map_err(|e| err(&e))?;
    let manager = conn
        .get_selection_owner(atoms.selection)
        .map_err(|e| err(&e))?
        .reply()
        .map_err(|e| err(&e))?
        .owner;
    if manager == NONE {
        return Err(format!(
            "no system tray owns _NET_SYSTEM_TRAY_S{screen_num} on the X display"
        ));
    }
    watch_manager(&conn, manager);

    let chosen = choose_visual(&conn, &screen, manager, &atoms)?;
    let window = conn.generate_id().map_err(|e| err(&e))?;
    let mask = EventMask::EXPOSURE | EventMask::STRUCTURE_NOTIFY | EventMask::BUTTON_PRESS;
    let (depth, aux) = if chosen.format.alpha {
        let colormap = conn.generate_id().map_err(|e| err(&e))?;
        conn.create_colormap(ColormapAlloc::NONE, colormap, screen.root, chosen.visual)
            .map_err(|e| err(&e))?;
        (
            chosen.format.depth,
            CreateWindowAux::new()
                .background_pixel(0)
                .border_pixel(0)
                .colormap(colormap)
                .event_mask(mask),
        )
    } else {
        (
            COPY_DEPTH_FROM_PARENT,
            CreateWindowAux::new()
                .background_pixmap(BackPixmap::PARENT_RELATIVE)
                .event_mask(mask),
        )
    };
    conn.create_window(
        depth,
        window,
        screen.root,
        0,
        0,
        INITIAL_SIZE,
        INITIAL_SIZE,
        0,
        WindowClass::INPUT_OUTPUT,
        chosen.visual,
        &aux,
    )
    .map_err(|e| err(&e))?;
    let mut hints = WmSizeHints::new();
    hints.min_size = Some((INITIAL_SIZE.into(), INITIAL_SIZE.into()));
    hints.base_size = Some((INITIAL_SIZE.into(), INITIAL_SIZE.into()));
    hints
        .set_normal_hints(&*conn, window)
        .map_err(|e| err(&e))?;
    conn.change_property32(
        PropMode::REPLACE,
        window,
        atoms.xembed_info,
        atoms.xembed_info,
        &[XEMBED_VERSION, XEMBED_MAPPED],
    )
    .map_err(|e| err(&e))?;
    let class = format!("{APP_NAME}\0{APP_NAME}\0");
    conn.change_property8(
        PropMode::REPLACE,
        window,
        AtomEnum::WM_CLASS,
        AtomEnum::STRING,
        class.as_bytes(),
    )
    .map_err(|e| err(&e))?;
    set_name(&conn, &atoms, window, &status.tooltip());
    let gc = conn.generate_id().map_err(|e| err(&e))?;
    conn.create_gc(gc, window, &CreateGCAux::new())
        .map_err(|e| err(&e))?;
    dock(&conn, &atoms, manager, window);
    conn.sync()
        .map_err(|e| format!("X request failed: {e:?}"))?;

    let shared = Arc::new(Mutex::new(Shared { status }));
    let wake = atoms.wake;
    let event_loop = Loop {
        conn: conn.clone(),
        atoms,
        root: screen.root,
        window,
        gc,
        format: chosen.format,
        size: (INITIAL_SIZE, INITIAL_SIZE),
        manager,
        parent: screen.root,
        shared: shared.clone(),
        actions,
    };
    std::thread::Builder::new()
        .name("tray-xembed".into())
        .spawn(move || event_loop.run())
        .map_err(|e| err(&e))?;
    Ok(Handle {
        conn,
        window,
        wake,
        shared,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const RGB24: PixelFormat = PixelFormat {
        depth: 24,
        red_mask: 0xff0000,
        green_mask: 0x00ff00,
        blue_mask: 0x0000ff,
        alpha: false,
        lsb_first: true,
    };

    #[test]
    fn encodes_rgb_by_masks() {
        assert_eq!(RGB24.encode([0x12, 0x34, 0x56, 255]), 0x123456);
        assert_eq!(
            RGB24.bytes(&[[0x12, 0x34, 0x56, 255]]),
            [0x56, 0x34, 0x12, 0]
        );
        let msb = PixelFormat {
            lsb_first: false,
            ..RGB24
        };
        assert_eq!(msb.bytes(&[[0x12, 0x34, 0x56, 255]]), [0, 0x12, 0x34, 0x56]);
    }

    #[test]
    fn argb_is_premultiplied() {
        let argb = PixelFormat {
            depth: 32,
            alpha: true,
            ..RGB24
        };
        assert_eq!(argb.alpha_mask(), 0xff000000);
        assert_eq!(argb.encode([0xff, 0x80, 0x00, 0x80]), 0x80804000);
        assert_eq!(argb.encode([0xff, 0xff, 0xff, 0]), 0);
    }

    #[test]
    fn narrow_masks_keep_high_bits() {
        let rgb565 = PixelFormat {
            depth: 16,
            red_mask: 0xf800,
            green_mask: 0x07e0,
            blue_mask: 0x001f,
            alpha: false,
            lsb_first: true,
        };
        assert_eq!(rgb565.encode([0xff, 0xff, 0xff, 255]), 0xffff);
        assert_eq!(rgb565.encode([0x80, 0, 0, 255]), 0x8000);
    }
}
