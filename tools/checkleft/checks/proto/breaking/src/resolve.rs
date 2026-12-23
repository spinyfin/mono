//! Resolve names using protobuf's innermost-to-outermost declaration scopes.

use std::collections::BTreeSet;

use crate::imports::Imported;
use crate::schema::{ParseFailure, Schema, qualify};

/// Rewrite every named type in `schema` to its canonical `.pkg.Name`, using the
/// file's own declarations and those in `imported`.
pub fn resolve(schema: &mut Schema, imported: &Imported) -> Result<(), ParseFailure> {
    let package = schema.package.clone().unwrap_or_default();
    let mut symbols: BTreeSet<String> = imported.symbols.keys().cloned().collect();
    for name in schema.messages.keys().chain(schema.enums.keys()) {
        let symbol = qualify(&package, name);
        if let Some(other) = imported.symbols.get(&symbol) {
            return Err(ParseFailure::resolution(format!(
                "`{symbol}` is declared by both this file and `{other}`"
            )));
        }
        symbols.insert(symbol);
    }
    // Include namespace prefixes: once a leading component matches a scope,
    // protobuf does not fall back to an outer scope if its suffix is missing.
    let mut namespaces = BTreeSet::new();
    for symbol in symbols.iter().chain(&imported.packages) {
        let mut prefix = symbol.as_str();
        namespaces.insert(prefix.to_owned());
        while let Some((parent, _)) = prefix.rsplit_once('.') {
            namespaces.insert(parent.to_owned());
            prefix = parent;
        }
    }
    let names = Names {
        package: &package,
        symbols,
        namespaces,
        imported,
    };

    let mut used = BTreeSet::new();
    for (name, message) in &mut schema.messages {
        let scope = qualify(&package, name);
        for field in message.fields.values_mut() {
            if field.named_type {
                field.type_text = names.resolve(&field.type_text, &scope, field.line)?;
                used.insert(field.type_text.clone());
            }
        }
    }
    for (name, service) in &mut schema.services {
        let scope = qualify(&package, name);
        for method in service.methods.values_mut() {
            method.input = names.resolve(&method.input, &scope, method.line)?;
            method.output = names.resolve(&method.output, &scope, method.line)?;
            used.extend([method.input.clone(), method.output.clone()]);
        }
    }
    schema.external = used
        .into_iter()
        .filter_map(|name| {
            let path = imported.symbols.get(name.strip_prefix('.')?)?.clone();
            Some((name, path))
        })
        .collect();
    schema.public_symbols = imported
        .public_symbols
        .iter()
        .map(|(name, path)| (format!(".{name}"), path.clone()))
        .collect();
    Ok(())
}

struct Names<'a> {
    package: &'a str,
    symbols: BTreeSet<String>,
    namespaces: BTreeSet<String>,
    imported: &'a Imported,
}

impl Names<'_> {
    fn resolve(&self, name: &str, scope: &str, line: u32) -> Result<String, ParseFailure> {
        if let Some(absolute) = name.strip_prefix('.') {
            if self.symbols.contains(absolute) {
                return Ok(format!(".{absolute}"));
            }
        } else {
            let first = name.split('.').next().unwrap_or(name);
            let mut outer = scope;
            loop {
                if self.namespaces.contains(&qualify(outer, first)) {
                    let candidate = qualify(outer, name);
                    if self.symbols.contains(&candidate) && !self.could_be_shadowed(outer) {
                        return Ok(format!(".{candidate}"));
                    }
                    break;
                }
                if outer.is_empty() {
                    break;
                }
                outer = outer.rsplit_once('.').map_or("", |(parent, _)| parent);
            }
        }
        let mut message = format!(
            "cannot resolve type `{name}` in scope `{scope}` to a declaration in this file or in an imported file this check covers; compatibility cannot be established"
        );
        if !self.imported.unavailable.is_empty() {
            let unavailable: Vec<&str> = self.imported.unavailable.iter().map(String::as_str).collect();
            message.push_str(&format!(" (not available: `{}`)", unavailable.join("`, `")));
        }
        Err(ParseFailure {
            line: Some(line),
            ..ParseFailure::resolution(message)
        })
    }

    /// Whether an import the check cannot read might declare the same name in a
    /// scope inside `found_in`, which protobuf would prefer. It can only add
    /// declarations from this file's package outwards without also clashing
    /// with a local message, so a match at package depth or deeper is safe.
    fn could_be_shadowed(&self, found_in: &str) -> bool {
        !self.imported.unavailable.is_empty()
            && !self.package.is_empty()
            && found_in != self.package
            && !found_in
                .strip_prefix(self.package)
                .is_some_and(|rest| rest.starts_with('.'))
    }
}
