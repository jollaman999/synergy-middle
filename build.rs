//! Puts the git commit the program is built from in `SYNERGY_MIDDLE_COMMIT`
//! for the info window: the `SYNERGY_MIDDLE_COMMIT` environment variable
//! when set (the Dockerfile passes it in, as the build there has no .git),
//! else `git rev-parse --short HEAD`, else "unknown".

use std::path::Path;
use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (!text.is_empty()).then_some(text)
}

fn main() {
    println!("cargo:rerun-if-env-changed=SYNERGY_MIDDLE_COMMIT");
    let given = std::env::var("SYNERGY_MIDDLE_COMMIT")
        .ok()
        .filter(|c| !c.is_empty());
    if let Some(commit) = given {
        println!("cargo:rustc-env=SYNERGY_MIDDLE_COMMIT={commit}");
        return;
    }
    let commit = git(&["rev-parse", "--short", "HEAD"]);
    println!(
        "cargo:rustc-env=SYNERGY_MIDDLE_COMMIT={}",
        commit.as_deref().unwrap_or("unknown")
    );
    println!("cargo:rerun-if-changed=build.rs");
    if commit.is_none() {
        return;
    }
    // A new commit moves HEAD, the branch it points at, or packed-refs.
    let mut watched = vec!["HEAD".to_string(), "packed-refs".to_string()];
    watched.extend(git(&["symbolic-ref", "-q", "HEAD"]));
    for name in watched {
        if let Some(path) = git(&["rev-parse", "--git-path", &name])
            && Path::new(&path).exists()
        {
            println!("cargo:rerun-if-changed={path}");
        }
    }
}
