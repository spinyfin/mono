//! Defense-in-depth scrubbing for runbook check summaries and error strings.
//!
//! Reuses `boss_engine_live_status_redact::redact_credentials` and adds rules
//! specific to Buildkite tokens (`bkua_*`), GitHub PATs (`github_pat_*`),
//! arbitrary PEM blocks (including truncated ones), JWTs (`eyJ...`), and
//! contiguous base64 runs longer than 80 characters.

use std::sync::OnceLock;

use regex::Regex;

pub const REDACTED: &str = boss_engine_live_status_redact::REDACTED;

/// Contiguous base64-alphabet runs strictly longer than this length are redacted.
pub const MAX_BASE64_RUN_LEN: usize = 80;

/// Maximum byte length persisted for any single evidence or failure string.
pub const MAX_SCRUBBED_BYTES: usize = 2048;

fn extra_patterns() -> &'static [Regex] {
    static PATTERNS: OnceLock<Vec<Regex>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        [
            // Buildkite API access tokens.
            r"\bbkua_[A-Za-z0-9_\-]{12,}",
            // Fine-grained GitHub PATs (supplementing ghp_/gho_/... in live-status-redact).
            r"\bgithub_pat_[A-Za-z0-9_]{16,}",
            // Any complete PEM block (certificates, private keys, PKCS#12, etc.).
            r"(?s)-----BEGIN [A-Z0-9 ]+-----.*?-----END [A-Z0-9 ]+-----",
            // Unclosed / truncated PEM header through end of input.
            r"(?s)-----BEGIN [A-Z0-9 ]+-----.*",
            // Compact JWS/JWT tokens (header.payload.signature).
            r"\beyJ[A-Za-z0-9_\-]+\.eyJ[A-Za-z0-9_\-]+\.[A-Za-z0-9_\-]*",
            // Authorization header values (including short or unusual schemes).
            r"(?i)\bauthorization\s*:\s*[^\r\n]+",
            // Bearer tokens (including shorter synthetic ones in error text).
            r"(?i)\bbearer\s+[A-Za-z0-9._\-+/=]{8,}",
            // Contiguous base64 runs strictly longer than 80 characters.
            r"[A-Za-z0-9+/=_\-]{81,}",
        ]
        .iter()
        .map(|pattern| Regex::new(pattern).expect("runbook redaction regex must compile"))
        .collect()
    })
}

/// Scrub secrets, tokens, PEM blocks, JWTs, auth headers, and long base64 runs
/// from `input`, then truncate cleanly on a UTF-8 boundary.
pub fn scrub(input: &str) -> String {
    let mut out = boss_engine_live_status_redact::redact_credentials(input);
    for re in extra_patterns() {
        out = re.replace_all(&out, REDACTED).into_owned();
    }
    if out.len() > MAX_SCRUBBED_BYTES {
        let head = boss_engine_utils::string_clip::floor_char_boundary(&out, MAX_SCRUBBED_BYTES);
        out.truncate(head);
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrubs_tokens_pem_jwt_auth_and_long_base64() {
        let bk = "bkua_1234567890abcdef1234567890abcdef";
        let gho = "gho_1234567890abcdefghij1234567890";
        let ghp = "ghp_1234567890abcdefghij1234567890";
        let pat = "github_pat_11ABCDEFG_1234567890abcdef123456";
        let jwt = "eyJhbGciOiJFUzI1NiJ9.eyJpc3MiOiIxMjM0NSJ9.signaturePartHere";
        let pem = "-----BEGIN PRIVATE KEY-----\nMIIEvgIBADANBg\n-----END PRIVATE KEY-----";
        let b64 = "A".repeat(81);

        let raw = format!(
            "bk={bk} gho={gho} ghp={ghp} pat={pat} jwt={jwt}\nAuthorization: Bearer supersecret12345\n{pem}\nb64={b64}"
        );
        let cleaned = scrub(&raw);
        for needle in [bk, gho, ghp, pat, jwt, "supersecret12345", "MIIEvgIBADANBg", &b64] {
            assert!(!cleaned.contains(needle), "leaked {needle} in {cleaned}");
        }
        assert!(cleaned.contains(REDACTED));
    }

    #[test]
    fn preserves_short_non_secret_evidence() {
        let msg = "Explicit App ID 6ZYE3S7J62.dev.spinyfin.bossios (id BUNDLE1234)";
        assert_eq!(scrub(msg), msg);
    }

    #[test]
    fn keeps_80_char_run_and_redacts_81_char_run() {
        let exact_80 = "B".repeat(80);
        let over_80 = "C".repeat(81);
        assert_eq!(scrub(&exact_80), exact_80);
        assert_eq!(scrub(&over_80), REDACTED);
    }

    #[test]
    fn scrubs_truncated_pem_block() {
        let truncated = "error: -----BEGIN PRIVATE KEY-----\nMIIEvgIBADAN";
        let cleaned = scrub(truncated);
        assert!(!cleaned.contains("MIIEvgIBADAN"));
        assert!(cleaned.contains(REDACTED));
    }
}
