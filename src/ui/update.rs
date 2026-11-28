use eframe::egui;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Duration;

const RELEASES: &str = "https://github.com/Timeless-Way-Interactive/g4v/releases";
const API: &str = "https://api.github.com/repos/Timeless-Way-Interactive/g4v/releases/latest";
const CURRENT: &str = env!("CARGO_PKG_VERSION");
const MAX_INSTALLER: u64 = 256 * 1024 * 1024;

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    size: u64,
    digest: Option<String>,
}

pub(super) struct Installer {
    version: String,
    name: String,
    size: u64,
    sha256: String,
}

fn version(value: &str) -> Option<[u32; 3]> {
    let mut parts = value.split('.');
    let mut numbers = [0; 3];
    for number in &mut numbers {
        let s = parts.next()?;
        *number = s.parse().ok()?;
        if number.to_string() != s {
            return None;
        }
    }
    parts.next().is_none().then_some(numbers)
}

fn select(release: Release, platform: &str, current: &str) -> Result<Option<Installer>, String> {
    let tag = release.tag_name.strip_prefix('v').ok_or("The release tag has an unexpected format.")?;
    let latest = version(tag).ok_or("The release tag has an unexpected format.")?;
    if release.draft || release.prerelease || latest <= version(current).ok_or("The installed version is invalid.")? {
        return Ok(None);
    }
    let name = match platform {
        "windows" => format!("g4v-setup-{tag}.exe"),
        "macos" => format!("g4v-{tag}-macos.dmg"),
        _ => return Err("G4V installers are available for Windows and macOS.".into()),
    };
    let asset = release.assets.iter().find(|asset| asset.name == name).ok_or("This release is missing the installer for your platform.")?;
    let sha256 = asset
        .digest
        .as_deref()
        .and_then(|s| s.strip_prefix("sha256:"))
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or("GitHub did not publish a SHA-256 digest for this installer.")?
        .to_ascii_lowercase();
    if !(1..=MAX_INSTALLER).contains(&asset.size) {
        return Err("GitHub reported an unexpected installer size.".into());
    }
    Ok(Some(Installer { version: tag.into(), name, size: asset.size, sha256 }))
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .user_agent("g4v-update")
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(30))
        .build()
}

fn check() -> Result<Option<Installer>, String> {
    let response = agent().get(API).set("Accept", "application/vnd.github+json").call().map_err(|e| match e {
        ureq::Error::Status(404, _) => "G4V has no published stable release yet.".into(),
        e => format!("Could not check GitHub for updates. {e}"),
    })?;
    let release =
        serde_json::from_reader(response.into_reader().take(1024 * 1024)).map_err(|e| format!("Could not read the release. {e}"))?;
    select(release, std::env::consts::OS, CURRENT)
}

fn copy_verified(reader: impl Read, mut writer: impl Write, size: u64, digest: &str) -> Result<(), String> {
    let mut reader = reader.take(size + 1);
    let mut buffer = [0; 64 * 1024];
    let mut hash = Sha256::new();
    let mut received = 0;
    loop {
        let count = reader.read(&mut buffer).map_err(|e| format!("The download was interrupted. {e}"))?;
        if count == 0 {
            break;
        }
        received += count as u64;
        hash.update(&buffer[..count]);
        writer.write_all(&buffer[..count]).map_err(|e| format!("Could not save the installer. {e}"))?;
    }
    if received != size || format!("{:x}", hash.finalize()) != digest {
        return Err("The download did not match GitHub’s size and SHA-256 digest. Check again before installing.".into());
    }
    Ok(())
}

pub(super) struct Download {
    folder: tempfile::TempDir,
    path: PathBuf,
    installer: Installer,
}

fn download(installer: Installer) -> Result<Download, String> {
    let folder = tempfile::Builder::new().prefix("g4v-update-").tempdir().map_err(|e| e.to_string())?;
    let path = folder.path().join(&installer.name);
    let url = format!("{RELEASES}/download/v{}/{}", installer.version, installer.name);
    let response = agent().get(&url).call().map_err(|e| format!("Could not download the installer. {e}"))?;
    let file = std::fs::File::create_new(&path).map_err(|e| e.to_string())?;
    copy_verified(response.into_reader(), file, installer.size, &installer.sha256)?;
    Ok(Download { folder, path, installer })
}

fn open_installer(path: &Path) -> Result<(), String> {
    let mut command = match std::env::consts::OS {
        "windows" => {
            let mut command = Command::new(path);
            let app = std::env::current_exe().map_err(|e| e.to_string())?;
            if let Some(dir) = app.parent().filter(|dir| dir.join("uninstall.exe").is_file()) {
                command.arg("--dir").arg(dir).arg("--upgrade");
            }
            command
        }
        "macos" => {
            let opened = Command::new("/usr/bin/open").arg(path).output().map_err(|e| format!("Could not open the disk image. {e}"))?;
            return if opened.status.success() {
                Ok(())
            } else {
                Err(format!("Could not open the disk image. {}", String::from_utf8_lossy(&opened.stderr).trim()))
            };
        }
        _ => return Err("Installers are available for Windows and macOS.".into()),
    };
    command.spawn().map_err(|e| format!("Could not open the installer. {e}"))?;
    Ok(())
}

fn background<T: Send + 'static>(
    ctx: &egui::Context,
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Receiver<Result<T, String>> {
    let (tx, rx) = mpsc::channel();
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        let _ = tx.send(work());
        ctx.request_repaint();
    });
    rx
}

fn poll<T>(rx: &Receiver<Result<T, String>>) -> Option<Result<T, String>> {
    match rx.try_recv() {
        Ok(result) => Some(result),
        Err(TryRecvError::Empty) => None,
        Err(TryRecvError::Disconnected) => Some(Err("The update check stopped unexpectedly. Try again.".into())),
    }
}

#[derive(Default)]
pub(super) enum Update {
    #[default]
    Idle,
    Checking(Receiver<Result<Option<Installer>, String>>),
    Current,
    Available(Installer),
    Downloading(Receiver<Result<Download, String>>),
    Ready(Download),
    Failed(String),
}

impl Update {
    pub(super) fn start(&mut self, ctx: &egui::Context) {
        if !matches!(self, Self::Checking(_) | Self::Downloading(_) | Self::Ready(_)) {
            *self = Self::Checking(background(ctx, check));
        }
    }

    /// Returns true when the installer has been opened and the app can close.
    pub(super) fn show(&mut self, ui: &mut egui::Ui, pending: Option<&str>) -> bool {
        let next = match self {
            Self::Checking(rx) => poll(rx).map(|result| match result {
                Ok(Some(installer)) => Self::Available(installer),
                Ok(None) => Self::Current,
                Err(e) => Self::Failed(e),
            }),
            Self::Downloading(rx) => poll(rx).map(|result| match result {
                Ok(download) => Self::Ready(download),
                Err(e) => Self::Failed(e),
            }),
            _ => None,
        };
        if let Some(next) = next {
            *self = next;
        }

        match self {
            Self::Idle => {}
            Self::Checking(_) => {
                ui.label("Checking for updates…");
                ui.spinner();
            }
            Self::Current => {
                ui.label("You have the latest version.");
            }
            Self::Downloading(_) => {
                ui.label("Downloading and verifying the installer…");
                ui.spinner();
            }
            Self::Available(installer) => {
                ui.label(format!("G4V {} is available.", installer.version));
                if ui.button("Download installer").clicked() {
                    let Self::Available(installer) = std::mem::take(self) else { unreachable!() };
                    *self = Self::Downloading(background(ui.ctx(), || download(installer)));
                }
            }
            Self::Ready(download) => {
                ui.label(format!("G4V {} is ready to install.", download.installer.version));
                if cfg!(target_os = "macos") {
                    ui.label("Drag g4v to Applications and choose Replace when Finder asks.");
                }
                if let Some(job) = pending {
                    ui.label(format!("Wait for {job} to finish before installing."));
                }
                if ui.add_enabled(pending.is_none(), egui::Button::new("Quit g4v and open installer")).clicked() {
                    match open_installer(&download.path) {
                        Ok(()) => {
                            let Self::Ready(download) = std::mem::take(self) else { unreachable!() };
                            // The installer opens this file after the current process quits.
                            let _ = download.folder.keep();
                            return true;
                        }
                        Err(e) => *self = Self::Failed(e),
                    }
                }
            }
            Self::Failed(e) => {
                ui.label(e.as_str());
            }
        }
        if matches!(self, Self::Idle | Self::Current | Self::Failed(_)) && ui.button("Check for updates").clicked() {
            self.start(ui.ctx());
        }
        ui.hyperlink_to("Release notes", RELEASES);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_a_newer_stable_release_and_requires_the_platform_digest() {
        let release = |tag: &str, digest: Option<String>| Release {
            tag_name: tag.into(),
            draft: false,
            prerelease: false,
            assets: vec![Asset { name: "g4v-0.3.10-macos.dmg".into(), size: 12, digest }],
        };
        let hash = format!("sha256:{}", "a".repeat(64));
        assert!(select(release("v0.3.10", Some(hash.clone())), "macos", "0.3.9").unwrap().is_some());
        assert!(select(release("v0.3.10", Some(hash)), "windows", "0.3.9").is_err());
        assert!(select(release("v0.3.10", None), "macos", "0.3.10").unwrap().is_none());
        assert!(select(release("v0.3.10", None), "macos", "0.3.9").is_err());
        assert!(select(release("v0.3.10/../../x", None), "macos", "0.3.9").is_err());
    }

    #[test]
    fn rejects_bad_or_incomplete_installer_downloads() {
        let bytes = b"installer";
        let hash = format!("{:x}", Sha256::digest(bytes));
        assert!(copy_verified(&bytes[..], std::io::sink(), 9, &hash).is_ok());
        assert!(copy_verified(&bytes[..], std::io::sink(), 10, &hash).is_err());
        assert!(copy_verified(&bytes[..], std::io::sink(), 8, &hash).is_err());
        assert!(copy_verified(&bytes[..], std::io::sink(), 9, &"0".repeat(64)).is_err());
    }
}
