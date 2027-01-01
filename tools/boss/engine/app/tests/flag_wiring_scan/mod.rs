//! Parse declared Rust inputs, following production modules instead of scanning
//! test fixtures, comments, or documentation as if they were call sites.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use syn::visit::{self, Visit};

#[derive(Default, Debug)]
pub struct Scan {
    pub declarations: BTreeMap<String, usize>,
    pub lookups: BTreeSet<(String, String)>,
}

#[derive(Default)]
struct Bindings {
    constants: BTreeMap<(String, String), BTreeSet<String>>,
    references: BTreeSet<(String, Vec<String>)>,
    settings_receivers: BTreeSet<Receiver>,
    flag_receivers: BTreeSet<Receiver>,
    calls: Vec<(String, Option<Receiver>, syn::Expr)>,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Receiver {
    Field(String),
    Local(String, String),
}

fn contains_type(ty: &syn::Type, name: &str) -> bool {
    match ty {
        syn::Type::Reference(reference) => contains_type(&reference.elem, name),
        syn::Type::Path(path) => path.path.segments.iter().any(|segment| {
            segment.ident == name
                || matches!(&segment.arguments,
                        syn::PathArguments::AngleBracketed(args) if args.args.iter().any(|arg|
                            matches!(arg, syn::GenericArgument::Type(ty) if contains_type(ty, name))))
        }),
        _ => false,
    }
}

pub fn sources(root: &Path) -> BTreeMap<PathBuf, String> {
    let mut result = BTreeMap::new();
    for entry in std::fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            result.extend(sources(&path));
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            let source = std::fs::read_to_string(&path).unwrap();
            result.insert(path, source);
        }
    }
    result
}

fn test_only(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        if attr.path().is_ident("test") { return true; }
        if !attr.path().is_ident("cfg") { return false; }
        let Ok(meta) = attr.parse_args::<syn::Meta>() else { return false; };
        fn enabled_only_in_tests(meta: &syn::Meta) -> bool {
            match meta {
                syn::Meta::Path(path) => path.is_ident("test"),
                syn::Meta::NameValue(value) => value.path.is_ident("feature")
                    && matches!(&value.value, syn::Expr::Lit(lit) if matches!(&lit.lit, syn::Lit::Str(s) if s.value() == "test-support")),
                syn::Meta::List(list) if list.path.is_ident("any") || list.path.is_ident("all") => {
                    let Ok(parts) = list.parse_args_with(syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated) else { return false; };
                    if list.path.is_ident("any") { parts.iter().all(enabled_only_in_tests) }
                    else { parts.iter().any(enabled_only_in_tests) }
                }
                _ => false,
            }
        }
        enabled_only_in_tests(&meta)
    })
}

struct Visitor<'a> {
    source: &'a Path,
    module_dir: PathBuf,
    scan: &'a mut Scan,
    bindings: &'a mut Bindings,
    children: Vec<PathBuf>,
}

impl<'ast> Visit<'ast> for Visitor<'_> {
    fn visit_item(&mut self, item: &'ast syn::Item) {
        let attrs = match item {
            syn::Item::Mod(i) => &i.attrs,
            syn::Item::Fn(i) => &i.attrs,
            syn::Item::Impl(i) => &i.attrs,
            syn::Item::Const(i) => &i.attrs,
            syn::Item::Static(i) => &i.attrs,
            syn::Item::Macro(i) => &i.attrs,
            _ => {
                visit::visit_item(self, item);
                return;
            }
        };
        if !test_only(attrs) {
            visit::visit_item(self, item);
        }
    }

    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        if let Some((_, items)) = &item.content {
            let previous = self.module_dir.clone();
            self.module_dir.push(item.ident.to_string());
            for item in items {
                self.visit_item(item);
            }
            self.module_dir = previous;
        } else {
            let explicit = item.attrs.iter().find_map(|attr| {
                if !attr.path().is_ident("path") {
                    return None;
                }
                if let syn::Meta::NameValue(value) = &attr.meta
                    && let syn::Expr::Lit(lit) = &value.value
                    && let syn::Lit::Str(path) = &lit.lit
                {
                    return Some(path.value());
                }
                None
            });
            if let Some(path) = explicit {
                self.children.push(self.source.parent().unwrap().join(path));
            } else {
                self.children.push(self.module_dir.join(format!("{}.rs", item.ident)));
                self.children
                    .push(self.module_dir.join(item.ident.to_string()).join("mod.rs"));
            }
        }
    }

    fn visit_macro(&mut self, node: &'ast syn::Macro) {
        if node
            .path
            .segments
            .last()
            .is_some_and(|segment| segment.ident == "declare_flags")
        {
            *self
                .scan
                .declarations
                .entry(self.source.to_string_lossy().into_owned())
                .or_default() += 1;
            return;
        }
        let tokens = node.tokens.to_string();
        if visit_macro_tokens(self, &tokens) {
            return;
        }
        record_is_enabled_from_token_text(self.bindings, self.source, &tokens);
    }

    fn visit_item_const(&mut self, item: &'ast syn::ItemConst) {
        record_str_const(self.bindings, self.source, &item.ident.to_string(), &item.expr);
        visit::visit_item_const(self, item);
    }

    fn visit_impl_item_const(&mut self, item: &'ast syn::ImplItemConst) {
        record_str_const(self.bindings, self.source, &item.ident.to_string(), &item.expr);
        visit::visit_impl_item_const(self, item);
    }

    fn visit_field(&mut self, field: &'ast syn::Field) {
        if let Some(name) = &field.ident {
            if contains_type(&field.ty, "SettingsStore") {
                self.bindings
                    .settings_receivers
                    .insert(Receiver::Field(name.to_string()));
            }
            if contains_type(&field.ty, "FeatureFlagsStore") {
                self.bindings.flag_receivers.insert(Receiver::Field(name.to_string()));
            }
        }
        visit::visit_field(self, field);
    }

    fn visit_local(&mut self, local: &'ast syn::Local) {
        fn constructs(expr: &syn::Expr, name: &str) -> bool {
            let syn::Expr::Call(call) = expr else {
                return false;
            };
            let syn::Expr::Path(path) = &*call.func else {
                return false;
            };
            let segments: Vec<_> = path.path.segments.iter().map(|s| s.ident.to_string()).collect();
            if segments.len() < 2 {
                return false;
            }
            let owner = &segments[segments.len() - 2];
            if owner == name {
                return true;
            }
            matches!(owner.as_str(), "Arc" | "Box") && call.args.first().is_some_and(|arg| constructs(arg, name))
        }
        if let syn::Pat::Ident(name) = &local.pat
            && let Some(init) = &local.init
        {
            let receiver = Receiver::Local(self.source.to_string_lossy().into_owned(), name.ident.to_string());
            if constructs(&init.expr, "SettingsStore") {
                self.bindings.settings_receivers.insert(receiver);
            } else if constructs(&init.expr, "FeatureFlagsStore") {
                self.bindings.flag_receivers.insert(receiver);
            }
        }
        visit::visit_local(self, local);
    }

    fn visit_pat_type(&mut self, pat: &'ast syn::PatType) {
        if let syn::Pat::Ident(name) = &*pat.pat {
            let receiver = Receiver::Local(self.source.to_string_lossy().into_owned(), name.ident.to_string());
            if contains_type(&pat.ty, "SettingsStore") {
                self.bindings.settings_receivers.insert(receiver);
            } else if contains_type(&pat.ty, "FeatureFlagsStore") {
                self.bindings.flag_receivers.insert(receiver);
            }
        }
        visit::visit_pat_type(self, pat);
    }

    fn visit_expr_method_call(&mut self, node: &'ast syn::ExprMethodCall) {
        if node.method == "is_enabled"
            && let Some(argument) = node.args.first()
        {
            record_is_enabled_call(self.bindings, self.source, &node.receiver, argument);
        }
        visit::visit_expr_method_call(self, node);
    }
}

fn record_str_const(bindings: &mut Bindings, source: &Path, ident: &str, expr: &syn::Expr) {
    if let syn::Expr::Lit(lit) = expr
        && let syn::Lit::Str(value) = &lit.lit
    {
        bindings
            .constants
            .entry((source.to_string_lossy().into_owned(), ident.to_string()))
            .or_default()
            .insert(value.value());
    }
}

fn record_is_enabled_call(bindings: &mut Bindings, source: &Path, receiver: &syn::Expr, argument: &syn::Expr) {
    let field = match receiver {
        syn::Expr::Path(path) if path.path.segments.len() == 1 => Some(Receiver::Local(
            source.to_string_lossy().into_owned(),
            path.path.segments[0].ident.to_string(),
        )),
        syn::Expr::Field(field) => match &field.member {
            syn::Member::Named(name) => Some(Receiver::Field(name.to_string())),
            _ => None,
        },
        _ => None,
    };
    bindings
        .calls
        .push((source.to_string_lossy().into_owned(), field, argument.clone()));
}

fn visit_macro_tokens(visitor: &mut Visitor<'_>, tokens: &str) -> bool {
    if let Ok(block) = syn::parse_str::<syn::Block>(&format!("{{ {tokens} }}")) {
        for stmt in &block.stmts {
            visit::visit_stmt(visitor, stmt);
        }
        return true;
    }
    if let Ok(expr) = syn::parse_str::<syn::Expr>(&format!("({tokens})")) {
        visit::visit_expr(visitor, &expr);
        return true;
    }
    if let Ok(expr) = syn::parse_str::<syn::Expr>(tokens) {
        visit::visit_expr(visitor, &expr);
        return true;
    }
    false
}

fn trailing_ident(text: &str) -> Option<&str> {
    let end = text.trim_end();
    if end.is_empty() {
        return None;
    }
    let start = end.rfind(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_');
    let ident = match start {
        Some(idx) => end.get(idx + 1..)?.trim(),
        None => end,
    };
    if ident.is_empty() || ident.starts_with(|ch: char| ch.is_ascii_digit()) {
        return None;
    }
    Some(ident)
}

fn receiver_from_call_prefix(source: &Path, prefix: &str) -> Option<Receiver> {
    let before_dot = prefix.trim_end().strip_suffix('.')?.trim_end();
    let ident = trailing_ident(before_dot)?;
    let before_ident = before_dot[..before_dot.len() - ident.len()].trim_end();
    if before_ident.is_empty() {
        Some(Receiver::Local(
            source.to_string_lossy().into_owned(),
            ident.to_string(),
        ))
    } else {
        Some(Receiver::Field(ident.to_string()))
    }
}

fn record_is_enabled_from_token_text(bindings: &mut Bindings, source: &Path, text: &str) {
    let mut search = text;
    while let Some(pos) = search.find("is_enabled") {
        let after = search[pos + "is_enabled".len()..].trim_start();
        if let Some(rest) = after.strip_prefix('(')
            && let Some(arg) = first_paren_arg(rest)
            && let Ok(expr) = syn::parse_str::<syn::Expr>(arg)
        {
            let prefix = &text[..text.len() - search.len() + pos];
            bindings.calls.push((
                source.to_string_lossy().into_owned(),
                receiver_from_call_prefix(source, prefix),
                expr,
            ));
        }
        search = &search[pos + 1..];
    }
}

fn first_paren_arg(rest: &str) -> Option<&str> {
    let mut depth = 1;
    for (idx, ch) in rest.char_indices() {
        match ch {
            '(' | '{' | '[' => depth += 1,
            ')' | '}' | ']' => {
                depth -= 1;
                if depth == 0 {
                    let inside = rest[..idx].trim();
                    return inside.split(',').next().map(str::trim).filter(|arg| !arg.is_empty());
                }
            }
            _ => {}
        }
    }
    None
}

struct ConstantVisitor<'a> {
    source: &'a Path,
    bindings: &'a mut Bindings,
}

impl<'ast> Visit<'ast> for ConstantVisitor<'_> {
    fn visit_item(&mut self, item: &'ast syn::Item) {
        let attrs = match item {
            syn::Item::Mod(i) => &i.attrs,
            syn::Item::Fn(i) => &i.attrs,
            syn::Item::Impl(i) => &i.attrs,
            syn::Item::Const(i) => &i.attrs,
            syn::Item::Static(i) => &i.attrs,
            syn::Item::Macro(i) => &i.attrs,
            _ => {
                visit::visit_item(self, item);
                return;
            }
        };
        if !test_only(attrs) {
            visit::visit_item(self, item);
        }
    }

    fn visit_item_const(&mut self, item: &'ast syn::ItemConst) {
        record_str_const(self.bindings, self.source, &item.ident.to_string(), &item.expr);
        visit::visit_item_const(self, item);
    }

    fn visit_impl_item_const(&mut self, item: &'ast syn::ImplItemConst) {
        record_str_const(self.bindings, self.source, &item.ident.to_string(), &item.expr);
        visit::visit_impl_item_const(self, item);
    }
}

fn crate_root(path: &str) -> &str {
    path.rsplit_once("/src/").map(|(root, _)| root).unwrap_or(path)
}

fn looks_like_constant(symbol: &[String]) -> bool {
    symbol.len() > 1
        || symbol
            .last()
            .is_some_and(|name| name.starts_with(|ch: char| ch.is_ascii_uppercase()))
}

fn qualifier_matches(path: &str, source: &str, qualifier: &str) -> bool {
    match qualifier {
        "crate" => crate_root(path) == crate_root(source),
        "self" | "Self" => path == source,
        "super" => {
            let source_path = Path::new(source);
            let super_dir = if matches!(
                source_path.file_name().and_then(|name| name.to_str()),
                Some("mod.rs" | "lib.rs" | "main.rs")
            ) {
                source_path.parent().and_then(Path::parent)
            } else {
                source_path.parent()
            };
            super_dir
                .is_some_and(|dir| Path::new(path).parent() == Some(dir) || Path::new(path) == dir.with_extension("rs"))
        }
        stem => {
            Path::new(path).file_stem().is_some_and(|file_stem| file_stem == stem)
                || path.contains(&format!("/{stem}/"))
                || path.contains(&format!("/{stem}.rs"))
        }
    }
}

fn resolve_constant_values(
    source: &str,
    symbol: &[String],
    constants: &BTreeMap<(String, String), BTreeSet<String>>,
) -> Result<BTreeSet<String>, String> {
    let name = symbol
        .last()
        .ok_or_else(|| format!("empty flag constant path in {source}"))?;
    let all: Vec<_> = constants.iter().filter(|((_, ident), _)| ident == name).collect();
    let candidates = if symbol.len() == 1 {
        if let Some(values) = constants.get(&(source.to_string(), name.clone())) {
            return Ok(values.clone());
        }
        let same_crate: Vec<_> = all
            .iter()
            .copied()
            .filter(|((path, _), _)| crate_root(path) == crate_root(source))
            .collect();
        if same_crate.is_empty() { all } else { same_crate }
    } else {
        let qualifier = &symbol[symbol.len() - 2];
        let qualified: Vec<_> = all
            .iter()
            .copied()
            .filter(|((path, _), _)| qualifier_matches(path, source, qualifier))
            .collect();
        if qualified.is_empty() { all } else { qualified }
    };
    if candidates.is_empty() {
        if looks_like_constant(symbol) {
            return Err(format!("unresolved flag constant {symbol:?} in {source}"));
        }
        return Ok(BTreeSet::new());
    }
    let mut distinct = BTreeSet::new();
    let mut values = BTreeSet::new();
    for (_, set) in &candidates {
        distinct.insert((*set).clone());
        values.extend(set.iter().cloned());
    }
    if distinct.len() > 1 {
        return Err(format!("ambiguous flag constant {symbol:?} in {source}"));
    }
    Ok(values)
}

pub fn scan(sources: &BTreeMap<PathBuf, String>) -> Scan {
    let mut pending: Vec<_> = sources
        .keys()
        .filter(|path| {
            matches!(
                path.file_name().and_then(|name| name.to_str()),
                Some("lib.rs" | "main.rs")
            )
        })
        .cloned()
        .collect();
    let mut visited = BTreeSet::new();
    let mut scan = Scan::default();
    let mut bindings = Bindings::default();
    for (path, source) in sources {
        let file = syn::parse_file(source).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        if test_only(&file.attrs) {
            continue;
        }
        let mut visitor = ConstantVisitor {
            source: path,
            bindings: &mut bindings,
        };
        visitor.visit_file(&file);
    }
    while let Some(path) = pending.pop() {
        if !visited.insert(path.clone()) {
            continue;
        }
        let Some(source) = sources.get(&path) else {
            continue;
        };
        let file = syn::parse_file(source).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        if test_only(&file.attrs) {
            continue;
        }
        let parent = path.parent().unwrap();
        let module_dir = if matches!(
            path.file_name().and_then(|name| name.to_str()),
            Some("lib.rs" | "main.rs" | "mod.rs")
        ) {
            parent.to_path_buf()
        } else {
            parent.join(path.file_stem().unwrap())
        };
        let mut visitor = Visitor {
            source: &path,
            module_dir,
            scan: &mut scan,
            bindings: &mut bindings,
            children: vec![],
        };
        visitor.visit_file(&file);
        pending.extend(visitor.children);
    }
    for (source, receiver, argument) in bindings.calls {
        // SettingsStore has an unrelated method with the same name. Resolve
        // its declared field type, rather than exempting any setting keys.
        if receiver.is_some_and(|field| {
            bindings.settings_receivers.contains(&field) && !bindings.flag_receivers.contains(&field)
        }) {
            continue;
        }
        match argument {
            syn::Expr::Lit(syn::ExprLit {
                lit: syn::Lit::Str(name),
                ..
            }) => {
                scan.lookups.insert((source, name.value()));
            }
            syn::Expr::Path(path) => {
                bindings.references.insert((
                    source,
                    path.path
                        .segments
                        .iter()
                        .map(|segment| segment.ident.to_string())
                        .collect(),
                ));
            }
            _ => {}
        }
    }
    for (source, symbol) in bindings.references {
        let values =
            resolve_constant_values(&source, &symbol, &bindings.constants).unwrap_or_else(|error| panic!("{error}"));
        scan.lookups
            .extend(values.into_iter().map(|value| (source.clone(), value)));
    }
    scan
}

#[test]
fn scanner_follows_production_modules_and_ignores_test_fixtures() {
    let inputs = BTreeMap::from([
        (
            PathBuf::from("src/lib.rs"),
            r##"
            mod flags;
            mod unrelated;
            struct Owner { config: Arc<SettingsStore>, switches: Arc<FeatureFlagsStore> }
            fn different_stores(owner: Owner, preferences: &SettingsStore) {
                let local = Arc::new(SettingsStore::new(path));
                local.is_enabled("local_setting");
                preferences.is_enabled("parameter_setting");
                owner.config.is_enabled("setting_key");
                owner.switches.is_enabled("typed_store_key");
                owner.switches.is_enabled(flags::FLAG);
            }
            #[cfg(test)] mod fixture;
            #[cfg(test)] mod tests { declare_flags! {} fn test() { flags.is_enabled("fixture"); } }
            // declare_flags! {} and flags.is_enabled("comment") are not code.
            const DOC: &str = "declare_flags! {}";
            const NEW_FLAG: &str = "constant_flag";
            fn production() { flags.is_enabled(r#"unknown_flag"#); flags.is_enabled(NEW_FLAG); }
        "##
            .into(),
        ),
        (
            PathBuf::from("src/flags.rs"),
            "boss_feature_flags::declare_flags! {} const FLAG: &str = \"flag_constant\"; fn read() { flags.is_enabled(FLAG); }".into(),
        ),
        (PathBuf::from("src/fixture.rs"), "declare_flags! {}".into()),
        (PathBuf::from("src/unrelated.rs"), "const FLAG: &str = \"unrelated_constant\";".into()),
    ]);
    let found = scan(&inputs);
    assert_eq!(found.declarations, BTreeMap::from([("src/flags.rs".into(), 1)]));
    assert_eq!(
        found.lookups,
        BTreeSet::from([
            ("src/lib.rs".into(), "unknown_flag".into()),
            ("src/lib.rs".into(), "constant_flag".into()),
            ("src/lib.rs".into(), "typed_store_key".into()),
            ("src/lib.rs".into(), "flag_constant".into()),
            ("src/flags.rs".into(), "flag_constant".into()),
        ])
    );
}

#[test]
fn scanner_resolves_crate_extern_associated_and_macro_constants() {
    let inputs = BTreeMap::from([
        (
            PathBuf::from("engine/example/src/lib.rs"),
            r##"
            const CRATE_FLAG: &str = "from_crate";
            const MACRO_FLAG: &str = "from_macro";
            fn production() {
                flags.is_enabled(crate::CRATE_FLAG);
                flags.is_enabled(boss_feature_flags::EXTERN_FLAG);
                assert!(flags.is_enabled(MACRO_FLAG));
                json!({ "flag": flags.is_enabled(MACRO_FLAG) });
            }
            impl Holder {
                const ASSOC: &str = "from_associated";
                fn read() { flags.is_enabled(Self::ASSOC); }
            }
        "##
            .into(),
        ),
        (
            PathBuf::from("engine/feature-flags/src/flags/extern_flag.rs"),
            r#"pub const EXTERN_FLAG: &str = "from_extern";"#.into(),
        ),
    ]);
    let found = scan(&inputs);
    assert_eq!(
        found.lookups,
        BTreeSet::from([
            ("engine/example/src/lib.rs".into(), "from_crate".into()),
            ("engine/example/src/lib.rs".into(), "from_extern".into()),
            ("engine/example/src/lib.rs".into(), "from_macro".into()),
            ("engine/example/src/lib.rs".into(), "from_associated".into()),
        ])
    );
}

#[test]
fn scanner_skips_settings_store_inside_macros_and_records_flag_lookups() {
    let inputs = BTreeMap::from([(
        PathBuf::from("src/lib.rs"),
        r##"
            struct Owner { config: Arc<SettingsStore>, switches: Arc<FeatureFlagsStore> }
            fn production(owner: Owner) {
                anyhow::ensure!(owner.config.is_enabled("macro_setting"), "msg");
                anyhow::ensure!(owner.switches.is_enabled("macro_flag"), "msg");
                json!({ "flag": owner.config.is_enabled("json_setting") });
                json!({ "flag": owner.switches.is_enabled("json_flag") });
            }
        "##
        .into(),
    )]);
    let found = scan(&inputs);
    assert_eq!(
        found.lookups,
        BTreeSet::from([
            ("src/lib.rs".into(), "macro_flag".into()),
            ("src/lib.rs".into(), "json_flag".into()),
        ])
    );
}

#[test]
#[should_panic(expected = "unresolved flag constant")]
fn scanner_rejects_an_unresolved_crate_qualified_constant() {
    let inputs = BTreeMap::from([(
        PathBuf::from("src/lib.rs"),
        String::from("fn production() { flags.is_enabled(crate::MISSING); }"),
    )]);
    let _ = scan(&inputs);
}
