use std::collections::BTreeMap;

use serde::{
    Deserialize, Deserializer, Serialize,
    de::{IgnoredAny, MapAccess, Visitor},
};

use crate::Diagnostic;

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Order {
    #[default]
    Sequential,
    Parallel,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct HostClass {
    #[serde(default)]
    pub os: String,
    #[serde(default)]
    pub notes: String,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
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

#[derive(Debug, Clone, Default, Deserialize, Serialize, bon::Builder)]
#[builder(on(String, into))]
#[serde(default)]
pub struct FrontMatter {
    pub kind: Option<String>,
    pub title: Option<String>,
    #[builder(default)]
    pub order: Order,
    #[builder(default)]
    pub classes: BTreeMap<String, HostClass>,
    #[builder(default)]
    pub hosts: BTreeMap<String, Host>,
    /// The names in `hosts`, in the order the document declares them.
    #[builder(default)]
    #[serde(skip_deserializing)]
    pub host_order: Vec<String>,
}

/// Reads the `hosts` keys in document order, which the sorted map loses.
#[derive(Default, Deserialize)]
#[serde(default)]
struct DeclaredHosts {
    #[serde(deserialize_with = "keys_in_order")]
    hosts: Vec<String>,
}

fn keys_in_order<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    struct Keys;
    impl<'de> Visitor<'de> for Keys {
        type Value = Vec<String>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("a mapping of hosts")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut keys = Vec::new();
            while let Some((key, _)) = map.next_entry::<String, IgnoredAny>()? {
                keys.push(key);
            }
            Ok(keys)
        }
    }
    deserializer.deserialize_map(Keys)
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
                let yaml = &source[first.len()..end];
                let error = |e: serde_yaml::Error| Diagnostic::new(1, "front-matter", e.to_string());
                let mut front: Self = serde_yaml::from_str(yaml).map_err(error)?;
                front.host_order = serde_yaml::from_str::<DeclaredHosts>(yaml).map_err(error)?.hosts;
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
