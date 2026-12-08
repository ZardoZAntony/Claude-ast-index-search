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
