//! Writes the Windows icon from the drawing in src/tray/icon.rs:
//!
//!     cargo run --example make_icons -- contrib/synergy-middle.ico [PNG_DIR]
//!
//! The .ico goes into the Windows release for the Start menu shortcut;
//! tests/icon_files.rs fails when it no longer matches the drawing. With
//! PNG_DIR, one PNG per size and state dot is written there as well.
//!
//!     cargo run --example make_icons -- --iconset synergy-middle.iconset
//!
//! writes the PNGs macOS's `iconutil -c icns` turns into the app icon.

use std::path::Path;

use synergy_middle::tray::icon;

const PNG_SIZES: [u32; 9] = [16, 22, 24, 32, 48, 64, 128, 256, 512];

/// The files of a macOS .iconset: each size at 1x and 2x.
const ICONSET: [(&str, u32); 10] = [
    ("icon_16x16.png", 16),
    ("icon_16x16@2x.png", 32),
    ("icon_32x32.png", 32),
    ("icon_32x32@2x.png", 64),
    ("icon_128x128.png", 128),
    ("icon_128x128@2x.png", 256),
    ("icon_256x256.png", 256),
    ("icon_256x256@2x.png", 512),
    ("icon_512x512.png", 512),
    ("icon_512x512@2x.png", 1024),
];

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let write = |path: &Path, data: &[u8]| {
        if let Err(e) = std::fs::write(path, data) {
            eprintln!("{}: {e}", path.display());
            std::process::exit(1);
        }
        println!("{}", path.display());
    };
    if let [flag, dir] = args.as_slice()
        && flag == "--iconset"
    {
        if let Err(e) = std::fs::create_dir_all(dir) {
            eprintln!("{dir}: {e}");
            std::process::exit(1);
        }
        for (name, size) in ICONSET {
            write(&Path::new(dir).join(name), &icon::render(size, None).png());
        }
        return;
    }
    let (ico, pngs) = match args.as_slice() {
        [ico] => (ico, None),
        [ico, dir] => (ico, Some(dir)),
        _ => {
            eprintln!("usage: make_icons ICO [PNG_DIR] | make_icons --iconset DIR");
            std::process::exit(2);
        }
    };
    write(Path::new(ico), &icon::ico(&icon::ICO_SIZES));
    let Some(dir) = pngs else { return };
    let dots = [
        ("", None),
        ("-lime", Some(icon::LIME)),
        ("-gray", Some(icon::GRAY)),
        ("-amber", Some(icon::AMBER)),
        ("-red", Some(icon::RED)),
    ];
    for size in PNG_SIZES {
        for (suffix, dot) in dots {
            let path = Path::new(dir).join(format!("{size}{suffix}.png"));
            write(&path, &icon::render(size, dot).png());
        }
    }
}
