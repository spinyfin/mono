use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result, ensure};

use super::{
    client::Store,
    manifest::{Manifest, version},
};

fn release_key(key: &str) -> Option<[u64; 3]> {
    let parts: Vec<_> = key.split('/').collect();
    if parts.len() != 4 || parts[0] != "boss" {
        return None;
    }
    let v = parts[1].strip_prefix('v')?;
    let parsed = version(v).ok()?;
    if parts[2].len() != 16
        || !parts[2]
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    let zip = format!("Boss-{v}.zip");
    (parts[3] == zip || parts[3] == format!("{zip}.sha256")).then_some(parsed)
}

pub(super) async fn prune(store: &impl Store, manifest: &Manifest, objects: &HashMap<String, u64>) -> Result<()> {
    let latest = manifest.latest()?;
    let retained: HashSet<_> = manifest
        .releases
        .iter()
        .flat_map(|r| [&r.zip_key, &r.sha256_key])
        .collect();
    for key in objects.keys() {
        if retained.contains(key) || key == super::manifest::KEY {
            continue;
        }
        match release_key(key) {
            Some(v) if v <= latest => store.delete(key).await?,
            Some(_) => {}
            None => eprintln!("warning: retaining unrecognized R2 key {key:?}"),
        }
    }
    Ok(())
}

// ListObjectsV2's small XML vocabulary. URL encoding keeps arbitrary object
// names out of XML; no DTDs, attributes, or general XML entities are evaluated.
pub(super) fn parse_list(xml: &str) -> Result<(HashMap<String, u64>, Option<String>)> {
    ensure!(
        xml.contains("<ListBucketResult") && xml.contains("</ListBucketResult>") && !xml.contains("<!"),
        "invalid R2 list response"
    );
    // R2 may omit the element (e.g. on empty pages); only an explicit
    // non-url encoding is unusable.
    if xml.contains("<EncodingType>") {
        ensure!(
            field(xml, "EncodingType")? == "url",
            "R2 LIST did not return URL-encoded keys"
        );
    }
    let mut objects = HashMap::new();
    for rest in xml.split("<Contents>").skip(1) {
        let contents = rest.split_once("</Contents>").context("unclosed R2 list entry")?.0;
        let key = decode(&field(contents, "Key")?)?;
        objects.insert(key, field(contents, "Size")?.parse()?);
    }
    let next = match field(xml, "IsTruncated")?.as_str() {
        "false" => None,
        "true" => {
            let token = field(xml, "NextContinuationToken")?;
            ensure!(!token.is_empty(), "empty R2 continuation token");
            Some(token)
        }
        _ => anyhow::bail!("invalid R2 truncation flag"),
    };
    Ok((objects, next))
}

fn field(xml: &str, name: &str) -> Result<String> {
    let value = xml
        .split_once(&format!("<{name}>"))
        .and_then(|(_, rest)| rest.split_once(&format!("</{name}>")))
        .context("missing R2 list field")?
        .0;
    ensure!(!value.contains('<'), "nested R2 list field");
    let mut decoded = String::new();
    let mut rest = value;
    while let Some((before, after)) = rest.split_once('&') {
        decoded.push_str(before);
        let (entity, tail) = after.split_once(';').context("invalid XML entity")?;
        decoded.push(match entity {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "apos" => '\'',
            _ => anyhow::bail!("unsupported XML entity"),
        });
        rest = tail;
    }
    decoded.push_str(rest);
    Ok(decoded)
}

fn decode(value: &str) -> Result<String> {
    let mut bytes = Vec::new();
    let mut rest = value.as_bytes();
    while let Some((&first, tail)) = rest.split_first() {
        if first == b'%' {
            ensure!(tail.len() >= 2, "invalid URL-encoded R2 key");
            bytes.push(u8::from_str_radix(std::str::from_utf8(&tail[..2])?, 16)?);
            rest = &tail[2..];
        } else {
            bytes.push(first);
            rest = tail;
        }
    }
    Ok(String::from_utf8(bytes)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retention_matches_only_complete_release_keys() {
        assert_eq!(
            release_key("boss/v1.2.3/0123456789abcdef/Boss-1.2.3.zip.sha256"),
            Some([1, 2, 3])
        );
        for key in [
            "boss/v1.2.3/0123456789abcdef/Boss-1.2.4.zip",
            "boss/v1.2.3/0123456789abcdef/Boss-1.2.3.zip/extra",
            "boss/preflight/test",
            "other/v1.2.3/0123456789abcdef/Boss-1.2.3.zip",
            "boss/v1.02.3/0123456789abcdef/Boss-1.02.3.zip",
        ] {
            assert!(release_key(key).is_none(), "{key}");
        }
    }
    #[test]
    fn paginated_list_decodes_keys_and_tokens_without_losing_plus() {
        let xml = "<ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><EncodingType>url</EncodingType><IsTruncated>true</IsTruncated><NextContinuationToken>a+/%=&amp;x</NextContinuationToken><Contents><Key>boss%2Fx+%C3%A9</Key><Size>42</Size></Contents></ListBucketResult>";
        let (objects, next) = parse_list(xml).unwrap();
        assert_eq!(objects.get("boss/x+é"), Some(&42));
        assert_eq!(next.as_deref(), Some("a+/%=&x"));
        assert!(parse_list(&xml.replace("<NextContinuationToken>", "<Missing>")).is_err());
        assert!(parse_list(&xml.replace("%2F", "%XX")).is_err());
        let (objects, _) = parse_list(&xml.replace("<EncodingType>url</EncodingType>", "")).unwrap();
        assert_eq!(objects.get("boss/x+é"), Some(&42));
        assert!(parse_list(&xml.replace("<EncodingType>url", "<EncodingType>base64")).is_err());
    }
}
