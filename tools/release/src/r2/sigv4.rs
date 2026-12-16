use std::collections::BTreeMap;

use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

pub(super) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(super) fn hash(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

pub(super) fn encode(value: &str, path: bool) -> String {
    value
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) || (path && b == b'/') {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

pub(super) fn query(pairs: &[(&str, &str)]) -> String {
    let mut pairs: Vec<_> = pairs
        .iter()
        .map(|(k, v)| (encode(k, false), encode(v, false)))
        .collect();
    pairs.sort();
    pairs
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

pub(super) struct Signer {
    pub access_key: String,
    pub secret_key: String,
    pub region: String,
}

impl Signer {
    pub fn authorization(&self, method: &str, path: &str, query: &str, headers: &BTreeMap<String, String>) -> String {
        let date = &headers["x-amz-date"];
        let names = headers.keys().cloned().collect::<Vec<_>>().join(";");
        let canonical_headers = headers
            .iter()
            .map(|(k, v)| format!("{k}:{}\n", v.split_whitespace().collect::<Vec<_>>().join(" ")))
            .collect::<String>();
        let canonical = format!(
            "{method}\n{path}\n{query}\n{canonical_headers}\n{names}\n{}",
            headers["x-amz-content-sha256"]
        );
        let scope = format!("{}/{}/s3/aws4_request", &date[..8], self.region);
        let to_sign = format!("AWS4-HMAC-SHA256\n{date}\n{scope}\n{}", hash(canonical.as_bytes()));
        let key = mac(format!("AWS4{}", self.secret_key).as_bytes(), &date[..8]);
        let key = mac(&key, &self.region);
        let key = mac(&key, "s3");
        let key = mac(&key, "aws4_request");
        format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope},SignedHeaders={names},Signature={}",
            self.access_key,
            hex(&mac(&key, &to_sign))
        )
    }
}

fn mac(key: &[u8], value: &str) -> Vec<u8> {
    let mut hmac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key length");
    hmac.update(value.as_bytes());
    hmac.finalize().into_bytes().to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    // Published AWS S3 single-chunk signature examples, including PUT and LIST:
    // https://docs.aws.amazon.com/AmazonS3/latest/developerguide/sig-v4-header-based-auth.html
    #[test]
    fn aws_signature_vectors() {
        let signer = Signer {
            access_key: "AKIAIOSFODNN7EXAMPLE".into(),
            secret_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(),
            region: "us-east-1".into(),
        };
        for (method, path, pairs, extras, body, expected) in [
            (
                "GET",
                "/test.txt",
                vec![],
                vec![("range", "bytes=0-9")],
                "",
                "f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41",
            ),
            (
                "PUT",
                "/test$file.text",
                vec![],
                vec![
                    ("date", "Fri, 24 May 2013 00:00:00 GMT"),
                    ("x-amz-storage-class", "REDUCED_REDUNDANCY"),
                ],
                "Welcome to Amazon S3.",
                "98ad721746da40c64f1a55b78f14c238d841ea1380cd77a1b5971af0ece108bd",
            ),
            (
                "GET",
                "/",
                vec![("lifecycle", "")],
                vec![],
                "",
                "fea454ca298b7da1c68078a5d1bdbfbbe0d65c699e0f91ac7a200a0136783543",
            ),
            (
                "GET",
                "/",
                vec![("prefix", "J"), ("max-keys", "2")],
                vec![],
                "",
                "34b48302e7b5fa45bde8084f4b7868a86f0a534bc59db6670ed5711ef69dc6f7",
            ),
        ] {
            let mut headers = BTreeMap::from([
                ("host".into(), "examplebucket.s3.amazonaws.com".into()),
                ("x-amz-date".into(), "20130524T000000Z".into()),
                ("x-amz-content-sha256".into(), hash(body.as_bytes())),
            ]);
            headers.extend(extras.into_iter().map(|(k, v)| (k.into(), v.into())));
            assert!(
                signer
                    .authorization(method, &encode(path, true), &query(&pairs), &headers)
                    .ends_with(expected)
            );
        }
        assert_eq!(encode("a /é+", false), "a%20%2F%C3%A9%2B");
    }
}
