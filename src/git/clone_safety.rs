//! Guards for bringing a project onto this computer: cloning it and downloading its submodules.
//!
//! Cloning only runs code the project's authors control when Git has a bug, but such bugs keep turning up
//! (CVE-2024-32002, CVE-2025-48384), and the Git on a Mac is often Apple's, which trails Git's security releases. So
//! before Git downloads any submodule, g4v checks the project for the shapes those attacks need, whatever Git is
//! installed. It also checks where a clone is going and what arrived.

use super::{ops::user_error, GitResult, Repo};
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Problems with a project's submodule definitions that are only ever seen in attacks on Git, given the output of
/// `git config -z -f .gitmodules --list` and of `git ls-files -s -z`.
pub fn submodule_problems(gitmodules: &str, index: &str) -> Vec<String> {
    let mut problems = Vec::new();
    let mut paths = Vec::new();
    for record in gitmodules.split('\0').filter(|r| !r.is_empty()) {
        let (key, value) = record.split_once('\n').unwrap_or((record, ""));
        let Some(rest) = key.strip_prefix("submodule.") else { continue };
        let Some((name, var)) = rest.rsplit_once('.') else { continue };
        if has_control(name) || has_control(value) {
            // A carriage return at the end of a path is how CVE-2025-48384 writes outside the submodule.
            problems.push(format!("Submodule “{}” has a hidden control character in its {var}.", visible(name)));
            continue;
        }
        if name.split(['/', '\\']).any(|c| c == "..") {
            problems.push(format!("Submodule name “{name}” points outside the project."));
        }
        match var {
            "path" => match path_problem(value) {
                Some(p) => problems.push(format!("Submodule “{name}” has the path “{value}”, which {p}.")),
                None => paths.push(value.replace('\\', "/")),
            },
            "url" if value.starts_with('-') => problems.push(format!("Submodule “{name}” has a URL that starts with “-”.")),
            "update" if value.starts_with('!') => problems.push(format!("Submodule “{name}” asks to run a command on update.")),
            _ => {}
        }
    }
    // CVE-2024-32002: on a disk that ignores case, a submodule placed "inside" a link of a differently-cased name
    // lands wherever the link points, such as inside `.git`. No real project puts a submodule under a link.
    let links: Vec<&str> = index
        .split('\0')
        .filter_map(|e| e.split_once('\t').filter(|(meta, _)| meta.starts_with("120000 ")).map(|(_, path)| path))
        .collect();
    for path in &paths {
        let lower = path.to_lowercase();
        for link in &links {
            let l = link.to_lowercase();
            if lower == l || lower.starts_with(&format!("{l}/")) {
                problems.push(format!("Submodule path “{path}” goes through the link “{link}”."));
            }
        }
    }
    problems
}

fn has_control(s: &str) -> bool {
    s.chars().any(char::is_control)
}

fn visible(s: &str) -> String {
    s.chars().map(|c| if c.is_control() { '�' } else { c }).collect()
}

/// Why a submodule path isn't a plain folder inside the project, if it isn't.
fn path_problem(path: &str) -> Option<&'static str> {
    if path.is_empty() {
        return Some("is empty");
    }
    if path.starts_with(['/', '\\']) || path.as_bytes().get(1) == Some(&b':') {
        return Some("is outside the project");
    }
    if path.starts_with('-') {
        return Some("starts with “-”");
    }
    for raw in path.split(['/', '\\']) {
        if raw == ".." {
            return Some("points outside the project");
        }
        // Windows ignores trailing dots and spaces, and `GIT~1` is the short name of `.git`.
        let part = raw.trim_end_matches(['.', ' ']).to_lowercase();
        if part == ".git" || part == "git~1" {
            return Some("points into Git's own folder");
        }
    }
    None
}

impl Repo {
    /// Refuses to download submodules for a project whose submodule definitions look like an attack on Git.
    pub fn check_submodules_safe(&self) -> GitResult<()> {
        if !self.root().join(".gitmodules").exists() {
            return Ok(());
        }
        let gitmodules = self.git().args(["config", "-z", "-f", ".gitmodules", "--list"]).ok_codes(&[0, 1]).quiet().run()?.text();
        let index = self.git().args(["ls-files", "-s", "-z"]).quiet().run()?.text();
        let problems = submodule_problems(&gitmodules, &index);
        if problems.is_empty() {
            return Ok(());
        }
        Err(user_error(
            "submodule update",
            &format!(
                "g4v did not download the submodules of {} because its .gitmodules file matches a known attack on Git:\n• {}\n\nAsk the project's owner about it before you open anything from this project.",
                self.root().display(),
                problems.join("\n• ")
            ),
        ))
    }

    /// Initializes and updates the given submodules (all of them when `paths` is empty), then theirs, checking each
    /// level before Git downloads it. Git's own `--recursive` would download nested submodules unchecked.
    pub fn init_submodules_checked(&self, paths: &[String]) -> GitResult<()> {
        self.init_submodules_at_depth(paths, 0)
    }

    fn init_submodules_at_depth(&self, paths: &[String], depth: usize) -> GitResult<()> {
        const MAX_DEPTH: usize = 16;
        if depth > MAX_DEPTH {
            return Err(user_error("submodule update", "Submodules are nested more than 16 levels deep. g4v stopped there."));
        }
        self.check_submodules_safe()?;
        self.git().args(["submodule", "update", "--init", "--"]).args(paths).run()?;
        let listing = self
            .git()
            .args(["config", "-z", "-f", ".gitmodules", "--get-regexp", r"^submodule\..*\.path$"])
            .ok_codes(&[0, 1])
            .quiet()
            .run()?
            .text();
        let wanted = |p: &String| paths.is_empty() || paths.iter().any(|w| w.trim_end_matches('/').eq_ignore_ascii_case(p));
        for path in super::submodules::parse_paths(&listing).iter().filter(|p| wanted(p)) {
            let dir = self.root().join(path);
            if !dir.join(".gitmodules").exists() || !super::submodules::is_present(self.root(), path) {
                continue;
            }
            let sub = Repo::open(&dir, self.log.clone()).map_err(|e| user_error("submodule update", &e.to_string()))?;
            sub.init_submodules_at_depth(&[], depth + 1)?;
        }
        Ok(())
    }

    /// Groups of tracked files whose names differ only in upper/lower case, when this disk can't tell them apart
    /// (the default on macOS and Windows). Only one of each group can exist in the folder.
    pub fn case_collisions(&self) -> Vec<Vec<String>> {
        let ignores_case = self
            .git()
            .args(["config", "--bool", "core.ignorecase"])
            .ok_codes(&[0, 1])
            .quiet()
            .run()
            .map(|o| o.text().trim() == "true")
            .unwrap_or(false);
        if !ignores_case {
            return Vec::new();
        }
        match self.git().args(["ls-files", "-z"]).quiet().run() {
            Ok(o) => case_collisions(o.text().split('\0').filter(|p| !p.is_empty())),
            Err(_) => Vec::new(),
        }
    }
}

/// Groups of paths that differ only in case, sorted.
pub fn case_collisions<'a>(paths: impl Iterator<Item = &'a str>) -> Vec<Vec<String>> {
    let mut groups: HashMap<String, Vec<String>> = HashMap::new();
    for p in paths {
        groups.entry(p.to_lowercase()).or_default().push(p.to_string());
    }
    let mut out: Vec<Vec<String>> = groups.into_values().filter(|g| g.len() > 1).collect();
    for g in &mut out {
        g.sort();
    }
    out.sort();
    out
}

/// Why `name` can't be the clone's folder name, if it can't. The name is joined to the chosen folder, so a
/// separator, `..` or an absolute path would put the clone somewhere else entirely.
pub fn folder_name_problem(name: &str) -> Option<&'static str> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    if name.contains(['/', '\\']) {
        return Some("The folder name can't contain / or \\.");
    }
    if name.contains(':') {
        return Some("The folder name can't contain “:”.");
    }
    if name == "." || name == ".." {
        return Some("Choose a real folder name.");
    }
    if has_control(name) {
        return Some("The folder name contains a hidden control character.");
    }
    if name.ends_with('.') {
        return Some("The folder name can't end with a dot.");
    }
    None
}

/// The cloud storage service that syncs `dest`, if any. Sync tools upload, evict and duplicate files under Git's feet
/// ("index 2", files that are only placeholders on disk), which damages a repository.
pub fn cloud_sync_service(dest: &Path) -> Option<&'static str> {
    let home = dirs::home_dir()?;
    let env = |k: &str| std::env::var_os(k);
    cloud_sync_service_in(dest, &home, env).or_else(|| cloud_sync_service_in(&resolve_existing(dest), &home, env))
}

/// `dest` with its nearest existing ancestor's links resolved (a clone folder doesn't exist yet).
fn resolve_existing(dest: &Path) -> PathBuf {
    let mut rest = Vec::new();
    let mut cur = dest;
    loop {
        if let Ok(real) = cur.canonicalize() {
            return rest.iter().rev().fold(real, |acc: PathBuf, part| acc.join(part));
        }
        match (cur.parent(), cur.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_os_string());
                cur = parent;
            }
            _ => return dest.to_path_buf(),
        }
    }
}

pub fn cloud_sync_service_in(dest: &Path, home: &Path, env: impl Fn(&str) -> Option<OsString>) -> Option<&'static str> {
    let under = |base: &Path| starts_with_ignore_case(dest, base);
    if under(&home.join("Library").join("Mobile Documents")) {
        return Some("iCloud Drive");
    }
    let provider = |name: &str| -> &'static str {
        let n = name.to_lowercase();
        if n.starts_with("dropbox") {
            "Dropbox"
        } else if n.starts_with("onedrive") {
            "OneDrive"
        } else if n.starts_with("googledrive") || n.starts_with("google drive") {
            "Google Drive"
        } else if n.starts_with("box") {
            "Box"
        } else {
            "a cloud storage service"
        }
    };
    let storage = home.join("Library").join("CloudStorage");
    if under(&storage) {
        let first =
            dest.strip_prefix(&storage).ok().and_then(|r| r.components().next()).map(|c| c.as_os_str().to_string_lossy().into_owned());
        return Some(provider(&first.unwrap_or_default()));
    }
    for name in ["Dropbox", "Google Drive", "OneDrive", "iCloudDrive"] {
        if under(&home.join(name)) {
            return Some(if name == "iCloudDrive" { "iCloud Drive" } else { provider(name) });
        }
    }
    for var in ["OneDrive", "OneDriveCommercial", "OneDriveConsumer"] {
        if let Some(dir) = env(var).filter(|d| !d.is_empty()) {
            if under(Path::new(&dir)) {
                return Some("OneDrive");
            }
        }
    }
    None
}

fn starts_with_ignore_case(path: &Path, base: &Path) -> bool {
    let norm = |p: &Path| p.to_string_lossy().replace('\\', "/").trim_end_matches('/').to_lowercase();
    let (p, b) = (norm(path), norm(base));
    !b.is_empty() && (p == b || p.starts_with(&format!("{b}/")))
}

/// The folder new clones go in when there's nothing better to suggest. On a Mac that's `~/Projects`, not Documents:
/// macOS asks before an app touches Documents or Desktop, and iCloud often syncs them.
pub fn default_clone_parent() -> Option<PathBuf> {
    if cfg!(target_os = "macos") {
        dirs::home_dir().map(|h| h.join("Projects"))
    } else {
        dirs::document_dir()
    }
}

/// A note when the Git in use predates the security fixes for the attacks above (Git 2.50.1 and its backports,
/// July 2025). g4v's own checks still apply; this only says that updating Git is wise. Windows is left out: those
/// attacks need a non-Windows file system, and the installer brings a current Git.
pub fn old_git_warning(version: &str) -> Option<String> {
    if cfg!(windows) {
        return None;
    }
    let (major, minor, patch) = parse_version(version)?;
    let fixed_patch = match (major, minor) {
        (2, m) if m >= 51 => 0,
        (2, 50) => 1,
        (2, 49) => 1,
        (2, 48) => 2,
        (2, 47) => 3,
        (2, 46) => 4,
        (2, 45) => 4,
        (2, 44) => 4,
        (2, 43) => 7,
        (m, _) if m > 2 => 0,
        _ => u32::MAX,
    };
    if patch >= fixed_patch {
        return None;
    }
    let how = if cfg!(target_os = "macos") { "`brew install git` (https://brew.sh)" } else { "your package manager" };
    Some(format!(
        "Your Git ({major}.{minor}.{patch}) is older than Git's July 2025 security fixes. g4v checks projects for the known attacks before downloading submodules, but please update Git with {how} and restart g4v."
    ))
}

/// `git version 2.39.5 (Apple Git-154)` → (2, 39, 5).
pub fn parse_version(version: &str) -> Option<(u32, u32, u32)> {
    let v = version.split_whitespace().find(|w| w.chars().next().is_some_and(|c| c.is_ascii_digit()))?;
    let mut it = v.split('.').map(|p| p.chars().take_while(char::is_ascii_digit).collect::<String>().parse::<u32>().ok());
    Some((it.next()??, it.next()??, it.next().flatten().unwrap_or(0)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn modules(entries: &[(&str, &str)]) -> String {
        entries.iter().map(|(k, v)| format!("{k}\n{v}\0")).collect()
    }

    #[test]
    fn ordinary_submodules_pass() {
        let m = modules(&[
            ("submodule.Engine.path", "Engine"),
            ("submodule.Engine.url", "https://github.com/team/engine.git"),
            ("submodule.libs/zlib.path", "Third Party/zlib"),
            ("submodule.libs/zlib.url", "../zlib.git"),
            ("submodule.libs/zlib.branch", "main"),
        ]);
        let index = "160000 abc 0\tEngine\x00100644 def 0\tREADME.md\x00120000 aaa 0\tdocs/latest\x00";
        assert!(submodule_problems(&m, index).is_empty());
    }

    #[test]
    fn carriage_return_in_a_path_is_refused() {
        // CVE-2025-48384.
        let m = modules(&[("submodule.x.path", "evil\r"), ("submodule.x.url", "https://example.com/x.git")]);
        let p = submodule_problems(&m, "");
        assert_eq!(p.len(), 1, "{p:?}");
        assert!(p[0].contains("control character"));
    }

    #[test]
    fn submodule_through_a_case_variant_link_is_refused() {
        // CVE-2024-32002: `a` links to `.git`, the submodule is at `A/modules/x`.
        let m = modules(&[("submodule.x.path", "A/modules/x"), ("submodule.x.url", "https://example.com/x.git")]);
        let index = "120000 aaa 0\ta\x00160000 bbb 0\tA/modules/x\x00";
        let p = submodule_problems(&m, index);
        assert_eq!(p.len(), 1, "{p:?}");
        assert!(p[0].contains("link"));
    }

    #[test]
    fn escaping_paths_names_and_options_are_refused() {
        for (key, value) in [
            ("submodule.x.path", "../outside"),
            ("submodule.x.path", "/etc/x"),
            ("submodule.x.path", "C:/x"),
            ("submodule.x.path", "sub/.git/hooks"),
            ("submodule.x.path", "sub/.GIT. /hooks"),
            ("submodule.x.path", "GIT~1/hooks"),
            ("submodule.x.path", "-x"),
            ("submodule.x.url", "--upload-pack=touch /tmp/pwned"),
            ("submodule.x.update", "!rm -rf ~"),
            ("submodule.../../x.path", "fine"),
        ] {
            assert!(!submodule_problems(&modules(&[(key, value)]), "").is_empty(), "{key} = {value}");
        }
    }

    #[test]
    fn collisions_group_names_that_differ_only_in_case() {
        let got = case_collisions(["Art/Hero.png", "art/hero.png", "Art/Other.png", "README.md", "readme.MD"].into_iter());
        assert_eq!(got, vec![vec!["Art/Hero.png".to_string(), "art/hero.png".to_string()], vec!["README.md".into(), "readme.MD".into()]]);
    }

    #[test]
    fn folder_names_stay_inside_the_chosen_folder() {
        assert_eq!(folder_name_problem("MyGame"), None);
        assert_eq!(folder_name_problem("My Game 2"), None);
        assert_eq!(folder_name_problem(""), None);
        for bad in ["..", ".", "../x", "a/b", r"a\b", "/abs", "x:y", "dot.", "tab\there"] {
            assert!(folder_name_problem(bad).is_some(), "{bad:?}");
        }
    }

    #[test]
    fn cloud_folders_are_recognized() {
        let home = Path::new("/Users/ada");
        let none = |_: &str| None;
        let svc = |p: &str| cloud_sync_service_in(Path::new(p), home, none);
        assert_eq!(svc("/Users/ada/Library/Mobile Documents/com~apple~CloudDocs/Game"), Some("iCloud Drive"));
        assert_eq!(svc("/Users/ada/Library/CloudStorage/Dropbox/Game"), Some("Dropbox"));
        assert_eq!(svc("/Users/ada/Library/CloudStorage/OneDrive-Studio/Game"), Some("OneDrive"));
        assert_eq!(svc("/Users/ada/Library/CloudStorage/GoogleDrive-ada@example.com/My Drive/Game"), Some("Google Drive"));
        assert_eq!(svc("/Users/ada/Dropbox/Game"), Some("Dropbox"));
        assert_eq!(svc("/Users/ada/Projects/Game"), None);
        assert_eq!(svc("/Users/ada/DropboxNotes/Game"), None);
        let onedrive = |k: &str| (k == "OneDrive").then(|| OsString::from(r"C:\Users\ada\OneDrive"));
        assert_eq!(cloud_sync_service_in(Path::new(r"C:\Users\ada\OneDrive\Game"), Path::new(r"C:\Users\ada"), onedrive), Some("OneDrive"));
        assert_eq!(cloud_sync_service_in(Path::new(r"C:\Projects\Game"), Path::new(r"C:\Users\ada"), onedrive), None);
    }

    #[test]
    fn versions_parse_and_old_ones_are_flagged() {
        assert_eq!(parse_version("git version 2.39.5 (Apple Git-154)"), Some((2, 39, 5)));
        assert_eq!(parse_version("git version 2.54.0.windows.1"), Some((2, 54, 0)));
        assert_eq!(parse_version("git version 2.50.1"), Some((2, 50, 1)));
        if !cfg!(windows) {
            assert!(old_git_warning("git version 2.39.5 (Apple Git-154)").is_some());
            assert!(old_git_warning("git version 2.43.6").is_some());
            assert!(old_git_warning("git version 2.43.7").is_none());
            assert!(old_git_warning("git version 2.50.0").is_some());
            assert!(old_git_warning("git version 2.50.1").is_none());
            assert!(old_git_warning("git version 2.54.0").is_none());
        }
        assert!(old_git_warning("not a version").is_none());
    }
}
