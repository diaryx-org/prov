//! A comment that names one of the repository's files by its path names one
//! that exists.
//!
//! rustdoc resolves the code a comment links to (the `doc-links` job runs it);
//! this reads the paths, which rustdoc does not. It is a test and nothing
//! else, so `cargo test --workspace` is what runs it.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

/// The files read for comments, and what starts a comment in each.
const COMMENTED: &[(&str, &str)] = &[
    (".rs", "//"),
    (".toml", "#"),
    (".figl", "#"),
    (".yml", "#"),
    (".sh", "#"),
    (".nix", "#"),
];

/// What is checked as a source file. A page (`.md`) is checked only under
/// `docs/`: any other is a made-up workspace's.
const EXTENSIONS: &[&str] = &["rs", "toml", "figl", "yml", "sh", "nix"];

/// Pages of a made-up workspace that happen to sit under `docs/`.
const MADE_UP: &[&str] = &["docs/index.md", "docs/design.md"];

/// Every path a comment names that is not a file here, as `file:line: path`.
fn dangling(root: &Path) -> Vec<String> {
    let listed = Command::new("git")
        .current_dir(root)
        .args(["ls-files", "--cached", "--others", "--exclude-standard"])
        .output()
        .expect("git runs");
    assert!(listed.status.success(), "git ls-files failed");
    let files: BTreeSet<String> = String::from_utf8_lossy(&listed.stdout)
        .lines()
        .filter(|path| root.join(path).is_file())
        .map(str::to_owned)
        .collect();

    let mut dangling = Vec::new();
    for file in &files {
        let Some((_, marker)) = COMMENTED.iter().find(|(ext, _)| file.ends_with(ext)) else {
            continue;
        };
        let text = std::fs::read_to_string(root.join(file)).unwrap();
        for (number, line) in text.lines().enumerate() {
            for path in paths(line, marker) {
                if !MADE_UP.contains(&path) && !exists(path, file, &files) {
                    dangling.push(format!("{file}:{}: {path}", number + 1));
                }
            }
        }
    }
    dangling
}

/// The paths a comment line names; none for a line of code.
fn paths<'a>(line: &'a str, marker: &str) -> Vec<&'a str> {
    // A figl value nests its lines, comments included, under `>`.
    let line = line.trim_start_matches(['>', ' ', '\t']);
    let Some(comment) = line.strip_prefix(marker) else {
        return Vec::new();
    };
    comment
        .split(|c: char| !(c.is_ascii_alphanumeric() || "_-./:~@<>$*{}".contains(c)))
        .map(|word| word.split("::").next().unwrap_or(word))
        .map(|word| word.trim_end_matches(['.', ':']))
        // `file.rs:12` is a line of the file.
        .map(|word| match word.rsplit_once(':') {
            Some((path, line)) if line.bytes().all(|b| b.is_ascii_digit()) => path,
            _ => word,
        })
        .filter(|word| word.contains('/') && !word.contains([':', '~', '@', '<', '$', '*', '{']))
        .filter(|word| {
            word.rsplit_once('.').is_some_and(|(stem, ext)| {
                !stem.ends_with('/')
                    && (EXTENSIONS.contains(&ext) || (ext == "md" && word.starts_with("docs/")))
            })
        })
        .collect()
}

/// Whether `path`, named in `from`, is a file here: from the repository's root
/// or from any directory `from` is under, which is how a crate's own files are
/// named inside it.
fn exists(path: &str, from: &str, files: &BTreeSet<String>) -> bool {
    files.contains(path)
        || Path::new(from)
            .ancestors()
            .skip(1)
            .filter_map(|dir| dir.join(path).to_str().map(str::to_owned))
            .any(|candidate| files.contains(&candidate))
}

#[test]
fn every_file_a_comment_names_exists() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let dangling = dangling(root);
    assert!(
        dangling.is_empty(),
        "comments name files that do not exist:\n  {}",
        dangling.join("\n  ")
    );
}

#[test]
fn a_path_is_read_out_of_the_prose_around_it() {
    assert_eq!(paths("//! See (`a/b.rs`).", "//"), ["a/b.rs"]);
    assert_eq!(
        paths("/// a/b.rs:12, and c/d.sh::x", "//"),
        ["a/b.rs", "c/d.sh"]
    );
    assert_eq!(paths("> > # `ci/run.sh`: it runs", "#"), ["ci/run.sh"]);
    assert_eq!(paths("// docs/a.md, not notes/a.md", "//"), ["docs/a.md"]);
    assert!(paths("// https://example.com/a.rs and ~/x/y.rs", "//").is_empty());
    assert!(paths("let a = \"b/c.rs\";", "//").is_empty());
}

#[test]
fn a_missing_file_is_missed() {
    let files = BTreeSet::from(["x/src/a.rs".to_owned()]);
    assert!(exists("x/src/a.rs", "Cargo.toml", &files));
    assert!(exists("src/a.rs", "x/Cargo.toml", &files));
    assert!(!exists("src/a.rs", "y/Cargo.toml", &files));
    assert!(!exists("x/src/b.rs", "Cargo.toml", &files));
}
