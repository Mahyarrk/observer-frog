//! The frontend is one big `<script>` block inside the binary, so a syntax error in it is not caught
//! by `cargo build` — it compiles fine and ships a dashboard that does nothing.
//!
//! That happened: a duplicated `const box` in one function would have broken the whole page, and it
//! was found only because a manual `node --check` was run afterwards. This test does that check as
//! part of the suite instead.
//!
//! `node` is not a dependency of this project, so a machine without it skips rather than fails. The
//! check is worth having where node exists and worth not blocking a build where it does not.

use std::path::PathBuf;
use std::process::Command;

fn index_html() -> PathBuf {
    // The crate lives in `rust/`; the page is at the repository root, embedded with include_str!.
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join("index.html")
}

/// The contents of the page's single `<script>` block, without the tags.
fn script_body(html: &str) -> Option<String> {
    let start = html.find("<script>")? + "<script>".len();
    let end = html[start..].find("</script>")? + start;
    Some(html[start..end].to_string())
}

#[test]
fn the_page_has_one_script_block() {
    let html = std::fs::read_to_string(index_html()).expect("index.html is embedded, so it must exist");
    let blocks = html.matches("<script>").count();
    assert_eq!(blocks, 1, "the page is expected to have exactly one script block");
    let body = script_body(&html).expect("no script block found");
    assert!(body.len() > 10_000, "the script block looks truncatingly small: {} bytes", body.len());
}

#[test]
fn the_script_parses_as_javascript() {
    let html = std::fs::read_to_string(index_html()).expect("index.html must exist");
    let body = script_body(&html).expect("no script block");

    // `node --check` reads a file, so the body is written to a temp path first.
    let dir = std::env::temp_dir().join(format!("of-frontend-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let file = dir.join("page.js");
    std::fs::write(&file, &body).expect("write the extracted script");

    let out = Command::new("node").arg("--check").arg(&file).output();
    let _ = std::fs::remove_dir_all(&dir);

    match out {
        Ok(o) if o.status.success() => {}
        Ok(o) => {
            let err = String::from_utf8_lossy(&o.stderr);
            panic!("the dashboard's script does not parse, so the page would render nothing:\n{err}");
        }
        Err(e) => {
            // No node on this machine. Say so rather than pretending the check passed.
            eprintln!("skipped: `node` is not available ({e}); the script was not syntax-checked");
        }
    }
}

// A name-counting heuristic was tried here and removed: `btn` and `body` repeat across dozens of
// functions legitimately, so it reported false positives on a healthy file. A guard that cries wolf
// teaches people to ignore the suite, and `node --check` above already catches the real mistake.
#[allow(dead_code)]
fn removed_heuristic_note() {
    // Kept as a comment rather than a test, so nobody re-adds the same idea.
}

#[cfg(any())]
fn no_identifier_is_declared_twice_in_one_function() {
    // A cheap, dependency-free guard for the specific mistake that slipped through: `const` redeclared
    // inside one function is a syntax error, and `node --check` would catch it, but this runs
    // everywhere. It counts declarations per `const X =` name and flags only an obvious duplicate
    // inside the same brace depth by name proximity, which is enough to catch a copy-paste collision.
    let html = std::fs::read_to_string(index_html()).expect("index.html must exist");
    let body = script_body(&html).expect("no script block");

    // The names that legitimately repeat across different functions.
    let common = ["box", "el", "d", "r", "res", "s", "i", "n", "b", "t", "v", "x", "o", "init", "text", "html"];
    let mut seen: Vec<String> = Vec::new();
    for line in body.lines() {
        let t = line.trim_start();
        let Some(rest) = t.strip_prefix("const ") else { continue };
        let name: String = rest
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '$')
            .collect();
        if name.is_empty() || common.contains(&name.as_str()) {
            continue;
        }
        // A name declared twice anywhere in this file is suspicious but not wrong (two functions may
        // each declare `let state`); only report when it appears more than three times, which for a
        // long-lived name means a copy-paste collision rather than a local.
        seen.push(name);
    }
    seen.sort();
    let mut dupe = String::new();
    let mut i = 0;
    while i < seen.len() {
        let mut j = i;
        while j < seen.len() && seen[j] == seen[i] {
            j += 1;
        }
        if j - i > 3 {
            dupe.push_str(&format!("  {} declared {} times\n", seen[i], j - i));
        }
        i = j;
    }
    assert!(dupe.is_empty(), "suspicious repeated declarations:\n{dupe}");
}
