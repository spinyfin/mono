//! Only the dependency metadata of jj's default index is interpreted here.
//! jj 0.26–0.46 use commit segment format 6. Since 0.33, operation links
//! encode SegmentControl instead of a textual segment id.
use std::fs::{self, File, Metadata};
use std::io::{self, Read};
use std::path::Path;

pub(crate) fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

pub(crate) fn id(bytes: &[u8]) -> io::Result<String> {
    if bytes.len() != 128 || !bytes.iter().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b)) {
        return Err(invalid("expected a 128-character lowercase hexadecimal id"));
    }
    Ok(String::from_utf8(bytes.to_vec()).expect("ASCII hex"))
}

pub(crate) fn regular(path: &Path) -> io::Result<Metadata> {
    let meta = fs::symlink_metadata(path).map_err(|error| at(path, error))?;
    if !meta.is_file() {
        return Err(invalid(format!("not a regular file: {}", path.display())));
    }
    Ok(meta)
}

/// jj publishes with NamedTempFile in each index directory. Only regular
/// .tmp files are ignorable; a renamed-away temporary file is harmless too.
pub(crate) fn temporary(entry: &fs::DirEntry) -> io::Result<bool> {
    if !entry.file_name().as_encoded_bytes().starts_with(b".tmp") {
        return Ok(false);
    }
    match regular(&entry.path()) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error),
    }
}

pub(crate) fn small_read(path: &Path) -> io::Result<Vec<u8>> {
    regular(path)?;
    let mut bytes = Vec::new();
    File::open(path)?.take(1024 * 1024 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > 1024 * 1024 {
        return Err(invalid("unexpectedly large operation link"));
    }
    Ok(bytes)
}

fn varint(bytes: &mut &[u8]) -> io::Result<u64> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let (&byte, rest) = bytes
            .split_first()
            .ok_or_else(|| invalid("truncated protobuf integer"))?;
        *bytes = rest;
        if shift == 63 && byte > 1 {
            return Err(invalid("protobuf integer overflow"));
        }
        value |= u64::from(byte & 127) << shift;
        if byte & 128 == 0 {
            return Ok(value);
        }
    }
    Err(invalid("protobuf integer overflow"))
}

pub(crate) fn link(path: &Path, directory: &str) -> io::Result<String> {
    link_inner(path, directory).map_err(|error| at(path, error))
}

fn at(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{}: {error}", path.display()))
}

fn link_inner(path: &Path, directory: &str) -> io::Result<String> {
    let bytes = small_read(path)?;
    if directory == "operations" {
        return id(&bytes);
    }
    let mut data = bytes.as_slice();
    let mut commit = None;
    while !data.is_empty() {
        match varint(&mut data)? {
            tag @ (10 | 26) => {
                if varint(&mut data)? != 64 || data.len() < 64 {
                    return Err(invalid("invalid segment id in operation link"));
                }
                if tag == 10 {
                    if commit.is_some() {
                        return Err(invalid("duplicate commit segment id"));
                    }
                    commit = Some(data[..64].iter().map(|b| format!("{b:02x}")).collect());
                }
                data = &data[64..];
            }
            16 => {
                u32::try_from(varint(&mut data)?).map_err(|_| invalid("invalid changed-path position"))?;
            }
            _ => return Err(invalid("unknown operation-link field; leaving this layout alone")),
        }
    }
    commit.ok_or_else(|| invalid("operation link has no commit segment"))
}

pub(crate) fn parent(path: &Path) -> io::Result<Option<String>> {
    parent_inner(path).map_err(|error| at(path, error))
}

fn parent_inner(path: &Path) -> io::Result<Option<String>> {
    regular(path)?;
    let mut file = File::open(path)?;
    let mut header = [0; 8];
    file.read_exact(&mut header)?;
    if u32::from_le_bytes(header[..4].try_into().unwrap()) != 6 {
        return Err(invalid("unknown commit segment format; leaving this layout alone"));
    }
    let length = u32::from_le_bytes(header[4..].try_into().unwrap());
    let parent = match length {
        0 => None,
        128 => {
            let mut name = [0; 128];
            file.read_exact(&mut name)?;
            Some(id(&name)?)
        }
        _ => return Err(invalid("unknown parent segment id length")),
    };
    // At least the four local-table counts must follow the dependency header.
    let mut counts = [0; 16];
    file.read_exact(&mut counts)?;
    Ok(parent)
}

pub(crate) fn directories(repo: &Path) -> io::Result<Vec<String>> {
    let index = repo.join("index");
    if small_read(&index.join("type"))? != b"default" {
        return Err(invalid("unknown index backend"));
    }
    let mut links = Vec::new();
    for entry in fs::read_dir(&index)? {
        let entry = entry?;
        if temporary(&entry)? {
            continue;
        }
        let name = entry.file_name();
        match name.to_str() {
            Some("operations" | "op_links") if entry.file_type()?.is_dir() => {
                links.push(name.into_string().unwrap());
            }
            Some("segments" | "changed_paths") if entry.file_type()?.is_dir() => {}
            Some("type") if entry.file_type()?.is_file() => {}
            _ => {
                return Err(invalid(format!(
                    "unrecognised index layout: {}",
                    entry.path().display()
                )));
            }
        }
    }
    if links.is_empty() || !index.join("segments").is_dir() {
        return Err(invalid("missing default-index directories"));
    }
    Ok(links)
}
