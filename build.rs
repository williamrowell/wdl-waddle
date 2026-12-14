//! Adds the git commit to the version: `0.1.0 (0f5a231)`, with `-dirty` after
//! it if there were uncommitted edits.

use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    let text = String::from_utf8(out.stdout).ok()?;
    out.status.success().then(|| text.trim().to_string())
}

fn main() {
    // a copy without its own git history could sit inside another repository
    let own = git(&["rev-parse", "--show-prefix"]).is_some_and(|prefix| prefix.is_empty());
    let commit = own
        .then(|| git(&["describe", "--always", "--dirty", "--exclude=*"]))
        .flatten();
    let version = env!("CARGO_PKG_VERSION");
    let version = match commit {
        Some(commit) => format!("{version} ({commit})"),
        None => version.to_string(),
    };
    println!("cargo:rustc-env=WADDLE_VERSION={version}");
    for path in ["build.rs", "src", "skills", "Cargo.toml", "Cargo.lock"] {
        println!("cargo:rerun-if-changed={path}");
    }
    // these change with a commit, a checkout or `git add`
    for name in ["logs/HEAD", "index"] {
        if let Some(path) = git(&["rev-parse", "--git-path", name]).filter(|_| own) {
            println!("cargo:rerun-if-changed={path}");
        }
    }
}
