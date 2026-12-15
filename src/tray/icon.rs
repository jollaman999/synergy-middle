//! The tray icon, drawn in code: a coloured disc with a white mouse pointer.
//! The colour tells the state at a glance.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgb(pub u8, pub u8, pub u8);

pub const GREEN: Rgb = Rgb(0x2e, 0xa0, 0x43);
pub const AMBER: Rgb = Rgb(0xd2, 0x99, 0x22);
pub const RED: Rgb = Rgb(0xcf, 0x22, 0x2e);
pub const WHITE: Rgb = Rgb(0xff, 0xff, 0xff);

/// Pointer outline in units of the icon size, tip first.
const POINTER: [(f32, f32); 7] = [
    (0.36, 0.20),
    (0.36, 0.74),
    (0.48, 0.63),
    (0.57, 0.82),
    (0.65, 0.78),
    (0.56, 0.60),
    (0.72, 0.60),
];
const DISC_RADIUS: f32 = 0.47;
const SUBSAMPLES: u32 = 4;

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

fn inside_disc(x: f32, y: f32) -> bool {
    let (dx, dy) = (x - 0.5, y - 0.5);
    dx * dx + dy * dy <= DISC_RADIUS * DISC_RADIUS
}

/// Draws the icon at `size` x `size` pixels with antialiased edges.
pub fn render(size: u32, color: Rgb) -> Image {
    let n = SUBSAMPLES * SUBSAMPLES;
    let mut rgba = Vec::with_capacity((size * size) as usize);
    for py in 0..size {
        for px in 0..size {
            let (mut disc, mut pointer) = (0u32, 0u32);
            for sy in 0..SUBSAMPLES {
                for sx in 0..SUBSAMPLES {
                    let x = (px as f32 + (sx as f32 + 0.5) / SUBSAMPLES as f32) / size as f32;
                    let y = (py as f32 + (sy as f32 + 0.5) / SUBSAMPLES as f32) / size as f32;
                    if inside_disc(x, y) {
                        disc += 1;
                        if inside_pointer(x, y) {
                            pointer += 1;
                        }
                    }
                }
            }
            if disc == 0 {
                rgba.push([0, 0, 0, 0]);
                continue;
            }
            let mix =
                |c: u8, w: u8| ((c as u32 * (disc - pointer) + w as u32 * pointer) / disc) as u8;
            rgba.push([
                mix(color.0, WHITE.0),
                mix(color.1, WHITE.1),
                mix(color.2, WHITE.2),
                (disc * 255 / n) as u8,
            ]);
        }
    }
    Image { size, rgba }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corners_are_clear_centre_is_pointer_edge_is_state_colour() {
        let img = render(32, RED);
        assert_eq!(img.rgba.len(), 32 * 32);
        assert_eq!(img.pixel(0, 0), [0, 0, 0, 0]);
        assert_eq!(img.pixel(31, 31), [0, 0, 0, 0]);
        // Left of the pointer, inside the disc.
        assert_eq!(img.pixel(6, 16), [0xcf, 0x22, 0x2e, 255]);
        // On the pointer shaft.
        assert_eq!(img.pixel(13, 14), [255, 255, 255, 255]);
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
        let img = render(32, GREEN);
        // Along the diagonal the disc edge cuts through pixels.
        let alphas: Vec<u8> = (0..32).map(|i| img.pixel(i, i)[3]).collect();
        assert!(alphas.iter().any(|&a| a > 0 && a < 255), "{alphas:?}");
    }
}
