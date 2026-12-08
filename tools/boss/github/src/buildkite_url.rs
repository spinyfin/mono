//! Canonical Buildkite build URL identity shared by CI consumers.

/// Return the organization/pipeline for a canonical HTTPS build URL.
pub fn pipeline(url: &str) -> Option<&str> {
    let path = url.strip_prefix("https://buildkite.com/")?;
    let (pipeline, build) = path.split_once("/builds/")?;
    let (org, slug) = pipeline.split_once('/')?;
    let number = build.split('#').next()?;
    (!org.is_empty()
        && !slug.is_empty()
        && !slug.contains('/')
        && !number.is_empty()
        && number.bytes().all(|b| b.is_ascii_digit()))
    .then_some(pipeline)
}

#[cfg(test)]
mod tests {
    #[test]
    fn accepts_only_canonical_build_urls() {
        assert_eq!(
            super::pipeline("https://buildkite.com/org/mono/builds/12#job"),
            Some("org/mono")
        );
        for url in [
            "http://buildkite.com/org/mono/builds/1",
            "https://buildkite.com//mono/builds/1",
            "https://buildkite.com/org/mono/builds/",
            "https://buildkite.com/org/mono/builds/1/other",
            "https://buildkite.com/org/mono/buildstuff/1",
        ] {
            assert_eq!(super::pipeline(url), None, "{url}");
        }
    }
}
