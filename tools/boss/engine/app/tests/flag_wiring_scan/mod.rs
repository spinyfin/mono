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
        }
    }

    fn visit_item_const(&mut self, item: &'ast syn::ItemConst) {
        if let syn::Expr::Lit(lit) = &*item.expr
            && let syn::Lit::Str(value) = &lit.lit
        {
            self.bindings
                .constants
                .entry((self.source.to_string_lossy().into_owned(), item.ident.to_string()))
                .or_default()
                .insert(value.value());
        }
        visit::visit_item_const(self, item);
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
            let field = match &*node.receiver {
                syn::Expr::Path(path) if path.path.segments.len() == 1 => Some(Receiver::Local(
                    self.source.to_string_lossy().into_owned(),
                    path.path.segments[0].ident.to_string(),
                )),
                syn::Expr::Field(field) => match &field.member {
                    syn::Member::Named(name) => Some(Receiver::Field(name.to_string())),
                    _ => None,
                },
                _ => None,
            };
            self.bindings
                .calls
                .push((self.source.to_string_lossy().into_owned(), field, argument.clone()));
        }
        visit::visit_expr_method_call(self, node);
    }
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
        let name = symbol.last().unwrap();
        let local = bindings.constants.get(&(source.clone(), name.clone()));
        let candidates: Vec<_> = bindings
            .constants
            .iter()
            .filter(|((path, ident), _)| {
                ident == name
                    && (symbol.len() == 1
                        || Path::new(path)
                            .file_stem()
                            .is_some_and(|stem| stem == symbol[symbol.len() - 2].as_str()))
            })
            .collect();
        if symbol.len() == 1
            && let Some(values) = local
        {
            scan.lookups
                .extend(values.iter().map(|value| (source.clone(), value.clone())));
        } else if candidates.len() == 1 {
            scan.lookups
                .extend(candidates[0].1.iter().map(|value| (source.clone(), value.clone())));
        } else {
            assert!(candidates.is_empty(), "ambiguous flag constant {symbol:?} in {source}");
        }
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
