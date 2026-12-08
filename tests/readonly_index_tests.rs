//! An index of the previous release lacks indexes a newer release adds on open. When the index file is
//! read-only, the newer release still answers from it instead of failing on the optional migration.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use rusqlite::Connection;
use tempfile::TempDir;

fn run(cwd: &Path, cache: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ast-index"))
        .current_dir(cwd)
        .env("AST_INDEX_CACHE_DIR", cache)
        .env("AST_INDEX_DISABLE_GC", "1")
        .env_remove("AST_INDEX_DB_PATH")
        .env_remove("KOTLIN_INDEX_DB_PATH")
        .args(args)
        .output()
        .unwrap()
}

fn index_db(cache: &Path) -> PathBuf {
    fs::read_dir(cache)
        .unwrap()
        .map(|entry| entry.unwrap().path().join("index.db"))
        .find(|path| path.is_file())
        .expect("index.db in the cache")
}

#[test]
fn a_read_only_index_of_the_previous_release_still_answers() {
    let tmp = TempDir::new().unwrap();
    let cache = TempDir::new().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join(".git")).unwrap();
    fs::write(root.join("A.php"), "<?php\nnamespace App;\n\nclass ReadOnlyProbe {}\n").unwrap();
    assert!(run(root, cache.path(), &["rebuild"]).status.success());

    let db = index_db(cache.path());
    Connection::open(&db)
        .unwrap()
        .execute_batch(
            "DROP INDEX idx_symbols_qualified_name_nocase;
             DROP INDEX idx_inheritance_parent_short;",
        )
        .unwrap();
    let mut permissions = fs::metadata(&db).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&db, permissions).unwrap();

    let out = run(root, cache.path(), &["--format", "json", "class", "ReadOnlyProbe"]);
    let mut writable = fs::metadata(&db).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    writable.set_readonly(false);
    fs::set_permissions(&db, writable).unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("App\\\\ReadOnlyProbe"), "{:?}", out);
}
