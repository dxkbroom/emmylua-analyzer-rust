use std::path::{Path, PathBuf};

use semver::{Op, Version, VersionReq};
use serde::Deserialize;

use crate::{EmmyrcEnvironmentProvider, LuaFileInfo};

use super::{ADDONS_DIR, RESOURCE_DIR, walk_resource_dir};

pub(super) const ENVIRONMENTS_DIR: &str = "environments";

#[derive(Deserialize)]
struct Provider {
    default: Version,
    releases: Vec<Version>,
    coverage: Coverage,
    guard: Option<VersionGuard>,
    #[serde(default)]
    addons: Vec<String>,
}

#[derive(Deserialize)]
struct Coverage {
    from: Version,
    before: Version,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct VersionGuard {
    pub function: String,
    #[serde(default)]
    pub version_prefix: String,
    #[serde(default)]
    pub returns_one: bool,
}

pub(crate) struct SelectedProvider {
    pub releases: Vec<SelectedRelease>,
    pub guard: Option<VersionGuard>,
}

pub(crate) struct SelectedRelease {
    pub version: Version,
    pub entry: PathBuf,
}

pub(crate) struct ProviderRelease {
    pub version: Version,
    pub root: PathBuf,
    pub entry: PathBuf,
    pub files: Vec<LuaFileInfo>,
}

pub(crate) fn load_provider(
    resources_root: &Path,
    selection: &EmmyrcEnvironmentProvider,
) -> Result<(Vec<ProviderRelease>, Option<VersionGuard>), String> {
    let source = selection
        .source
        .strip_prefix("builtin:")
        .filter(|source| {
            !source.is_empty()
                && source
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
        .ok_or_else(|| format!("invalid built-in provider source: {}", selection.source))?;
    let base = Path::new(ENVIRONMENTS_DIR).join(source);
    let manifest = RESOURCE_DIR
        .get_file(base.join("provider.json"))
        .ok_or_else(|| format!("unknown environment provider: {}", selection.source))?;
    let provider: Provider = serde_json::from_slice(manifest.contents())
        .map_err(|error| format!("invalid provider metadata: {error}"))?;
    let releases = select_releases(&provider, &selection.version)?;
    let definitions = releases
        .into_iter()
        .map(|version| {
            let relative = base.join(version.to_string());
            let root = resources_root.join(&relative);
            let dir = RESOURCE_DIR
                .get_dir(&relative)
                .ok_or_else(|| format!("missing provider definitions for {version}"))?;
            if dir.get_file(relative.join("environment.lua")).is_none() {
                return Err(format!("missing environment.lua for {version}"));
            }
            let mut files = Vec::new();
            walk_resource_dir(dir, &mut files);
            for file in &mut files {
                file.path = resources_root
                    .join(&file.path)
                    .to_string_lossy()
                    .into_owned();
            }
            for addon in &provider.addons {
                let relative = Path::new(ADDONS_DIR).join(addon);
                let Some(dir) = RESOURCE_DIR.get_dir(&relative) else {
                    return Err(format!("missing provider addon {addon}"));
                };
                let mut addon_files = Vec::new();
                walk_resource_dir(dir, &mut addon_files);
                for file in addon_files {
                    let path = Path::new(&file.path);
                    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                        continue;
                    };
                    if !name.ends_with(".lua") {
                        continue;
                    }
                    let content = file
                        .content
                        .replace("---@class ", "---@class (internal) ")
                        .replace("---@alias ", "---@alias (internal) ");
                    files.push(LuaFileInfo {
                        path: root.join(name).to_string_lossy().into_owned(),
                        content,
                    });
                }
            }
            Ok(ProviderRelease {
                version: version.clone(),
                entry: root.join("environment.lua"),
                root,
                files,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    Ok((definitions, provider.guard))
}

fn select_releases<'a>(provider: &'a Provider, target: &str) -> Result<Vec<&'a Version>, String> {
    let exact = if target == "default" {
        Some(provider.default.clone())
    } else {
        Version::parse(target).ok()
    };
    let releases: Vec<_> = if let Some(exact) = exact {
        provider
            .releases
            .iter()
            .filter(|version| **version == exact)
            .collect()
    } else {
        // Accept both comma separators and whitespace between comparator terms.
        let target = if target.contains(',') {
            target.to_owned()
        } else {
            let mut normalized = String::new();
            for token in target.split_whitespace() {
                if !normalized.is_empty() && !normalized.ends_with(['<', '>', '=', '~', '^']) {
                    normalized.push(',');
                }
                normalized.push_str(token);
            }
            normalized
        };
        let requirement = VersionReq::parse(&target)
            .map_err(|error| format!("invalid environment version requirement: {error}"))?;
        if !range_is_covered(&requirement, &provider.coverage) {
            return Err(format!(
                "provider definitions do not cover environment versions {target}"
            ));
        }
        provider
            .releases
            .iter()
            .filter(|version| requirement.matches(version))
            .collect()
    };
    if releases.is_empty() {
        return Err(format!(
            "no bundled definitions match environment version {target}"
        ));
    }
    Ok(releases)
}

fn range_is_covered(requirement: &VersionReq, coverage: &Coverage) -> bool {
    let mut lower = None;
    let mut upper = None;
    for comparator in &requirement.comparators {
        if !comparator.pre.is_empty() {
            return false;
        }
        let major = comparator.major;
        let minor = comparator.minor.unwrap_or(0);
        let patch = comparator.patch.unwrap_or(0);
        let floor = Version::new(major, minor, patch);
        let next_major = || major.checked_add(1).map(|major| Version::new(major, 0, 0));
        let next_minor = || {
            minor
                .checked_add(1)
                .map(|minor| Version::new(major, minor, 0))
        };
        let next_patch = || {
            patch
                .checked_add(1)
                .map(|patch| Version::new(major, minor, patch))
        };
        let next_prefix = || match (comparator.minor, comparator.patch) {
            (None, _) => next_major(),
            (Some(_), None) => next_minor(),
            (Some(_), Some(_)) => next_patch(),
        };
        let (from, before) = match comparator.op {
            Op::GreaterEq => (Some(floor), None),
            Op::Greater => (next_prefix(), None),
            Op::Less => (None, Some(floor)),
            Op::LessEq => (None, next_prefix()),
            Op::Exact | Op::Wildcard => (Some(floor), next_prefix()),
            Op::Tilde => (
                Some(floor),
                if comparator.minor.is_none() {
                    next_major()
                } else {
                    next_minor()
                },
            ),
            Op::Caret => {
                let ceiling = if major > 0 || comparator.minor.is_none() {
                    next_major()
                } else if minor > 0 || comparator.patch.is_none() {
                    next_minor()
                } else {
                    next_patch()
                };
                (Some(floor), ceiling)
            }
            _ => return false,
        };
        if let Some(from) = from {
            lower = Some(lower.map_or(from.clone(), |old: Version| old.max(from)));
        }
        if let Some(before) = before {
            upper = Some(upper.map_or(before.clone(), |old: Version| old.min(before)));
        }
    }
    lower.is_some_and(|lower| lower >= coverage.from)
        && upper.is_some_and(|upper| upper <= coverage.before)
}
