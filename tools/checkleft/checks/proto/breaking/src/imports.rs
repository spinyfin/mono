//! What a file's `import` statements make visible, at one revision.
//!
//! An import path is relative to an include root the check is not told, so it
//! is looked up under every ancestor directory of the importing file. Exactly
//! one of those candidates may exist. A file that imports make visible is its
//! direct imports plus their transitive `import public` chain.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::schema::{self, Import, ParseFailure, Schema};

/// Reads a repository file at one revision; `None` when the check cannot see
/// it, because it does not exist there or is outside the check's scope.
pub type Lookup<'a> = dyn Fn(&str) -> Option<String> + 'a;

/// The declarations a file's imports make visible to it.
#[derive(Debug, Default)]
pub struct Imported {
    /// Fully qualified message and enum names, mapped to the declaring file.
    pub symbols: BTreeMap<String, String>,
    /// Fully qualified message and enum names re-exported through
    /// `import public`, mapped to the declaring file.
    pub public_symbols: BTreeMap<String, String>,
    /// Packages of the visible files.
    pub packages: BTreeSet<String>,
    /// Import statements that name no file the check can see.
    pub unavailable: BTreeSet<String>,
}

/// The repository paths `import`, written in `importer`, could name.
fn candidates(importer: &str, import: &str) -> Vec<String> {
    if import.split('/').any(|part| matches!(part, "" | "." | "..")) {
        return Vec::new();
    }
    let mut directory = importer;
    let mut out = Vec::new();
    while let Some((parent, _)) = directory.rsplit_once('/') {
        out.push(format!("{parent}/{import}"));
        directory = parent;
    }
    out.push(import.to_owned());
    out
}

/// Receives each visible file's path, whether it is re-exported through
/// `import public`, and its parse result.
type Visit<'a> = dyn FnMut(&str, bool, Result<Schema, ParseFailure>) -> Result<(), ParseFailure> + 'a;

/// Visit every file `imports` make visible to `importer`. `probe` sees every
/// candidate path, whether or not it exists.
fn walk(
    importer: &str,
    imports: &[Import],
    lookup: &Lookup<'_>,
    probe: &mut dyn FnMut(&str),
    visit: &mut Visit<'_>,
    unavailable: &mut BTreeSet<String>,
) -> Result<(), ParseFailure> {
    let mut queue: VecDeque<(String, String, bool)> = imports
        .iter()
        .map(|import| (importer.to_owned(), import.path.clone(), import.public))
        .collect();
    // Maps each visited file path to whether it has already been reached through
    // an `import public` edge.
    let mut seen: BTreeMap<String, bool> = BTreeMap::new();
    while let Some((from, import, public)) = queue.pop_front() {
        let mut found = Vec::new();
        for candidate in candidates(&from, &import) {
            probe(&candidate);
            if let Some(source) = lookup(&candidate) {
                found.push((candidate, source));
            }
        }
        if found.len() > 1 {
            let paths: Vec<&str> = found.iter().map(|(path, _)| path.as_str()).collect();
            return Err(ParseFailure::resolution(format!(
                "import `{import}` is ambiguous between `{}`",
                paths.join("` and `")
            )));
        }
        let Some((path, source)) = found.pop() else {
            unavailable.insert(import);
            continue;
        };
        if let Some(was_public) = seen.get_mut(&path) {
            if !public || *was_public {
                continue;
            }
            *was_public = true;
        } else {
            seen.insert(path.clone(), public);
        }
        let parsed = schema::parse_unresolved(&path, &source);
        if let Ok(parsed) = &parsed {
            queue.extend(
                parsed
                    .imports
                    .iter()
                    .filter(|import| import.public)
                    .map(|import| (path.clone(), import.path.clone(), public)),
            );
        }
        visit(&path, public, parsed)?;
    }
    Ok(())
}

/// Collect the declarations visible to `importer` through `imports`.
pub fn load(importer: &str, imports: &[Import], lookup: &Lookup<'_>) -> Result<Imported, ParseFailure> {
    let mut out = Imported::default();
    let mut unavailable = BTreeSet::new();
    walk(
        importer,
        imports,
        lookup,
        &mut |_| {},
        &mut |path, public, parsed| {
            let parsed = parsed.map_err(|failure| {
                ParseFailure::resolution(format!("imported file `{path}` does not parse: {}", failure.message))
            })?;
            let package = parsed.package.as_deref().unwrap_or("");
            if !package.is_empty() {
                out.packages.insert(package.to_owned());
            }
            for name in parsed.messages.keys().chain(parsed.enums.keys()) {
                let symbol = schema::qualify(package, name);
                if let Some(other) = out.symbols.insert(symbol.clone(), path.to_owned())
                    && other != path
                {
                    return Err(ParseFailure::resolution(format!(
                        "`{symbol}` is declared by both `{other}` and `{path}`"
                    )));
                }
                if public {
                    out.public_symbols.insert(symbol, path.to_owned());
                }
            }
            Ok(())
        },
        &mut unavailable,
    )?;
    out.unavailable = unavailable;
    Ok(out)
}

/// Add every path that resolving `source`'s imports may need to read.
pub fn required_paths(importer: &str, source: &str, lookup: &Lookup<'_>, out: &mut BTreeSet<String>) {
    // A file that does not parse is reported by the check itself.
    let Ok(root) = schema::parse_unresolved(importer, source) else {
        return;
    };
    // Ambiguity and parse errors are reported by `load`; discovery only needs
    // the paths.
    let _ = walk(
        importer,
        &root.imports,
        lookup,
        &mut |candidate| {
            out.insert(candidate.to_owned());
        },
        &mut |_, _, _| Ok(()),
        &mut BTreeSet::new(),
    );
}
