//! Copy one project folder into Google Drive or OneDrive.
//!
//! The app already merges a shared folder (journals + content-hashed images).
//! Sharing is "put this folder where the other person's Drive or OneDrive
//! client can see it, then open it in refcanvas." Unchanged images are not
//! rewritten, so the sync client only uploads new files.

use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

use bevy::prelude::*;

use super::oplog;
use super::tabs::{self, TabRequest, TabRequests, Tabs};
use crate::canvas::camera::View;
use crate::canvas::node::{CanvasNode, TabOwner};
use crate::dialogs::{DialogResults, Dialogs};

/// Why the next folder picker was opened. The picker only returns a path, so
/// the share flow has to claim that path before the tab bar treats it as
/// "open project".
#[derive(Resource, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum FolderPurpose {
    #[default]
    Open,
    /// Copy the project in this tab into the picked parent folder.
    Share(u64),
}

#[derive(Resource, Default)]
pub struct ShareDialog {
    pub open: bool,
    pub tab_id: Option<u64>,
    pub note: Option<String>,
    /// Set when the destination already holds a project. The dialog offers to
    /// open it instead of overwriting.
    pub existing: Option<PathBuf>,
}

enum ShareReport {
    Copied { tab_id: u64, dest: PathBuf },
    Exists { dest: PathBuf },
    Failed { message: String },
}

#[derive(Resource)]
pub struct ShareState {
    inflight: bool,
    slot: Arc<Mutex<Option<ShareReport>>>,
}

impl Default for ShareState {
    fn default() -> Self {
        Self {
            inflight: false,
            slot: Arc::new(Mutex::new(None)),
        }
    }
}

impl ShareState {
    pub fn is_copying(&self) -> bool {
        self.inflight
    }

    fn start(&mut self, tab_id: u64, source: PathBuf, parent: PathBuf, name: String) {
        if self.inflight {
            return;
        }
        self.inflight = true;
        let slot = Arc::clone(&self.slot);
        std::thread::spawn(move || {
            let report = match copy_project(&source, &parent, &name) {
                Ok(dest) => ShareReport::Copied { tab_id, dest },
                Err(ShareCopyError::Exists(dest)) => ShareReport::Exists { dest },
                Err(ShareCopyError::SameFolder) => ShareReport::Failed {
                    message: "This project is already in that folder.".into(),
                },
                Err(ShareCopyError::Failed(message)) => ShareReport::Failed { message },
            };
            if let Ok(mut guard) = slot.lock() {
                *guard = Some(report);
            }
        });
    }
}

#[derive(Debug)]
enum ShareCopyError {
    Exists(PathBuf),
    SameFolder,
    Failed(String),
}

/// True when `path` already lives in OneDrive or Google Drive.
pub fn is_synced_path(path: &Path) -> bool {
    if components_look_synced(path) {
        return true;
    }
    synced_env_roots()
        .iter()
        .any(|root| starts_with_ci(path, root))
}

fn components_look_synced(path: &Path) -> bool {
    path.components().any(|component| {
        let Component::Normal(name) = component else {
            return false;
        };
        let name = name.to_string_lossy().to_lowercase();
        name == "onedrive"
            || name.starts_with("onedrive -")
            || name.starts_with("onedrive-")
            || name == "google drive"
            || name == "my drive"
    })
}

fn synced_env_roots() -> Vec<PathBuf> {
    ["OneDrive", "OneDriveConsumer", "OneDriveCommercial"]
        .into_iter()
        .filter_map(|key| std::env::var_os(key).map(PathBuf::from))
        .filter(|path| !path.as_os_str().is_empty())
        .collect()
}

fn starts_with_ci(path: &Path, root: &Path) -> bool {
    let path = norm_key(path);
    let root = norm_key(root);
    if root.is_empty() {
        return false;
    }
    path == root || path.starts_with(&(root.clone() + "\\")) || path.starts_with(&(root + "/"))
}

fn norm_key(path: &Path) -> String {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out.to_string_lossy()
        .trim_end_matches(['\\', '/'])
        .to_lowercase()
}

fn is_within(path: &Path, parent: &Path) -> bool {
    let path = norm_key(path);
    let parent = norm_key(parent);
    if parent.is_empty() || path == parent {
        return false;
    }
    path.starts_with(&(parent.clone() + "\\")) || path.starts_with(&(parent + "/"))
}

/// Copy `journal/`, `checkpoints/`, `images/`, `context.json` and `project.db` into
/// `<parent>/<name>`. `cache/` is skipped; previews rebuild on open.
fn copy_project(source: &Path, parent: &Path, name: &str) -> Result<PathBuf, ShareCopyError> {
    let name = name.trim();
    let name = if name.is_empty() || name == "." || name == ".." {
        "project"
    } else {
        name
    };
    let dest = parent.join(name);
    if norm_key(&dest) == norm_key(source) {
        return Err(ShareCopyError::SameFolder);
    }
    if is_within(source, &dest) || is_within(&dest, source) {
        return Err(ShareCopyError::Failed(
            "Choose a folder that is not inside this project.".into(),
        ));
    }
    if dest.exists() {
        if !dest.is_dir() {
            return Err(ShareCopyError::Failed(format!(
                "{} is not a folder.",
                dest.display()
            )));
        }
        if oplog::has_journals(&dest.join("journal"))
            || oplog::has_checkpoints(&dest.join("checkpoints"))
        {
            return Err(ShareCopyError::Exists(dest));
        }
        if !dir_is_empty(&dest) {
            return Err(ShareCopyError::Failed(format!(
                "{} is not empty.",
                dest.display()
            )));
        }
    }

    let created = !dest.exists();
    if let Err(err) = copy_payload(source, &dest) {
        if created {
            let _ = std::fs::remove_dir_all(&dest);
        }
        return Err(ShareCopyError::Failed(err));
    }
    Ok(dest)
}

fn copy_payload(source: &Path, dest: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dest).map_err(|err| err.to_string())?;
    for dir in ["journal", "checkpoints", "images"] {
        let from = source.join(dir);
        if from.is_dir() {
            copy_tree(&from, &dest.join(dir)).map_err(|err| err.to_string())?;
        }
    }
    let context = source.join(super::context_file::FILE_NAME);
    if context.is_file() {
        std::fs::copy(&context, dest.join(super::context_file::FILE_NAME))
            .map_err(|err| err.to_string())?;
    }
    let db = source.join("project.db");
    if db.is_file() {
        std::fs::copy(&db, dest.join("project.db")).map_err(|err| err.to_string())?;
    }
    Ok(())
}

fn copy_tree(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let to = dst.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_tree(&entry.path(), &to)?;
        } else if kind.is_file() {
            std::fs::copy(entry.path(), &to)?;
        }
    }
    Ok(())
}

fn dir_is_empty(path: &Path) -> bool {
    std::fs::read_dir(path)
        .map(|mut entries| entries.next().is_none())
        .unwrap_or(true)
}

/// Take a finished share-folder pick before the tab shortcuts open it as a
/// project. Saves the source tab first so the copy includes the latest edits.
#[allow(clippy::too_many_arguments)]
pub fn claim_share_folder(
    mut purpose: ResMut<FolderPurpose>,
    dialogs: NonSend<Dialogs>,
    mut results: ResMut<DialogResults>,
    mut share: ResMut<ShareState>,
    mut tabs: ResMut<Tabs>,
    view: Res<View>,
    mut nodes: Query<(Entity, &Transform, &mut CanvasNode, &Sprite, &TabOwner)>,
) {
    let FolderPurpose::Share(tab_id) = *purpose else {
        return;
    };
    if dialogs.is_open() {
        return;
    }
    *purpose = FolderPurpose::Open;
    let Some(parent) = results.folders.pop() else {
        return;
    };
    results.folders.clear();
    if share.is_copying() {
        return;
    }
    let Some(source) = tabs.root_of(tab_id) else {
        return;
    };
    let name = source
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "project".to_string());
    tabs::flush_tab(&mut tabs, tab_id, &view, &mut nodes);
    share.start(tab_id, source, parent, name);
}

/// Apply a finished copy: switch to the shared folder and close the old tab.
pub fn poll_share(
    mut share: ResMut<ShareState>,
    mut dialog: ResMut<ShareDialog>,
    mut requests: ResMut<TabRequests>,
    mut notices: ResMut<crate::feedback::Notices>,
    real: Res<Time<Real>>,
) {
    let report = {
        let Ok(mut slot) = share.slot.lock() else {
            return;
        };
        slot.take()
    };
    let Some(report) = report else {
        return;
    };
    share.inflight = false;
    match report {
        ShareReport::Copied { tab_id, dest } => {
            let shown = dest.display().to_string();
            requests.queue.push(TabRequest::Open(dest));
            requests.queue.push(TabRequest::Close(tab_id));
            notices.push(
                format!("Shared. The other person opens {shown}"),
                real.elapsed_secs(),
            );
            dialog.open = false;
            dialog.note = None;
            dialog.existing = None;
        }
        ShareReport::Exists { dest } => {
            dialog.existing = Some(dest);
            dialog.note =
                Some("That folder already has a project. Open it instead of overwriting.".into());
        }
        ShareReport::Failed { message } => {
            dialog.note = Some(message);
            dialog.existing = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cloud_folder_names_count_as_synced() {
        assert!(is_synced_path(Path::new(r"C:\Users\a\OneDrive\canvas")));
        assert!(is_synced_path(Path::new(r"D:\My Drive\canvas")));
        assert!(is_synced_path(Path::new(r"D:\Google Drive\canvas")));
        assert!(!is_synced_path(Path::new(r"C:\Users\a\Documents\canvas")));
    }

    #[test]
    fn copy_skips_cache_and_refuses_an_existing_journal() {
        let root = std::env::temp_dir().join(format!(
            "refcanvas-share-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&root);
        let src = root.join("srcproj");
        std::fs::create_dir_all(src.join("journal")).unwrap();
        std::fs::create_dir_all(src.join("images")).unwrap();
        std::fs::create_dir_all(src.join("checkpoints")).unwrap();
        std::fs::create_dir_all(src.join("cache")).unwrap();
        std::fs::write(src.join("journal").join("a.jsonl"), b"{}\n").unwrap();
        std::fs::write(src.join("images").join("pic.png"), b"img").unwrap();
        std::fs::write(src.join("cache").join("pic_512.png"), b"prev").unwrap();
        std::fs::write(src.join("project.db"), b"db").unwrap();
        let parent = root.join("drive");
        std::fs::create_dir_all(&parent).unwrap();

        let dest = copy_project(&src, &parent, "srcproj").unwrap();
        assert!(dest.join("journal").join("a.jsonl").is_file());
        assert!(dest.join("images").join("pic.png").is_file());
        assert!(dest.join("checkpoints").is_dir());
        assert!(dest.join("project.db").is_file());
        assert!(!dest.join("cache").exists());

        let err = copy_project(&src, &parent, "srcproj").unwrap_err();
        assert!(matches!(err, ShareCopyError::Exists(_)));
        let _ = std::fs::remove_dir_all(&root);
    }
}
