//! Where `unsafe` may be written.
//!
//! The library denies `unsafe_code` and lifts it for the `ffi` module alone.
//! The compiler holds the library to that. This file holds the rest: it reads
//! every Rust source file of the repository and fails when the keyword is in
//! a file that is not listed below, or when the lint is named anywhere but in
//! the two places that set it.
//!
//! Comments, strings and character literals are skipped, so a sentence about
//! unsafe code is not a use of it.

use std::fs;
use std::path::{Path, PathBuf};

/// Under these, relative to the package, `unsafe` is expected.
const UNSAFE_UNDER: &[&str] = &["src/ffi/"];

/// And in these files, relative to the repository, each for the reason given.
const UNSAFE_IN: &[(&str, &str)] = &[
    ("forklite/tests/leak.rs", "asks SQLite how much memory it holds"),
    ("forklite/tests/escape.rs", "puts a recorder in the place of every VFS of the platform"),
    ("forklite/tests/two_copies.rs", "registers the VFSes of another copy of the crate"),
    ("bench/src/lib.rs", "a counting global allocator and SQLite's memory statistics"),
];

/// The files that name the `unsafe_code` lint, and how many times.
const LINT_NAMED_IN: &[(&str, usize)] = &[
    ("forklite/src/lib.rs", 1),
    ("forklite/src/ffi/mod.rs", 1),
    ("xtask/src/main.rs", 1),
    ("python/src/lib.rs", 1),
];

/// The identifiers and keywords of `source`, in order, with comments, string
/// literals and character literals left out.
fn words(source: &str) -> Vec<String> {
    let text: Vec<char> = source.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    let at = |i: usize| text.get(i).copied();
    while let Some(c) = at(i) {
        if c == '/' && at(i + 1) == Some('/') {
            while at(i).is_some_and(|c| c != '\n') {
                i += 1;
            }
        } else if c == '/' && at(i + 1) == Some('*') {
            // Block comments nest.
            let mut depth = 1;
            i += 2;
            while depth > 0 && at(i).is_some() {
                if at(i) == Some('/') && at(i + 1) == Some('*') {
                    depth += 1;
                    i += 2;
                } else if at(i) == Some('*') && at(i + 1) == Some('/') {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
        } else if c == '"' {
            i = after_string(&text, i);
        } else if c == '\'' {
            if at(i + 1) == Some('\\') {
                // An escaped character literal: skip to the closing quote.
                i += 2;
                while at(i).is_some_and(|c| c != '\'') {
                    i += 1;
                }
                i += 1;
            } else if at(i + 2) == Some('\'') {
                i += 3;
            } else {
                // A lifetime. Its name is read as a word, which is harmless.
                i += 1;
            }
        } else if c.is_alphabetic() || c == '_' {
            let start = i;
            while at(i).is_some_and(|c| c.is_alphanumeric() || c == '_') {
                i += 1;
            }
            let word: String = text[start..i].iter().collect();
            // `r"..."`, `r#"..."#`, and the same after `b` or `c`.
            if matches!(word.as_str(), "r" | "br" | "cr") {
                let mut hashes = 0;
                while at(i + hashes) == Some('#') {
                    hashes += 1;
                }
                if at(i + hashes) == Some('"') {
                    i = after_raw_string(&text, i + hashes + 1, hashes);
                    continue;
                }
            }
            out.push(word);
        } else {
            i += 1;
        }
    }
    out
}

/// The index after the string literal whose opening quote is at `open`.
fn after_string(text: &[char], open: usize) -> usize {
    let mut i = open + 1;
    while let Some(&c) = text.get(i) {
        match c {
            '\\' => i += 2,
            '"' => return i + 1,
            _ => i += 1,
        }
    }
    i
}

/// The index after a raw string whose contents start at `start` and which
/// closes with a quote and `hashes` hash signs.
fn after_raw_string(text: &[char], start: usize, hashes: usize) -> usize {
    let mut i = start;
    while let Some(&c) = text.get(i) {
        if c == '"' && (1..=hashes).all(|k| text.get(i + k) == Some(&'#')) {
            return i + 1 + hashes;
        }
        i += 1;
    }
    i
}

fn count(source: &str, word: &str) -> usize {
    words(source).iter().filter(|w| *w == word).count()
}

/// Every `.rs` file under `dir`, build output left out.
fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries {
        let path = entry.expect("a directory entry").path();
        if path.is_dir() {
            if path.file_name().is_some_and(|name| name != "target") {
                rust_files(&path, out);
            }
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

/// The sources this test answers for, as `(name, text)`, the name relative
/// to the repository with forward slashes.
///
/// In a checkout that is the three packages of the workspace and the Python
/// extension, which is a crate outside it. In the published crate, which is
/// tested on its own, it is the crate.
fn sources() -> Vec<(String, String)> {
    let package = Path::new(env!("CARGO_MANIFEST_DIR"));
    let repository = package.parent().expect("the package has a parent directory");
    let in_checkout = repository.join("xtask").join("Cargo.toml").is_file();

    let mut files = Vec::new();
    for dir in ["src", "tests", "examples", "benches"] {
        rust_files(&package.join(dir), &mut files);
    }
    if in_checkout {
        rust_files(&repository.join("bench"), &mut files);
        rust_files(&repository.join("xtask"), &mut files);
        rust_files(&repository.join("python").join("src"), &mut files);
    }
    files.sort();

    files
        .into_iter()
        .map(|path| {
            let text = fs::read_to_string(&path).expect("a source file that can be read");
            let relative = if in_checkout {
                path.strip_prefix(repository).expect("a file of the repository").to_path_buf()
            } else {
                Path::new("forklite")
                    .join(path.strip_prefix(package).expect("a file of the package"))
            };
            (relative.to_string_lossy().replace('\\', "/"), text)
        })
        .collect()
}

fn unsafe_expected_in(name: &str) -> bool {
    UNSAFE_UNDER.iter().any(|dir| name.starts_with(&format!("forklite/{dir}")))
        || UNSAFE_IN.iter().any(|(file, _)| name == *file)
}

#[test]
fn unsafe_is_written_only_in_the_listed_files() {
    let sources = sources();
    // The library alone is 6 files; fewer means the walk found the wrong
    // place and the test would pass on nothing.
    assert!(sources.len() >= 10, "only {} source files found", sources.len());

    let strays: Vec<String> = sources
        .iter()
        .filter(|(name, _)| !unsafe_expected_in(name))
        .filter_map(|(name, text)| {
            let n = count(text, "unsafe");
            (n > 0).then(|| format!("{name}: {n}"))
        })
        .collect();
    assert!(
        strays.is_empty(),
        "`unsafe` outside forklite/src/ffi/ and the files listed in tests/policy.rs:\n{}",
        strays.join("\n")
    );
}

#[test]
fn every_listed_file_still_has_unsafe() {
    // A file that no longer needs its place in the list should leave it.
    let sources = sources();
    for (file, why) in UNSAFE_IN {
        if let Some((_, text)) = sources.iter().find(|(name, _)| name == file) {
            assert!(count(text, "unsafe") > 0, "{file} is listed ({why}) and has no `unsafe`");
        }
    }
    for file in ["forklite/src/ffi/conn.rs", "forklite/src/ffi/vfs.rs"] {
        let (_, text) = sources
            .iter()
            .find(|(name, _)| name == file)
            .unwrap_or_else(|| panic!("{file} is missing"));
        assert!(count(text, "unsafe") > 0, "{file} has no `unsafe`");
    }
}

#[test]
fn the_lint_is_named_only_where_it_is_set() {
    let sources = sources();
    for (name, text) in &sources {
        let named = count(text, "unsafe_code");
        let expected =
            LINT_NAMED_IN.iter().find(|(file, _)| name == file).map_or(0, |(_, times)| *times);
        assert_eq!(
            named, expected,
            "{name} names the `unsafe_code` lint {named} times, expected {expected}"
        );
    }

    let text = |file: &str| {
        sources
            .iter()
            .find(|(name, _)| name == file)
            .map(|(_, text)| text.replace(char::is_whitespace, ""))
            .unwrap_or_else(|| panic!("{file} is missing"))
    };
    assert!(
        text("forklite/src/lib.rs").contains("#![deny(unsafe_code)]"),
        "the library no longer denies `unsafe_code`"
    );
    assert!(
        text("forklite/src/ffi/mod.rs").contains("#![expect(unsafe_code,reason="),
        "the `ffi` module no longer says why it lifts the lint"
    );
    // The extension is in a checkout and not in the published crate.
    if sources.iter().any(|(name, _)| name.starts_with("xtask/")) {
        assert!(
            text("python/src/lib.rs").contains("#![deny(unsafe_code)]"),
            "the Python extension no longer denies `unsafe_code`"
        );
    }
}

#[test]
fn comments_and_literals_are_not_code() {
    // Each line holds the word once, in a place that is not code.
    let not_code = r###"
        // unsafe in a line comment
        /* unsafe in a block /* unsafe nested */ unsafe still inside */
        let a = "unsafe in a string, with \" unsafe after a quote";
        let b = r#"unsafe in a raw string with a " quote"#;
        let c = br##"unsafe "# unsafe"##;
        let d = ['"', '\'', 'u']; let e = "unsafe";
        fn f<'unsafe_lifetime>(x: &'unsafe_lifetime str) {}
    "###;
    assert_eq!(count(not_code, "unsafe"), 0, "{:?}", words(not_code));

    let code = r###"
        fn g(p: *const u8) -> u8 { unsafe { *p } } // unsafe
        unsafe impl Send for T {}
        let s = "\\"; unsafe { h() }
        let q = '"'; unsafe { h() }
    "###;
    assert_eq!(count(code, "unsafe"), 4, "{:?}", words(code));
}
