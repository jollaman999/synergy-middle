//! System fonts for Korean, Japanese and Chinese, which egui's built-in
//! fonts cannot draw. Nothing is bundled: the font comes from fontconfig
//! (Linux) or from known file names under the system font directories.
//! Without one the settings window falls back to English.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use eframe::egui;
use eframe::egui::{FontData, FontDefinitions, FontFamily};

use crate::i18n::Lang;

/// A font face: the file and, for a collection (.ttc), which face in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FontFile {
    pub path: PathBuf,
    pub index: u32,
}

impl FontFile {
    fn new(path: impl Into<PathBuf>, index: u32) -> Self {
        FontFile {
            path: path.into(),
            index,
        }
    }
}

/// fontconfig's name for the language.
#[cfg(target_os = "linux")]
fn fc_lang(lang: Lang) -> &'static str {
    match lang {
        Lang::Ko => "ko",
        Lang::Ja => "ja",
        Lang::ZhCn => "zh-cn",
        Lang::ZhTw => "zh-tw",
        _ => "en",
    }
}

/// Reads what `fc-match -f '%{file}\n%{index}\n%{lang}'` printed. None
/// when the best match does not cover `fc_lang`: fontconfig answers with
/// some font even when none has the script.
pub fn parse_fc_match(out: &str, fc_lang: &str) -> Option<FontFile> {
    let mut lines = out.splitn(3, '\n');
    let file = lines.next()?.trim();
    let index = lines.next()?.trim().parse().ok()?;
    let covers = lines
        .next()
        .unwrap_or("")
        .trim()
        .split('|')
        .any(|l| l == fc_lang);
    (!file.is_empty() && covers).then(|| FontFile::new(file, index))
}

/// The sans font fontconfig picks for `lang`, if `fc-match` runs and the
/// font covers the language.
#[cfg(target_os = "linux")]
fn fontconfig(lang: Lang) -> Option<FontFile> {
    let out = std::process::Command::new("fc-match")
        .arg("-f")
        .arg("%{file}\n%{index}\n%{lang}")
        .arg(format!("sans:lang={}", fc_lang(lang)))
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_fc_match(&String::from_utf8_lossy(&out.stdout), fc_lang(lang))
}

#[cfg(not(target_os = "linux"))]
fn fontconfig(_lang: Lang) -> Option<FontFile> {
    None
}

/// Font files known to cover `lang`, best first, as distributions and
/// Windows install them.
#[cfg(not(any(windows, target_os = "macos")))]
pub fn known_fonts(lang: Lang) -> Vec<FontFile> {
    // Noto Sans CJK collections hold JP, KR, SC, TC and HK in this order.
    let noto = |index: u32| {
        [
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/google-noto-cjk/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/opentype/noto-cjk/NotoSansCJK-Regular.ttc",
        ]
        .map(|p| FontFile::new(p, index))
    };
    let fallback = [
        "/usr/share/fonts/truetype/droid/DroidSansFallbackFull.ttf",
        "/usr/share/fonts/droid/DroidSansFallbackFull.ttf",
        "/usr/share/fonts/google-droid-sans-fonts/DroidSansFallbackFull.ttf",
    ]
    .map(|p| FontFile::new(p, 0));
    let wqy = [
        "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
        "/usr/share/fonts/wenquanyi/wqy-microhei/wqy-microhei.ttc",
        "/usr/share/fonts/wqy-microhei/wqy-microhei.ttc",
        "/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc",
        "/usr/share/fonts/wenquanyi/wqy-zenhei/wqy-zenhei.ttc",
        "/usr/share/fonts/wqy-zenhei/wqy-zenhei.ttc",
    ]
    .map(|p| FontFile::new(p, 0));
    let own: Vec<FontFile> = match lang {
        Lang::Ko => [
            "/usr/share/fonts/truetype/nanum/NanumGothic.ttf",
            "/usr/share/fonts/nanum/NanumGothic.ttf",
            "/usr/share/fonts/naver-nanum/NanumGothic.ttf",
            "/usr/share/fonts/TTF/NanumGothic.ttf",
        ]
        .map(|p| FontFile::new(p, 0))
        .to_vec(),
        Lang::Ja => [
            "/usr/share/fonts/opentype/ipafont-gothic/ipag.ttf",
            "/usr/share/fonts/ipa-gothic/ipag.ttf",
            "/usr/share/fonts/truetype/fonts-japanese-gothic.ttf",
            "/usr/share/fonts/vlgothic/VL-Gothic-Regular.ttf",
            "/usr/share/fonts/truetype/vlgothic/VL-Gothic-Regular.ttf",
        ]
        .map(|p| FontFile::new(p, 0))
        .to_vec(),
        Lang::ZhCn => wqy.to_vec(),
        Lang::ZhTw => [
            FontFile::new("/usr/share/fonts/truetype/arphic/uming.ttc", 0),
            FontFile::new("/usr/share/fonts/TTF/uming.ttc", 0),
        ]
        .into_iter()
        .chain(wqy)
        .collect(),
        _ => return Vec::new(),
    };
    let index = match lang {
        Lang::Ja => 0,
        Lang::Ko => 1,
        Lang::ZhCn => 2,
        _ => 3,
    };
    noto(index).into_iter().chain(own).chain(fallback).collect()
}

/// Font files known to cover `lang`, best first, as distributions and
/// Windows install them.
#[cfg(windows)]
pub fn known_fonts(lang: Lang) -> Vec<FontFile> {
    let dir = std::env::var_os("WINDIR")
        .or_else(|| std::env::var_os("SystemRoot"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("C:\\Windows"))
        .join("Fonts");
    let names: &[&str] = match lang {
        Lang::Ko => &["malgun.ttf", "gulim.ttc"],
        Lang::Ja => &["YuGothM.ttc", "meiryo.ttc", "msgothic.ttc"],
        Lang::ZhCn => &["msyh.ttc", "simsun.ttc"],
        Lang::ZhTw => &["msjh.ttc", "mingliu.ttc"],
        _ => &[],
    };
    names
        .iter()
        .map(|n| FontFile::new(dir.join(n), 0))
        .collect()
}

/// Font files known to cover `lang`, best first, as macOS installs them.
/// Arial Unicode, which covers all four, comes last.
#[cfg(target_os = "macos")]
pub fn known_fonts(lang: Lang) -> Vec<FontFile> {
    const FONTS: &str = "/System/Library/Fonts";
    let own: &[&str] = match lang {
        Lang::Ko => &["AppleSDGothicNeo.ttc"],
        Lang::Ja => &["ヒラギノ角ゴシック W3.ttc", "Hiragino Sans GB.ttc"],
        Lang::ZhCn => &["Hiragino Sans GB.ttc", "STHeiti Light.ttc"],
        Lang::ZhTw => &["STHeiti Light.ttc", "Hiragino Sans GB.ttc"],
        _ => return Vec::new(),
    };
    own.iter()
        .map(|n| FontFile::new(Path::new(FONTS).join(n), 0))
        .chain([
            FontFile::new(
                Path::new(FONTS)
                    .join("Supplemental")
                    .join("Arial Unicode.ttf"),
                0,
            ),
            FontFile::new("/Library/Fonts/Arial Unicode.ttf", 0),
        ])
        .collect()
}

/// A font on this system that draws `lang`, or None. Languages egui's own
/// fonts draw need none.
pub fn find(lang: Lang) -> Option<FontFile> {
    if !lang.needs_cjk_font() {
        return None;
    }
    fontconfig(lang).or_else(|| known_fonts(lang).into_iter().find(|f| f.path.is_file()))
}

/// What `install_fonts` set up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    /// The language the window can be shown in: the one asked for, or
    /// English when no font for it was found.
    pub shown: Lang,
    /// Languages whose own names (`Lang::native_name`) can be drawn.
    pub drawable: Vec<Lang>,
}

/// egui's default fonts with system fonts for `lang` and the other CJK
/// languages added as fallbacks, `lang`'s first so shared Han characters
/// take its shapes. Each file is read once.
pub fn definitions(
    lang: Lang,
    find: impl Fn(Lang) -> Option<FontFile>,
    read: impl Fn(&Path) -> io::Result<Vec<u8>>,
) -> (FontDefinitions, Installed) {
    let mut defs = FontDefinitions::default();
    let mut installed = Installed {
        shown: lang,
        drawable: Lang::ALL
            .into_iter()
            .filter(|l| !l.needs_cjk_font())
            .collect(),
    };
    let mut loaded: Vec<PathBuf> = Vec::new();
    let order = std::iter::once(lang)
        .chain(Lang::ALL.into_iter().filter(|&l| l != lang))
        .filter(|l| l.needs_cjk_font());
    for l in order {
        let font = find(l);
        let added = match &font {
            Some(f) if loaded.contains(&f.path) => true,
            Some(f) => match read(&f.path) {
                Ok(bytes) => {
                    let name = format!("system-{}", l.code());
                    let data = FontData::from_blob(Arc::new(bytes), f.index);
                    defs.font_data.insert(name.clone(), Arc::new(data));
                    for family in [FontFamily::Proportional, FontFamily::Monospace] {
                        defs.families.entry(family).or_default().push(name.clone());
                    }
                    loaded.push(f.path.clone());
                    true
                }
                Err(e) => {
                    if l == lang {
                        eprintln!(
                            "fonts: cannot read {} for {}: {e}",
                            f.path.display(),
                            l.code()
                        );
                    }
                    false
                }
            },
            None => false,
        };
        if added {
            installed.drawable.push(l);
        } else if l == lang {
            if font.is_none() {
                eprintln!(
                    "fonts: no font for {} found on this system, showing English",
                    l.code()
                );
            }
            installed.shown = Lang::En;
        }
    }
    installed.drawable.sort();
    (defs, installed)
}

/// Gives `ctx` the fonts `lang` needs. Show the window in the returned
/// `shown` language (pass it to `i18n::set`).
pub fn install_fonts(ctx: &egui::Context, lang: Lang) -> Installed {
    let (defs, installed) = definitions(lang, find, |p| std::fs::read(p));
    ctx.set_fonts(defs);
    installed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fc_match_output_must_cover_the_language() {
        let out = "/usr/share/fonts/x/NotoSansCJK-Regular.ttc\n2\naa|ja|ko|zh-cn|zh-tw";
        assert_eq!(
            parse_fc_match(out, "zh-cn"),
            Some(FontFile::new(
                "/usr/share/fonts/x/NotoSansCJK-Regular.ttc",
                2
            ))
        );
        let dejavu = "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf\n0\naa|af|de|en|fr";
        assert_eq!(parse_fc_match(dejavu, "ko"), None);
        assert_eq!(parse_fc_match("", "ko"), None);
        assert_eq!(parse_fc_match("/a.ttf\nx\nko", "ko"), None);
        assert_eq!(parse_fc_match("\n0\nko", "ko"), None);
    }

    #[test]
    fn a_missing_font_falls_back_to_english() {
        let (defs, got) = definitions(Lang::Ko, |_| None, |_| unreachable!());
        assert_eq!(got.shown, Lang::En);
        assert_eq!(
            got.drawable,
            [Lang::En, Lang::De, Lang::Fr, Lang::Es],
            "only languages egui draws itself"
        );
        assert_eq!(
            defs.font_data.len(),
            FontDefinitions::default().font_data.len()
        );

        let unreadable = |_: &Path| Err(io::Error::from(io::ErrorKind::NotFound));
        let (_, got) = definitions(
            Lang::Ja,
            |_| Some(FontFile::new("/nowhere/x.ttc", 0)),
            unreadable,
        );
        assert_eq!(got.shown, Lang::En);
    }

    #[test]
    fn one_file_is_read_once_and_the_chosen_language_comes_first() {
        let reads = std::cell::Cell::new(0);
        let (defs, got) = definitions(
            Lang::ZhTw,
            |l| {
                Some(FontFile::new(
                    "/fonts/cjk.ttc",
                    if l == Lang::ZhTw { 3 } else { 0 },
                ))
            },
            |_| {
                reads.set(reads.get() + 1);
                Ok(vec![0u8; 4])
            },
        );
        assert_eq!(reads.get(), 1);
        assert_eq!(got.shown, Lang::ZhTw);
        assert_eq!(got.drawable, Lang::ALL);
        let added = &defs.font_data["system-zh-TW"];
        assert_eq!(added.index, 3);
        let fallbacks = &defs.families[&FontFamily::Proportional];
        assert_eq!(fallbacks.last().map(String::as_str), Some("system-zh-TW"));
        assert!(defs.families[&FontFamily::Monospace].contains(&"system-zh-TW".to_string()));
        assert_eq!(
            definitions(Lang::De, |_| None, |_| unreachable!()).1.shown,
            Lang::De
        );
    }

    /// The fonts of this machine: run where a CJK font is installed.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn this_system_has_a_font_for_each_cjk_language() {
        if cfg!(target_os = "linux")
            && std::process::Command::new("fc-match")
                .arg("--version")
                .output()
                .is_err()
            && !known_fonts(Lang::Ko).iter().any(|f| f.path.is_file())
        {
            eprintln!("skipped: no fontconfig and no known CJK font");
            return;
        }
        for (lang, sample) in [
            (Lang::Ko, "연결됨"),
            (Lang::Ja, "接続済み"),
            (Lang::ZhCn, "已连接"),
            (Lang::ZhTw, "已連線"),
        ] {
            let font = find(lang).unwrap_or_else(|| panic!("no font for {lang:?}"));
            assert!(font.path.is_file(), "{font:?}");
            eprintln!("{}: {} #{}", lang.code(), font.path.display(), font.index);

            let ctx = egui::Context::default();
            let got = install_fonts(&ctx, lang);
            assert_eq!(got.shown, lang);
            ctx.run_ui(egui::RawInput::default(), |_| {})
                .textures_delta
                .clear();
            let id = egui::FontId::proportional(14.0);
            assert!(
                ctx.fonts_mut(|f| f.has_glyphs(&id, sample)),
                "{lang:?} cannot draw {sample}"
            );
        }
    }

    #[test]
    fn egui_alone_cannot_draw_hangul() {
        let ctx = egui::Context::default();
        ctx.run_ui(egui::RawInput::default(), |_| {})
            .textures_delta
            .clear();
        let id = egui::FontId::proportional(14.0);
        assert!(!ctx.fonts_mut(|f| f.has_glyphs(&id, "연결됨")));
        assert!(ctx.fonts_mut(|f| f.has_glyphs(&id, "Zwischenablage: wird geöffnet")));
    }
}
