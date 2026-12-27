//! Ferrum Modpack Engine (FME) core types.
//!
//! This module is intentionally independent of Packwiz. Provider adapters and
//! archive importers translate external formats into these native structures.
//! Keep this layer deterministic: network access and filesystem installation
//! belong in separate services built on top of this model.

use serde::{Deserialize, Serialize};
use std::path::{Component, Path};

pub const MANIFEST_FILE: &str = "ferrum-modpack.toml";
pub const MANIFEST_SCHEMA: u32 = 1;

pub const LOCK_FILE: &str = "ferrum-modpack.lock";
pub const LOCK_SCHEMA: u32 = 1;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Lockfile {
    pub schema: u32,
    /// SHA-256 of the exact ferrum-modpack.toml bytes used to resolve this lock.
    pub manifest_sha256: String,
    #[serde(default)]
    pub entries: Vec<LockEntry>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct LockEntry {
    pub provider: Provider,
    pub project_id: String,
    pub version_id: String,
    pub path: String,
    pub url: String,
    pub sha256: String,
    pub size: u64,
    pub filename: String,
}

impl Lockfile {
    /// Construct a lockfile from provider-resolved artifacts.
    /// The resolver supplies exact file metadata; FME owns validation and serialization.
    pub fn from_resolved(
        manifest: &Manifest,
        manifest_bytes: &[u8],
        entries: Vec<LockEntry>,
    ) -> Result<Self, Vec<ValidationIssue>> {
        let lock = Self {
            schema: LOCK_SCHEMA,
            manifest_sha256: sha256_hex(manifest_bytes),
            entries,
        };
        let issues = lock.validate_against(manifest, manifest_bytes);
        if issues.is_empty() { Ok(lock) } else { Err(issues) }
    }

    pub fn to_toml(&self) -> Result<String, Vec<ValidationIssue>> {
        let issues = self.validate_structure();
        if !issues.is_empty() { return Err(issues); }
        toml::to_string_pretty(self).map_err(|error| vec![issue(
            LOCK_FILE, format!("could not serialize lockfile: {error}")
        )])
    }

    pub fn parse(contents: &str) -> Result<Self, Vec<ValidationIssue>> {
        let lock: Self = toml::from_str(contents).map_err(|error| vec![issue(
            LOCK_FILE, format!("invalid TOML: {error}")
        )])?;
        let issues = lock.validate_structure();
        if issues.is_empty() { Ok(lock) } else { Err(issues) }
    }

    pub fn validate_structure(&self) -> Vec<ValidationIssue> {
        let mut issues = Vec::new();
        let mut destinations = std::collections::BTreeSet::new();
        let mut identities = std::collections::BTreeSet::new();
        if self.schema != LOCK_SCHEMA {
            issues.push(issue("schema", format!("unsupported lock schema {}; expected {}", self.schema, LOCK_SCHEMA)));
        }
        if !valid_sha256(&self.manifest_sha256) {
            issues.push(issue("manifest_sha256", "must be a 64-character hexadecimal SHA-256 digest"));
        }
        if self.entries.len() > 50_000 {
            issues.push(issue("entries", "contains more than 50,000 resolved files"));
        }
        for (index, entry) in self.entries.iter().enumerate() {
            let prefix = format!("entries[{index}]");
            if entry.project_id.trim().is_empty() || entry.version_id.trim().is_empty() {
                issues.push(issue(&prefix, "project_id and version_id are required"));
            }
            if !safe_relative_path(&entry.path) {
                issues.push(issue(format!("{prefix}.path"), "must be a safe relative path"));
            }
            if !destinations.insert(entry.path.to_ascii_lowercase()) {
                issues.push(issue(format!("{prefix}.path"), "destination path is duplicated"));
            }
            let identity = format!("{:?}:{}:{}", entry.provider, entry.project_id, entry.version_id);
            if !identities.insert(identity) {
                issues.push(issue(&prefix, "provider project/version is duplicated in the lockfile"));
            }
            if !valid_sha256(&entry.sha256) {
                issues.push(issue(format!("{prefix}.sha256"), "must be a 64-character hexadecimal SHA-256 digest"));
            }
            if !safe_filename(&entry.filename) {
                issues.push(issue(format!("{prefix}.filename"), "must be a plain filename"));
            }
            match reqwest::Url::parse(&entry.url) {
                Ok(url) if url.scheme() == "https" && url.username().is_empty() && url.password().is_none() => {}
                _ => issues.push(issue(format!("{prefix}.url"), "must be a valid HTTPS download URL without embedded credentials")),
            }
        }
        issues
    }

    /// Verify that every locked artifact exists beneath root with its recorded size and SHA-256.
    /// Symbolic links are rejected for the root, intermediate directories and files.
    pub fn verify_files(&self, root: &Path) -> Vec<ValidationIssue> {
        use std::io::Read;
        use sha2::{Digest, Sha256};

        let mut issues = Vec::new();
        match std::fs::symlink_metadata(root) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return vec![issue("root", "instance root must be a real directory, not a symbolic link")];
            }
            Ok(_) => {}
            Err(error) => return vec![issue("root", format!("could not inspect instance root: {error}"))],
        }

        for (index, entry) in self.entries.iter().enumerate() {
            let field = format!("entries[{index}]");
            if !safe_relative_path(&entry.path) {
                issues.push(issue(format!("{field}.path"), "unsafe destination path"));
                continue;
            }
            let mut path = root.to_path_buf();
            let components = entry.path.split('/').collect::<Vec<_>>();
            let mut failed = false;
            for (component_index, component) in components.iter().enumerate() {
                path.push(component);
                let metadata = match std::fs::symlink_metadata(&path) {
                    Ok(metadata) => metadata,
                    Err(error) => {
                        issues.push(issue(format!("{field}.path"), format!("file is missing or inaccessible: {error}")));
                        failed = true;
                        break;
                    }
                };
                if metadata.file_type().is_symlink() {
                    issues.push(issue(format!("{field}.path"), "destination traverses a symbolic link"));
                    failed = true;
                    break;
                }
                let is_last = component_index + 1 == components.len();
                if (!is_last && !metadata.is_dir()) || (is_last && !metadata.is_file()) {
                    issues.push(issue(format!("{field}.path"), if is_last {
                        "locked artifact is not a regular file"
                    } else {
                        "destination parent is not a directory"
                    }));
                    failed = true;
                    break;
                }
                if is_last && metadata.len() != entry.size {
                    issues.push(issue(format!("{field}.size"), format!("expected {} bytes, found {} bytes", entry.size, metadata.len())));
                    failed = true;
                    break;
                }
            }
            if failed { continue; }

            let mut file = match std::fs::File::open(&path) {
                Ok(file) => file,
                Err(error) => {
                    issues.push(issue(format!("{field}.path"), format!("could not open locked artifact: {error}")));
                    continue;
                }
            };
            let mut hasher = Sha256::new();
            let mut buffer = [0u8; 64 * 1024];
            let mut read_error = None;
            loop {
                match file.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(count) => hasher.update(&buffer[..count]),
                    Err(error) => { read_error = Some(error); break; }
                }
            }
            if let Some(error) = read_error {
                issues.push(issue(format!("{field}.sha256"), format!("could not hash locked artifact: {error}")));
                continue;
            }
            let digest = hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect::<String>();
            if !digest.eq_ignore_ascii_case(&entry.sha256) {
                issues.push(issue(format!("{field}.sha256"), "downloaded file does not match the locked SHA-256"));
            }
        }
        issues
    }

    /// Ensure a lock is complete and corresponds exactly to the manifest dependencies.
    pub fn validate_against(&self, manifest: &Manifest, manifest_bytes: &[u8]) -> Vec<ValidationIssue> {
        let mut issues = self.validate_structure();
        let actual_digest = sha256_hex(manifest_bytes);
        if self.manifest_sha256 != actual_digest {
            issues.push(issue("manifest_sha256", "does not match the supplied manifest file"));
        }
        let expected = manifest.mods.iter().filter(|dependency| dependency.enabled).map(|dependency| (
            format!("{:?}:{}:{}", dependency.provider, dependency.project_id, dependency.version_id),
            dependency.path.as_str()
        )).collect::<std::collections::BTreeMap<_, _>>();
        let actual = self.entries.iter().map(|entry| (
            format!("{:?}:{}:{}", entry.provider, entry.project_id, entry.version_id),
            entry.path.as_str()
        )).collect::<std::collections::BTreeMap<_, _>>();
        for (identity, path) in &expected {
            match actual.get(identity) {
                None => issues.push(issue("entries", format!("missing locked dependency {identity}"))),
                Some(locked_path) if locked_path != path => issues.push(issue("entries", format!("destination mismatch for {identity}"))),
                _ => {}
            }
        }
        for identity in actual.keys() {
            if !expected.contains_key(identity) {
                issues.push(issue("entries", format!("lock contains dependency not present in manifest: {identity}")));
            }
        }
        issues
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn safe_filename(value: &str) -> bool {
    !value.is_empty() && value.len() <= 255 && value != "." && value != ".."
        && !value.contains('/') && !value.contains('\\') && !value.chars().any(char::is_control)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Manifest {
    pub schema: u32,
    pub pack: PackMetadata,
    pub minecraft: MinecraftTarget,
    #[serde(default)]
    pub mods: Vec<ModDependency>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PackMetadata {
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub authors: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MinecraftTarget {
    pub version: String,
    #[serde(default)]
    pub loader: Loader,
    #[serde(default)]
    pub loader_version: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Loader {
    #[default]
    Vanilla,
    NeoForge,
    Fabric,
    Quilt,
    Forge,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModDependency {
    /// Whether FME should resolve and install this dependency.
    #[serde(default = "default_mod_enabled")]
    pub enabled: bool,
    /// Stable provider identity: modrinth, curseforge, or direct.
    pub provider: Provider,
    /// Provider project ID, or a stable local identifier for direct files.
    pub project_id: String,
    /// Exact provider version/file ID. FME manifests are reproducible by default.
    pub version_id: String,
    /// Relative destination inside the instance, normally mods/<filename>.
    pub path: String,
    /// Direct .mrpack artifacts retain their original source and integrity metadata.
    #[serde(default)]
    pub direct_url: Option<String>,
    #[serde(default)]
    pub expected_size: Option<u64>,
    #[serde(default)]
    pub expected_hashes: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub side: ModSide,
    #[serde(default)]
    pub required: bool,
    /// When true, automatic update operations must leave this dependency at its pinned version.
    #[serde(default)]
    pub pinned: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    Modrinth,
    CurseForge,
    Direct,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ModSide {
    #[default]
    Both,
    Client,
    Server,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidationIssue {
    pub field: String,
    pub message: String,
}

fn default_mod_enabled() -> bool { true }

impl Manifest {
    /// Return dependencies eligible for an automatic update.
    /// Pinned entries are omitted unless the caller explicitly requests an override.
    pub fn update_targets(&self, include_pinned: bool) -> Vec<&ModDependency> {
        self.mods.iter().filter(|dependency| dependency.enabled && (include_pinned || !dependency.pinned)).collect()
    }

    /// Parse and validate the native FME manifest.
    pub fn parse(contents: &str) -> Result<Self, Vec<ValidationIssue>> {
        let manifest: Self = toml::from_str(contents).map_err(|error| {
            vec![ValidationIssue {
                field: MANIFEST_FILE.into(),
                message: format!("invalid TOML: {error}"),
            }]
        })?;
        let issues = manifest.validate();
        if issues.is_empty() { Ok(manifest) } else { Err(issues) }
    }

    /// Validate schema, identifiers, target and every managed destination.
    pub fn validate(&self) -> Vec<ValidationIssue> {
        let mut issues = Vec::new();
        let mut paths = std::collections::BTreeSet::new();
        let mut projects = std::collections::BTreeSet::new();

        if self.schema != MANIFEST_SCHEMA {
            issues.push(issue("schema", format!("unsupported schema {}; expected {}", self.schema, MANIFEST_SCHEMA)));
        }
        for (field, value) in [
            ("pack.id", self.pack.id.as_str()),
            ("pack.name", self.pack.name.as_str()),
            ("pack.version", self.pack.version.as_str()),
            ("minecraft.version", self.minecraft.version.as_str()),
        ] {
            if value.trim().is_empty() || value.chars().any(char::is_control) {
                issues.push(issue(field, "must be non-empty and contain no control characters"));
            }
        }
        if !valid_id(&self.pack.id) {
            issues.push(issue("pack.id", "must contain only lowercase letters, numbers, dots, underscores or hyphens"));
        }
        if self.minecraft.loader_version.as_deref().is_some_and(|version|
            version.trim().is_empty() || version.len() > 256 || version.chars().any(char::is_control)) {
            issues.push(issue("minecraft.loader_version", "must be a non-empty version string of at most 256 characters"));
        }
        if self.mods.len() > 50_000 {
            issues.push(issue("mods", "contains more than 50,000 dependencies"));
        }
        for (index, dependency) in self.mods.iter().enumerate() {
            let prefix = format!("mods[{index}]");
            if dependency.project_id.trim().is_empty() || dependency.version_id.trim().is_empty() {
                issues.push(issue(&prefix, "project_id and version_id are required"));
            }
            if !safe_relative_path(&dependency.path) {
                issues.push(issue(format!("{prefix}.path"), "must be a safe relative path without traversal, roots or empty components"));
            }
            if !paths.insert(dependency.path.to_ascii_lowercase()) {
                issues.push(issue(format!("{prefix}.path"), "destination path is duplicated"));
            }
            if dependency.provider == Provider::Direct {
                if !dependency.direct_url.as_deref().is_some_and(|url|
                    url.starts_with("https://") && url.len() <= 4096 && !url.chars().any(char::is_control))
                {
                    issues.push(issue(format!("{prefix}.direct_url"), "direct dependencies require a valid HTTPS download URL"));
                }
                if !dependency.expected_size.is_some_and(|size| (1..=2 * 1024 * 1024 * 1024).contains(&size)) {
                    issues.push(issue(format!("{prefix}.expected_size"), "direct dependencies require a file size between 1 byte and 2 GiB"));
                }
                let valid_digest = |algorithm: &str, length: usize| dependency.expected_hashes.get(algorithm)
                    .is_some_and(|value| value.len() == length && value.bytes().all(|byte| byte.is_ascii_hexdigit()));
                if !valid_digest("sha1", 40) && !valid_digest("sha512", 128) {
                    issues.push(issue(format!("{prefix}.expected_hashes"), "direct dependencies require a valid SHA-1 or SHA-512 digest"));
                }
            }
            let key = format!("{:?}:{}:{}", dependency.provider, dependency.project_id, dependency.version_id);
            if !projects.insert(key) {
                issues.push(issue(&prefix, "the same provider project/version is listed more than once"));
            }
        }
        issues
    }
}

fn issue(field: impl Into<String>, message: impl Into<String>) -> ValidationIssue {
    ValidationIssue { field: field.into(), message: message.into() }
}

fn valid_id(value: &str) -> bool {
    !value.is_empty() && value.len() <= 128
        && value.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'_' | b'-'))
}

fn safe_portable_component(value: &str) -> bool {
    if value.is_empty() || value.ends_with('.') || value.ends_with(' ')
        || value.chars().any(char::is_control)
    {
        return false;
    }
    let stem = value.split('.').next().unwrap_or_default()
        .trim_end_matches(|character| character == ' ' || character == '.')
        .to_ascii_uppercase();
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return false;
    }
    !["COM", "LPT"].iter().any(|prefix| {
        stem.strip_prefix(prefix).is_some_and(|suffix| {
            suffix.len() == 1 && matches!(suffix.as_bytes()[0], b'1'..=b'9')
        })
    })
}

fn safe_relative_path(value: &str) -> bool {
    if value.is_empty() || value.len() > 512
        || value.contains('\\') || value.contains('\0') || value.contains(':')
        || value.starts_with('/') || value.ends_with('/')
        || value.split('/').any(|component| {
            component == "." || component == ".." || !safe_portable_component(component)
        })
    {
        return false;
    }
    let mut components = value.split('/');
    let first = components.next().unwrap_or_default();
    if [
        ".ferrum", "versions", "libraries", "assets", "natives", "saves",
    ].iter().any(|reserved| first.eq_ignore_ascii_case(reserved)) {
        return false;
    }
    if components.next().is_none()
        && (first.eq_ignore_ascii_case(MANIFEST_FILE) || first.eq_ignore_ascii_case(LOCK_FILE))
    {
        return false;
    }
    let path = Path::new(value);
    path.is_relative()
        && path.components().all(|component| matches!(component, Component::Normal(_)))
        && path.components().count() > 0
}

/// Classify a managed Minecraft asset from its canonical game-directory path.
/// Only files under mods/ are loader-specific mods; resourcepacks/ and
/// shaderpacks/ are independent client assets and must never enter mod resolution.
pub fn asset_type_for_path(path: &str) -> &'static str {
    match path.split('/').next() {
        Some("mods") => "mod",
        Some("resourcepacks") => "resource_pack",
        Some("shaderpacks") => "shader_pack",
        _ => "other",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Manifest {
        Manifest {
            schema: MANIFEST_SCHEMA,
            pack: PackMetadata { id: "example-pack".into(), name: "Example Pack".into(), version: "1.0.0".into(), summary: None, authors: vec![] },
            minecraft: MinecraftTarget { version: "1.21.11".into(), loader: Loader::NeoForge, loader_version: None },
            mods: vec![ModDependency {
                enabled: true, provider: Provider::Modrinth, project_id: "example-project".into(),
                version_id: "example-version".into(), path: "mods/example.jar".into(), direct_url: None, expected_size: None, expected_hashes: Default::default(),
                side: ModSide::Both, required: true, pinned: false,
            }],
        }
    }

    #[test]
    fn direct_dependencies_require_https_size_and_integrity_metadata() {
        let mut manifest = sample();
        manifest.mods[0].provider = Provider::Direct;
        manifest.mods[0].direct_url = Some("https://cdn.example.org/mod.jar".into());
        manifest.mods[0].expected_size = Some(1024);
        manifest.mods[0].expected_hashes.insert(
            "sha1".into(), "0123456789012345678901234567890123456789".into()
        );
        assert!(manifest.validate().is_empty());

        manifest.mods[0].direct_url = None;
        manifest.mods[0].expected_size = Some(0);
        manifest.mods[0].expected_hashes.clear();
        let issues = manifest.validate();
        assert!(issues.iter().any(|item| item.field == "mods[0].direct_url"));
        assert!(issues.iter().any(|item| item.field == "mods[0].expected_size"));
        assert!(issues.iter().any(|item| item.field == "mods[0].expected_hashes"));
    }

    #[test]
    fn older_manifest_entries_default_to_enabled_and_unpinned() {
        let contents = r#"
schema = 1
[pack]
id = "legacy-pack"
name = "Legacy Pack"
version = "1.0.0"
[minecraft]
version = "1.21.1"
loader = "fabric"
[[mods]]
provider = "modrinth"
project_id = "sodium"
version_id = "version-1"
path = "mods/sodium.jar"
"#;
        let manifest = Manifest::parse(contents).expect("legacy manifest remains valid");
        assert!(!manifest.mods[0].pinned);
        assert!(manifest.mods[0].enabled);
    }

    #[test]
    fn automatic_updates_exclude_pinned_mods_unless_overridden() {
        let mut manifest = sample();
        manifest.mods.push(ModDependency {
            enabled: true, provider: Provider::CurseForge,
            project_id: "another-project".into(),
            version_id: "another-version".into(),
            path: "mods/another.jar".into(), direct_url: None, expected_size: None, expected_hashes: Default::default(),
            side: ModSide::Both,
            required: true,
            pinned: true,
        });
        let automatic = manifest.update_targets(false);
        assert_eq!(automatic.len(), 1);
        assert_eq!(automatic[0].project_id, "example-project");
        let overridden = manifest.update_targets(true);
        assert_eq!(overridden.len(), 2);
    }

    #[test]
    fn disabled_dependencies_are_excluded_from_automatic_updates() {
        let mut manifest = sample();
        manifest.mods[0].enabled = false;
        assert!(manifest.update_targets(false).is_empty());
        assert!(manifest.update_targets(true).is_empty());
    }

    #[test]
    fn accepts_a_valid_native_manifest() {
        assert!(sample().validate().is_empty());
    }

    #[test]
    fn rejects_unsafe_and_duplicate_paths() {
        let mut manifest = sample();
        manifest.mods[0].path = "../outside.jar".into();
        manifest.mods.push(ModDependency {
            enabled: true, provider: Provider::CurseForge, project_id: "123".into(), version_id: "456".into(),
            path: "../outside.jar".into(), direct_url: None, expected_size: None, expected_hashes: Default::default(), side: ModSide::Server, required: false, pinned: false,
        });
        let issues = manifest.validate();
        assert!(issues.iter().any(|item| item.field == "mods[0].path"));
        assert!(issues.iter().any(|item| item.field == "mods[1].path"));
    }

    #[test]
    fn rejects_non_portable_destination_paths() {
        for path in [
            "/rooted.jar",
            "C:/outside.jar",
            "mods//bad.jar",
            "mods/",
            "mods/./test.jar",
            "mods/../test.jar",
            ".ferrum/pack-overrides.json",
            "ferrum-modpack.toml",
            "ferrum-modpack.lock",
            "versions/1.21.1/client.jar",
            "libraries/org/example/library.jar",
            "assets/indexes/1.21.json",
            "natives/libexample.so",
            "saves/World/level.dat",
            "mods//duplicate.jar",
            "mods/NUL.jar",
            "mods/COM1.jar",
            "mods/trailing.",
        ] {
            assert!(!safe_relative_path(path), "accepted unsafe path: {path}");
        }
    }


    #[test]
    fn creates_and_roundtrips_a_native_lockfile() {
        let manifest = sample();
        let bytes = b"manifest bytes";
        let lock = Lockfile::from_resolved(&manifest, bytes, vec![LockEntry {
            provider: Provider::Modrinth, project_id: "example-project".into(),
            version_id: "example-version".into(), path: "mods/example.jar".into(),
            url: "https://cdn.example.org/example.jar".into(),
            sha256: "c".repeat(64), size: 42, filename: "example.jar".into(),
        }]).expect("resolved lockfile");
        let serialized = lock.to_toml().expect("serialize lockfile");
        let parsed = Lockfile::parse(&serialized).expect("parse lockfile");
        assert_eq!(parsed, lock);
        assert!(parsed.validate_against(&manifest, bytes).is_empty());
    }

    #[test]
    fn lockfile_requires_https_and_valid_hashes() {
        let lock = Lockfile {
            schema: LOCK_SCHEMA,
            manifest_sha256: "a".repeat(64),
            entries: vec![LockEntry {
                provider: Provider::Modrinth, project_id: "project".into(),
                version_id: "version".into(), path: "mods/test.jar".into(),
                url: "http://example.com/test.jar".into(), sha256: "bad".into(),
                size: 12, filename: "test.jar".into(),
            }],
        };
        let issues = lock.validate_structure();
        assert!(issues.iter().any(|item| item.field == "entries[0].url"));
        assert!(issues.iter().any(|item| item.field == "entries[0].sha256"));
    }

    #[test]
    fn verifies_locked_artifact_size_and_sha256() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("fme-lock-test-{}-{nonce}", std::process::id()));
        std::fs::create_dir_all(root.join("mods")).unwrap();
        let bytes = b"test mod artifact";
        std::fs::write(root.join("mods/test.jar"), bytes).unwrap();
        let lock = Lockfile {
            schema: LOCK_SCHEMA,
            manifest_sha256: "a".repeat(64),
            entries: vec![LockEntry {
                provider: Provider::Modrinth, project_id: "project".into(),
                version_id: "version".into(), path: "mods/test.jar".into(),
                url: "https://cdn.example.org/test.jar".into(),
                sha256: sha256_hex(bytes), size: bytes.len() as u64, filename: "test.jar".into(),
            }],
        };
        assert!(lock.verify_files(&root).is_empty());
        std::fs::write(root.join("mods/test.jar"), b"tampered").unwrap();
        assert!(!lock.verify_files(&root).is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn lockfile_must_match_exact_manifest_bytes_and_dependencies() {
        let manifest = sample();
        let bytes = b"manifest bytes";
        let lock = Lockfile {
            schema: LOCK_SCHEMA,
            manifest_sha256: sha256_hex(bytes),
            entries: vec![LockEntry {
                provider: Provider::Modrinth, project_id: "example-project".into(),
                version_id: "example-version".into(), path: "mods/example.jar".into(),
                url: "https://cdn.example.org/example.jar".into(),
                sha256: "b".repeat(64), size: 100, filename: "example.jar".into(),
            }],
        };
        assert!(lock.validate_against(&manifest, bytes).is_empty());
        assert!(!lock.validate_against(&manifest, b"changed").is_empty());
    }

    #[test]
    fn classifies_mods_resource_packs_shaderpacks_and_other_assets() {
        assert_eq!(asset_type_for_path("mods/example.jar"), "mod");
        assert_eq!(asset_type_for_path("resourcepacks/example.zip"), "resource_pack");
        assert_eq!(asset_type_for_path("resourcepacks/Example/pack.mcmeta"), "resource_pack");
        assert_eq!(asset_type_for_path("shaderpacks/example.zip"), "shader_pack");
        assert_eq!(asset_type_for_path("config/options.txt"), "other");
    }

    #[test]
    fn parses_toml_and_checks_schema() {
        let contents = r#"
schema = 1

[pack]
id = "example-pack"
name = "Example Pack"
version = "1.0.0"

[minecraft]
version = "1.21.11"
loader = "neoforge"
"#;
        let manifest = Manifest::parse(contents).expect("valid manifest");
        assert_eq!(manifest.minecraft.loader, Loader::NeoForge);
    }
}
