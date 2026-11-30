//! `.g4v/binaries.toml`: a repository's declaration that it ships precompiled binaries.
//!
//! ```toml
//! notes_ref        = "refs/notes/binaries"
//! release_repo     = "Owner/Name"
//! install_roots    = ["Game/Binaries", "UnrealEngine/Engine/Binaries"]
//! marker           = "Game/Binaries/Win64/.binkey"
//! block_if_running = ["DungeonBreakEditor.exe", "ShaderCompileWorker.exe"]
//! source_paths     = ["Game/Source", "Game/Plugins", "Game/DungeonBreak.uproject"]
//! launch           = ["Game/Binaries/Win64/DungeonBreakEditor.exe", "Game/DungeonBreak.uproject"]
//! post_sync        = { run = ["Sync.ps1", "-DependenciesOnly"], when_changed = ["UnrealEngine"] }
//! platforms        = ["windows-x86_64"]
//! ```
//!
//! A machine first looks for `.g4v/binaries.<os>.toml` (`binaries.macos.toml`, `binaries.windows.toml`, …, with
//! Rust's OS names) and uses `.g4v/binaries.toml` only when there is none. So each platform can have its own builds,
//! notes ref, install folders and commands, and a g4v that predates per-platform files still reads the shared one.
//!
//! Every path is checked here, when the file is loaded, so the rest of the module can rely on them.

use super::paths::{is_safe_rel, is_under};
use serde::Deserialize;
use std::path::Path;

pub const CONFIG_PATH: &str = ".g4v/binaries.toml";

/// This machine's own config file, looked for before [`CONFIG_PATH`].
pub fn platform_config_path() -> String {
    format!(".g4v/binaries.{}.toml", std::env::consts::OS)
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BinariesConfig {
    /// Where CI records per-commit build state, e.g. `refs/notes/binaries`.
    pub notes_ref: String,
    /// `owner/name` of the GitHub repository whose releases hold the builds.
    pub release_repo: String,
    /// The only folders files may be written to. Every manifest entry must be inside one.
    pub install_roots: Vec<String>,
    /// File holding the key of the installed build. The installed manifest is kept next to it.
    pub marker: String,
    /// Executables that hold the installed files open; installing waits until they are closed.
    #[serde(default)]
    pub block_if_running: Vec<String>,
    /// Local edits under these paths mean the user builds their own binaries (a programmer).
    #[serde(default)]
    pub source_paths: Vec<String>,
    /// Program to start for "Launch", then its arguments. Arguments naming an existing workspace path are passed
    /// as absolute paths.
    #[serde(default)]
    pub launch: Vec<String>,
    /// A command to run after the workspace moved, when one of `when_changed` changed.
    #[serde(default)]
    pub post_sync: Option<PostSync>,
    /// `<os>-<arch>` the builds run on (Rust's names: `windows-x86_64`, `macos-aarch64`, `linux-x86_64`, …). Empty:
    /// any. On any other machine g4v doesn't offer the builds at all: Get Latest works as for any repository.
    #[serde(default)]
    pub platforms: Vec<String>,
    /// The repository-relative file this was read from (not part of the file).
    #[serde(skip)]
    pub path: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PostSync {
    pub run: Vec<String>,
    /// Run only when one of these paths differs between the old and new commit. Empty = always.
    #[serde(default)]
    pub when_changed: Vec<String>,
}

/// A config as loaded from disk, with the hash that trust decisions are tied to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadedConfig {
    pub config: BinariesConfig,
    pub hash: String,
}

impl BinariesConfig {
    pub fn parse(text: &str) -> Result<BinariesConfig, String> {
        Self::parse_at(text, CONFIG_PATH)
    }

    /// Parses the text of the config file at `path` (repository-relative; used in messages and to find the same
    /// file in other commits).
    pub fn parse_at(text: &str, path: &str) -> Result<BinariesConfig, String> {
        let mut c: BinariesConfig = toml::from_str(text).map_err(|e| format!("{path} is not valid: {e}"))?;
        c.path = path.to_string();
        c.validate()?;
        Ok(c)
    }

    fn validate(&self) -> Result<(), String> {
        let path = &self.path;
        let bad = |what: &str, v: &str| Err(format!("{path}: {what} \"{v}\" is not allowed"));
        let r = &self.notes_ref;
        if !r.starts_with("refs/notes/") || !is_safe_rel(r) || r.contains(char::is_whitespace) {
            return bad("notes_ref", r);
        }
        let repo_ok = self.release_repo.split_once('/').is_some_and(|(o, n)| {
            let part = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
            part(o) && part(n) && n != "." && n != ".."
        });
        if !repo_ok {
            return bad("release_repo", &self.release_repo);
        }
        if self.install_roots.is_empty() {
            return Err(format!("{path}: install_roots must list at least one folder"));
        }
        for p in self.install_roots.iter().chain(&self.source_paths) {
            if !is_safe_rel(p) {
                return bad("path", p);
            }
        }
        // `.git` is never a place to install into, at any depth.
        if self.install_roots.iter().any(|p| p.split('/').any(|s| s.eq_ignore_ascii_case(".git"))) {
            return bad("install root", ".git");
        }
        if !is_safe_rel(&self.marker) || !self.in_install_root(&self.marker) {
            return bad("marker (must be inside an install root)", &self.marker);
        }
        if let Some(exe) = self.launch.first() {
            if !is_safe_rel(exe) {
                return bad("launch program", exe);
            }
        }
        if let Some(ps) = &self.post_sync {
            match ps.run.first() {
                Some(exe) if is_safe_rel(exe) => {}
                Some(exe) => return bad("post_sync program", exe),
                None => return Err(format!("{path}: post_sync.run is empty")),
            }
            for p in &ps.when_changed {
                if !is_safe_rel(p) {
                    return bad("post_sync.when_changed path", p);
                }
            }
        }
        for name in &self.block_if_running {
            if name.is_empty() || name.contains(['/', '\\', ':', '"', '*', '?']) {
                return bad("block_if_running entry", name);
            }
        }
        Ok(())
    }

    /// This machine, in the form `platforms` uses.
    pub fn this_platform() -> String {
        format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
    }

    /// Whether the builds run on this machine.
    pub fn supports_this_platform(&self) -> bool {
        self.platforms.is_empty() || self.platforms.iter().any(|p| p.eq_ignore_ascii_case(&Self::this_platform()))
    }

    pub fn in_install_root(&self, rel: &str) -> bool {
        self.install_roots.iter().any(|root| is_under(rel, root))
    }

    /// The installed manifest lives next to the marker (`.binmanifest.json`), the same place the PowerShell
    /// fetch script keeps it, so both tools see the same install.
    pub fn installed_manifest(&self) -> String {
        match self.marker.rsplit_once('/') {
            Some((dir, _)) => format!("{dir}/.binmanifest.json"),
            None => ".binmanifest.json".into(),
        }
    }
}

impl LoadedConfig {
    /// Reads the config from the working tree: this platform's file if there is one, else the shared one. `Ok(None)`
    /// when the repository doesn't use binaries.
    pub fn load(root: &Path) -> Result<Option<LoadedConfig>, String> {
        for rel in [platform_config_path(), CONFIG_PATH.to_string()] {
            let bytes = match std::fs::read(root.join(&rel)) {
                Ok(b) => b,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(format!("Could not read {rel}: {e}")),
            };
            let text = String::from_utf8(super::strip_bom(&bytes).to_vec()).map_err(|_| format!("{rel} is not UTF-8"))?;
            let config = BinariesConfig::parse_at(&text, &rel)?;
            return Ok(Some(LoadedConfig { config, hash: super::sha256_hex(&bytes) }));
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = r#"
notes_ref        = "refs/notes/binaries"
release_repo     = "Owner/Repo-Name"
install_roots    = ["Game/Binaries", "UnrealEngine/Engine/Binaries"]
marker           = "Game/Binaries/Win64/.binkey"
block_if_running = ["Editor.exe"]
source_paths     = ["Game/Source"]
launch           = ["Game/Binaries/Win64/Editor.exe", "Game/Game.uproject"]
post_sync        = { run = ["Sync.ps1", "-DependenciesOnly"], when_changed = ["UnrealEngine"] }
"#;

    #[test]
    fn parses_the_documented_example() {
        let c = BinariesConfig::parse(GOOD).unwrap();
        assert_eq!(c.installed_manifest(), "Game/Binaries/Win64/.binmanifest.json");
        assert!(c.in_install_root("UnrealEngine/Engine/Binaries/Win64/x.dll"));
        assert!(!c.in_install_root("UnrealEngine/Engine/Config/x.ini"));
    }

    #[test]
    fn refuses_unsafe_values() {
        for (from, to) in [
            ("\"Game/Binaries\", ", "\"../outside\", "),
            ("Game/Binaries/Win64/.binkey", "Elsewhere/.binkey"),
            ("Owner/Repo-Name", "Owner/../x"),
            ("refs/notes/binaries", "refs/heads/main"),
            ("[\"Sync.ps1\"", "[\"C:/Windows/evil.exe\""),
            ("\"Game/Binaries/Win64/Editor.exe\"", "\"/usr/bin/evil\""),
            ("\"Game/Binaries\", ", "\"Game/.git/hooks\", "),
        ] {
            let text = GOOD.replace(from, to);
            assert_ne!(text, GOOD, "replacement {from} did not apply");
            assert!(BinariesConfig::parse(&text).is_err(), "accepted: {to}");
        }
        assert!(BinariesConfig::parse(&format!("{GOOD}\nunknown = 1\n")).is_err());
    }

    #[test]
    fn a_platform_file_wins_over_the_shared_one() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".g4v")).unwrap();
        assert!(LoadedConfig::load(tmp.path()).unwrap().is_none());
        std::fs::write(tmp.path().join(CONFIG_PATH), GOOD).unwrap();
        assert_eq!(LoadedConfig::load(tmp.path()).unwrap().unwrap().config.path, CONFIG_PATH);
        let mine = GOOD.replace("refs/notes/binaries", "refs/notes/binaries-here");
        std::fs::write(tmp.path().join(platform_config_path()), &mine).unwrap();
        let c = LoadedConfig::load(tmp.path()).unwrap().unwrap().config;
        assert_eq!(c.path, platform_config_path());
        assert_eq!(c.notes_ref, "refs/notes/binaries-here");
        // A broken platform file is an error, never a silent fall back to another platform's builds.
        std::fs::write(tmp.path().join(platform_config_path()), "nonsense").unwrap();
        let e = LoadedConfig::load(tmp.path()).unwrap_err();
        assert!(e.contains(&platform_config_path()), "{e}");
    }

    #[test]
    fn platforms_limit_where_builds_are_offered() {
        assert!(BinariesConfig::parse(GOOD).unwrap().supports_this_platform(), "no list: everywhere");
        let here = BinariesConfig::parse(&format!("{GOOD}platforms = [\"{}\"]\n", BinariesConfig::this_platform())).unwrap();
        assert!(here.supports_this_platform());
        let elsewhere = BinariesConfig::parse(&format!("{GOOD}platforms = [\"plan9-mips\"]\n")).unwrap();
        assert!(!elsewhere.supports_this_platform());
    }
}
