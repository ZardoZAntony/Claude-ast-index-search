//! The calls a PHP method makes, each with the type its receiver resolves to — read from the
//! syntax tree, so a call spread over lines is one call at the line it starts on.
//!
//! A receiver's type comes from what the code states: `$this`, `self::`/`static::`/`parent::`,
//! `Foo::`, `new Foo`, a typed or promoted property, a typed parameter, `/** @var Foo $x */`,
//! the declared return type of a method called on a known type, and a `class-string<T>`
//! template (`getHandler(Foo::class)` returning `T`). A call whose declaration leaves the result
//! open (or is not found) and whose only argument is `Foo::class` — a service locator's
//! `get(Foo::class)` — is taken to return `Foo` when the next method called on it is one `Foo`
//! has; a type read further off such a guess rests on it too (`guessed`). A variable whose latest
//! binding states no type — a `foreach`, a destructuring, an unknown call — is unknown rather
//! than guessed, as is one bound differently in branches that have ended (`if`/`else`).

use std::cell::OnceCell;
use std::collections::HashSet;
use std::rc::Rc;

use anyhow::Result;
use tree_sitter::Node;

use super::php_ast::{self, Names};
use super::php_model::{self, ClassModel, MethodModel, TypeRef};

/// Class declarations by FQN, from wherever the caller keeps them (the index, a test fixture).
pub trait Classes {
    fn class(&self, fqn: &str) -> Option<Rc<ClassModel>>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConstRef {
    /// As written, the class part resolved for `self::`/`static::`: `Enum::CASE`.
    pub written: String,
    /// `Ns\Enum::CASE`.
    pub fqn: String,
}

#[derive(Debug, Clone)]
pub struct CallSite {
    /// Where the call expression starts: the receiver's first line.
    pub line: usize,
    /// Where the method (class, function) name stands.
    pub name_line: usize,
    /// Byte offset of the name in its line, from 0.
    pub name_column: usize,
    /// `method`, `static`, `new` or `function`.
    pub kind: &'static str,
    /// The method called (`__construct` for `new`), or the function.
    pub method: String,
    /// The receiver as written: `$this->dispatcher`, `self`, `$handler`, `Foo`.
    pub receiver: String,
    pub receiver_type: Option<String>,
    /// What stated the type: `this`, `self`, `static`, `parent`, `class`, `new`, `property`,
    /// `param`, `@var`, `return`, `template`, `class-string`, `catch`, `enum`; `unknown` when
    /// nothing did.
    pub resolved_by: &'static str,
    /// The type rests on a `Foo::class` guess (`class-string`), here or earlier along the chain
    /// or binding: it may confirm a call on the class, not rule one out.
    pub guessed: bool,
    /// Class constants and enum cases passed as arguments (not those of nested calls).
    pub constants: Vec<ConstRef>,
    /// Classes passed as `Foo::class`.
    pub classes: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct MethodCalls {
    pub line: usize,
    pub end_line: usize,
    pub calls: Vec<CallSite>,
}

/// Calls made by `class_fqn::method` as declared in `content`; `None` when the file does not
/// declare that method with a body. `this_class` is the class `$this`, `self::` and `static::`
/// stand for: the declaring class, or for a trait method the class using the trait.
pub fn method_calls(
    content: &str,
    class_fqn: &str,
    method: &str,
    this_class: &str,
    classes: &dyn Classes,
) -> Result<Option<MethodCalls>> {
    let tree = php_ast::parse(content)?;
    let root = tree.root_node();
    let names = Names::of(root, content);
    let Some(class_node) = php_model::find_class_node(root, content, &names, class_fqn) else {
        return Ok(None);
    };
    let Some(method_node) = class_node.child_by_field_name("body").and_then(|body| {
        php_ast::named_children(body).into_iter().find(|m| {
            m.kind() == "method_declaration"
                && m.child_by_field_name("name")
                    .is_some_and(|n| php_ast::text(n, content).eq_ignore_ascii_case(method))
        })
    }) else {
        return Ok(None);
    };
    let Some(body) = method_node.child_by_field_name("body") else {
        return Ok(None);
    };
    // As declared: `new foo()` reaches a class declared `Foo`.
    let this = classes.class(this_class);
    let this_class = this.as_ref().map_or(this_class, |c| c.fqn.as_str());
    let ctx = Ctx::new(content, &names, this_class, classes);
    let mut found = Vec::new();
    let mut stack = vec![body];
    while let Some(node) = stack.pop() {
        if let Some(site) = ctx.call_site(node) {
            found.push((node.end_byte(), site));
        }
        let mut cursor = node.walk();
        let children: Vec<Node> = node.children(&mut cursor).collect();
        stack.extend(children.into_iter().rev());
    }
    // In the order calls run: `$a->b()->c()` and `f(g())` finish the inner call first.
    found.sort_by_key(|(end, site)| (site.line, *end));
    Ok(Some(MethodCalls {
        line: php_ast::line(method_node),
        end_line: php_ast::end_line(method_node),
        calls: found.into_iter().map(|(_, site)| site).collect(),
    }))
}

/// Calls of method `method` (any letter case; `->`, `?->` or `::`) whose name stands on one of
/// `lines`, anywhere in `content`: in methods, functions, closures and code outside classes. In a
/// trait `$this` stands for the trait. Sorted by where the name stands.
pub fn calls_named(
    content: &str,
    method: &str,
    lines: &[usize],
    classes: &dyn Classes,
) -> Result<Vec<CallSite>> {
    let mut lines = lines.to_vec();
    lines.sort_unstable();
    lines.dedup();
    let tree = php_ast::parse(content)?;
    let root = tree.root_node();
    let names = Names::of(root, content);
    let classes = FileClasses {
        root,
        src: content,
        names: &names,
        declared: OnceCell::new(),
        index: classes,
    };
    let spans_a_line = |node: Node| {
        let first = lines.partition_point(|l| *l < php_ast::line(node));
        lines.get(first).is_some_and(|l| *l <= php_ast::end_line(node))
    };
    let mut found = Vec::new();
    // Each node with the class `$this` stands for in it: none outside classes and in anonymous ones.
    let mut stack: Vec<(Node, Rc<str>)> = vec![(root, Rc::from(""))];
    while let Some((node, class)) = stack.pop() {
        if !spans_a_line(node) {
            continue;
        }
        let class = match node.kind() {
            "anonymous_class" => Rc::from(""),
            kind if php_ast::CLASS_LIKE_KINDS.contains(&kind) => {
                Rc::from(php_model::declared_fqn(node, content, &names).unwrap_or_default())
            }
            _ => class,
        };
        let named = matches!(
            node.kind(),
            "member_call_expression" | "nullsafe_member_call_expression" | "scoped_call_expression"
        ) && node.child_by_field_name("name").is_some_and(|n| {
            lines.binary_search(&php_ast::line(n)).is_ok()
                && php_ast::text(n, content).eq_ignore_ascii_case(method)
        });
        if named {
            if let Some(site) = Ctx::new(content, &names, &class, &classes).call_site(node) {
                found.push(site);
            }
        }
        let mut cursor = node.walk();
        let children: Vec<Node> = node.children(&mut cursor).collect();
        stack.extend(children.into_iter().map(|child| (child, class.clone())));
    }
    found.sort_by_key(|site| (site.name_line, site.name_column));
    Ok(found)
}

/// The classes of a file being read, from its own syntax tree, before those of the index: the
/// file need not be parsed again for its own class.
struct FileClasses<'t> {
    root: Node<'t>,
    src: &'t str,
    names: &'t Names,
    declared: OnceCell<Vec<Rc<ClassModel>>>,
    index: &'t dyn Classes,
}

impl Classes for FileClasses<'_> {
    fn class(&self, fqn: &str) -> Option<Rc<ClassModel>> {
        let declared = self.declared.get_or_init(|| {
            php_model::class_models_in(self.root, self.src, self.names)
                .into_iter()
                .map(Rc::new)
                .collect()
        });
        declared
            .iter()
            .find(|c| c.fqn.eq_ignore_ascii_case(fqn))
            .cloned()
            .or_else(|| self.index.class(fqn))
    }
}

/// The method `name` a type has: declared in the class, a trait it uses, a parent, or — for an
/// abstract class or an interface — an interface. Returns the declaring class with it.
pub fn find_method(
    classes: &dyn Classes,
    fqn: &str,
    name: &str,
) -> Option<(Rc<ClassModel>, MethodModel)> {
    let mut seen = HashSet::new();
    find_method_in(classes, fqn, name, &mut seen)
}

fn find_method_in(
    classes: &dyn Classes,
    fqn: &str,
    name: &str,
    seen: &mut HashSet<String>,
) -> Option<(Rc<ClassModel>, MethodModel)> {
    if !seen.insert(fqn.to_ascii_lowercase()) {
        return None;
    }
    let class = classes.class(fqn)?;
    if let Some(method) = class.method(name) {
        return Some((class.clone(), method.clone()));
    }
    let inherited = class
        .traits
        .iter()
        .chain(class.parent.iter())
        .chain(class.interfaces.iter())
        .cloned()
        .collect::<Vec<_>>();
    inherited
        .iter()
        .find_map(|next| find_method_in(classes, next, name, seen))
}

/// The declaration stating what `method` returns: the method itself or, for an override leaving
/// it open (no type, `{@inheritdoc}`), the nearest overridden one that does not.
fn stating_return(
    classes: &dyn Classes,
    declaring: Rc<ClassModel>,
    method: MethodModel,
) -> (Rc<ClassModel>, MethodModel) {
    let mut seen = HashSet::new();
    let mut current = (declaring, method);
    while current.1.returns_any
        && current.1.returns_class_of_param.is_none()
        && seen.insert(current.0.fqn.to_ascii_lowercase())
    {
        let (class, method) = &current;
        let overridden = class
            .traits
            .iter()
            .chain(&class.parent)
            .chain(&class.interfaces)
            .find_map(|next| find_method(classes, next, &method.name));
        match overridden {
            Some(next) => current = next,
            None => break,
        }
    }
    current
}

/// Type of property `$name` on `fqn`, looking through traits and parents.
fn property_type(classes: &dyn Classes, fqn: &str, name: &str) -> Option<String> {
    let mut seen = HashSet::new();
    let mut queue = vec![fqn.to_string()];
    while let Some(current) = queue.pop() {
        if !seen.insert(current.to_ascii_lowercase()) {
            continue;
        }
        let Some(class) = classes.class(&current) else {
            continue;
        };
        if let Some(t) = class.properties.get(name) {
            return match t {
                TypeRef::Class(c) => Some(c.clone()),
                TypeRef::SelfType => Some(class.fqn.clone()),
                TypeRef::Static => Some(fqn.to_string()),
            };
        }
        queue.extend(class.traits.iter().cloned());
        queue.extend(class.parent.iter().cloned());
    }
    None
}

struct Ctx<'a> {
    src: &'a str,
    names: &'a Names,
    class: String,
    /// What `class` extends, read when `parent` is first met.
    parent: OnceCell<Option<String>>,
    classes: &'a dyn Classes,
}

/// A type and what stated it.
#[derive(Debug, Clone)]
struct Ty {
    class: String,
    by: &'static str,
    /// It rests on a `Foo::class` guess: the guess itself or a type read further off it.
    guessed: bool,
}

impl Ty {
    fn stated(class: String, by: &'static str) -> Ty {
        Ty { class, by, guessed: false }
    }

    /// A type read off `owner`'s: read off a guess, it rests on the guess too.
    fn read_off(owner: &Ty, class: String, by: &'static str) -> Ty {
        Ty { class, by, guessed: owner.guessed }
    }
}

type Typed = Option<Ty>;

/// What stated the class of a sole `Foo::class` argument: a guess, which counts only when the
/// class has the method called on it.
const GUESS: &str = "class-string";

const FUNCTION_LIKE: [&str; 4] = [
    "method_declaration",
    "function_definition",
    "anonymous_function",
    "arrow_function",
];

/// Written like calls, but language constructs, not functions.
const LANGUAGE_CONSTRUCTS: [&str; 8] = [
    "isset", "empty", "unset", "eval", "exit", "die", "list", "array",
];

const CALL_KINDS: [&str; 5] = [
    "member_call_expression",
    "nullsafe_member_call_expression",
    "scoped_call_expression",
    "object_creation_expression",
    "function_call_expression",
];

impl<'a> Ctx<'a> {
    /// `this_class` is the class `$this` stands for; empty outside classes.
    fn new(src: &'a str, names: &'a Names, this_class: &str, classes: &'a dyn Classes) -> Self {
        Ctx {
            src,
            names,
            class: this_class.to_string(),
            parent: OnceCell::new(),
            classes,
        }
    }

    fn parent(&self) -> Option<String> {
        self.parent
            .get_or_init(|| {
                self.own_class()
                    .and_then(|c| self.classes.class(&c))
                    .and_then(|c| c.parent.clone())
            })
            .clone()
    }

    fn text(&self, node: Node) -> &str {
        php_ast::text(node, self.src)
    }

    fn call_site(&self, node: Node) -> Option<CallSite> {
        let (kind, name_node, receiver, typed, arguments) = match node.kind() {
            "member_call_expression" | "nullsafe_member_call_expression" => {
                let object = node.child_by_field_name("object")?;
                let name = node.child_by_field_name("name")?;
                if name.kind() != "name" {
                    return None; // `$this->$method()`: no name to follow
                }
                (
                    "method",
                    name,
                    self.text(object).to_string(),
                    self.type_of(object),
                    node.child_by_field_name("arguments"),
                )
            }
            "scoped_call_expression" => {
                let scope = node.child_by_field_name("scope")?;
                let name = node.child_by_field_name("name")?;
                if name.kind() != "name" {
                    return None;
                }
                (
                    "static",
                    name,
                    self.text(scope).to_string(),
                    self.scope_type(scope),
                    node.child_by_field_name("arguments"),
                )
            }
            "object_creation_expression" => {
                let class = php_ast::named_children(node).into_iter().find(|n| {
                    matches!(n.kind(), "name" | "qualified_name" | "relative_name")
                })?;
                (
                    "new",
                    class,
                    self.text(class).to_string(),
                    self.class_name_type(class).map(|t| Ty::stated(t, "new")),
                    php_ast::named_children(node)
                        .into_iter()
                        .find(|n| n.kind() == "arguments"),
                )
            }
            "function_call_expression" => {
                let function = node.child_by_field_name("function")?;
                if !matches!(function.kind(), "name" | "qualified_name") {
                    return None;
                }
                let written = self.text(function);
                // `\count()` is the global built-in written fully qualified.
                let global = written.strip_prefix('\\').unwrap_or(written);
                let lower = global.to_ascii_lowercase();
                if !global.contains('\\')
                    && (super::treesitter::php::BUILTIN_FUNCTIONS.contains(lower.as_str())
                        || LANGUAGE_CONSTRUCTS.contains(&lower.as_str()))
                {
                    return None;
                }
                (
                    "function",
                    function,
                    String::new(),
                    None,
                    node.child_by_field_name("arguments"),
                )
            }
            _ => return None,
        };
        let method = match kind {
            "new" => "__construct".to_string(),
            _ => self.text(name_node).trim_start_matches('\\').to_string(),
        };
        let typed = typed
            .filter(|t| t.by != GUESS || find_method(self.classes, &t.class, &method).is_some());
        let (constants, classes) = arguments
            .map(|a| self.argument_constants(a))
            .unwrap_or_default();
        let (receiver_type, resolved_by, guessed) = match typed {
            Some(t) => (Some(t.class), t.by, t.guessed),
            None => (None, if kind == "function" { "function" } else { "unknown" }, false),
        };
        Some(CallSite {
            line: php_ast::line(node),
            name_line: php_ast::line(name_node),
            name_column: name_node.start_position().column,
            kind,
            method,
            receiver,
            receiver_type,
            resolved_by,
            guessed,
            constants,
            classes,
        })
    }

    /// `self`, `static`, `parent`, or a class name before `::`.
    fn scope_type(&self, scope: Node) -> Typed {
        match scope.kind() {
            "relative_scope" => match self.text(scope).to_ascii_lowercase().as_str() {
                "self" => self.own_class().map(|c| Ty::stated(c, "self")),
                "static" => self.own_class().map(|c| Ty::stated(c, "static")),
                "parent" => self.parent().map(|p| Ty::stated(p, "parent")),
                _ => None,
            },
            "name" | "qualified_name" | "relative_name" => {
                self.class_name_type(scope).map(|t| Ty::stated(t, "class"))
            }
            _ => self.type_of(scope),
        }
    }

    fn class_name_type(&self, name: Node) -> Option<String> {
        let written = self.text(name);
        match written.to_ascii_lowercase().as_str() {
            "self" | "static" => self.own_class(),
            "parent" => self.parent(),
            _ => Some(self.names.resolve_class(written, name.start_byte())),
        }
    }

    /// Type of an expression, as far as the code states it.
    fn type_of(&self, expr: Node) -> Typed {
        match expr.kind() {
            "variable_name" => {
                let var = self.text(expr).trim_start_matches('$');
                if var == "this" {
                    return self.own_class().map(|c| Ty::stated(c, "this"));
                }
                self.variable_type(var, expr)
            }
            "parenthesized_expression" => self.type_of(php_ast::named_children(expr).into_iter().next()?),
            "object_creation_expression" => {
                let class = php_ast::named_children(expr).into_iter().find(|n| {
                    matches!(n.kind(), "name" | "qualified_name" | "relative_name")
                })?;
                self.class_name_type(class).map(|t| Ty::stated(t, "new"))
            }
            "member_access_expression" | "nullsafe_member_access_expression" => {
                let owner = self.type_of(expr.child_by_field_name("object")?)?;
                let name = expr.child_by_field_name("name")?;
                property_type(self.classes, &owner.class, self.text(name))
                    .map(|t| Ty::read_off(&owner, t, "property"))
            }
            "member_call_expression" | "nullsafe_member_call_expression" => {
                let owner = self.type_of(expr.child_by_field_name("object")?);
                self.return_type(owner, expr)
            }
            "scoped_call_expression" => {
                let owner = self.scope_type(expr.child_by_field_name("scope")?);
                self.return_type(owner, expr)
            }
            "class_constant_access_expression" => {
                // `Status::Active`: an enum case is an instance of its enum.
                let parts = php_ast::named_children(expr);
                let (scope, member) = (parts.first()?, parts.get(1)?);
                let owner = self.scope_type(*scope)?;
                let class = self.classes.class(&owner.class)?;
                let case = self.text(*member);
                class
                    .cases
                    .iter()
                    .any(|c| c.name == case)
                    .then(|| Ty::read_off(&owner, class.fqn.clone(), "enum"))
            }
            "clone_expression" => self.type_of(php_ast::named_children(expr).into_iter().next()?),
            "binary_expression" => {
                let op = expr.child_by_field_name("operator")?;
                if self.text(op) != "??" {
                    return None;
                }
                self.type_of(expr.child_by_field_name("left")?)
                    .or_else(|| self.type_of(expr.child_by_field_name("right")?))
            }
            _ => None,
        }
    }

    /// The type a method call on `owner` returns: the declared one (an override leaving it open
    /// declares what the overridden method does); when the declaration leaves it open or the
    /// method is not found, the class of a sole `Foo::class` argument.
    fn return_type(&self, owner: Typed, call: Node) -> Typed {
        let name = call.child_by_field_name("name").filter(|n| n.kind() == "name")?;
        let found = owner.and_then(|owner| {
            find_method(self.classes, &owner.class, self.text(name)).map(|found| (owner, found))
        });
        if let Some((owner, (declaring, method))) = found {
            let (declaring, method) = stating_return(self.classes, declaring, method);
            if let Some(position) = method.returns_class_of_param {
                let argument = call
                    .child_by_field_name("arguments")
                    .map(php_ast::named_children)
                    .and_then(|args| args.into_iter().nth(position));
                if let Some(class) = argument.and_then(|a| self.class_string(a)) {
                    return Some(Ty::read_off(&owner, class, "template"));
                }
            }
            if let Some(t) = &method.returns {
                let t = match t {
                    TypeRef::Class(c) => c.clone(),
                    TypeRef::SelfType => declaring.fqn.clone(),
                    TypeRef::Static => owner.class.clone(),
                };
                return Some(Ty::read_off(&owner, t, "return"));
            }
            if !method.returns_any {
                return None;
            }
        }
        self.sole_class_argument(call).map(|class| Ty { class, by: GUESS, guessed: true })
    }

    /// `Foo` of a call whose only argument is `Foo::class`.
    fn sole_class_argument(&self, call: Node) -> Option<String> {
        let arguments = call.child_by_field_name("arguments")?;
        match php_ast::named_children(arguments).as_slice() {
            [only] if only.kind() == "argument" => self.class_string(*only),
            _ => None,
        }
    }

    /// `Foo::class` in an argument.
    fn class_string(&self, argument: Node) -> Option<String> {
        let expr = php_ast::named_children(argument).into_iter().next()?;
        if expr.kind() != "class_constant_access_expression" {
            return None;
        }
        let parts = php_ast::named_children(expr);
        let (scope, member) = (parts.first()?, parts.get(1)?);
        if !self.text(*member).eq_ignore_ascii_case("class") {
            return None;
        }
        self.scope_type(*scope).map(|t| t.class)
    }

    /// Type of `$var` at `at`: the latest binding before it in the enclosing function — a
    /// typed parameter, an assignment, `/** @var */`, `catch` — or, inside a closure or an
    /// arrow function, in the code around it.
    fn variable_type(&self, var: &str, at: Node) -> Typed {
        let mut scope = enclosing_function(at)?;
        let mut position = at.start_byte();
        loop {
            if let Some(found) = self.binding_in(scope, var, position) {
                return found;
            }
            let captures = match scope.kind() {
                "arrow_function" => true,
                "anonymous_function" => closure_captures(scope, var, self.src),
                _ => false,
            };
            if !captures {
                return None;
            }
            position = scope.start_byte();
            scope = enclosing_function(scope)?;
        }
    }

    /// `Some(type)` when `function` binds `$var` before `position` (the type itself may be
    /// unknown), `None` when it does not. The latest binding that holds whichever branches run
    /// counts together with the later ones inside branches that have ended: their types must
    /// agree, or the type is unknown. Assigning `null` agrees with any type.
    fn binding_in(&self, function: Node, var: &str, position: usize) -> Option<Typed> {
        let mut bindings: Vec<Binding> = Vec::new();
        let mut bind = |node: Node, typed: Typed, null: bool| {
            bindings.push(Binding {
                at: node.start_byte(),
                holds: holds_at(node, function, position),
                null,
                typed,
            });
        };
        if let Some(params) = function.child_by_field_name("parameters") {
            for param in php_ast::named_children(params) {
                let named = param
                    .child_by_field_name("name")
                    .is_some_and(|n| self.text(n).trim_start_matches('$') == var);
                if named {
                    let typed = param
                        .child_by_field_name("type")
                        .and_then(|t| php_model::type_ref(t, self.src, self.names))
                        .and_then(|t| self.concrete(t))
                        .map(|t| Ty::stated(t, "param"));
                    bind(param, typed, false);
                }
            }
        }
        let body = function.child_by_field_name("body")?;
        let mut stack = vec![body];
        while let Some(node) = stack.pop() {
            if node.start_byte() >= position {
                continue;
            }
            if node != body && FUNCTION_LIKE.contains(&node.kind()) {
                continue; // a closure binds its own variables
            }
            match node.kind() {
                "assignment_expression" | "reference_assignment_expression"
                    if node.end_byte() <= position =>
                {
                    if let Some(left) = node.child_by_field_name("left") {
                        if left.kind() == "variable_name" && self.var_name(left) == var {
                            let right = node.child_by_field_name("right");
                            let typed = self
                                .documented_statement_type(node, var)
                                .or_else(|| self.type_of(right?));
                            bind(node, typed, right.is_some_and(|r| r.kind() == "null"));
                        } else if binds_in_list(left, var, self.src) {
                            bind(node, None, false);
                        }
                    }
                }
                "foreach_statement" => {
                    if foreach_binds(node, var, self.src) {
                        let typed = self.documented_statement_type(node, var);
                        bind(node, typed, false);
                    }
                }
                "if_statement" => {
                    if let Some(narrowed) = self.instanceof_narrowing(node, var, position) {
                        bind(node, Some(Ty::stated(narrowed, "instanceof")), false);
                    }
                }
                "catch_clause" => {
                    let named = node
                        .child_by_field_name("name")
                        .is_some_and(|n| self.var_name(n) == var);
                    if named {
                        let typed = node.child_by_field_name("type").and_then(|types| {
                            let list = php_ast::named_children(types);
                            match list.as_slice() {
                                [only] => php_model::type_ref(*only, self.src, self.names)
                                    .and_then(|t| self.concrete(t))
                                    .map(|t| Ty::stated(t, "catch")),
                                _ => None,
                            }
                        });
                        bind(node, typed, false);
                    }
                }
                "comment" => {
                    let text = self.text(node);
                    if text.starts_with("/**") && text.contains(&format!("${var}")) {
                        if let Some(t) =
                            php_model::doc_var_type(text, Some(var), node.start_byte(), self.names)
                        {
                            if let Some(t) = self.concrete(t) {
                                bind(node, Some(Ty::stated(t, "@var")), false);
                            }
                        }
                    }
                }
                _ => {}
            }
            let mut cursor = node.walk();
            let children: Vec<Node> = node.children(&mut cursor).collect();
            stack.extend(children.into_iter().rev());
        }
        bindings.sort_by_key(|b| b.at);
        let from = bindings.iter().rposition(|b| b.holds).unwrap_or(0);
        let reaching = bindings.get(from..).filter(|r| !r.is_empty())?;
        let stated: Vec<&Typed> = reaching.iter().filter(|b| !b.null).map(|b| &b.typed).collect();
        let Some(Some(last)) = stated.last().copied() else {
            return Some(None);
        };
        let agree = stated
            .iter()
            .all(|s| s.as_ref().is_some_and(|t| t.class.eq_ignore_ascii_case(&last.class)));
        if !agree {
            return Some(None);
        }
        let guessed = stated.iter().any(|s| s.as_ref().is_some_and(|t| t.guessed));
        Some(Some(Ty { guessed, ..last.clone() }))
    }

    /// The class an `if` narrows `$var` to at `position`: inside `if ($var instanceof Foo) {…}`,
    /// or after a guard `if (!$var instanceof Foo) { return; }` that always leaves.
    fn instanceof_narrowing(&self, if_node: Node, var: &str, position: usize) -> Option<String> {
        let condition = if_node.child_by_field_name("condition")?;
        let mut expr = php_ast::named_children(condition).into_iter().next()?;
        let mut negated = false;
        loop {
            match expr.kind() {
                "parenthesized_expression" => {
                    expr = php_ast::named_children(expr).into_iter().next()?;
                }
                "unary_op_expression" if self.text(expr).trim_start().starts_with('!') => {
                    negated = !negated;
                    expr = php_ast::named_children(expr).into_iter().next()?;
                }
                _ => break,
            }
        }
        if expr.kind() != "binary_expression"
            || expr
                .child_by_field_name("operator")
                .is_none_or(|op| op.kind() != "instanceof")
        {
            return None;
        }
        let left = expr.child_by_field_name("left")?;
        if left.kind() != "variable_name" || self.var_name(left) != var {
            return None;
        }
        let right = expr.child_by_field_name("right")?;
        if !matches!(right.kind(), "name" | "qualified_name" | "relative_name") {
            return None;
        }
        let class = self.class_name_type(right)?;
        let body = if_node.child_by_field_name("body")?;
        let inside = body.start_byte() <= position && position < body.end_byte();
        let after_guard = negated && if_node.end_byte() <= position && always_leaves(body);
        ((!negated && inside) || after_guard).then_some(class)
    }

    /// `/** @var Foo $x */` right above the statement holding `node`.
    fn documented_statement_type(&self, node: Node, var: &str) -> Typed {
        let mut statement = node;
        while let Some(parent) = statement.parent() {
            if statement.kind().ends_with("_statement") {
                break;
            }
            statement = parent;
        }
        let doc = php_model::doc_before(statement, self.src)?;
        let t = php_model::doc_var_type(doc, Some(var), statement.start_byte(), self.names)?;
        self.concrete(t).map(|t| Ty::stated(t, "@var"))
    }

    fn concrete(&self, t: TypeRef) -> Option<String> {
        match t {
            TypeRef::Class(c) => Some(c),
            TypeRef::SelfType | TypeRef::Static => self.own_class(),
        }
    }

    /// The class `$this`, `self::` and `static::` stand for; none in code outside a class.
    fn own_class(&self) -> Option<String> {
        (!self.class.is_empty()).then(|| self.class.clone())
    }

    fn var_name<'s>(&'s self, node: Node) -> &'s str {
        self.text(node).trim_start_matches('$')
    }

    /// Class constants and `Foo::class` among the arguments, not inside nested calls or closures.
    fn argument_constants(&self, arguments: Node) -> (Vec<ConstRef>, Vec<String>) {
        let mut constants = Vec::new();
        let mut classes = Vec::new();
        let mut stack: Vec<Node> = php_ast::named_children(arguments);
        while let Some(node) = stack.pop() {
            if CALL_KINDS.contains(&node.kind()) || FUNCTION_LIKE.contains(&node.kind()) {
                continue;
            }
            if node.kind() == "class_constant_access_expression" {
                let parts = php_ast::named_children(node);
                if let (Some(scope), Some(member)) = (parts.first(), parts.get(1)) {
                    let member = self.text(*member);
                    if let Some(owner) = self.scope_type(*scope).map(|t| t.class) {
                        if member.eq_ignore_ascii_case("class") {
                            classes.push(owner);
                        } else {
                            let written_scope = match scope.kind() {
                                "relative_scope" => php_ast::short_name(&owner).to_string(),
                                _ => self.text(*scope).trim_start_matches('\\').to_string(),
                            };
                            constants.push(ConstRef {
                                written: format!("{written_scope}::{member}"),
                                fqn: format!("{owner}::{member}"),
                            });
                        }
                    }
                }
                continue;
            }
            stack.extend(php_ast::named_children(node));
        }
        constants.reverse();
        classes.reverse();
        (constants, classes)
    }
}

/// A block whose last statement returns, throws, breaks or continues.
fn always_leaves(body: Node) -> bool {
    let last = if body.kind() == "compound_statement" {
        php_ast::named_children(body).into_iter().last()
    } else {
        Some(body)
    };
    last.is_some_and(|statement| match statement.kind() {
        "return_statement" | "break_statement" | "continue_statement" => true,
        "expression_statement" => php_ast::named_children(statement)
            .first()
            .is_some_and(|e| matches!(e.kind(), "throw_expression" | "exit_statement")),
        _ => false,
    })
}

/// A binding of a variable met on the way to where it is used.
struct Binding {
    at: usize,
    /// It runs whenever the use is reached, as far as branches go.
    holds: bool,
    /// `$var = null`.
    null: bool,
    typed: Typed,
}

/// Whether `node` runs whenever `position` in `function` is reached, as far as branches go:
/// each `if` arm, loop body, `catch`, `case`, `match` arm, `?:` arm or right side of `&&`,
/// `||`, `??` holding `node` holds `position` too.
fn holds_at(node: Node, function: Node, position: usize) -> bool {
    let mut child = node;
    while child != function {
        let Some(parent) = child.parent() else {
            break;
        };
        let holds_position = child.start_byte() <= position && position < child.end_byte();
        if !holds_position && is_branch(parent, child) {
            return false;
        }
        child = parent;
    }
    true
}

/// `child` runs only on some paths through `parent`.
fn is_branch(parent: Node, child: Node) -> bool {
    let is = |field: &str| parent.child_by_field_name(field) == Some(child);
    match parent.kind() {
        "if_statement" | "conditional_expression" => !is("condition"),
        "while_statement" | "foreach_statement" => is("body"),
        "for_statement" => is("body") || is("update"),
        "try_statement" => child.kind() == "catch_clause",
        "switch_block" | "match_block" => true,
        "binary_expression" => {
            is("right")
                && parent
                    .child_by_field_name("operator")
                    .is_some_and(|op| matches!(op.kind(), "&&" | "||" | "??" | "and" | "or"))
        }
        _ => false,
    }
}

fn enclosing_function(node: Node) -> Option<Node> {
    let mut current = node.parent();
    while let Some(n) = current {
        if FUNCTION_LIKE.contains(&n.kind()) {
            return Some(n);
        }
        current = n.parent();
    }
    None
}

fn closure_captures(closure: Node, var: &str, src: &str) -> bool {
    php_ast::named_children(closure)
        .into_iter()
        .filter(|c| c.kind() == "anonymous_function_use_clause")
        .any(|clause| {
            let mut stack = vec![clause];
            while let Some(n) = stack.pop() {
                if n.kind() == "variable_name" && php_ast::text(n, src).trim_start_matches('$') == var {
                    return true;
                }
                stack.extend(php_ast::named_children(n));
            }
            false
        })
}

fn foreach_binds(foreach: Node, var: &str, src: &str) -> bool {
    // The iterated expression is the first named child; the bindings follow `as`.
    php_ast::named_children(foreach)
        .into_iter()
        .skip(1)
        .filter(|n| n.kind() != "compound_statement" && Some(*n) != foreach.child_by_field_name("body"))
        .any(|n| binds_in_list(n, var, src) || (n.kind() == "variable_name" && php_ast::text(n, src).trim_start_matches('$') == var))
}

/// `$var` appears as a target inside a destructuring or a `foreach` binding.
fn binds_in_list(node: Node, var: &str, src: &str) -> bool {
    let mut stack = vec![node];
    while let Some(n) = stack.pop() {
        if n.kind() == "variable_name" && php_ast::text(n, src).trim_start_matches('$') == var {
            return true;
        }
        if CALL_KINDS.contains(&n.kind()) {
            continue;
        }
        stack.extend(php_ast::named_children(n));
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    struct Fixture(HashMap<String, Rc<ClassModel>>);

    impl Fixture {
        fn of(files: &[&str]) -> Fixture {
            let mut map = HashMap::new();
            for content in files {
                for model in php_model::class_models(content).unwrap() {
                    map.insert(model.fqn.to_ascii_lowercase(), Rc::new(model));
                }
            }
            Fixture(map)
        }
    }

    impl Classes for Fixture {
        fn class(&self, fqn: &str) -> Option<Rc<ClassModel>> {
            self.0.get(&fqn.to_ascii_lowercase()).cloned()
        }
    }

    const BRIDGE_BASE: &str = r#"<?php
namespace Share;
abstract class AbstractBridge
{
    /**
     * @template T of HandlerInterface
     * @param class-string<T> $handlerClass
     * @return T
     */
    protected static function getHandler(string $handlerClass): HandlerInterface {}
}
"#;

    const HANDLER: &str = r#"<?php
namespace Basket;
use Share\DispatcherInterface;
use Share\Enum\EntityType;
final readonly class ChangedHandler
{
    public function __construct(private DispatcherInterface $dispatcher) {}
    public function handle(Event $event): void
    {
        $this->dispatcher->dispatchPreferSync(
            $fuserId,
            EntityType::BASKET_SUMMARY,
            ['siteId' => $siteId],
        );
    }
}
"#;

    const DISPATCHER: &str = "<?php\nnamespace Share;\ninterface DispatcherInterface { public function dispatchPreferSync(int $id, $type, array $ctx = []): void; }\n";

    fn calls(fixture: &Fixture, content: &str, class: &str, method: &str) -> Vec<CallSite> {
        method_calls(content, class, method, class, fixture).unwrap().unwrap().calls
    }

    #[test]
    fn bridge_resolves_handler_by_var_doc_and_by_class_string_template() {
        let with_doc = r#"<?php
namespace Basket;
use Share\AbstractBridge;
final class Bridge extends AbstractBridge
{
    public static function onSaved(Event $event): void
    {
        /** @var ChangedHandler $handler */
        $handler = self::getHandler(ChangedHandler::class);
        $handler->handle($event);
    }
    public static function onDeleted(Event $event): void
    {
        $handler = self::getHandler(ChangedHandler::class);
        $handler->handle($event);
    }
}
"#;
        let fixture = Fixture::of(&[BRIDGE_BASE, HANDLER, with_doc]);
        let saved = calls(&fixture, with_doc, "Basket\\Bridge", "onSaved");
        assert_eq!(saved[0].method, "getHandler");
        assert_eq!(saved[0].receiver_type.as_deref(), Some("Basket\\Bridge"));
        assert_eq!(saved[0].classes, vec!["Basket\\ChangedHandler"]);
        assert_eq!(saved[1].method, "handle");
        assert_eq!(saved[1].receiver_type.as_deref(), Some("Basket\\ChangedHandler"));
        assert_eq!(saved[1].resolved_by, "@var");
        assert_eq!(saved[1].line, 10);

        let deleted = calls(&fixture, with_doc, "Basket\\Bridge", "onDeleted");
        assert_eq!(deleted[1].receiver_type.as_deref(), Some("Basket\\ChangedHandler"));
        assert_eq!(deleted[1].resolved_by, "template");
    }

    #[test]
    fn multiline_call_through_promoted_property_carries_its_constants() {
        let fixture = Fixture::of(&[HANDLER, DISPATCHER]);
        let sites = calls(&fixture, HANDLER, "Basket\\ChangedHandler", "handle");
        assert_eq!(sites.len(), 1);
        let call = &sites[0];
        assert_eq!(call.line, 10);
        assert_eq!(call.receiver_type.as_deref(), Some("Share\\DispatcherInterface"));
        assert_eq!(call.resolved_by, "property");
        assert_eq!(
            call.constants,
            vec![ConstRef {
                written: "EntityType::BASKET_SUMMARY".into(),
                fqn: "Share\\Enum\\EntityType::BASKET_SUMMARY".into()
            }]
        );
    }

    #[test]
    fn variable_types_follow_the_latest_binding() {
        let src = r#"<?php
namespace App;
class Svc
{
    public function run(Repo $repo, array $items): void
    {
        $repo->find(1);
        $made = new Maker();
        $made->make();
        foreach ($items as $made) {
            $made->unknown();
        }
        try {} catch (Failure $e) { $e->report(); }
        $fn = function () use ($repo) { $repo->inner(); };
        $arrow = fn() => $repo->arrow();
        $repo = $this->other();
        $repo->afterReassign();
    }
}
"#;
        let fixture = Fixture::of(&[src]);
        let sites = calls(&fixture, src, "App\\Svc", "run");
        let by_method = |m: &str| sites.iter().find(|s| s.method == m).unwrap();
        assert_eq!(by_method("find").resolved_by, "param");
        assert_eq!(by_method("make").receiver_type.as_deref(), Some("App\\Maker"));
        assert_eq!(by_method("unknown").receiver_type, None);
        assert_eq!(by_method("report").receiver_type.as_deref(), Some("App\\Failure"));
        assert_eq!(by_method("inner").receiver_type.as_deref(), Some("App\\Repo"));
        assert_eq!(by_method("arrow").receiver_type.as_deref(), Some("App\\Repo"));
        assert_eq!(by_method("afterReassign").receiver_type, None);
        assert_eq!(by_method("other").receiver_type.as_deref(), Some("App\\Svc"));
    }

    #[test]
    fn return_types_chain_and_static_returns_the_receiver() {
        let src = r#"<?php
namespace App;
class Builder
{
    public function with(): static { return $this; }
    public function repo(): Repo {}
    public function run(): void
    {
        $this->with()->repo()->save();
        (new Builder())->with()->done();
        parent::boot();
    }
}
"#;
        let fixture = Fixture::of(&[src]);
        let sites = calls(&fixture, src, "App\\Builder", "run");
        let by_method = |m: &str| sites.iter().find(|s| s.method == m).unwrap();
        assert_eq!(by_method("save").receiver_type.as_deref(), Some("App\\Repo"));
        assert_eq!(by_method("save").resolved_by, "return");
        assert_eq!(by_method("done").receiver_type.as_deref(), Some("App\\Builder"));
        assert_eq!(by_method("boot").receiver_type, None, "no parent declared");
        assert!(sites.iter().any(|s| s.kind == "new" && s.receiver == "Builder"));
    }

    #[test]
    fn a_trait_method_reads_this_as_the_class_using_the_trait() {
        let src = r#"<?php
namespace App;
trait Notifies
{
    public function notify(): void
    {
        $this->send();
        self::format();
    }
}
final class Mailer
{
    use Notifies;
    public function send(): void {}
    public static function format(): string { return ''; }
}
"#;
        let fixture = Fixture::of(&[src]);
        let sites = method_calls(src, "App\\Notifies", "notify", "App\\Mailer", &fixture)
            .unwrap()
            .unwrap()
            .calls;
        assert_eq!(sites[0].receiver_type.as_deref(), Some("App\\Mailer"));
        assert_eq!(sites[1].receiver_type.as_deref(), Some("App\\Mailer"));
        let (declaring, _) = find_method(&fixture, "App\\Mailer", "send").unwrap();
        assert_eq!(declaring.fqn, "App\\Mailer");
    }

    #[test]
    fn find_method_walks_traits_parents_and_interfaces() {
        let src = r#"<?php
namespace App;
trait Logs { public function log(): void {} }
interface Port { public function send(): void; }
abstract class Base implements Port { use Logs; public function boot(): void {} }
final class Impl extends Base {}
"#;
        let fixture = Fixture::of(&[src]);
        let (declaring, _) = find_method(&fixture, "App\\Impl", "log").unwrap();
        assert_eq!(declaring.fqn, "App\\Logs");
        let (declaring, _) = find_method(&fixture, "App\\Impl", "BOOT").unwrap();
        assert_eq!(declaring.fqn, "App\\Base");
        let (declaring, method) = find_method(&fixture, "App\\Impl", "send").unwrap();
        assert_eq!(declaring.fqn, "App\\Port");
        assert!(method.is_abstract);
    }

    #[test]
    fn instanceof_narrows_inside_the_if_and_after_a_guard_that_leaves() {
        let src = r#"<?php
namespace App;
class Svc
{
    public function run(Event $event): void
    {
        $entity = $event->getParameter('ENTITY');
        if (!$entity instanceof Item) {
            return;
        }
        $entity->guarded();
        $other = $event->getParameter('OTHER');
        if ($other instanceof Item) {
            $other->inside();
        }
        $other->outside();
        $third = $event->getParameter('THIRD');
        if (!$third instanceof Item) {
            $this->log();
        }
        $third->notGuarded();
    }
}
"#;
        let fixture = Fixture::of(&[src]);
        let sites = calls(&fixture, src, "App\\Svc", "run");
        let by_method = |m: &str| sites.iter().find(|s| s.method == m).unwrap();
        assert_eq!(by_method("guarded").receiver_type.as_deref(), Some("App\\Item"));
        assert_eq!(by_method("guarded").resolved_by, "instanceof");
        assert_eq!(by_method("inside").receiver_type.as_deref(), Some("App\\Item"));
        assert_eq!(by_method("outside").receiver_type, None);
        assert_eq!(by_method("notGuarded").receiver_type, None);
    }

    #[test]
    fn builtin_functions_are_skipped_project_functions_kept() {
        let src = "<?php\nclass A { public function f() { count([]); \\sprintf('%s', 1); isset($a); plural_form(1); \\App\\helper(); } }\n";
        let fixture = Fixture::of(&[src]);
        let sites = calls(&fixture, src, "A", "f");
        let names: Vec<&str> = sites.iter().map(|s| s.method.as_str()).collect();
        assert_eq!(names, vec!["plural_form", "App\\helper"]);
    }

    const LOCATOR: &str = r#"<?php
namespace Bitrix\Main\DI;
final class ServiceLocator
{
    public static function getInstance(): static {}
    public function get(string $id): mixed {}
    public function name(string $id): string {}
    public function service(string $id): Service {}
}
"#;

    const USE_CASE: &str = r#"<?php
namespace App\UseCase;
final class EnsureGuid
{
    public function execute(int $id): Guid {}
    public function uuid(): \Ramsey\Uuid\UuidInterface {}
}
interface Guid { public function toString(): string; }
"#;

    const USER: &str = "<?php\nnamespace App;\nclass User { public function name(): string {} }\n";

    #[test]
    fn a_sole_class_string_argument_types_an_open_result() {
        let src = r#"<?php
namespace App;
use App\UseCase\EnsureGuid;
use Bitrix\Main\DI\ServiceLocator;
final class Packet
{
    public function fill(ServiceLocator $locator, $em): void
    {
        ServiceLocator::getInstance()->get(EnsureGuid::class)->execute(1);
        ServiceLocator::getInstance()->get(EnsureGuid::class)
            ->execute(2);
        $locator->get(EnsureGuid::class)?->execute(3);
        $useCase = $locator->get(EnsureGuid::class);
        $useCase->execute(4);
        $this->container->get(EnsureGuid::class)->execute(5)->toString();
        $locator->get(EnsureGuid::class)->uuid()?->toUuid();
    }
}
"#;
        let fixture = Fixture::of(&[LOCATOR, USE_CASE, src]);
        let sites = calls(&fixture, src, "App\\Packet", "fill");
        let at = |method: &str, line: usize| {
            sites
                .iter()
                .find(|s| s.method == method && s.name_line == line)
                .unwrap_or_else(|| panic!("{method} at {line}: {sites:#?}"))
        };
        for line in [9, 11, 12, 14, 15] {
            let execute = at("execute", line);
            assert_eq!(execute.receiver_type.as_deref(), Some("App\\UseCase\\EnsureGuid"), "{line}");
            assert_eq!(execute.resolved_by, "class-string", "{line}");
        }
        let wrapped = at("execute", 11);
        assert_eq!(wrapped.line, 10, "the call starts where its receiver does");
        assert_eq!(wrapped.name_column, 14);
        // The declared type of `get` on a known receiver is `mixed`: the call itself stays typed.
        assert_eq!(at("get", 9).resolved_by, "return");
        let to_string = at("toString", 15);
        assert_eq!(to_string.receiver_type.as_deref(), Some("App\\UseCase\\Guid"));
        assert_eq!(to_string.resolved_by, "return");
        assert!(to_string.guessed, "read off a guess, it rests on it");
        assert!(!at("get", 9).guessed);
        // A class outside the index, read off a guess: what it declares is not checked.
        let uuid = at("toUuid", 16);
        assert_eq!(uuid.receiver_type.as_deref(), Some("Ramsey\\Uuid\\UuidInterface"));
        assert_eq!(uuid.resolved_by, "return");
    }

    #[test]
    fn a_class_string_argument_does_not_override_what_is_declared_or_missing() {
        let src = r#"<?php
namespace App;
use App\UseCase\EnsureGuid;
use Bitrix\Main\DI\ServiceLocator;
final class Packet
{
    public function fill(ServiceLocator $locator, $em): void
    {
        $locator->get(EnsureGuid::class)->missing();
        $locator->get(EnsureGuid::class, 'fallback')->execute(1);
        $locator->service(EnsureGuid::class)->execute(2);
        $locator->name(EnsureGuid::class)->execute(3);
        $em->getRepository(User::class)->find(4);
    }
}
"#;
        let fixture = Fixture::of(&[LOCATOR, USE_CASE, USER, src]);
        let sites = calls(&fixture, src, "App\\Packet", "fill");
        let on = |method: &str, line: usize| {
            sites
                .iter()
                .find(|s| s.method == method && s.name_line == line)
                .unwrap_or_else(|| panic!("{method} at {line}: {sites:#?}"))
        };
        assert_eq!(on("missing", 9).receiver_type, None, "EnsureGuid has no `missing`");
        assert_eq!(on("execute", 10).receiver_type, None, "two arguments");
        let declared = on("execute", 11);
        assert_eq!(declared.receiver_type.as_deref(), Some("Bitrix\\Main\\DI\\Service"));
        assert_eq!(declared.resolved_by, "return");
        assert_eq!(on("execute", 12).receiver_type, None, "`name` returns a string");
        assert_eq!(on("find", 13).receiver_type, None, "a repository of User is no User");
    }

    #[test]
    fn calls_named_reads_code_outside_classes_and_only_the_lines_asked() {
        let src = r#"<?php
use App\UseCase\EnsureGuid;
$locator = \Bitrix\Main\DI\ServiceLocator::getInstance();
$locator->get(EnsureGuid::class)->EXECUTE(1);
function run(): void { (new EnsureGuid())->execute(2); }
$anonymous = new class { public function f(): void { $this->execute(3); } };
$locator->get(EnsureGuid::class)->execute(4);
"#;
        let fixture = Fixture::of(&[LOCATOR, USE_CASE]);
        let sites = calls_named(src, "execute", &[6, 4, 5], &fixture).unwrap();
        let lines: Vec<usize> = sites.iter().map(|s| s.name_line).collect();
        assert_eq!(lines, vec![4, 5, 6]);
        assert_eq!(sites[0].receiver_type.as_deref(), Some("App\\UseCase\\EnsureGuid"));
        assert_eq!(sites[0].resolved_by, "class-string");
        assert_eq!(sites[0].name_column, src.lines().nth(3).unwrap().find("EXECUTE").unwrap());
        assert_eq!(sites[1].resolved_by, "new");
        assert_eq!(sites[2].receiver_type, None, "`$this` of an anonymous class names no class");
    }

    #[test]
    fn calls_named_reads_the_class_of_the_file_from_its_own_tree() {
        let src = r#"<?php
namespace App;
final class Holder
{
    public function __construct(private \App\UseCase\EnsureGuid $useCase) {}
    public function run(): void { $this->useCase->execute(1); }
}
"#;
        // The index knows the use case, not the holder.
        let fixture = Fixture::of(&[USE_CASE]);
        let sites = calls_named(src, "execute", &[6], &fixture).unwrap();
        assert_eq!(sites[0].receiver_type.as_deref(), Some("App\\UseCase\\EnsureGuid"));
        assert_eq!(sites[0].resolved_by, "property");
    }

    #[test]
    fn a_variable_bound_differently_in_branches_that_ended_is_unknown() {
        let src = r#"<?php
namespace App;
class Svc
{
    public function run(bool $c, Repo $repo): void
    {
        if ($c) { $svc = $this->a(); } else { $svc = $this->b(); }
        $svc->first();
        $kept = $this->a();
        if ($c) { $kept = $this->b(); $kept->inside(); }
        $kept->second();
        $item = null;
        if ($c) { $item = $this->a(); }
        $item?->third();
        $same = $this->a();
        foreach ([1] as $i) { $same = $this->a(); }
        $same->fourth();
        $c && ($cond = $this->b());
        $cond->fifth();
        /** @var A $svc */
        $svc->sixth();
    }
    public function a(): A {}
    public function b(): B {}
}
"#;
        let fixture = Fixture::of(&[src]);
        let sites = calls(&fixture, src, "App\\Svc", "run");
        let receiver = |m: &str| {
            let site = sites.iter().find(|s| s.method == m).unwrap();
            site.receiver_type.as_deref()
        };
        assert_eq!(receiver("first"), None, "A or B");
        assert_eq!(receiver("inside"), Some("App\\B"), "inside the branch the binding holds");
        assert_eq!(receiver("second"), None, "A, or B when the branch ran");
        assert_eq!(receiver("third"), Some("App\\A"), "`null` agrees with any type");
        assert_eq!(receiver("fourth"), Some("App\\A"), "a loop binding agreeing with the one before");
        assert_eq!(receiver("fifth"), Some("App\\B"), "the only binding there is");
        assert_eq!(receiver("sixth"), Some("App\\A"), "a `@var` after the branches settles it");
    }

    #[test]
    fn an_override_leaving_the_result_open_returns_what_the_overridden_method_declares() {
        let src = r#"<?php
namespace App;
abstract class Factory
{
    /** @return Product */
    abstract public function make(string $class);
}
final class SvcFactory extends Factory
{
    /** {@inheritdoc} */
    public function make(string $class) {}
}
/** @template-covariant T */
final class Box
{
    /** @return T */
    public function get(string $class) {}
}
final class Product { public function execute(): void {} }
final class Svc { public function execute(): void {} }
final class Client
{
    public function run(SvcFactory $factory, Box $box): void
    {
        $factory->make(Svc::class)->execute();
        $box->get(Svc::class)->execute();
    }
}
"#;
        let fixture = Fixture::of(&[src]);
        let sites = calls(&fixture, src, "App\\Client", "run");
        let executes: Vec<(Option<&str>, &str)> = sites
            .iter()
            .filter(|s| s.method == "execute")
            .map(|s| (s.receiver_type.as_deref(), s.resolved_by))
            .collect();
        assert_eq!(
            executes,
            vec![(Some("App\\Product"), "return"), (Some("App\\Svc"), "class-string")],
            "a covariant template is no class either"
        );
    }

    #[test]
    fn this_stands_for_the_class_as_declared() {
        let src = r#"<?php
namespace App;
trait Notifies { public function notify(): void { $this->send(); } }
final class Mailer { use Notifies; public function send(): void {} }
"#;
        let fixture = Fixture::of(&[src]);
        let sites = method_calls(src, "App\\Notifies", "notify", "app\\mailer", &fixture)
            .unwrap()
            .unwrap()
            .calls;
        assert_eq!(sites[0].receiver_type.as_deref(), Some("App\\Mailer"));
    }
}
