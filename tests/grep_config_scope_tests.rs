//! Grep-based commands read what the index reads: `exclude` files stay out of them, while hidden paths
//! listed in `include_hidden` stay in and `external:` directories stay out unless `--external`.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use tempfile::TempDir;

fn run(cwd: &Path, cache: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ast-index"))
        .current_dir(cwd)
        .env("AST_INDEX_CACHE_DIR", cache)
        .env("AST_INDEX_DISABLE_GC", "1")
        .env("NO_COLOR", "1")
        .env_remove("AST_INDEX_DB_PATH")
        .env_remove("KOTLIN_INDEX_DB_PATH")
        .args(args)
        .output()
        .unwrap()
}

fn write(root: &Path, rel: &str, content: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

const CONFIG: &str = "include_hidden:\n  - .default\nexclude:\n  - orm_annotation.php\n  - \"*.css\"\nexternal:\n  - core/lib\n";

fn project() -> (TempDir, TempDir) {
    let tmp = TempDir::new().unwrap();
    let cache = TempDir::new().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join(".git")).unwrap();
    write(root, ".ast-index.yaml", CONFIG);
    write(root, "local/Own.php", "<?php\n// TODO: own probe\nclass OwnProbe {}\n");
    write(root, "local/tpl/.default/template.php", "<?php\n// TODO: template probe\n$x = 'TemplateProbe';\n");
    write(root, "local/module/orm_annotation.php", "<?php\n// TODO: annotation probe\nclass EO_AnnotationProbe {}\n");
    write(root, "local/styles.css", "/* TODO: style probe */\n.StyleProbe {}\n");
    write(root, "core/lib/Core.php", "<?php\n// TODO: core probe\nclass CoreProbe {}\n");
    let out = run(root, cache.path(), &["rebuild"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    (tmp, cache)
}

fn stdout(o: &Output) -> String {
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stdout).into_owned()
}

#[test]
fn todo_reads_listed_hidden_paths_and_skips_excluded_and_external_files() {
    let (tmp, cache) = project();
    let out = stdout(&run(tmp.path(), cache.path(), &["todo"]));
    assert!(out.contains("own probe"), "{out}");
    assert!(out.contains("template probe"), "include_hidden path was skipped: {out}");
    assert!(!out.contains("annotation probe"), "excluded file was read: {out}");
    assert!(!out.contains("style probe"), "excluded pattern was read: {out}");
    assert!(!out.contains("core probe"), "external directory was read: {out}");

    let external = stdout(&run(tmp.path(), cache.path(), &["--external", "todo"]));
    assert!(external.contains("core probe"), "{external}");
    assert!(!external.contains("annotation probe"), "{external}");
}

#[test]
fn search_content_matches_skip_excluded_files() {
    let (tmp, cache) = project();
    let out = stdout(&run(tmp.path(), cache.path(), &["search", "Probe"]));
    assert!(out.contains("TemplateProbe"), "{out}");
    assert!(!out.contains("orm_annotation.php"), "excluded file was read: {out}");
    assert!(!out.contains("core/lib"), "external directory was read: {out}");
}

#[test]
fn under_external_an_excluded_directory_is_walked_only_on_the_way_to_its_external_part() {
    let tmp = TempDir::new().unwrap();
    let cache = TempDir::new().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join(".git")).unwrap();
    write(root, ".ast-index.yaml", "exclude:\n  - vendor/\nexternal:\n  - vendor/framework/lib\n");
    write(root, "local/Own.php", "<?php\n// TODO: own probe\n");
    write(root, "vendor/framework/lib/Core.php", "<?php\n// TODO: framework probe\n");
    write(root, "vendor/framework/tests/CoreTest.php", "<?php\n// TODO: framework tests probe\n");
    write(root, "vendor/other/Lib.php", "<?php\n// TODO: other probe\n");
    write(root, "vendor/autoload.php", "<?php\n// TODO: autoload probe\n");
    assert!(run(root, cache.path(), &["rebuild"]).status.success());

    let out = stdout(&run(root, cache.path(), &["todo"]));
    assert!(out.contains("own probe"), "{out}");
    assert!(!out.contains("framework probe"), "external directory was read: {out}");

    let external = stdout(&run(root, cache.path(), &["--external", "todo"]));
    assert!(external.contains("own probe"), "{external}");
    assert!(external.contains("framework probe"), "exclude hid the external directory: {external}");
    for excluded in ["framework tests probe", "other probe", "autoload probe"] {
        assert!(!external.contains(excluded), "{excluded}: {external}");
    }
}

#[test]
fn exclude_applies_to_attached_subtrees_as_rebuild_does() {
    let tmp = TempDir::new().unwrap();
    let cache = TempDir::new().unwrap();
    let main = tmp.path().join("main");
    let util = tmp.path().join("util");
    fs::create_dir_all(main.join(".git")).unwrap();
    write(&main, ".ast-index.yaml", "exclude:\n  - orm_annotation.php\n  - vendor/\n");
    write(&main, "Own.php", "<?php\n$own = 'SubtreeProbe';\n");
    write(&util, "lib/U.php", "<?php\n$kept = 'SubtreeProbe';\n");
    write(&util, "lib/orm_annotation.php", "<?php\n$annotation = 'SubtreeProbe';\n");
    write(&util, "lib/vendor/V.php", "<?php\n$vendored = 'SubtreeProbe';\n");
    assert!(run(&main, cache.path(), &["rebuild"]).status.success());
    assert!(run(&main, cache.path(), &["subtree", "add", "util", "../util"]).status.success());

    let out = stdout(&run(&main, cache.path(), &["search", "SubtreeProbe"]));
    assert!(out.contains("U.php"), "{out}");
    assert!(!out.contains("orm_annotation.php"), "excluded file of a subtree was read: {out}");
    assert!(!out.contains("V.php"), "excluded directory of a subtree was read: {out}");
}
