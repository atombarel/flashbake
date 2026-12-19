//! One platform representation for the CLI, image configs, registry and local indexes.
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{fmt, str::FromStr};

#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct Platform {
    pub os: String,
    #[serde(rename = "architecture")]
    pub arch: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub variant: String,
    #[serde(
        rename = "os.version",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub version: String,
}

impl FromStr for Platform {
    type Err = anyhow::Error;
    fn from_str(value: &str) -> Result<Self> {
        let value = value.trim().to_ascii_lowercase();
        let (value, version) = value.split_once('@').unwrap_or((&value, ""));
        let parts = value.split('/').collect::<Vec<_>>();
        let (os, arch, variant) = match &parts[..] {
            [arch] => ("linux", *arch, ""),
            [os, arch] => (*os, *arch, ""),
            [os, arch, variant] if !variant.is_empty() => (*os, *arch, *variant),
            _ => bail!("invalid platform {value}"),
        };
        let (os, version) = if let Some((os, v)) = os.split_once('(') {
            ensure!(version.is_empty(), "duplicate OS version");
            (os, v.strip_suffix(')').context("invalid OS version")?)
        } else {
            (os, version)
        };
        ensure!(matches!(os, "linux" | "windows"), "unsupported OS {os}");
        let arch = match arch {
            "x86_64" | "x86-64" => "amd64",
            "x86" | "i386" | "i686" => "386",
            "aarch64" => "arm64",
            "powerpc64le" => "ppc64le",
            "powerpc64" if cfg!(target_endian = "little") => "ppc64le",
            "amd64" | "386" | "arm" | "arm64" | "ppc64le" | "ppc64" | "s390x" | "riscv64"
            | "mips" | "mipsle" | "mips64" | "mips64le" | "loong64" => arch,
            _ => bail!("unsupported architecture {arch}"),
        };
        let variant = match (arch, variant) {
            ("arm", "") => "v7".to_owned(),
            ("arm" | "arm64" | "amd64", v) if v.starts_with(|c: char| c.is_ascii_digit()) => {
                format!("v{v}")
            }
            (_, v) => v.to_owned(),
        };
        for s in [&variant[..], version] {
            ensure!(
                s.is_empty()
                    || (s.starts_with(|c: char| c.is_ascii_alphanumeric())
                        && s.bytes()
                            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))),
                "invalid platform component {s}"
            );
        }
        Ok(Self {
            os: os.into(),
            arch: arch.into(),
            variant,
            version: version.into(),
        })
    }
}

impl fmt::Display for Platform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.os)?;
        if !self.version.is_empty() {
            write!(f, "({})", self.version)?;
        }
        write!(f, "/{}", self.arch)?;
        if !self.variant.is_empty() {
            write!(f, "/{}", self.variant)?;
        }
        Ok(())
    }
}

impl Platform {
    pub fn arguments(host: &Self, platform: &Self) -> crate::vars::Vars {
        let mut globals = crate::vars::Vars::new();
        for (prefix, p) in [("BUILD", host), ("TARGET", platform)] {
            globals.insert(format!("{prefix}OS"), p.os.clone());
            globals.insert(format!("{prefix}ARCH"), p.arch.clone());
            globals.insert(format!("{prefix}VARIANT"), p.variant.clone());
            globals.insert(format!("{prefix}PLATFORM"), p.to_string());
            globals.insert(format!("{prefix}OSVERSION"), p.version.clone());
        }
        globals
    }

    pub fn host() -> Result<Self> {
        std::env::consts::ARCH.parse()
    }
    pub fn list(value: Option<&str>) -> Result<Vec<Self>> {
        let Some(value) = value else {
            return Ok(vec![Self::host()?]);
        };
        let mut platforms = Vec::new();
        for p in value.split(',') {
            let platform = p.parse::<Self>()?;
            ensure!(
                !platforms
                    .iter()
                    .any(|other: &Self| other.matches(&platform) && platform.matches(other)),
                "duplicate platform {platform}"
            );
            platforms.push(platform);
        }
        Ok(platforms)
    }

    fn variant_key(&self) -> &str {
        match (self.arch.as_str(), self.variant.as_str()) {
            ("arm", "" | "7") => "v7",
            ("arm64", "" | "8" | "v8.0") => "v8",
            ("amd64", "" | "1") => "v1",
            (_, v) => v,
        }
    }

    pub fn matches(&self, other: &Self) -> bool {
        self.os == other.os
            && self.arch == other.arch
            && self.variant_key() == other.variant_key()
            && (self.version.is_empty() || self.version == other.version)
    }

    /// An index may leave these optional fields to a nested index or config.
    /// Only reject a candidate early when it is known to be incompatible.
    pub fn could_match(&self, candidate: &Self) -> bool {
        self.os == candidate.os
            && self.arch == candidate.arch
            && (candidate.variant.is_empty() || self.variant_key() == candidate.variant_key())
            && (self.version.is_empty()
                || candidate.version.is_empty()
                || self.version == candidate.version)
    }

    pub fn inherit(mut self, parent: Option<&Self>) -> Result<Self> {
        if let Some(p) = parent {
            ensure!(
                self.os == p.os
                    && self.arch == p.arch
                    && (self.variant.is_empty()
                        || p.variant.is_empty()
                        || self.variant_key() == p.variant_key())
                    && (self.version.is_empty()
                        || p.version.is_empty()
                        || self.version == p.version),
                "image platform {self} conflicts with descriptor {p}"
            );
            if self.variant.is_empty() {
                self.variant.clone_from(&p.variant);
            }
            if self.version.is_empty() {
                self.version.clone_from(&p.version);
            }
        }
        Ok(self)
    }

    pub fn from_config(config: &Value, descriptor: Option<&Self>) -> Result<Self> {
        let actual: Self = Self::deserialize(config).context("invalid image platform")?;
        actual.inherit(descriptor)
    }

    pub fn apply(&self, config: &mut Value) {
        config["os"] = self.os.as_str().into();
        config["architecture"] = self.arch.as_str().into();
        if !self.variant.is_empty() {
            config["variant"] = self.variant.as_str().into();
        }
        if !self.version.is_empty() {
            config["os.version"] = self.version.as_str().into();
        }
    }

    // Preserve the original cache key for unqualified Linux references.
    pub fn cache_key(&self) -> String {
        if self.os == "linux" && self.variant.is_empty() && self.version.is_empty() {
            self.arch.clone()
        } else {
            self.to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn variant_and_version_selection() {
        let list = Platform::list(Some("linux/arm/v7,linux/386,linux/ppc64le,linux/s390x,linux/riscv64,windows(10.0.20348.1)/amd64")).unwrap();
        assert_eq!(list.len(), 6);
        assert!(list[0].matches(&"linux/arm".parse().unwrap()));
        assert!(!list[0].matches(&"linux/arm/v6".parse().unwrap()));
        assert!(list[5].matches(&"windows/amd64@10.0.20348.1".parse().unwrap()));
        assert!(!list[5].matches(&"windows/amd64@10.0.14393.1".parse().unwrap()));
        assert!(Platform::list(Some("linux/arm64,linux/arm64/v8")).is_err());
        let partial = Platform::from_config(
            &serde_json::json!({"os":"linux","architecture":"arm"}),
            None,
        )
        .unwrap();
        let wanted: Platform = "linux/arm/v6".parse().unwrap();
        assert!(wanted.could_match(&partial));
        assert!(!wanted.matches(&partial));
        let config = serde_json::json!({"os":"linux","architecture":"arm","variant":"v6"});
        assert_eq!(
            Platform::from_config(&config, Some(&partial)).unwrap(),
            wanted
        );
        assert!(Platform::from_config(&config, Some(&list[0])).is_err());
        assert_eq!(partial.inherit(Some(&wanted)).unwrap(), wanted);
        let windows = "windows/amd64".parse().unwrap();
        assert!(list[5].could_match(&windows));
        assert!(!list[5].matches(&windows));
    }
}
