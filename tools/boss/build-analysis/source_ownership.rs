//! Lists the source files rustc would read for a set of crate roots.
//!
//! Reads `{"units": [{"id", "root", "test", "features", "only"}]}` on stdin,
//! with paths relative to the working directory, and writes each unit's
//! reachable files, plus a physical line count per file, on stdout. The
//! optional `only` list confines the walk to those files. It follows `mod`
//! items (external, inline and `#[path]`) and literal `include!`s, under the
//! unit's `cfg(test)` and feature set. Predicates it cannot decide are treated
//! as enabled. Module or include syntax it cannot follow is reported as an
//! error so that the caller can fail closed.
//!
//! The walk is over tokens rather than the syntax tree so that declarations
//! inside function bodies and macro arguments are seen too.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::str::FromStr;

use anyhow::{Context, Result};
use proc_macro2::{Delimiter, Group, TokenStream, TokenTree};
use serde::{Deserialize, Serialize};
use syn::punctuated::Punctuated;
use syn::{Expr, Lit, LitStr, Meta, Token};

#[derive(Deserialize)]
struct Request {
    units: Vec<Unit>,
}

#[derive(Deserialize)]
struct Unit {
    id: String,
    root: String,
    #[serde(default)]
    test: bool,
    #[serde(default)]
    features: BTreeSet<String>,
    /// The walk neither reports nor reads past a file outside this set.
    #[serde(default)]
    only: Option<BTreeSet<String>>,
}

#[derive(Serialize)]
struct Response {
    units: Vec<UnitFiles>,
    lines: BTreeMap<String, usize>,
}

#[derive(Default, Serialize)]
struct UnitFiles {
    id: String,
    files: BTreeSet<String>,
    /// Variables named by `include!(env!(..))`; the caller decides whether
    /// each one points at generated output.
    env_includes: BTreeSet<String>,
    errors: BTreeSet<String>,
}

struct Source {
    ops: Result<Vec<Op>, String>,
    lines: usize,
}

enum Op {
    InnerMeta(Meta),
    OuterMeta(Meta),
    ResetPending,
    SetInUse,
    MacroMod { body: Vec<Op> },
    ExternalMod { name: String },
    InlineMod { name: String, body: Vec<Op> },
    IncludeLiteral(String),
    IncludeEnv(String),
    IncludeInvalid,
    Group { is_brace: bool, ops: Vec<Op> },
    Error { message: String, gated_by_disabled: bool },
}

#[derive(Default)]
struct Sources(HashMap<PathBuf, Option<Rc<Source>>>);

impl Sources {
    fn load(&mut self, path: &Path) -> Option<Rc<Source>> {
        self.0
            .entry(path.to_path_buf())
            .or_insert_with(|| {
                let text = std::fs::read_to_string(path).ok()?;
                let lines = text.lines().count();
                // Leaf files with neither `mod` nor `include` cannot reach any
                // other file or emit any module/include error, so skip tokenizing.
                let ops = if !text.contains("mod") && !text.contains("include") {
                    Ok(Vec::new())
                } else {
                    TokenStream::from_str(&text)
                        .map(parse_ops)
                        .map_err(|error| error.to_string())
                };
                Some(Rc::new(Source { ops, lines }))
            })
            .clone()
    }
}

/// Where the declarations at one nesting level resolve from.
#[derive(Clone)]
struct Scope {
    file: PathBuf,
    /// Directory that holds the children of `mod name;`.
    child_dir: PathBuf,
    /// Directory that a `#[path]` attribute is relative to.
    path_base: PathBuf,
    /// Inside `mod $name { .. }`, where the two directories above are unknown.
    unnamed: bool,
}

struct Walker<'a> {
    unit: &'a Unit,
    sources: &'a mut Sources,
    lines: &'a mut BTreeMap<String, usize>,
    visited: BTreeSet<(PathBuf, bool)>,
    found: UnitFiles,
}

fn normalize(path: &Path) -> PathBuf {
    let mut parts: Vec<Component> = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir if matches!(parts.last(), Some(Component::Normal(_))) => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    parts.iter().collect()
}

fn parent(path: &Path) -> PathBuf {
    path.parent().map(Path::to_path_buf).unwrap_or_default()
}

fn literal(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Lit(expr) => match &expr.lit {
            Lit::Str(value) => Some(value.value()),
            _ => None,
        },
        _ => None,
    }
}

fn nested(meta: &syn::MetaList) -> Option<Vec<Meta>> {
    meta.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
        .ok()
        .map(|list| list.into_iter().collect())
}

/// Three-valued `cfg` evaluation; `None` means the predicate is not modelled.
fn evaluate(meta: &Meta, unit: &Unit) -> Option<bool> {
    match meta {
        Meta::Path(path) if path.is_ident("test") => Some(unit.test),
        Meta::NameValue(pair) if pair.path.is_ident("feature") => {
            literal(&pair.value).map(|name| unit.features.contains(&name))
        }
        Meta::List(list) => {
            let values: Vec<_> = nested(list)?.iter().map(|item| evaluate(item, unit)).collect();
            if list.path.is_ident("not") {
                values.first().copied().flatten().map(|value| !value)
            } else if list.path.is_ident("all") {
                if values.contains(&Some(false)) {
                    Some(false)
                } else {
                    values.iter().all(|v| *v == Some(true)).then_some(true)
                }
            } else if list.path.is_ident("any") {
                if values.contains(&Some(true)) {
                    Some(true)
                } else {
                    values.iter().all(|v| *v == Some(false)).then_some(false)
                }
            } else {
                None
            }
        }
        _ => None,
    }
}

/// The effect of the outer attributes preceding an item.
#[derive(Default)]
struct Attributes {
    disabled: bool,
    path: Option<String>,
}

impl Walker<'_> {
    fn error(&mut self, scope: &Scope, message: impl std::fmt::Display) {
        self.found.errors.insert(format!("{}: {message}", scope.file.display()));
    }

    fn apply(&mut self, scope: &Scope, meta: &Meta, attributes: &mut Attributes) {
        match meta {
            Meta::List(list) if list.path.is_ident("cfg") => {
                if let Some([predicate]) = nested(list).as_deref()
                    && evaluate(predicate, self.unit) == Some(false)
                {
                    attributes.disabled = true;
                }
            }
            Meta::List(list) if list.path.is_ident("cfg_attr") => {
                let Some(parts) = nested(list) else {
                    if list.tokens.to_string().contains("path") {
                        self.error(scope, "unsupported cfg_attr syntax");
                    }
                    return;
                };
                let Some((predicate, rest)) = parts.split_first() else {
                    return;
                };
                let decided = evaluate(predicate, self.unit);
                for item in rest {
                    let changes_modules = ["path", "cfg", "cfg_attr"]
                        .iter()
                        .any(|name| item.path().is_ident(name));
                    match decided {
                        Some(true) => self.apply(scope, item, attributes),
                        None if changes_modules => {
                            self.error(scope, "cfg_attr with an undecidable predicate changes a module");
                        }
                        _ => {}
                    }
                }
            }
            Meta::NameValue(pair) if pair.path.is_ident("path") => match literal(&pair.value) {
                Some(value) => attributes.path = Some(value),
                None => self.error(scope, "#[path] is not a string literal"),
            },
            _ => {}
        }
    }

    fn file(&mut self, path: &Path, directory_owner: bool) -> bool {
        let Some(source) = self.sources.load(path) else {
            return false;
        };
        let name = path.to_string_lossy().into_owned();
        if self.unit.only.as_ref().is_some_and(|only| !only.contains(&name)) {
            return true;
        }
        self.found.files.insert(name.clone());
        self.lines.insert(name, source.lines);
        if !self.visited.insert((path.to_path_buf(), directory_owner)) {
            return true;
        }
        let directory = parent(path);
        let child_dir = match path.file_stem() {
            Some(stem) if !directory_owner => directory.join(stem),
            _ => directory.clone(),
        };
        let scope = Scope {
            file: path.to_path_buf(),
            child_dir,
            path_base: directory,
            unnamed: false,
        };
        match &source.ops {
            Ok(ops) => self.ops(&scope, ops),
            Err(error) => self.error(&scope, format!("cannot tokenize: {error}")),
        }
        true
    }

    fn external_module(&mut self, scope: &Scope, name: &str, path: Option<String>) {
        if scope.unnamed {
            self.error(
                scope,
                format!("cannot resolve module {name} inside a module named by a macro variable"),
            );
            return;
        }
        if let Some(path) = path {
            let target = normalize(&scope.path_base.join(&path));
            if !self.file(&target, true) {
                self.error(scope, format!("#[path] module {name} names a missing file {path}"));
            }
            return;
        }
        let flat = normalize(&scope.child_dir.join(format!("{name}.rs")));
        let nested = normalize(&scope.child_dir.join(name).join("mod.rs"));
        match (self.sources.load(&flat), self.sources.load(&nested)) {
            (Some(_), None) => {
                self.file(&flat, false);
            }
            (None, Some(_)) => {
                self.file(&nested, true);
            }
            (Some(_), Some(_)) => self.error(scope, format!("module {name} is ambiguous")),
            (None, None) => self.error(scope, format!("cannot resolve module {name}")),
        }
    }

    fn ops(&mut self, scope: &Scope, ops: &[Op]) {
        let mut pending = Attributes::default();
        // Set by an inner `#![cfg(..)]`, which covers the rest of this level.
        let mut level_disabled = false;
        let mut in_use = false;
        for op in ops {
            match op {
                Op::InnerMeta(meta) => {
                    let mut attributes = Attributes::default();
                    self.apply(scope, meta, &mut attributes);
                    level_disabled |= attributes.disabled;
                }
                Op::OuterMeta(meta) => {
                    self.apply(scope, meta, &mut pending);
                }
                Op::ResetPending => {
                    pending = Attributes::default();
                    in_use = false;
                }
                Op::SetInUse => in_use = true,
                Op::MacroMod { body } => {
                    if !level_disabled && !pending.disabled {
                        let inline = Scope {
                            unnamed: true,
                            ..scope.clone()
                        };
                        self.ops(&inline, body);
                    }
                    pending = Attributes::default();
                }
                Op::ExternalMod { name } => {
                    if !level_disabled && !pending.disabled {
                        self.external_module(scope, name, pending.path.take());
                    }
                }
                Op::InlineMod { name, body } => {
                    if !level_disabled && !pending.disabled {
                        let directory = match pending.path.take() {
                            Some(path) => normalize(&scope.path_base.join(path)),
                            None => scope.child_dir.join(name),
                        };
                        let inline = Scope {
                            file: scope.file.clone(),
                            child_dir: directory.clone(),
                            path_base: directory,
                            unnamed: scope.unnamed,
                        };
                        self.ops(&inline, body);
                    }
                    pending = Attributes::default();
                }
                Op::IncludeLiteral(value) => {
                    if !level_disabled && !pending.disabled {
                        let target = normalize(&parent(&scope.file).join(value));
                        if !self.file(&target, true) {
                            self.error(scope, format!("include! names a missing file {value}"));
                        }
                    }
                }
                Op::IncludeEnv(variable) => {
                    if !level_disabled && !pending.disabled {
                        self.found.env_includes.insert(variable.clone());
                    }
                }
                Op::IncludeInvalid => {
                    if !level_disabled && !pending.disabled {
                        self.error(scope, "include! argument is neither a literal nor env!(..)");
                    }
                }
                Op::Group { is_brace, ops } => {
                    if !level_disabled && !pending.disabled {
                        self.ops(scope, ops);
                    }
                    if *is_brace && !in_use {
                        pending = Attributes::default();
                    }
                }
                Op::Error {
                    message,
                    gated_by_disabled,
                } => {
                    if !*gated_by_disabled || (!level_disabled && !pending.disabled) {
                        self.error(scope, message);
                    }
                }
            }
        }
    }
}

fn parse_include(argument: &Group) -> Op {
    let stream = argument.stream();
    if let Ok(value) = syn::parse2::<LitStr>(stream.clone()) {
        return Op::IncludeLiteral(value.value());
    }
    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    if let [
        TokenTree::Ident(name),
        TokenTree::Punct(bang),
        TokenTree::Group(inner),
        ..,
    ] = tokens.as_slice()
        && name == "env"
        && bang.as_char() == '!'
        && let Ok(variable) = syn::parse2::<LitStr>(inner.stream())
    {
        return Op::IncludeEnv(variable.value());
    }
    Op::IncludeInvalid
}

fn parse_ops(stream: TokenStream) -> Vec<Op> {
    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    let mut ops = Vec::new();
    let mut in_use = false;
    let mut index = 0;
    while index < tokens.len() {
        let next = tokens.get(index + 1);
        match &tokens[index] {
            TokenTree::Punct(punct) if punct.as_char() == '#' => {
                let inner = matches!(next, Some(TokenTree::Punct(bang)) if bang.as_char() == '!');
                let offset = if inner { 2 } else { 1 };
                if let Some(TokenTree::Group(group)) = tokens.get(index + offset)
                    && group.delimiter() == Delimiter::Bracket
                {
                    let stream = group.stream();
                    let is_relevant = matches!(
                        stream.clone().into_iter().next(),
                        Some(TokenTree::Ident(ident)) if ident == "cfg" || ident == "cfg_attr" || ident == "path"
                    );
                    if is_relevant && let Ok(meta) = syn::parse2::<Meta>(stream) {
                        ops.push(if inner {
                            Op::InnerMeta(meta)
                        } else {
                            Op::OuterMeta(meta)
                        });
                    }
                    index += offset + 1;
                    continue;
                }
            }
            TokenTree::Punct(punct) if matches!(punct.as_char(), ';' | ',') => {
                ops.push(Op::ResetPending);
                in_use = false;
            }
            TokenTree::Ident(ident) if ident == "use" => {
                ops.push(Op::SetInUse);
                in_use = true;
            }
            TokenTree::Ident(ident) if ident == "mod" => {
                if matches!(next, Some(TokenTree::Punct(dollar)) if dollar.as_char() == '$') {
                    match tokens.get(index + 3) {
                        Some(TokenTree::Group(body)) if body.delimiter() == Delimiter::Brace => {
                            ops.push(Op::MacroMod {
                                body: parse_ops(body.stream()),
                            });
                            index += 4;
                            continue;
                        }
                        // `mod $name:ident` is a macro matcher, not a declaration.
                        Some(TokenTree::Punct(colon)) if colon.as_char() == ':' => {}
                        _ => ops.push(Op::Error {
                            message: "cannot follow a module named by a macro variable".to_owned(),
                            gated_by_disabled: false,
                        }),
                    }
                }
                if let Some(TokenTree::Ident(name)) = next {
                    let name = name.to_string();
                    let name = name.strip_prefix("r#").unwrap_or(&name).to_owned();
                    match tokens.get(index + 2) {
                        Some(TokenTree::Punct(punct)) if punct.as_char() == ';' => {
                            ops.push(Op::ExternalMod { name });
                        }
                        Some(TokenTree::Group(body)) if body.delimiter() == Delimiter::Brace => {
                            ops.push(Op::InlineMod {
                                name,
                                body: parse_ops(body.stream()),
                            });
                            index += 3;
                            continue;
                        }
                        _ => ops.push(Op::Error {
                            message: format!("unsupported declaration of module {name}"),
                            gated_by_disabled: false,
                        }),
                    }
                    index += 2;
                    continue;
                }
            }
            TokenTree::Ident(ident) if ident == "include" => match (next, tokens.get(index + 2)) {
                (Some(TokenTree::Punct(bang)), Some(TokenTree::Group(argument))) if bang.as_char() == '!' => {
                    ops.push(parse_include(argument));
                    index += 3;
                    continue;
                }
                _ if in_use => ops.push(Op::Error {
                    message: "importing include! under a `use` is unsupported".to_owned(),
                    gated_by_disabled: false,
                }),
                _ => {}
            },
            TokenTree::Group(group) => {
                // A `use a::{b, c}` group is still part of the `use`.
                if in_use {
                    if group
                        .stream()
                        .into_iter()
                        .any(|token| matches!(&token, TokenTree::Ident(ident) if ident == "include"))
                    {
                        ops.push(Op::Error {
                            message: "importing include! under a `use` is unsupported".to_owned(),
                            gated_by_disabled: true,
                        });
                    }
                } else {
                    let inner_ops = parse_ops(group.stream());
                    if !inner_ops.is_empty() {
                        ops.push(Op::Group {
                            is_brace: group.delimiter() == Delimiter::Brace,
                            ops: inner_ops,
                        });
                    } else if group.delimiter() == Delimiter::Brace {
                        ops.push(Op::ResetPending);
                    }
                }
            }
            _ => {}
        }
        index += 1;
    }
    ops
}

fn walk(request: Request) -> Response {
    let mut sources = Sources::default();
    let mut lines = BTreeMap::new();
    let units = request
        .units
        .iter()
        .map(|unit| {
            let mut walker = Walker {
                unit,
                sources: &mut sources,
                lines: &mut lines,
                visited: BTreeSet::new(),
                found: UnitFiles {
                    id: unit.id.clone(),
                    ..UnitFiles::default()
                },
            };
            if !walker.file(&normalize(Path::new(&unit.root)), true) {
                walker
                    .found
                    .errors
                    .insert(format!("{}: crate root is missing", unit.root));
            }
            walker.found
        })
        .collect();
    Response { units, lines }
}

fn main() -> Result<()> {
    let mut input = String::new();
    std::io::stdin()
        .read_to_string(&mut input)
        .context("reading the request")?;
    let request: Request = serde_json::from_str(&input).context("parsing the request")?;
    let mut output = std::io::stdout().lock();
    serde_json::to_writer(&mut output, &walk(request))?;
    output.flush()?;
    Ok(())
}
