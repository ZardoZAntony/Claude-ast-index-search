//! `callers 'Type::method'` on calls a line alone leaves untyped, read from the syntax tree: a type
//! resting on a `Foo::class` guess or on branches that disagree never rules a call out, an override
//! with `{@inheritdoc}` returns what it overrides, two calls on one line of a CRLF file keep their
//! own types, and a class written in another letter case is still found.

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

fn class(name: &str, method: &str) -> String {
    format!("<?php\nnamespace App;\n\nclass {name}\n{{\n    public function {method}(int $id): void\n    {{\n    }}\n}}\n")
}

const REPOSITORY: &str = r#"<?php
namespace App;

class UserRepository
{
    public function query(): static
    {
        return $this;
    }

    public function find(int $id): void
    {
    }
}
"#;

const FACTORY: &str = r#"<?php
namespace App;

abstract class Factory
{
    /** @return Product */
    abstract public function make(string $class);
}
"#;

const SVC_FACTORY: &str = r#"<?php
namespace App;

final class SvcFactory extends Factory
{
    /** {@inheritdoc} */
    public function make(string $class)
    {
    }
}
"#;

const CLIENT: &str = r#"<?php
namespace App;

final class Client
{
    private \app\userrepository $repo;

    public function run(bool $c, SvcFactory $factory): void
    {
        $this->em->getRepository(User::class)->find(1);
        if ($c) { $svc = $this->a(); } else { $svc = $this->b(); }
        $svc->run();
        $factory->make(Svc::class)->execute(1);
        $x = $this->x();
        $y = $this->y();
        $x->execute(2); $y->execute(3);
        $this->repo->query()
            ->find(2);
    }

    public function a(): A {}
    public function b(): B {}
    public function x(): X {}
    public function y(): Y {}
}
"#;

fn project() -> (TempDir, TempDir) {
    let tmp = TempDir::new().unwrap();
    let cache = TempDir::new().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join(".git")).unwrap();
    write(root, "src/User.php", &class("User", "find"));
    write(root, "src/UserRepository.php", REPOSITORY);
    write(root, "src/A.php", &class("A", "run"));
    write(root, "src/B.php", &class("B", "run"));
    write(root, "src/Factory.php", FACTORY);
    write(root, "src/SvcFactory.php", SVC_FACTORY);
    for name in ["Product", "Svc", "X", "Y"] {
        write(root, &format!("src/{name}.php"), &class(name, "execute"));
    }
    write(root, "src/Client.php", &CLIENT.replace('\n', "\r\n"));
    run(root, cache.path(), &["rebuild"]);
    (tmp, cache)
}

/// `line receiver` of each call in `section`, the receiver empty when none.
fn sites(v: &Value, section: &str) -> Vec<String> {
    v[section]
        .as_array()
        .unwrap_or_else(|| panic!("no {section} in {v:#}"))
        .iter()
        .map(|c| format!("{} {}", c["line"], c["receiver"].as_str().unwrap_or("")))
        .collect()
}

fn callers(tmp: &TempDir, cache: &TempDir, spec: &str) -> Value {
    run(tmp.path(), cache.path(), &["--format", "json", "callers", spec])
}

#[test]
fn a_class_string_guess_counts_a_call_but_never_rules_one_out() {
    let (tmp, cache) = project();
    let repository = callers(&tmp, &cache, "App\\UserRepository::find");
    assert_eq!(sites(&repository, "calls"), vec!["18 app\\userrepository"]);
    assert_eq!(sites(&repository, "unresolved"), vec!["10 "], "guessed User: no receiver");
    assert!(sites(&repository, "excluded").is_empty(), "{repository:#}");

    let user = callers(&tmp, &cache, "App\\User::find");
    assert_eq!(sites(&user, "calls"), vec!["10 App\\User"]);
    assert_eq!(sites(&user, "excluded"), vec!["18 app\\userrepository"]);
}

#[test]
fn branches_that_disagree_leave_the_receiver_unresolved() {
    let (tmp, cache) = project();
    let v = callers(&tmp, &cache, "App\\A::run");
    assert!(sites(&v, "calls").is_empty(), "{v:#}");
    assert!(sites(&v, "excluded").is_empty(), "{v:#}");
    assert_eq!(sites(&v, "unresolved"), vec!["12 "]);
}

#[test]
fn an_inheritdoc_override_returns_the_type_the_parent_declares() {
    let (tmp, cache) = project();
    let product = callers(&tmp, &cache, "App\\Product::execute");
    assert_eq!(sites(&product, "calls"), vec!["13 App\\Product"]);
    let svc = callers(&tmp, &cache, "App\\Svc::execute");
    assert!(sites(&svc, "calls").is_empty(), "{svc:#}");
    assert!(sites(&svc, "excluded").contains(&"13 App\\Product".to_string()), "{svc:#}");
}

#[test]
fn two_calls_on_one_crlf_line_keep_their_own_receivers() {
    let (tmp, cache) = project();
    let v = callers(&tmp, &cache, "App\\X::execute");
    assert_eq!(sites(&v, "calls"), vec!["16 App\\X"]);
    assert_eq!(sites(&v, "excluded"), vec!["13 App\\Product", "16 App\\Y"]);
    assert!(sites(&v, "unresolved").is_empty(), "{v:#}");
    assert_eq!(v["calls"][0]["context"], "$x->execute(2); $y->execute(3);");
}
