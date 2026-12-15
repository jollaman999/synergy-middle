//! Tries the portal clipboard on this desktop: opens a session and closes
//! it again.
//!
//! With --write it also reads the clipboard, offers a short test text, then
//! HTML and PNG, and puts the text that was there back. While each offer is
//! held, another program can read the clipboard to see it. This replaces
//! what the user copied: a program that copies the clipboard as soon as it
//! changes (a remote desktop tool, say) keeps the test text, and then the
//! old text is not put back.
//!
//! portal_clip [--token-file FILE] [--dialog-wait SECONDS] [--hold SECONDS] [--write]
//!
//! Without --token-file no restore token is kept and GNOME asks every time.

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    linux::main()
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("portal_clip: Linux only");
}

#[cfg(target_os = "linux")]
mod linux {
    use std::path::PathBuf;
    use std::process::ExitCode;
    use std::time::{Duration, Instant};

    use synergy_middle::portal_clip::{Event, Options, Portal, TEXT};

    const TEST_TEXT: &str = "synergy-middle portal clipboard test";
    const TEST_HTML: &str = "<b>synergy-middle portal clipboard test</b>";
    /// A 2x2 RGB image.
    const TEST_PNG: [u8; 75] = [
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x02, 0x08, 0x02, 0x00, 0x00, 0x00, 0xfd,
        0xd4, 0x9a, 0x73, 0x00, 0x00, 0x00, 0x12, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xf8,
        0xcf, 0xc0, 0xc0, 0x00, 0xc2, 0x0c, 0xff, 0x81, 0x00, 0x00, 0x1f, 0xee, 0x05, 0xfb, 0x0b,
        0xd9, 0x68, 0x8b, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];

    struct Args {
        token_file: Option<PathBuf>,
        dialog_wait: Duration,
        hold: Duration,
        write: bool,
    }

    fn args() -> Result<Args, String> {
        let mut a = Args {
            token_file: None,
            dialog_wait: Duration::from_secs(120),
            hold: Duration::from_secs(8),
            write: false,
        };
        let mut it = std::env::args().skip(1);
        while let Some(k) = it.next() {
            let mut value = || it.next().ok_or(format!("{k} needs a value"));
            let secs = |v: String| {
                v.parse::<u64>()
                    .map(Duration::from_secs)
                    .map_err(|e| format!("{v}: {e}"))
            };
            match k.as_str() {
                "--token-file" => a.token_file = Some(value()?.into()),
                "--dialog-wait" => a.dialog_wait = secs(value()?)?,
                "--hold" => a.hold = secs(value()?)?,
                "--write" => a.write = true,
                _ => return Err(format!("unknown argument {k}")),
            }
        }
        Ok(a)
    }

    /// Prints events until `until` returns true for one, or `wait` passes.
    /// Remembers whether something else took the clipboard.
    fn pump(
        p: &Portal,
        wait: Duration,
        taken: &mut bool,
        mut until: impl FnMut(&Event) -> bool,
    ) -> Option<Event> {
        let end = Instant::now() + wait;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            let e = p.events().recv_timeout(left).ok()?;
            match &e {
                Event::Read { mime, data, .. } => println!(
                    "event read {mime}: {}",
                    match data {
                        Ok(d) => format!("{} bytes", d.len()),
                        Err(e) => format!("error {e}"),
                    }
                ),
                Event::OwnerChanged { mime_types } => {
                    *taken = true;
                    println!("event owner changed: {mime_types:?}")
                }
                e => println!("event {e:?}"),
            }
            if until(&e) {
                return Some(e);
            }
        }
    }

    fn read(p: &Portal, mime: &str, taken: &mut bool) -> Result<Vec<u8>, String> {
        p.read(mime);
        match pump(
            p,
            Duration::from_secs(10),
            taken,
            |e| matches!(e, Event::Read { mime: m, .. } if m == mime),
        ) {
            Some(Event::Read { data, .. }) => data,
            _ => Err("no answer".into()),
        }
    }

    fn hold(p: &Portal, name: &str, wait: Duration, taken: &mut bool) {
        println!("HOLD {name} {}", wait.as_secs());
        pump(p, wait, taken, |_| false);
        println!("END {name}");
    }

    pub fn main() -> ExitCode {
        let a = match args() {
            Ok(a) => a,
            Err(e) => {
                eprintln!("portal_clip: {e}");
                return ExitCode::FAILURE;
            }
        };
        let started = Instant::now();
        let p = match Portal::start(Options {
            token_file: a.token_file.clone(),
            dialog_wait: a.dialog_wait,
            read_limit: 16 << 20,
        }) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("portal_clip: {e}");
                return ExitCode::FAILURE;
            }
        };
        let mut taken = false;
        let ready = pump(
            &p,
            a.dialog_wait + Duration::from_secs(30),
            &mut taken,
            |e| matches!(e, Event::Ready | Event::Lost { .. }),
        );
        println!("after {:.1} s", started.elapsed().as_secs_f64());
        if ready != Some(Event::Ready) {
            println!("RESULT no session");
            p.shutdown();
            return ExitCode::FAILURE;
        }
        if !a.write {
            println!("RESULT opened");
            p.shutdown();
            return ExitCode::SUCCESS;
        }

        let original = match read(&p, TEXT, &mut taken) {
            Ok(d) => d,
            Err(e) => {
                println!("RESULT could not read the clipboard first ({e}); left alone");
                p.shutdown();
                return ExitCode::FAILURE;
            }
        };
        println!("original text: {} bytes", original.len());
        taken = false;

        p.set_selection(vec![
            (TEXT.into(), TEST_TEXT.into()),
            ("text/plain".into(), TEST_TEXT.into()),
        ]);
        match read(&p, TEXT, &mut taken) {
            Ok(d) => println!(
                "same session reads back test text: {}",
                d == TEST_TEXT.as_bytes()
            ),
            Err(e) => println!("same session read: {e}"),
        }
        hold(&p, "text", a.hold, &mut taken);

        if !taken {
            p.set_selection(vec![
                ("text/html".into(), TEST_HTML.into()),
                ("image/png".into(), TEST_PNG.to_vec()),
                (TEXT.into(), TEST_TEXT.into()),
            ]);
            hold(&p, "rich", a.hold, &mut taken);
        }

        if taken {
            println!("RESULT something else took the clipboard meanwhile; not restoring");
        } else {
            p.set_selection(vec![
                (TEXT.into(), original.clone()),
                ("text/plain".into(), original),
            ]);
            hold(&p, "restore", Duration::from_secs(2), &mut taken);
            println!("RESULT restored");
        }
        p.shutdown();
        ExitCode::SUCCESS
    }
}
