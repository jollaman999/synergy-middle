//! The icon files in contrib/ hold the drawing in src/tray/icon.rs:
//! the SVG for Linux launchers has the same outline, and the Windows .ico
//! is what `cargo run --example make_icons` writes.

use std::path::Path;

use synergy_middle::tray::icon;

fn contrib(name: &str) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("contrib")
        .join(name)
}

/// The value of attribute `name` in `svg`.
fn attr<'a>(svg: &'a str, name: &str) -> &'a str {
    let key = format!(" {name}=\"");
    let start = svg.find(&key).unwrap_or_else(|| panic!("no {name}")) + key.len();
    let len = svg[start..].find('"').unwrap();
    &svg[start..start + len]
}

fn numbers(s: &str) -> Vec<f32> {
    s.split(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-'))
        .filter(|t| !t.is_empty())
        .map(|t| t.parse().unwrap())
        .collect()
}

#[test]
fn svg_has_the_outline_of_the_code() {
    let svg = std::fs::read_to_string(contrib("synergy-middle.svg")).unwrap();
    assert_eq!(
        numbers(attr(&svg, "viewBox")),
        [0.0, 0.0, icon::VIEW, icon::VIEW]
    );
    let d = attr(&svg, "d");
    assert!(d.starts_with('M') && d.ends_with('Z'), "{d}");
    let points: Vec<(f32, f32)> = numbers(d).chunks(2).map(|p| (p[0], p[1])).collect();
    assert_eq!(points, icon::POINTER);
    assert_eq!(numbers(attr(&svg, "stroke-width")), [icon::EDGE]);
    assert_eq!(attr(&svg, "stroke-linejoin"), "round");
    assert_eq!(attr(&svg, "fill"), "#ffffff");
    assert_eq!(attr(&svg, "stroke"), "#000000");
}

#[test]
fn ico_is_the_drawing_at_every_size() {
    let file = std::fs::read(contrib("synergy-middle.ico")).unwrap();
    let count = u16::from_le_bytes([file[4], file[5]]) as usize;
    assert_eq!(count, icon::ICO_SIZES.len());
    for (i, size) in icon::ICO_SIZES.into_iter().enumerate() {
        let entry = &file[6 + 16 * i..6 + 16 * (i + 1)];
        let len = u32::from_le_bytes(entry[8..12].try_into().unwrap()) as usize;
        let offset = u32::from_le_bytes(entry[12..16].try_into().unwrap()) as usize;
        let png = &file[offset..offset + len];
        let decoded = image::load_from_memory_with_format(png, image::ImageFormat::Png)
            .unwrap()
            .into_rgba8();
        assert_eq!(decoded.dimensions(), (size, size));
        assert!(
            decoded.into_raw() == icon::render(size, None).rgba_bytes(),
            "{size} px differs from the drawing; run \
             cargo run --example make_icons -- contrib/synergy-middle.ico"
        );
    }
}

#[test]
fn the_demo_palette_keeps_the_tray_dot_colours() {
    let post = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/demo-gif/post.py"),
    )
    .unwrap();
    for icon::Rgb(r, g, b) in [icon::LIME, icon::AMBER, icon::GRAY, icon::RED] {
        let hex = format!("\"{r:02x}{g:02x}{b:02x}\"");
        assert!(post.contains(&hex), "post.py's DOT_COLORS lacks {hex}");
    }
}
