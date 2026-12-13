//! GitHub's public GraphQL schema, vendored, and a validator for the query
//! strings Boss sends to `gh api graphql`.
//!
//! A query GitHub rejects at validation time fails the same way on every
//! call, however often it is retried. Validating each query Boss builds
//! against the schema in a unit test catches that class of defect (selecting
//! a field directly on a union, a field that does not exist, a misspelt
//! argument) before it reaches GitHub.
//!
//! # The vendored schema
//!
//! `schema/github.graphql` is GitHub's published public schema, from
//! <https://docs.github.com/public/fpt/schema.docs.graphql> (the same document
//! `octokit/graphql-schema` mirrors), compacted by this crate's
//! `compact_schema` tool: descriptions are dropped and each definition sits on
//! one line, so the file stays reviewable as a per-type diff when refreshed.
//! The first line records where it came from.
//!
//! To refresh it:
//!
//! ```sh
//! curl -sSL -o /tmp/schema.docs.graphql https://docs.github.com/public/fpt/schema.docs.graphql
//! bazel run //tools/boss/github-graphql-schema:compact_schema -- \
//!   /tmp/schema.docs.graphql "$PWD/tools/boss/github-graphql-schema/schema/github.graphql"
//! ```
//!
//! then run every test that depends on this crate.

use std::sync::OnceLock;

use apollo_compiler::validation::Valid;
use apollo_compiler::{ExecutableDocument, Schema};

/// The compacted vendored schema text.
pub const SCHEMA_SDL: &str = include_str!("../schema/github.graphql");

/// The vendored schema, parsed and validated once per process.
///
/// Panics if the vendored file does not parse: that is a broken checkout or a
/// bad refresh, not something a caller can recover from.
pub fn schema() -> &'static Valid<Schema> {
    static SCHEMA: OnceLock<Valid<Schema>> = OnceLock::new();
    SCHEMA.get_or_init(|| {
        Schema::parse_and_validate(SCHEMA_SDL, "github.graphql")
            .unwrap_or_else(|err| panic!("vendored GitHub GraphQL schema is invalid:\n{}", err.errors))
    })
}

/// Validate one GraphQL request document against GitHub's schema.
///
/// Returns every diagnostic as one string, so a failing test shows GitHub's
/// own vocabulary for what is wrong with the query.
pub fn validate_query(query: &str) -> Result<(), String> {
    ExecutableDocument::parse_and_validate(schema(), query, "query.graphql")
        .map(|_| ())
        .map_err(|err| err.errors.to_string())
}

#[cfg(test)]
mod tests {
    use super::validate_query;

    #[test]
    fn vendored_schema_parses_and_validates() {
        super::schema();
    }

    #[test]
    fn accepts_a_well_formed_query() {
        validate_query("{ rateLimit { remaining } viewer { login } }").unwrap();
    }

    /// The query shape the merge poller sent after it regressed: `isRequired`
    /// selected directly on the `StatusCheckRollupContext` union. GitHub
    /// rejects it with "Selections can't be made directly on unions".
    #[test]
    fn rejects_a_field_selected_directly_on_a_union() {
        let query = r#"{ repository(owner: "o", name: "r") { pullRequest(number: 1) { commits(last: 1) { nodes { commit { statusCheckRollup { contexts(first: 30) { nodes { __typename isRequired ... on CheckRun { name } ... on StatusContext { context } } } } } } } } } }"#;
        let err = validate_query(query).unwrap_err();
        assert!(err.contains("isRequired"), "{err}");
    }

    #[test]
    fn rejects_an_unknown_field_and_an_unknown_argument() {
        assert!(validate_query("{ viewer { loginName } }").is_err());
        assert!(validate_query(r#"{ repository(owner: "o", name: "r", branch: "x") { id } }"#).is_err());
    }

    #[test]
    fn accepts_is_required_inside_a_member_fragment() {
        let query = r#"{ repository(owner: "o", name: "r") { pullRequest(number: 1) { commits(last: 1) { nodes { commit { statusCheckRollup { contexts(first: 30) { nodes { __typename ... on CheckRun { name isRequired(pullRequestNumber: 1) } ... on StatusContext { context isRequired(pullRequestNumber: 1) } } } } } } } } } }"#;
        validate_query(query).unwrap();
    }
}
