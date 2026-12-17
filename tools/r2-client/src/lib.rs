//! A small client for Cloudflare R2's S3 API: SigV4 signing, streaming
//! single-PUT uploads with conditional writes, HEAD verification, GET, LIST and
//! DELETE. Credentials and signed headers are never logged.

mod client;
mod config;
mod error;
mod list;
mod sigv4;
mod transfer;

pub use client::{Client, Condition, Object, PutResult, Store};
pub use config::ClientConfig;
pub use error::RequestError;
pub use transfer::{Checksums, ObjectHead, Payload};
