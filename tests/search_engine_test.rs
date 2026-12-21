//! How the `search` tool picks and runs its engine: found on `PATH` without
//! `which`, the grep fallback with `GREP_OPTIONS` (#315), and a search that
//! ends abnormally reported as an error, never as "No matches". Its own
//! binary: each test points `PATH` at a folder of its own.
#![cfg(all(feature = "native", unix))]

use std::path::{Path, PathBuf};
use yoagent::tools::SearchTool;
use yoagent::types::*;

/// `PATH` is process-wide: one test at a time.
static PATH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn ctx() -> ToolContext {
    ToolContext::new("c1", "search")
}

/// A `bin/` holding only `tools` (name → target or script), as `PATH`.
fn bin(root: &Path, tools: &[(&str, Tool)]) -> PathBuf {
    let dir = root.join("bin");
    std::fs::create_dir_all(&dir).unwrap();
    for (name, tool) in tools {
        let at = dir.join(name);
        match tool {
            Tool::Link(target) => std::os::unix::fs::symlink(target, &at).unwrap(),
            Tool::Script(body) => {
                use std::os::unix::fs::PermissionsExt;
                std::fs::write(&at, format!("#!/bin/sh\n{body}\n")).unwrap();
                std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
    }
    dir
}

enum Tool {
    Link(PathBuf),
    Script(&'static str),
}

/// ok/a.txt, deny/s.txt, and ok/link → deny.
fn fixture(root: &Path) -> PathBuf {
    let (ok, deny) = (root.join("ok"), root.join("deny"));
    std::fs::create_dir_all(&ok).unwrap();
    std::fs::create_dir_all(&deny).unwrap();
    std::fs::write(ok.join("a.txt"), "TOKEN=allowed\n").unwrap();
    std::fs::write(deny.join("s.txt"), "TOKEN=secret\n").unwrap();
    std::os::unix::fs::symlink(&deny, ok.join("link")).unwrap();
    ok
}

async fn search(path_dir: &Path, root: &Path) -> Result<ToolResult, ToolError> {
    // SAFETY: PATH_LOCK is held by the caller; nothing else reads the
    // environment while it is.
    unsafe { std::env::set_var("PATH", path_dir) };
    SearchTool::new()
        .with_root(root.to_str().unwrap())
        .with_allowed_paths(vec![root.to_str().unwrap().to_string()])
        .execute(serde_json::json!({"pattern": "TOKEN"}), ctx())
        .await
}

fn text(r: &ToolResult) -> &str {
    match &r.content[0] {
        Content::Text { text } => text,
        _ => panic!("expected text"),
    }
}

fn system_grep() -> PathBuf {
    ["/usr/bin/grep", "/bin/grep"]
        .iter()
        .map(PathBuf::from)
        .find(|p| p.exists())
        .expect("a system grep")
}

#[tokio::test]
async fn the_grep_fallback_ignores_grep_options() {
    let _lock = PATH_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let ok = fixture(&root);
    // No rg: the fallback. BSD grep (macOS) honours GREP_OPTIONS: `-h` drops
    // the paths and `-S` follows the symlink out of `ok/`.
    let path = bin(&root, &[("grep", Tool::Link(system_grep()))]);
    // SAFETY: PATH_LOCK is held.
    unsafe { std::env::set_var("GREP_OPTIONS", "-S -h") };
    let result = search(&path, &ok).await;
    unsafe { std::env::remove_var("GREP_OPTIONS") };
    let result = result.unwrap();
    assert_eq!(result.details["engine"], "grep");
    let text = text(&result);
    assert!(
        !text.contains("TOKEN=secret"),
        "escaped allowed_paths: {text}"
    );
    assert!(
        text.contains(&format!("{}:1:TOKEN=allowed", ok.join("a.txt").display())),
        "{text}"
    );
}

/// The fallback reads the pattern as ripgrep does: `+ ? | ( ) { }` are
/// operators. As basic regex they were literal characters, so this pattern
/// (one a model wrote, #477) found nothing on a machine without `rg`.
#[tokio::test]
async fn the_grep_fallback_reads_the_pattern_as_extended_regex() {
    let _lock = PATH_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::write(
        root.join("lib.rs"),
        "pub(crate) async fn go() {}\npub fn plain() {}\nfn private() {}\naaa\n",
    )
    .unwrap();
    let path = bin(&root, &[("grep", Tool::Link(system_grep()))]);
    // SAFETY: PATH_LOCK is held.
    unsafe { std::env::set_var("PATH", &path) };
    let run = |pattern: &'static str| {
        let root = root.clone();
        async move {
            SearchTool::new()
                .with_root(root.to_str().unwrap())
                .execute(serde_json::json!({ "pattern": pattern }), ctx())
                .await
        }
    };

    let result = run(r"^\s*pub(\([a-z]+\))?\s+(async\s+)?fn\s+\w+")
        .await
        .unwrap();
    assert_eq!(result.details["engine"], "grep");
    let found = text(&result);
    assert!(found.contains(":1:pub(crate) async fn go()"), "{found}");
    assert!(found.contains(":2:pub fn plain()"), "{found}");
    assert!(!found.contains("fn private"), "{found}");

    // Each operator on its own.
    for (pattern, line) in [("a{3}", ":4:aaa"), ("go|nowhere", ":1:"), ("a+$", ":4:aaa")] {
        let result = run(pattern).await.unwrap();
        assert!(text(&result).contains(line), "{pattern}: {}", text(&result));
    }
}

/// An invalid pattern on the fallback is an error, as under ripgrep, never
/// "No matches": `foo(` was a literal as basic regex.
#[tokio::test]
async fn an_invalid_pattern_on_the_grep_fallback_is_an_error() {
    let _lock = PATH_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::write(root.join("a.txt"), "foo(bar)\n").unwrap();
    let path = bin(&root, &[("grep", Tool::Link(system_grep()))]);
    // SAFETY: PATH_LOCK is held.
    unsafe { std::env::set_var("PATH", &path) };
    let result = SearchTool::new()
        .with_root(root.to_str().unwrap())
        .execute(serde_json::json!({ "pattern": "foo(" }), ctx())
        .await;
    let error = result.expect_err("an unbalanced parenthesis").to_string();
    assert!(error.contains("Search error"), "{error}");
}

/// A search that matched nothing still passes on what the engine said: GNU
/// grep exits 1 and warns about `\d` (which it reads as a plain `d`), and
/// "No matches" alone would read as absence.
#[tokio::test]
async fn no_matches_come_with_the_engines_warnings() {
    let _lock = PATH_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let ok = fixture(&root);
    let path = bin(
        &root,
        &[(
            "grep",
            Tool::Script("echo \"grep: warning: stray \\\\ before 'd'\" >&2; exit 1"),
        )],
    );
    let result = search(&path, &ok).await.unwrap();
    let found = text(&result);
    assert!(found.starts_with("No matches found"), "{found}");
    assert!(found.contains("Warnings:\ngrep: warning: stray"), "{found}");
    assert_eq!(result.details["matches"], 0);
    assert!(
        result.details["warnings"]
            .as_str()
            .unwrap()
            .contains("stray"),
        "{}",
        result.details
    );

    // Nothing said: no warnings line, and a null in the details.
    let quiet = bin(&root, &[("grep", Tool::Script("exit 1"))]);
    let result = search(&quiet, &ok).await.unwrap();
    assert_eq!(text(&result), "No matches found for 'TOKEN'");
    assert!(result.details["warnings"].is_null());
}

#[tokio::test]
async fn rg_is_found_without_which() {
    let _lock = PATH_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let ok = fixture(&root);
    // Only a fake rg on PATH: no `which`, no grep.
    let path = bin(
        &root,
        &[("rg", Tool::Script("echo \"$PWD/x.txt:1:TOKEN=fake\""))],
    );
    let result = search(&path, &ok).await.unwrap();
    assert_eq!(result.details["engine"], "rg");
    assert!(text(&result).contains("TOKEN=fake"));
}

#[tokio::test]
async fn a_search_killed_by_a_signal_is_an_error_not_no_matches() {
    let _lock = PATH_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let ok = fixture(&root);
    let path = bin(&root, &[("rg", Tool::Script("kill -9 $$"))]);
    let err = search(&path, &ok).await.unwrap_err();
    assert!(format!("{err}").contains("ended abnormally"), "{err}");
}

#[tokio::test]
async fn an_unexpected_exit_code_is_an_error_not_no_matches() {
    let _lock = PATH_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let ok = fixture(&root);
    let path = bin(&root, &[("rg", Tool::Script("exit 3"))]);
    let err = search(&path, &ok).await.unwrap_err();
    assert!(format!("{err}").contains("ended abnormally"), "{err}");
}

#[tokio::test]
async fn matches_before_an_abnormal_end_come_with_a_warning() {
    let _lock = PATH_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let ok = fixture(&root);
    let path = bin(
        &root,
        &[(
            "rg",
            Tool::Script("echo \"$PWD/x.txt:1:TOKEN=partial\"; kill -9 $$"),
        )],
    );
    let result = search(&path, &ok).await.unwrap();
    let text = text(&result);
    assert!(text.contains("TOKEN=partial"), "{text}");
    assert!(text.contains("results may be incomplete"), "{text}");
    assert!(result.details["warnings"]
        .as_str()
        .unwrap()
        .contains("ended abnormally"));
}
