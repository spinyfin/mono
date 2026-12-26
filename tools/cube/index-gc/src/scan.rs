use std::collections::{HashMap, HashSet};
use std::fs::{self, Metadata};
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::{format, quarantine};

pub(crate) fn old(meta: &Metadata, cutoff: SystemTime) -> io::Result<bool> {
    Ok(meta.modified()? < cutoff)
}

#[derive(PartialEq, Eq)]
struct Stamp {
    modified: SystemTime,
    len: u64,
    #[cfg(unix)]
    inode: u64,
}

impl Stamp {
    fn new(meta: &Metadata) -> io::Result<Self> {
        Ok(Self {
            modified: meta.modified()?,
            len: meta.len(),
            #[cfg(unix)]
            inode: {
                use std::os::unix::fs::MetadataExt;
                meta.ino()
            },
        })
    }
}

pub(crate) struct Scan {
    pub directories: Vec<String>,
    pub reachable: HashSet<String>,
    parents: HashMap<String, Option<String>>,
    entries: HashMap<PathBuf, Stamp>,
    old: Vec<String>,
}

impl Scan {
    pub fn load(repo: &Path, cutoff: SystemTime) -> io::Result<Self> {
        // A missing/unreadable operation directory is not an empty op store.
        let _ = fs::read_dir(repo.join("op_store/operations"))?;
        let mut scan = Self {
            directories: format::directories(repo)?,
            reachable: HashSet::new(),
            parents: HashMap::new(),
            entries: HashMap::new(),
            old: Vec::new(),
        };
        let mut fresh = Vec::new();
        for entry in fs::read_dir(repo.join("index/segments"))? {
            let entry = entry?;
            if format::temporary(&entry)? {
                continue;
            }
            let name = format::id(entry.file_name().as_encoded_bytes())?;
            let path = entry.path();
            let parent = format::parent(&path)?;
            if old(&format::regular(&path)?, cutoff)? {
                scan.old.push(name.clone());
            } else {
                // A fresh, not-yet-linked segment also protects its parents.
                fresh.push(name.clone());
            }
            scan.parents.insert(name, parent);
        }
        // Verify all dependency chains, including orphan segments. Missing or
        // cyclic parent metadata is never evidence that another file is unused.
        let mut depths = HashMap::new();
        for name in scan.parents.keys() {
            let mut chain = HashSet::new();
            let mut ordered = Vec::new();
            let mut current = Some(name);
            let mut depth = 0;
            while let Some(name) = current {
                if let Some(known) = depths.get(name) {
                    depth = *known;
                    break;
                }
                if !chain.insert(name.clone()) {
                    return Err(format::invalid("cycle in commit segment parents"));
                }
                ordered.push(name.clone());
                current = scan
                    .parents
                    .get(name)
                    .ok_or_else(|| format::invalid(format!("missing parent {name}")))?
                    .as_ref();
            }
            for name in ordered.into_iter().rev() {
                depth += 1;
                depths.insert(name, depth);
            }
        }
        // Children first even across batches, so an interruption never leaves
        // an orphan child whose parent was collected in an earlier batch.
        scan.old
            .sort_unstable_by(|a, b| depths[b].cmp(&depths[a]).then_with(|| a.cmp(b)));
        for name in fresh {
            scan.mark(repo, name)?;
        }
        Ok(scan)
    }

    pub fn validate_links(&mut self, repo: &Path) -> io::Result<()> {
        for directory in self.directories.clone() {
            for entry in fs::read_dir(repo.join("index").join(&directory))? {
                let entry = entry?;
                if format::temporary(&entry)? {
                    continue;
                }
                format::id(entry.file_name().as_encoded_bytes())?;
                let target = format::link(&entry.path(), &directory)?;
                if !self.parents.contains_key(&target) {
                    // A writer may have published a new segment since the
                    // directory scan. Follow it rather than rejecting activity.
                    self.mark(repo, target)?;
                }
            }
        }
        Ok(())
    }

    pub fn refresh_roots(&mut self, repo: &Path) -> io::Result<()> {
        // A newly created directory is part of the root set immediately.
        self.directories = format::directories(repo)?;
        for directory in self.directories.clone() {
            for entry in fs::read_dir(repo.join("index").join(&directory))? {
                let entry = entry?;
                if format::temporary(&entry)? {
                    continue;
                }
                format::id(entry.file_name().as_encoded_bytes())?;
                let path = entry.path();
                let stamp = Stamp::new(&format::regular(&path)?)?;
                if self.entries.get(&path) != Some(&stamp) {
                    self.mark(repo, format::link(&path, &directory)?)?;
                    self.entries.insert(path, stamp);
                }
            }
        }
        Ok(())
    }

    pub fn mark(&mut self, repo: &Path, mut name: String) -> io::Result<()> {
        let mut chain = HashSet::new();
        loop {
            if !chain.insert(name.clone()) {
                return Err(format::invalid("cycle in commit segment parents"));
            }
            if self.reachable.contains(&name) {
                return Ok(());
            }
            let parent = match self.parents.get(&name) {
                Some(parent) => parent.clone(),
                None => {
                    let live = repo.join("index/segments").join(&name);
                    let parent = match format::parent(&live) {
                        Ok(parent) => parent,
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {
                            format::parent(&quarantine::location(repo, "segments", &name))?
                        }
                        Err(error) => return Err(error),
                    };
                    self.parents.insert(name.clone(), parent.clone());
                    parent
                }
            };
            self.reachable.insert(name);
            match parent {
                Some(parent) => name = parent,
                None => return Ok(()),
            }
        }
    }

    pub fn candidates(&self) -> Vec<String> {
        self.old
            .iter()
            .filter(|name| !self.reachable.contains(*name))
            .cloned()
            .collect()
    }
}
