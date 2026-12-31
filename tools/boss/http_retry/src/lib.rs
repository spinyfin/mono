//! Thin re-export of [`http_retry`] for Boss crates.
//!
//! Kept so existing `boss-http-retry` consumers stay on one stable crate name
//! while the retry policy, retry loop, backoff math, and process-wide
//! `reqwest::Client` / `rustls` crypto provider setup live in
//! `//lib/rust/http_retry`.

pub use http_retry::{RetryPolicy, backoff_delay, ensure_rustls_provider, http_client, jitter, retry_typed};
