//! The icon, drawn in code from one outline: a white arrow pointer with a
//! thin black edge, like the desktop's own pointer, so it reads on light and
//! dark panels. A small dot at the lower right tells the state: light
//! green while connected, otherwise why it is not. `contrib/synergy-middle.svg` has the same outline for
//! launchers and menus.

use std::sync::{Arc, Mutex};

use super::State;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgb(pub u8, pub u8, pub u8);

pub const AMBER: Rgb = Rgb(0xd2, 0x99, 0x22);
pub const RED: Rgb = Rgb(0xcf, 0x22, 0x2e);
pub const GRAY: Rgb = Rgb(0x8c, 0x95, 0x9f);
pub const LIME: Rgb = Rgb(0x8f, 0xd1, 0x4f);
pub const WHITE: Rgb = Rgb(0xff, 0xff, 0xff);
pub const BLACK: Rgb = Rgb(0x00, 0x00, 0x00);

/// Side of the square the shapes below are given in: the SVG's viewBox.
pub const VIEW: f32 = 256.0;
/// Pointer outline, tip first, then down the left edge and round the tail.
pub const POINTER: [(f32, f32); 7] = [
    (56.0, 12.0),
    (56.0, 216.0),
    (108.0, 163.0),
    (129.0, 208.0),
    (154.0, 196.0),
    (134.0, 152.0),
    (196.0, 152.0),
];
/// Width of the black edge, centred on the outline.
pub const EDGE: f32 = 10.0;
/// The state dot: centre x, centre y and radius. It has the same edge.
pub const DOT: (f32, f32, f32) = (208.0, 208.0, 40.0);
/// Without the dot (launchers, menus, window icons) the pointer is drawn
/// this much further right. Its left side is straight and its weight sits
/// at x = 102: moved by 26 it sits in the middle instead of leaning left.
/// With the dot the two together are already centred.
pub const PLAIN_SHIFT_X: f32 = 26.0;

/// The edge never gets thinner than this many pixels, so small icons keep it.
const MIN_EDGE_PX: f32 = 1.0;

/// Sizes in the Windows .ico: the small and large icon at 100% to 250%
/// scaling, and the big ones Explorer shows.
pub const ICO_SIZES: [u32; 9] = [16, 20, 24, 32, 40, 48, 64, 128, 256];

/// Square image, straight (not premultiplied) RGBA, rows top to bottom.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    pub size: u32,
    pub rgba: Vec<[u8; 4]>,
}

impl Image {
    pub fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
        self.rgba[(y * self.size + x) as usize]
    }

    /// ARGB32 in network byte order, as StatusNotifierItem wants it.
    pub fn argb_be(&self) -> Vec<u8> {
        self.rgba
            .iter()
            .flat_map(|&[r, g, b, a]| [a, r, g, b])
            .collect()
    }

    pub fn rgba_bytes(&self) -> Vec<u8> {
        self.rgba.iter().flatten().copied().collect()
    }

    pub fn png(&self) -> Vec<u8> {
        use image::ImageEncoder;
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new(&mut png)
            .write_image(
                &self.rgba_bytes(),
                self.size,
                self.size,
                image::ExtendedColorType::Rgba8,
            )
            .expect("encoding an RGBA image in memory");
        png
    }
}

/// The dot for `state`: light green while connected, grey while waiting
/// for the Synergy client, amber when the server cannot be reached, red for
/// an error in the config file.
pub fn dot(state: State) -> Option<Rgb> {
    match state {
        State::Connected => Some(LIME),
        State::WaitingForClient => Some(GRAY),
        State::UpstreamUnreachable => Some(AMBER),
        State::ConfigError => Some(RED),
    }
}

fn inside_pointer(x: f32, y: f32) -> bool {
    let mut inside = false;
    let mut j = POINTER.len() - 1;
    for i in 0..POINTER.len() {
        let (xi, yi) = POINTER[i];
        let (xj, yj) = POINTER[j];
        if (yi > y) != (yj > y) && x < (xj - xi) * (y - yi) / (yj - yi) + xi {
            inside = !inside;
        }
        j = i;
    }
    inside
}

/// Distance from (x, y) to the pointer outline. Measured to the segments,
/// it rounds the outer corners like SVG's round line join.
fn outline_distance(x: f32, y: f32) -> f32 {
    let mut best = f32::MAX;
    let mut j = POINTER.len() - 1;
    for i in 0..POINTER.len() {
        let (ax, ay) = POINTER[j];
        let (bx, by) = POINTER[i];
        let (dx, dy) = (bx - ax, by - ay);
        let t = (((x - ax) * dx + (y - ay) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
        let (ex, ey) = (x - ax - t * dx, y - ay - t * dy);
        best = best.min(ex * ex + ey * ey);
        j = i;
    }
    best.sqrt()
}

/// What covers the point (x, y) of the view: the dot on top of the pointer.
fn paint(x: f32, y: f32, half_edge: f32, dot: Option<Rgb>) -> Option<Rgb> {
    if let Some(color) = dot {
        let (cx, cy, r) = DOT;
        let d = ((x - cx) * (x - cx) + (y - cy) * (y - cy)).sqrt();
        if d <= r + half_edge {
            return Some(if d >= r - half_edge { BLACK } else { color });
        }
    }
    if outline_distance(x, y) <= half_edge {
        Some(BLACK)
    } else if inside_pointer(x, y) {
        Some(WHITE)
    } else {
        None
    }
}

/// Draws the icon at `size` x `size` pixels with antialiased edges, with
/// the state dot in `dot`, if any.
pub fn render(size: u32, dot: Option<Rgb>) -> Image {
    let subsamples: u32 = if size <= 64 { 8 } else { 4 };
    let n = (subsamples * subsamples) as f32;
    let scale = VIEW / size as f32;
    let half_edge = EDGE.max(MIN_EDGE_PX * scale) / 2.0;
    // Moves the drawing by under half a pixel so the outer sides of the
    // straight edges, left and under the wing, fall on pixel boundaries.
    let snap = |at: f32| (at / scale).round() * scale - at;
    let shift = if dot.is_none() { PLAIN_SHIFT_X } else { 0.0 };
    let dx = snap(POINTER[0].0 + shift - half_edge) + shift;
    let dy = snap(POINTER[6].1 + half_edge);
    let mut rgba = Vec::with_capacity((size * size) as usize);
    for py in 0..size {
        for px in 0..size {
            let (mut r, mut g, mut b, mut a) = (0u32, 0u32, 0u32, 0u32);
            for sy in 0..subsamples {
                for sx in 0..subsamples {
                    let x = (px as f32 + (sx as f32 + 0.5) / subsamples as f32) * scale - dx;
                    let y = (py as f32 + (sy as f32 + 0.5) / subsamples as f32) * scale - dy;
                    if let Some(c) = paint(x, y, half_edge, dot) {
                        r += c.0 as u32;
                        g += c.1 as u32;
                        b += c.2 as u32;
                        a += 1;
                    }
                }
            }
            if a == 0 {
                rgba.push([0, 0, 0, 0]);
                continue;
            }
            let avg = |c: u32| ((c + a / 2) / a) as u8;
            rgba.push([avg(r), avg(g), avg(b), (a as f32 * 255.0 / n).round() as u8]);
        }
    }
    Image { size, rgba }
}

/// `render(size, dot)`, drawn once and kept: the tray shows the same few
/// images again on every update.
pub fn cached(size: u32, dot: Option<Rgb>) -> Arc<Image> {
    type Drawn = Vec<((u32, Option<Rgb>), Arc<Image>)>;
    static DRAWN: Mutex<Drawn> = Mutex::new(Vec::new());
    let mut drawn = DRAWN.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, image)) = drawn.iter().find(|(key, _)| *key == (size, dot)) {
        return Arc::clone(image);
    }
    let image = Arc::new(render(size, dot));
    drawn.push(((size, dot), Arc::clone(&image)));
    image
}

/// A Windows .ico with the icon at every size in `sizes`, each stored as
/// PNG, which Windows reads in icons since Vista.
pub fn ico(sizes: &[u32]) -> Vec<u8> {
    let images: Vec<(u32, Vec<u8>)> = sizes
        .iter()
        .map(|&size| (size, render(size, None).png()))
        .collect();
    let mut out = Vec::new();
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&(images.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * images.len();
    for (size, png) in &images {
        let side = if *size >= 256 { 0 } else { *size as u8 };
        out.extend_from_slice(&[side, side, 0, 0]);
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&32u16.to_le_bytes());
        out.extend_from_slice(&(png.len() as u32).to_le_bytes());
        out.extend_from_slice(&(offset as u32).to_le_bytes());
        offset += png.len();
    }
    for (_, png) in &images {
        out.extend_from_slice(png);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pixel at view coordinates (x, y) of an icon of `size`.
    fn at(img: &Image, x: f32, y: f32) -> [u8; 4] {
        let s = img.size as f32 / VIEW;
        img.pixel((x * s) as u32, (y * s) as u32)
    }

    #[test]
    fn pointer_is_white_edged_black_on_clear() {
        for size in [16, 22, 32, 48, 256] {
            let img = render(size, None);
            assert_eq!(img.rgba.len(), (size * size) as usize);
            assert_eq!(img.pixel(0, 0), [0, 0, 0, 0], "{size}");
            assert_eq!(img.pixel(size - 1, 0), [0, 0, 0, 0], "{size}");
            assert_eq!(img.pixel(size - 1, size - 1), [0, 0, 0, 0], "{size}");
        }
        let img = render(256, None);
        // Drawn without the dot, the pointer sits PLAIN_SHIFT_X further right.
        let plain = |x: f32, y: f32| at(&img, x + PLAIN_SHIFT_X, y);
        // Inside the pointer, near its widest part.
        assert_eq!(plain(100.0, 140.0), [255, 255, 255, 255]);
        // On the left edge and on the underside of the wing.
        assert_eq!(plain(56.0, 100.0), [0, 0, 0, 255]);
        assert_eq!(plain(170.0, 152.0), [0, 0, 0, 255]);
        // Left of the moved left edge, right of the slanted edge, and where
        // the dot would be.
        assert_eq!(plain(40.0, 100.0), [0, 0, 0, 0]);
        assert_eq!(plain(150.0, 60.0), [0, 0, 0, 0]);
        assert_eq!(at(&img, 220.0, 210.0), [0, 0, 0, 0]);
    }

    #[test]
    fn small_icons_keep_a_whole_pixel_of_edge() {
        // At 16 px the left edge (x = 56, moved to 82 without the dot) is
        // 5.1 px: one full black column.
        let img = render(16, None);
        assert_eq!(img.pixel(5, 8), [0, 0, 0, 255]);
        assert_eq!(img.pixel(6, 8)[..3], [255, 255, 255]);
        assert_eq!(img.pixel(4, 8), [0, 0, 0, 0]);
        // With the dot the pointer stays where it was.
        let img = render(16, Some(LIME));
        assert_eq!(img.pixel(3, 8), [0, 0, 0, 255]);
        assert_eq!(img.pixel(2, 8), [0, 0, 0, 0]);
    }

    #[test]
    fn tail_is_short_and_slim_but_kept_at_16_px() {
        let img = render(256, None);
        let white = (100..256)
            .filter(|&x| img.pixel(x, 185) == [255, 255, 255, 255])
            .count();
        assert!(
            (14..=24).contains(&white),
            "{white} px of white in the tail"
        );
        let below = |img: &Image, y: u32| (0..img.size).all(|x| img.pixel(x, y)[3] == 0);
        assert!(below(&img, 224), "the tail ends above y 224");
        let img = render(16, None);
        for y in 10..=12 {
            let opaque = (6..16).filter(|&x| img.pixel(x, y)[3] >= 200).count();
            assert!(opaque >= 1, "row {y}: the tail is gone at 16 px");
        }
    }

    #[test]
    fn dot_shows_the_state() {
        assert_eq!(dot(State::Connected), Some(LIME));
        assert_eq!(dot(State::WaitingForClient), Some(GRAY));
        assert_eq!(dot(State::UpstreamUnreachable), Some(AMBER));
        assert_eq!(dot(State::ConfigError), Some(RED));
        let (cx, cy, r) = DOT;
        for color in [LIME, GRAY, AMBER, RED] {
            let img = render(64, Some(color));
            let Rgb(cr, cg, cb) = color;
            assert_eq!(at(&img, cx, cy), [cr, cg, cb, 255]);
            assert_eq!(at(&img, cx + r, cy), [0, 0, 0, 255]);
        }
        let plain = render(64, None);
        assert_eq!(at(&plain, cx, cy), [0, 0, 0, 0]);
        let with_dot = render(64, Some(RED));
        let far = |img: &Image| at(img, 100.0, 140.0);
        assert_eq!(far(&plain), far(&with_dot), "the dot leaves the pointer");
    }

    #[test]
    fn a_cached_icon_is_drawn_once_and_matches_a_fresh_one() {
        for size in [16, 22, 24, 32, 48, 64] {
            for dot in [None, Some(LIME), Some(GRAY), Some(AMBER), Some(RED)] {
                let first = cached(size, dot);
                assert_eq!(*first, render(size, dot), "{size} {dot:?}");
                assert!(
                    Arc::ptr_eq(&first, &cached(size, dot)),
                    "{size} {dot:?} drawn again"
                );
            }
        }
        assert_ne!(*cached(32, Some(LIME)), *cached(32, Some(RED)));
        assert_ne!(cached(32, None).size, cached(16, None).size);
    }

    #[test]
    fn argb_be_moves_alpha_first() {
        let img = Image {
            size: 1,
            rgba: vec![[1, 2, 3, 4]],
        };
        assert_eq!(img.argb_be(), [4, 1, 2, 3]);
        assert_eq!(img.rgba_bytes(), [1, 2, 3, 4]);
    }

    #[test]
    fn edge_pixels_are_partly_transparent() {
        let img = render(32, None);
        // The slanted edge from the tip cuts through pixels.
        let alphas: Vec<u8> = (0..32).map(|x| img.pixel(x, 12)[3]).collect();
        assert!(alphas.iter().any(|&a| a > 0 && a < 255), "{alphas:?}");
    }

    #[test]
    fn ico_holds_every_size_as_png() {
        let sizes = [16, 32, 256];
        let ico = ico(&sizes);
        let u16_at = |i: usize| u16::from_le_bytes([ico[i], ico[i + 1]]);
        let u32_at = |i: usize| u32::from_le_bytes(ico[i..i + 4].try_into().unwrap());
        assert_eq!((u16_at(0), u16_at(2), u16_at(4)), (0, 1, 3));
        let mut end = 6 + 16 * sizes.len();
        for (i, size) in sizes.into_iter().enumerate() {
            let entry = 6 + 16 * i;
            let side = if size == 256 { 0 } else { size as u8 };
            assert_eq!(ico[entry..entry + 4], [side, side, 0, 0]);
            assert_eq!((u16_at(entry + 4), u16_at(entry + 6)), (1, 32));
            let (len, offset) = (u32_at(entry + 8) as usize, u32_at(entry + 12) as usize);
            assert_eq!(offset, end, "entries follow each other");
            end += len;
            let png = &ico[offset..offset + len];
            let decoded = image::load_from_memory_with_format(png, image::ImageFormat::Png)
                .unwrap()
                .into_rgba8();
            assert_eq!(decoded.dimensions(), (size, size));
            assert_eq!(decoded.into_raw(), render(size, None).rgba_bytes());
        }
        assert_eq!(end, ico.len());
    }
}
