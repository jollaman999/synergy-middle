//! The log panel of the settings window: the last lines of the relay's log
//! file, read again from its end every half second, like the log in the
//! Synergy window.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui;

use crate::i18n::{Key, Lang};
use crate::log_file;
use crate::settings_ui;

/// Lines kept and shown.
pub const MAX_LINES: usize = 500;
/// How often the file is read again.
pub const READ_EVERY: Duration = Duration::from_millis(500);
/// Most bytes read at once; more than this and only the end is read.
const MAX_READ: u64 = 256 * 1024;
/// Bytes before the read position kept to notice a file that was replaced.
const MARK_LEN: u64 = 64;
/// Height the panel keeps when the settings above it need the room.
pub const MIN_HEIGHT: f32 = 120.0;

/// The end of a growing text file, read a piece at a time.
pub struct Tail {
    path: PathBuf,
    lines: VecDeque<String>,
    /// Where the next read starts: 0 or just past a newline.
    pos: u64,
    /// The bytes just before `pos`.
    mark: Vec<u8>,
    found: bool,
}

impl Tail {
    pub fn new(path: &Path) -> Self {
        Tail {
            path: path.to_path_buf(),
            lines: VecDeque::new(),
            pos: 0,
            mark: Vec::new(),
            found: false,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// False until the file was seen, and again while it is missing.
    pub fn found(&self) -> bool {
        self.found
    }

    pub fn lines(&self) -> impl Iterator<Item = &str> {
        self.lines.iter().map(String::as_str)
    }

    /// Reads what was added since the last call. A file moved to `.1`
    /// (rotated) is read to its end first, then the new file from its
    /// start; a file cut short is read again from its start. True when
    /// `lines` changed.
    pub fn read(&mut self) -> io::Result<bool> {
        let mut f = match File::open(&self.path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.found = false;
                self.pos = 0;
                self.mark.clear();
                return Ok(false);
            }
            Err(e) => return Err(e),
        };
        self.found = true;
        let len = f.metadata()?.len();
        let mut changed = false;
        if !self.continues(&mut f, len)? {
            if let Ok(mut old) = File::open(log_file::rotated(&self.path)) {
                let old_len = old.metadata()?.len();
                if self.pos > 0 && self.continues(&mut old, old_len)? {
                    changed |= self.read_from(&mut old, old_len)?;
                }
            }
            self.pos = 0;
            self.mark.clear();
        }
        changed |= self.read_from(&mut f, len)?;
        Ok(changed)
    }

    /// True when `f` is the file read so far: at least as long, and with
    /// the same bytes before `pos`.
    fn continues(&self, f: &mut File, len: u64) -> io::Result<bool> {
        if len < self.pos {
            return Ok(false);
        }
        if self.mark.is_empty() {
            return Ok(true);
        }
        let mut seen = vec![0; self.mark.len()];
        f.seek(SeekFrom::Start(self.pos - seen.len() as u64))?;
        f.read_exact(&mut seen)?;
        Ok(seen == self.mark)
    }

    /// Reads the whole lines of `f` from `pos` to `len`, or only those of
    /// its last `MAX_READ` bytes when there is more.
    fn read_from(&mut self, f: &mut File, len: u64) -> io::Result<bool> {
        if len <= self.pos {
            return Ok(false);
        }
        let skip = len - self.pos > MAX_READ;
        let start = if skip { len - MAX_READ } else { self.pos };
        let mut data = Vec::new();
        f.seek(SeekFrom::Start(start))?;
        f.take(len - start).read_to_end(&mut data)?;
        let mut from = 0;
        if skip && let Some(nl) = data.iter().position(|&b| b == b'\n') {
            from = nl + 1;
        }
        let to = match data.iter().rposition(|&b| b == b'\n') {
            Some(nl) if nl >= from => nl + 1,
            _ if data.len() as u64 >= MAX_READ => data.len(),
            _ => from,
        };
        let whole = &data[from.min(to)..to];
        if skip {
            self.lines.clear();
        }
        for line in whole.split(|&b| b == b'\n') {
            self.lines.push_back(
                String::from_utf8_lossy(line)
                    .trim_end_matches('\r')
                    .to_string(),
            );
        }
        if whole.ends_with(b"\n") || whole.is_empty() {
            self.lines.pop_back();
        }
        while self.lines.len() > MAX_LINES {
            self.lines.pop_front();
        }
        let consumed = start + to as u64;
        if consumed > self.pos {
            self.pos = consumed;
            let k = self.pos.min(MARK_LEN);
            self.mark = vec![0; k as usize];
            f.seek(SeekFrom::Start(self.pos - k))?;
            f.read_exact(&mut self.mark)?;
        }
        Ok(skip || !whole.is_empty())
    }
}

/// What the panel keeps between frames.
struct View {
    tail: Option<Tail>,
    text: String,
    error: Option<String>,
    next_read: Instant,
}

impl View {
    fn new(path: Option<PathBuf>) -> Self {
        View {
            tail: path.map(|p| Tail::new(&p)),
            text: String::new(),
            error: None,
            next_read: Instant::now(),
        }
    }

    fn read(&mut self, now: Instant) {
        if now < self.next_read {
            return;
        }
        self.next_read = now + READ_EVERY;
        let Some(tail) = self.tail.as_mut() else {
            return;
        };
        match tail.read() {
            Ok(changed) => {
                self.error = None;
                if changed {
                    self.text = tail.lines().collect::<Vec<_>>().join("\n");
                }
            }
            Err(e) => self.error = Some(format!("cannot read {}: {e}", tail.path().display())),
        }
    }
}

/// `[2026-12-15T21:40:02.123] `, the time stamp `log_file` puts before
/// every line, with `d` for a digit.
const STAMP_PATTERN: &[u8] = b"[dddd-dd-ddTdd:dd:dd.ddd] ";

/// The length of the time stamp `line` starts with, or 0 when it starts
/// with none.
pub fn stamp_len(line: &str) -> usize {
    let b = line.as_bytes();
    let stamped = b.len() >= STAMP_PATTERN.len()
        && STAMP_PATTERN.iter().zip(b).all(|(&p, &c)| {
            if p == b'd' {
                c.is_ascii_digit()
            } else {
                c == p
            }
        });
    if stamped { STAMP_PATTERN.len() } else { 0 }
}

/// `text` laid out in `font`: the time stamp of each line in `weak`, the
/// rest in `normal`.
pub fn log_job(
    text: &str,
    font: egui::FontId,
    normal: egui::Color32,
    weak: egui::Color32,
) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    let format = |color| egui::TextFormat::simple(font.clone(), color);
    for line in text.split_inclusive('\n') {
        let n = stamp_len(line);
        if n > 0 {
            job.append(&line[..n], 0.0, format(weak));
        }
        job.append(&line[n..], 0.0, format(normal));
    }
    job
}

/// Draws the log panel into `ui`, filling it: a title row with a Copy
/// button, and below it, in a frame with the background of a text field,
/// the last `MAX_LINES` lines in a monospace font, each time stamp dimmed. The view follows new lines
/// while it is scrolled to the bottom and stays put while the user reads
/// further up. Its texts are in `lang`; the log itself stays English.
/// `path` is the log file to follow; `None` shows that there is no log.
pub fn show(ui: &mut egui::Ui, lang: Lang, path: Option<&Path>) {
    let id = egui::Id::unique("synergy-middle-log-view");
    let view = ui.data_mut(|d| {
        d.get_temp_mut_or_insert_with(id, || {
            Arc::new(Mutex::new(View::new(path.map(Path::to_path_buf))))
        })
        .clone()
    });
    let mut view = view.lock().unwrap_or_else(|e| e.into_inner());
    view.read(Instant::now());
    ui.ctx().request_repaint_after(READ_EVERY);

    let View {
        tail, text, error, ..
    } = &mut *view;
    ui.add_space(2.0);
    ui.horizontal(|ui| {
        let title = egui::RichText::new(Key::LogTitle.text(lang));
        ui.label(title.size(settings_ui::TITLE_SIZE).strong());
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .add_enabled(!text.is_empty(), egui::Button::new(Key::Copy.text(lang)))
                .on_hover_text(Key::CopyHelp.text(lang))
                .clicked()
            {
                ui.ctx().copy_text(text.clone());
            }
        });
    });
    if let Some(e) = error {
        ui.colored_label(ui.visuals().error_fg_color, e.as_str());
    }
    let missing = match tail {
        None => Some(Key::NoLogFile.text(lang).to_string()),
        Some(t) if !t.found() => Some(Key::NoLogYet.text(lang).to_string()),
        Some(_) => None,
    };
    ui.add_space(4.0);
    let v = ui.visuals();
    let frame = egui::Frame::new()
        .fill(v.text_edit_bg_color())
        .stroke(v.widgets.noninteractive.bg_stroke)
        .corner_radius(v.widgets.noninteractive.corner_radius)
        .inner_margin(egui::Margin::same(6));
    if let Some(m) = missing {
        frame.show(ui, |ui| {
            ui.weak(m);
            ui.allocate_space(ui.available_size());
        });
        return;
    }
    let mut layouter = |ui: &egui::Ui, buf: &dyn egui::TextBuffer, wrap_width: f32| {
        let v = ui.visuals();
        let mut job = log_job(
            buf.as_str(),
            egui::TextStyle::Monospace.resolve(ui.style()),
            v.text_color(),
            v.weak_text_color(),
        );
        job.wrap.max_width = wrap_width;
        ui.fonts_mut(|f| f.layout_job(job))
    };
    frame.show(ui, |ui| {
        egui::ScrollArea::vertical()
            .id_salt("log")
            .auto_shrink(false)
            .stick_to_bottom(true)
            .show(ui, |ui| {
                ui.add(
                    egui::TextEdit::multiline(&mut text.as_str())
                        .font(egui::TextStyle::Monospace)
                        .frame(egui::Frame::NONE)
                        .desired_width(f32::INFINITY)
                        .layouter(&mut layouter),
                );
            });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    struct TempDir(PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn temp_dir(name: &str) -> TempDir {
        let dir = std::env::temp_dir().join(format!(
            "synergy-middle-log-view-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    fn append(path: &Path, text: &str) {
        log_file::open(path)
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
    }

    fn lines(t: &Tail) -> Vec<&str> {
        t.lines().collect()
    }

    #[test]
    fn follows_new_lines_and_waits_for_the_end_of_a_line() {
        let dir = temp_dir("follow");
        let path = dir.0.join("x.log");
        let mut t = Tail::new(&path);
        assert!(!t.read().unwrap());
        assert!(!t.found());

        append(&path, "one\r\ntwo\nthr");
        assert!(t.read().unwrap());
        assert!(t.found());
        assert_eq!(lines(&t), ["one", "two"]);
        assert!(!t.read().unwrap(), "nothing new");

        append(&path, "ee\nfour\n");
        assert!(t.read().unwrap());
        assert_eq!(lines(&t), ["one", "two", "three", "four"]);
    }

    #[test]
    fn keeps_the_last_lines_and_reads_only_the_end_of_a_big_file() {
        let dir = temp_dir("big");
        let path = dir.0.join("x.log");
        let mut text = String::new();
        for i in 0..20_000 {
            text.push_str(&format!("line {i:05} {}\n", "x".repeat(20)));
        }
        assert!(text.len() as u64 > MAX_READ);
        append(&path, &text);
        let mut t = Tail::new(&path);
        assert!(t.read().unwrap());
        let got = lines(&t);
        assert_eq!(got.len(), MAX_LINES);
        assert_eq!(
            got[0],
            format!("line {:05} {}", 20_000 - MAX_LINES, "x".repeat(20))
        );
        assert_eq!(got[MAX_LINES - 1], format!("line 19999 {}", "x".repeat(20)));

        append(&path, "next\n");
        assert!(t.read().unwrap());
        let got = lines(&t);
        assert_eq!(got.len(), MAX_LINES);
        assert_eq!(*got.last().unwrap(), "next");
    }

    #[test]
    fn a_rotated_file_is_read_to_its_end_then_the_new_one() {
        let dir = temp_dir("rotate");
        let path = dir.0.join("x.log");
        append(&path, "a\nb\n");
        let mut t = Tail::new(&path);
        t.read().unwrap();
        append(&path, "c\n");
        std::fs::rename(&path, log_file::rotated(&path)).unwrap();
        append(&path, "d\n");
        assert!(t.read().unwrap());
        assert_eq!(lines(&t), ["a", "b", "c", "d"]);

        append(&path, "e\n");
        t.read().unwrap();
        assert_eq!(lines(&t), ["a", "b", "c", "d", "e"]);
    }

    #[test]
    fn a_file_cut_short_or_replaced_is_read_from_its_start() {
        let dir = temp_dir("cut");
        let path = dir.0.join("x.log");
        append(&path, "first run line\n");
        let mut t = Tail::new(&path);
        t.read().unwrap();

        std::fs::write(&path, "new\n").unwrap();
        assert!(t.read().unwrap());
        assert_eq!(lines(&t), ["first run line", "new"]);

        std::fs::write(&path, "same length but other\n").unwrap();
        assert!(t.read().unwrap());
        assert_eq!(
            lines(&t),
            ["first run line", "new", "same length but other"]
        );

        std::fs::remove_file(&path).unwrap();
        assert!(!t.read().unwrap());
        assert!(!t.found());
        append(&path, "back\n");
        assert!(t.read().unwrap());
        assert_eq!(*lines(&t).last().unwrap(), "back");
    }

    /// Draws the panel for the log at `path` in a window of 600 by 300
    /// and gives the filled rectangles, the texts and the clip of each text.
    fn draw(
        path: Option<&Path>,
    ) -> (
        egui::Visuals,
        Vec<egui::epaint::RectShape>,
        Vec<(String, egui::Rect, egui::Rect)>,
    ) {
        fn walk(
            s: &egui::Shape,
            clip: egui::Rect,
            rects: &mut Vec<egui::epaint::RectShape>,
            texts: &mut Vec<(String, egui::Rect, egui::Rect)>,
        ) {
            match s {
                egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, clip, rects, texts)),
                egui::Shape::Rect(r) => rects.push(r.clone()),
                egui::Shape::Text(t) => texts.push((
                    t.galley.text().to_string(),
                    t.galley.rect.translate(t.pos.to_vec2()),
                    clip,
                )),
                _ => {}
            }
        }
        let ctx = egui::Context::default();
        ctx.set_theme(egui::Theme::Light);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(600.0, 300.0));
        let (mut rects, mut texts) = (Vec::new(), Vec::new());
        for _ in 0..3 {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            };
            let mut full = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| show(ui, Lang::En, path));
            });
            full.textures_delta.clear();
            rects.clear();
            texts.clear();
            for c in &full.shapes {
                walk(&c.shape, c.clip_rect, &mut rects, &mut texts);
            }
        }
        (
            ctx.style_of(egui::Theme::Light).visuals.clone(),
            rects,
            texts,
        )
    }

    #[test]
    fn the_log_sits_in_a_frame_below_its_title() {
        let dir = temp_dir("frame");
        let path = dir.0.join("x.log");
        append(&path, "first line\nsecond line\n");
        for path in [Some(path.as_path()), None] {
            let (v, rects, texts) = draw(path);
            let copy = texts.iter().find(|(t, ..)| t == "Copy").expect("Copy").1;
            let frame = rects
                .iter()
                .find(|r| r.fill == v.text_edit_bg_color() && r.stroke.width >= 1.0)
                .unwrap_or_else(|| panic!("{path:?}: no frame in {rects:?}"))
                .rect;
            assert!(
                frame.top() >= copy.bottom() + 4.0,
                "{path:?}: frame at {frame:?}, Copy at {copy:?}"
            );
            let want = if path.is_some() {
                "first line\nsecond line"
            } else {
                Key::NoLogFile.text(Lang::En)
            };
            let (_, rect, clip) = texts
                .iter()
                .find(|(t, ..)| t == want)
                .unwrap_or_else(|| panic!("{want:?} not in {texts:?}"));
            assert!(frame.contains_rect(*rect), "{rect:?} outside {frame:?}");
            assert!(clip.contains_rect(rect.shrink(0.5)), "{rect:?} cut off");
            assert!(rect.left() >= frame.left() + 6.0, "no margin: {rect:?}");
        }
    }

    const STAMP: &str = "[2026-12-15T21:40:02.123] ";

    #[test]
    fn only_a_whole_time_stamp_counts() {
        assert_eq!(STAMP.len(), 26);
        assert_eq!(stamp_len(&format!("{STAMP}listening")), 26);
        assert_eq!(stamp_len(STAMP), 26);
        assert_eq!(stamp_len(STAMP.trim_end()), 0, "no space after it");
        assert_eq!(stamp_len("[2026-12-15T21:40:02.123]listening"), 0);
        assert_eq!(stamp_len("[2026-12-15T21:40:02.12x] listening"), 0);
        assert_eq!(stamp_len("[2026-12-15 21:40:02.123] listening"), 0);
        assert_eq!(stamp_len("    a line without a stamp"), 0);
        assert_eq!(stamp_len(""), 0);
        assert_eq!(stamp_len("[가나다라마바사아자차카타파하] x"), 0);
    }

    #[test]
    fn time_stamps_are_dimmed_and_the_rest_is_not() {
        let font = egui::FontId::monospace(12.0);
        let (normal, weak) = (egui::Color32::WHITE, egui::Color32::GRAY);
        let text = format!("{STAMP}one\n  two\n{STAMP}three");
        let job = log_job(&text, font.clone(), normal, weak);
        assert_eq!(job.text, text);
        let got: Vec<_> = job
            .sections
            .iter()
            .map(|s| {
                (
                    &job.text[s.byte_range.start.0..s.byte_range.end.0],
                    s.format.color,
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                (STAMP, weak),
                ("one\n  two\n", normal),
                (STAMP, weak),
                ("three", normal),
            ]
        );
        assert!(job.sections.iter().all(|s| s.format.font_id == font));
        assert!(log_job("", font, normal, weak).sections.is_empty());
    }
}
