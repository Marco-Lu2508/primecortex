use super::*;
use std::sync::atomic::{AtomicU64, Ordering};

static N: AtomicU64 = AtomicU64::new(0);

fn temp_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pc-walk-{}-{tag}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir.canonicalize().expect("canonical temp dir")
}

#[test]
fn glob_and_rule_basics() {
    let rule = IgnoreRule::parse("*.log").expect("rule");
    assert!(rule.matches("a/b.log", false));
    assert!(!rule.matches("a/b.txt", false));
    let anchored = IgnoreRule::parse("/build").expect("rule");
    assert!(anchored.matches("build", true));
    assert!(!anchored.matches("src/build", true));
    let neg = IgnoreRule::parse("!keep.log").expect("rule");
    assert!(neg.negated && neg.matches("keep.log", false));
    let dir_only = IgnoreRule::parse("target/").expect("rule");
    assert!(dir_only.matches("target", true));
    assert!(!dir_only.matches("target", false));
}

#[test]
fn walk_respects_gitignore_and_hidden_rules() {
    let root = temp_root("ignore");
    std::fs::write(root.join(".gitignore"), "*.log\n!keep.log\nignored/\n").expect("fixture");
    std::fs::write(root.join("a.txt"), "a").expect("fixture");
    std::fs::write(root.join("debug.log"), "x").expect("fixture");
    std::fs::write(root.join("keep.log"), "x").expect("fixture");
    std::fs::create_dir_all(root.join("ignored/sub")).expect("fixture");
    std::fs::write(root.join("ignored/sub/nested.txt"), "x").expect("fixture");
    std::fs::create_dir_all(root.join(".git/objects")).expect("fixture");
    std::fs::write(root.join(".git/objects/blob"), "x").expect("fixture");
    std::fs::write(root.join(".hidden"), "x").expect("fixture");
    std::fs::create_dir_all(root.join("src")).expect("fixture");
    std::fs::write(root.join("src/main.rs"), "fn main(){}").expect("fixture");

    let found: Vec<String> = walk(&root, WalkOptions::search())
        .iter()
        .map(|e| slash_path(e.path.strip_prefix(&root).expect("under root")))
        .collect();
    assert!(found.contains(&"a.txt".to_owned()), "got {found:?}");
    assert!(found.contains(&"keep.log".to_owned()), "got {found:?}");
    assert!(!found.contains(&"debug.log".to_owned()), "got {found:?}");
    assert!(
        !found.iter().any(|p| p.starts_with("ignored")),
        "got {found:?}"
    );
    assert!(
        !found.iter().any(|p| p.starts_with(".git/")),
        "got {found:?}"
    );
    assert!(!found.contains(&".hidden".to_owned()), "got {found:?}");
    assert!(found.contains(&"src/main.rs".to_owned()), "got {found:?}");
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn walk_skips_symlinks_to_outside_and_inside() {
    let root = temp_root("symlink-skip");
    let outside = temp_root("symlink-outside");
    std::fs::write(outside.join("secret.txt"), "needle outside").expect("fixture");
    std::fs::write(root.join("real.txt"), "inside").expect("fixture");
    std::os::unix::fs::symlink(outside.join("secret.txt"), root.join("link-file.txt"))
        .expect("symlink file");
    std::os::unix::fs::symlink(&outside, root.join("link-dir")).expect("symlink dir");
    std::os::unix::fs::symlink(root.join("real.txt"), root.join("link-inside.txt"))
        .expect("symlink inside");

    let found: Vec<String> = walk(&root, WalkOptions::search())
        .iter()
        .map(|e| slash_path(e.path.strip_prefix(&root).expect("under root")))
        .collect();
    assert_eq!(found, vec!["real.txt".to_owned()], "got {found:?}");
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&outside);
}
