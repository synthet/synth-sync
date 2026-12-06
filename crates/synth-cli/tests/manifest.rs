//! `synth-sync manifest`: the line format is pinned by golden files (cutover-gaps AC-5); conflict
//! copies are summarised on stderr and fail the run with exit code 3 on request (AC-6).
//!
//! The golden hashes are the published BLAKE3 test values for "" and "abc", so the files check the
//! hash, not just this program's own earlier output.
use std::path::Path;
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_synth-sync");
const GOLDEN: &str = include_str!("golden/manifest.txt");
const GOLDEN_SHARE: &str = include_str!("golden/manifest-share.txt");
const CONFLICT: &str = "a/z.sync-conflict-20261206-120000-AAAAAAA.txt";

fn put(root: &Path, rel: &str, data: &[u8]) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, data).unwrap();
}

/// A share folder with listed files (spaces, non-ASCII, upper case to test byte order), files the
/// built-in rules always skip, and `cache/`, which only the share's own pattern skips.
fn tree(root: &Path, with_conflict: bool) {
    put(root, "b.txt", b"abc");
    put(root, "Zeta.txt", b"abc");
    put(root, "a/z.txt", b"");
    put(root, "a/b c/na\u{ef}ve.txt", b"abc");
    put(root, "\u{e9}.txt", b"");
    put(root, "cache/tmp.bin", b"abc");
    put(root, ".synth/index.db", b"x");
    put(root, ".sync/ID", b"x");
    put(root, "part.!sync", b"x");
    put(root, "a/desktop.ini", b"x");
    put(root, "a/Thumbs.db", b"x");
    std::fs::create_dir_all(root.join("empty")).unwrap();
    if with_conflict {
        put(root, CONFLICT, b"abc");
    }
}

fn run(home: &Path, args: &[&str]) -> Output {
    Command::new(BIN)
        .arg("--home")
        .arg(home)
        .args(args)
        .env("RUST_LOG", "warn")
        .output()
        .unwrap()
}

fn text(b: &[u8]) -> String {
    String::from_utf8(b.to_vec()).unwrap()
}

#[test]
fn manifest_matches_golden_file_and_is_stable() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("share");
    tree(&root, true);
    let home = dir.path().join("home");
    let first = run(&home, &["manifest", root.to_str().unwrap()]);
    assert_eq!(first.status.code(), Some(0), "{}", text(&first.stderr));
    assert!(!first.stdout.contains(&b'\r'), "CR in output");
    assert_eq!(text(&first.stdout), GOLDEN);
    let second = run(&home, &["manifest", root.to_str().unwrap()]);
    assert_eq!(first.stdout, second.stdout, "two runs differ");
    let err = text(&first.stderr);
    assert!(err.contains("1 conflict copy"), "stderr: {err}");
    assert!(err.contains(CONFLICT), "stderr: {err}");
}

#[test]
fn manifest_applies_share_ignore_patterns() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("share");
    tree(&root, true);
    let home = dir.path().join("home");
    let init = run(&home, &["init", "--name", "t"]);
    assert!(init.status.success(), "{}", text(&init.stderr));
    let created = run(&home, &["share", "create", root.to_str().unwrap()]);
    assert!(created.status.success(), "{}", text(&created.stderr));
    let id = text(&created.stdout).trim().to_string();
    let ignored = run(&home, &["share", "ignore", &id, "cache"]);
    assert!(ignored.status.success(), "{}", text(&ignored.stderr));
    let out = run(&home, &["manifest", root.to_str().unwrap(), "--share", &id]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), GOLDEN_SHARE);
}

#[test]
fn manifest_fail_on_conflicts_exits_3_only_when_there_are_conflicts() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let with = dir.path().join("with");
    tree(&with, true);
    let out = run(
        &home,
        &["manifest", with.to_str().unwrap(), "--fail-on-conflicts"],
    );
    assert_eq!(out.status.code(), Some(3), "{}", text(&out.stderr));
    assert_eq!(
        text(&out.stdout),
        GOLDEN,
        "the manifest is still printed in full"
    );

    let without = dir.path().join("without");
    tree(&without, false);
    let out = run(
        &home,
        &["manifest", without.to_str().unwrap(), "--fail-on-conflicts"],
    );
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(
        !text(&out.stderr).contains("conflict"),
        "{}",
        text(&out.stderr)
    );
}
