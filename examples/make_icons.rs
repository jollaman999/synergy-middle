//! Writes the Windows icon from the drawing in src/tray/icon.rs:
//!
//!     cargo run --example make_icons -- contrib/synergy-middle.ico [PNG_DIR]
//!
//! The .ico goes into the Windows release for the Start menu shortcut;
//! tests/icon_files.rs fails when it no longer matches the drawing. With
//! PNG_DIR, one PNG per size and state dot is written there as well.

use std::path::Path;

use synergy_middle::tray::icon;

const PNG_SIZES: [u32; 9] = [16, 22, 24, 32, 48, 64, 128, 256, 512];

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (ico, pngs) = match args.as_slice() {
        [ico] => (ico, None),
        [ico, dir] => (ico, Some(dir)),
        _ => {
            eprintln!("usage: make_icons ICO [PNG_DIR]");
            std::process::exit(2);
        }
    };
    let write = |path: &Path, data: &[u8]| {
        if let Err(e) = std::fs::write(path, data) {
            eprintln!("{}: {e}", path.display());
            std::process::exit(1);
        }
        println!("{}", path.display());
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
