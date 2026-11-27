//! **`cargo xtask verify`: every check that can run here, and one line for
//! all of them.**
//!
//! What is counted is claims: `cargo check`, the two `cargo test` runs,
//! clippy, and that the player holds no `unsafe` code, which is why miri is
//! not needed: every line of the project's is Rust the compiler checks, and what lies
//! beyond it is the C libraries, which miri cannot see. A stage that cannot run
//! is recorded, never hidden, and never counted green. The first stage that
//! fails stops the run.

use std::process::{Command, ExitCode};

/// The three numbers, said when the run ends however it ends, so a run that
/// dies in the middle still says what it found.
struct Tally {
    held: u32,
    wrong: u32,
    not_run: u32,
}

impl Drop for Tally {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.wrong += 1;
        }
        println!();
        println!("CrateSound, held: {}          wrong: {}          not run: {}", self.held, self.wrong, self.not_run);
    }
}

pub fn run() -> ExitCode {
    let mut tally = Tally { held: 0, wrong: 0, not_run: 0 };
    let cargo = |args: &[&str]| {
        println!("  cargo {}", args.join(" "));
        crate::succeeds(Command::new("cargo").args(args).current_dir(crate::root()))
    };

    println!("== [1/3] Rust build and tests ==");
    for stage in [
        &["check", "--workspace", "--all-targets", "--offline"][..],
        &["test", "--workspace", "--offline"],
        &["test", "--workspace", "--release", "--offline"],
    ] {
        if !cargo(stage) {
            tally.wrong += 1;
            return ExitCode::FAILURE;
        }
        tally.held += 1;
    }

    println!("== [2/3] Lints ==");
    if crate::succeeds(Command::new("cargo").args(["clippy", "--version"]).stdout(std::process::Stdio::null())) {
        // Warnings are errors here: a lint that only prints is a lint that
        // gets scrolled past.
        if !cargo(&["clippy", "--workspace", "--all-targets", "--all-features", "--offline", "--", "-D", "warnings"]) {
            tally.wrong += 1;
            return ExitCode::FAILURE;
        }
        println!("  clean");
        tally.held += 1;
    } else {
        println!("  NOT RUN  cargo clippy is not available on this machine");
        tally.not_run += 1;
    }

    println!("== [3/3] No unsafe code, so no miri ==");
    match unsafe_in(&crate::root().join("src")) {
        Ok(found) if found.is_empty() => {
            println!("  none in src/");
            tally.held += 1;
        }
        Ok(found) => {
            for line in &found {
                println!("  WRONG  {line}");
            }
            println!("  unsafe code is what miri checks, and miri is not run here");
            tally.wrong += 1;
            return ExitCode::FAILURE;
        }
        Err(e) => {
            println!("  NOT RUN  src/ could not be read: {e}");
            tally.not_run += 1;
        }
    }
    ExitCode::SUCCESS
}

/// Every line of code under `dir` that holds the keyword `unsafe`, as
/// `file:line: text`; comments are not code. An error when a file cannot be
/// read, so a check that read nothing never says it found nothing.
fn unsafe_in(dir: &std::path::Path) -> std::io::Result<Vec<String>> {
    let mut found = Vec::new();
    let mut read = 0;
    let mut folders = vec![dir.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder)? {
            let path = entry?.path();
            if path.is_dir() {
                folders.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") {
                read += 1;
                let text = std::fs::read_to_string(&path)?;
                found.extend(unsafe_lines(&text).into_iter().map(|(n, line)| format!("{}:{n}: {}", path.display(), line.trim())));
            }
        }
    }
    if read == 0 {
        return Err(std::io::Error::other("no .rs file in it"));
    }
    Ok(found)
}

/// The lines of `text` whose code, before any `//`, holds `unsafe` as a word.
fn unsafe_lines(text: &str) -> Vec<(usize, &str)> {
    text.lines()
        .enumerate()
        .filter(|(_, line)| {
            let code = line.split("//").next().unwrap_or("");
            code.split(|c: char| !(c.is_alphanumeric() || c == '_')).any(|word| word == "unsafe")
        })
        .map(|(i, line)| (i + 1, line))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `unsafe` as code is found; in a comment, a doc or a longer name it is not.
    #[test]
    fn unsafe_code_is_found_and_words_about_it_are_not() {
        let text = "fn a() {}\n    unsafe { b() }\n//! unsafe impl<T> Send for X {}\n/// an unsafe call\nlet not_unsafe_at_all = 1;\nunsafe impl Send for Y {} // and a comment\n";
        assert_eq!(unsafe_lines(text).into_iter().map(|(n, _)| n).collect::<Vec<_>>(), vec![2, 6]);
    }

    /// The player's own sources hold none, as the stage says.
    #[test]
    fn the_player_holds_no_unsafe_code() {
        assert_eq!(unsafe_in(&crate::root().join("src")).unwrap(), Vec::<String>::new());
    }
}
