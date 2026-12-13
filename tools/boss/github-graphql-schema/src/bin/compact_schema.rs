//! Compacts GitHub's published GraphQL schema into the vendored form at
//! `schema/github.graphql`: descriptions dropped, one definition per line.
//! See the crate documentation for the refresh procedure.
//!
//! Usage: `compact_schema <input.graphql> <output.graphql>`

use apollo_compiler::ast::{Definition, Document};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [input, output] = args.as_slice() else {
        eprintln!("usage: compact_schema <input.graphql> <output.graphql>");
        std::process::exit(2);
    };
    let source = std::fs::read_to_string(input).unwrap_or_else(|err| panic!("reading {input}: {err}"));
    let document = Document::parse(source, input).unwrap_or_else(|err| panic!("parsing {input}:\n{}", err.errors));
    let mut out = String::from(
        "# GitHub public GraphQL schema, compacted. Source: https://docs.github.com/public/fpt/schema.docs.graphql\n",
    );
    for mut definition in document.definitions {
        strip_descriptions(&mut definition);
        out.push_str(&definition.serialize().no_indent().to_string());
        out.push('\n');
    }
    std::fs::write(output, out).unwrap_or_else(|err| panic!("writing {output}: {err}"));
}

fn strip_descriptions(definition: &mut Definition) {
    match definition {
        Definition::DirectiveDefinition(def) => {
            let def = def.make_mut();
            def.description = None;
            for arg in &mut def.arguments {
                arg.make_mut().description = None;
            }
        }
        Definition::SchemaDefinition(def) => def.make_mut().description = None,
        Definition::ScalarTypeDefinition(def) => def.make_mut().description = None,
        Definition::ObjectTypeDefinition(def) => {
            let def = def.make_mut();
            def.description = None;
            for field in &mut def.fields {
                let field = field.make_mut();
                field.description = None;
                for arg in &mut field.arguments {
                    arg.make_mut().description = None;
                }
            }
        }
        Definition::InterfaceTypeDefinition(def) => {
            let def = def.make_mut();
            def.description = None;
            for field in &mut def.fields {
                let field = field.make_mut();
                field.description = None;
                for arg in &mut field.arguments {
                    arg.make_mut().description = None;
                }
            }
        }
        Definition::UnionTypeDefinition(def) => def.make_mut().description = None,
        Definition::EnumTypeDefinition(def) => {
            let def = def.make_mut();
            def.description = None;
            for value in &mut def.values {
                value.make_mut().description = None;
            }
        }
        Definition::InputObjectTypeDefinition(def) => {
            let def = def.make_mut();
            def.description = None;
            for field in &mut def.fields {
                field.make_mut().description = None;
            }
        }
        _ => {}
    }
}
