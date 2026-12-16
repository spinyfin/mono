use std::collections::HashMap;

use anyhow::{Context, Result, ensure};

// ListObjectsV2's small XML vocabulary. URL encoding keeps arbitrary object
// names out of XML; no DTDs, attributes, or general XML entities are evaluated.
pub(crate) fn parse_list(xml: &str) -> Result<(HashMap<String, u64>, Option<String>)> {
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

/// The text of the first `<name>` element, with the five XML entities decoded.
pub(crate) fn field(xml: &str, name: &str) -> Result<String> {
    let value = xml
        .split_once(&format!("<{name}>"))
        .and_then(|(_, rest)| rest.split_once(&format!("</{name}>")))
        .context("missing R2 XML field")?
        .0;
    ensure!(!value.contains('<'), "nested R2 XML field");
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
    fn paginated_list_decodes_keys_and_tokens_without_losing_plus() {
        let xml = "<ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><EncodingType>url</EncodingType><IsTruncated>true</IsTruncated><NextContinuationToken>a+/%=&amp;x</NextContinuationToken><Contents><Key>dir%2Fx+%C3%A9</Key><Size>42</Size></Contents></ListBucketResult>";
        let (objects, next) = parse_list(xml).unwrap();
        assert_eq!(objects.get("dir/x+é"), Some(&42));
        assert_eq!(next.as_deref(), Some("a+/%=&x"));
        assert!(parse_list(&xml.replace("<NextContinuationToken>", "<Missing>")).is_err());
        assert!(parse_list(&xml.replace("%2F", "%XX")).is_err());
        let (objects, _) = parse_list(&xml.replace("<EncodingType>url</EncodingType>", "")).unwrap();
        assert_eq!(objects.get("dir/x+é"), Some(&42));
        assert!(parse_list(&xml.replace("<EncodingType>url", "<EncodingType>base64")).is_err());
    }
}
