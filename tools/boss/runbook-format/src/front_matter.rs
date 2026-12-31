use std::collections::BTreeMap;

use serde::Deserialize;

use crate::Diagnostic;

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Order {
    #[default]
    Sequential,
    Parallel,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct HostClass {
    #[serde(default)]
    pub os: String,
    #[serde(default)]
    pub notes: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Host {
    #[serde(default)]
    pub class: String,
    #[serde(default)]
    pub os: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub status: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct FrontMatter {
    pub kind: Option<String>,
    pub title: Option<String>,
    pub order: Order,
    pub classes: BTreeMap<String, HostClass>,
    pub hosts: BTreeMap<String, Host>,
}

impl FrontMatter {
    pub(crate) fn parse(source: &str) -> Result<(Self, usize), Diagnostic> {
        let mut lines = source.split_inclusive('\n');
        let first = lines.next().unwrap_or_default();
        if first.trim() != "---" {
            return Ok((Self::default(), 0));
        }
        let mut end = first.len();
        for line in lines {
            if matches!(line.trim(), "---" | "...") {
                let mut front: Self = serde_yaml::from_str(&source[first.len()..end])
                    .map_err(|e| Diagnostic::new(1, "front-matter", e.to_string()))?;
                for (name, host) in &mut front.hosts {
                    if !host.class.is_empty() {
                        let class = front.classes.get(&host.class).ok_or_else(|| {
                            Diagnostic::new(1, "host-class", format!("Host {name} has unknown class {}", host.class))
                        })?;
                        if host.os.is_empty() {
                            host.os.clone_from(&class.os);
                        }
                    }
                }
                return Ok((front, end + line.len()));
            }
            end += line.len();
        }
        Err(Diagnostic::new(1, "front-matter", "Unclosed YAML front matter"))
    }

    pub(crate) fn resolve_hosts(&self, selectors: &[String], line: usize) -> Result<Vec<String>, Diagnostic> {
        for selector in selectors {
            if !self
                .hosts
                .iter()
                .any(|(name, host)| selector == name || selector == &host.class || selector == &host.os)
            {
                return Err(Diagnostic::new(
                    line,
                    "host-selector",
                    format!("Host selector {selector} matches no host"),
                ));
            }
        }
        Ok(self
            .hosts
            .iter()
            .filter(|(name, host)| {
                selectors.is_empty()
                    || selectors
                        .iter()
                        .any(|s| s == *name || s == &host.class || s == &host.os)
            })
            .map(|(name, _)| name.clone())
            .collect())
    }
}
