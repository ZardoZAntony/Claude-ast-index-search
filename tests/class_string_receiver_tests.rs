//! A call on what a service locator returns for `Foo::class`: `callees` types the receiver as
//! `Foo` and names the line of the method name, `callers 'Foo::method'` counts the call as one
//! on `Foo` — on one line, wrapped before `->method(`, through `?->` and through a variable.

use std::fs;
use std::path::Path;
use std::process::Command;

use serde_json::Value;
use tempfile::TempDir;

fn run(cwd: &Path, cache: &Path, args: &[&str]) -> Value {
    let out = Command::new(env!("CARGO_BIN_EXE_ast-index"))
        .current_dir(cwd)
        .args(args)
        .env("AST_INDEX_CACHE_DIR", cache)
        .env("AST_INDEX_DISABLE_GC", "1")
        .env_remove("AST_INDEX_DB_PATH")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap_or(Value::Null)
}

fn write(root: &Path, rel: &str, content: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

const LOCATOR: &str = r#"<?php
namespace Bitrix\Main\DI;

final class ServiceLocator
{
    public static function getInstance(): static
    {
        return new static();
    }

    /** @return mixed */
    public function get(string $id)
    {
        return null;
    }
}
"#;

const USE_CASE: &str = r#"<?php
namespace App\UseCase;

final class EnsureGuid
{
    public function execute(int $id): string
    {
        return '';
    }
}
"#;

const OTHER: &str = r#"<?php
namespace App\UseCase;

final class SyncProfile
{
    public function execute(int $id): void
    {
    }
}
"#;

const PACKET: &str = r#"<?php
namespace App;

use App\UseCase\EnsureGuid;
use App\UseCase\SyncProfile;
use Bitrix\Main\DI\ServiceLocator;

final class Packet
{
    public function fill(ServiceLocator $locator): void
    {
        $guid = (string)ServiceLocator::getInstance()->get(EnsureGuid::class)
            ->execute(1);
        ServiceLocator::getInstance()->get(EnsureGuid::class)->execute(2);
        $locator->get(EnsureGuid::class)?->execute(3);
        $useCase = $locator->get(EnsureGuid::class);
        $useCase->execute(4);
        $locator->get(SyncProfile::class)->execute(5);
    }
}
"#;

fn project() -> (TempDir, TempDir) {
    let tmp = TempDir::new().unwrap();
    let cache = TempDir::new().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join(".git")).unwrap();
    write(root, "bitrix/main/lib/di/servicelocator.php", LOCATOR);
    write(root, "src/UseCase/EnsureGuid.php", USE_CASE);
    write(root, "src/UseCase/SyncProfile.php", OTHER);
    write(root, "src/Packet.php", PACKET);
    run(root, cache.path(), &["rebuild"]);
    (tmp, cache)
}

#[test]
fn callees_types_the_result_of_get_by_its_class_string_argument() {
    let (tmp, cache) = project();
    let tree = run(
        tmp.path(),
        cache.path(),
        &["callees", "App\\Packet::fill", "--depth", "1", "--format", "json"],
    );
    let calls = tree["calls"].as_array().unwrap();
    let executes: Vec<&Value> = calls.iter().filter(|c| c["method"] == "execute").collect();
    assert_eq!(executes.len(), 5, "{calls:#?}");

    let wrapped = executes[0];
    assert_eq!(wrapped["call"], "App\\UseCase\\EnsureGuid::execute");
    assert_eq!(wrapped["receiver_type"], "App\\UseCase\\EnsureGuid");
    assert_eq!(wrapped["resolved_by"], "class-string");
    assert_eq!(wrapped["declared_at"], "src/UseCase/EnsureGuid.php:6-9");
    assert_eq!(wrapped["line"], 12, "the call starts with its receiver");
    assert_eq!(wrapped["name_line"], 13, "the method name is on the next line");

    let lines: Vec<(i64, &str)> = executes
        .iter()
        .map(|c| (c["name_line"].as_i64().unwrap(), c["receiver_type"].as_str().unwrap_or("")))
        .collect();
    assert_eq!(
        lines,
        vec![
            (13, "App\\UseCase\\EnsureGuid"),
            (14, "App\\UseCase\\EnsureGuid"),
            (15, "App\\UseCase\\EnsureGuid"),
            (17, "App\\UseCase\\EnsureGuid"),
            (18, "App\\UseCase\\SyncProfile"),
        ]
    );
    let get = calls.iter().find(|c| c["method"] == "get").unwrap();
    assert_eq!(get["resolved_by"], "return", "the locator's own call keeps its declared type");
}

#[test]
fn callers_count_calls_on_a_class_string_result_as_calls_on_the_class() {
    let (tmp, cache) = project();
    let v = run(
        tmp.path(),
        cache.path(),
        &["--format", "json", "callers", "App\\UseCase\\EnsureGuid::execute"],
    );
    let at = |section: &str| -> Vec<String> {
        v[section]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| format!("{}:{}", c["path"].as_str().unwrap(), c["line"]))
            .collect()
    };
    assert_eq!(
        at("calls"),
        vec![
            "src/Packet.php:13",
            "src/Packet.php:14",
            "src/Packet.php:15",
            "src/Packet.php:17",
        ]
    );
    assert!(at("excluded").is_empty(), "a guess rules out no call: {v:#}");
    assert_eq!(at("unresolved"), vec!["src/Packet.php:18"], "guessed SyncProfile");
    assert!(v["unresolved"][0]["receiver"].is_null());
    let wrapped = &v["calls"][0];
    assert_eq!(wrapped["receiver"], "App\\UseCase\\EnsureGuid");
    assert_eq!(wrapped["context"], "->execute(1);");
}
