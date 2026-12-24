// SPDX-License-Identifier: Apache-2.0
//! Windows-install source discovery for the `windows` ingestion method.
//!
//! A "source" is any tree that contains `Program Files/Adobe/...` — a Wine
//! `drive_c`, a mounted Windows `C:`, or a hand-copied dump. Discovery resolves
//! the base that holds `Program Files`, then locates per-app directories and the
//! shared Adobe runtime that every app needs.

use std::path::{Path, PathBuf};

use anyhow::{bail, Result};

use crate::catalog::App;

pub struct Source {
    base: PathBuf, // directory that contains "Program Files" (+ "ProgramData")
}

impl Source {
    /// Resolve a source root. Accepts the tree itself, or one with a `drive_c`
    /// (or `c`) sub-dir, as long as `Program Files/Adobe` lives under it.
    pub fn discover(root: &Path) -> Result<Source> {
        if !root.exists() {
            bail!("source does not exist: {}", root.display());
        }
        let candidates = [
            root.to_path_buf(),
            root.join("drive_c"),
            root.join("c"),
            root.join("C:"),
        ];
        for base in candidates {
            if find_child(&base, "Program Files")
                .and_then(|pf| find_child(&pf, "Adobe"))
                .is_some()
            {
                return Ok(Source { base });
            }
        }
        bail!(
            "no 'Program Files/Adobe' found under {} (point --source at a Windows drive_c / C:)",
            root.display()
        );
    }

    pub fn root(&self) -> &Path {
        &self.base
    }

    fn program_files_adobe(&self) -> Option<PathBuf> {
        find_child(&self.base, "Program Files").and_then(|pf| find_child(&pf, "Adobe"))
    }

    /// The folders under `Program Files/Adobe` named like `app`, whatever is in them.
    fn named_dirs(&self, app: &App) -> Vec<PathBuf> {
        let Some(entries) = self.program_files_adobe().and_then(|p| std::fs::read_dir(p).ok()) else { return vec![] };
        entries
            .flatten()
            .filter(|e| e.path().is_dir() && e.file_name().to_string_lossy().starts_with(app.dir_prefix))
            .map(|e| e.path())
            .collect()
    }

    /// Every installed version of `app`, newest first: the folders that hold its program. A folder
    /// without it (what an uninstall leaves behind, or another product: "Adobe Photoshop Elements")
    /// is not an install. A beta comes after every regular version.
    pub fn app_dirs(&self, app: &App) -> Vec<PathBuf> {
        let mut found: Vec<_> = self
            .named_dirs(app)
            .into_iter()
            .filter_map(|dir| {
                let exe = find_exe(&dir, app)?;
                let name = dir.file_name()?.to_string_lossy().to_string();
                let regular = !name.to_lowercase().contains("(beta)");
                // The same build twice ("Adobe Photoshop 2026 - Copy"): the shorter name is Adobe's.
                let name = std::cmp::Reverse(name);
                Some(((regular, crate::inventory::year_of(&name.0), crate::pe::file_version(&exe), name), dir))
            })
            .collect();
        found.sort_by(|a, b| b.0.cmp(&a.0));
        found.into_iter().map(|(_, d)| d).collect()
    }

    /// The installed directory for `app`, if present (e.g. `.../Adobe Photoshop 2025`): the newest.
    pub fn app_dir(&self, app: &App) -> Option<PathBuf> {
        self.app_dirs(app).into_iter().next()
    }

    /// Why `app_dir` found nothing, for the user.
    pub fn why_missing(&self, app: &App) -> String {
        let empty: Vec<String> = self.named_dirs(app).iter().map(|d| folder_name(d)).collect();
        let exe = app.exe.rsplit('/').next().unwrap_or(app.exe);
        let mut why = format!("{} not found in {}", app.name, self.base.display());
        if !empty.is_empty() {
            why += &format!(" ({exe} is not in {})", empty.join(", "));
        }
        why
    }

    /// The shared Adobe runtime + app-data directories that exist in this source.
    /// Every one that's present is required for the apps to run and gets staged.
    pub fn shared_paths(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        // Common Files/Adobe under both Program Files trees.
        for pf in ["Program Files", "Program Files (x86)"] {
            if let Some(p) = find_child(&self.base, pf)
                .and_then(|p| find_child(&p, "Common Files"))
                .and_then(|p| find_child(&p, "Adobe"))
            {
                out.push(p);
            }
        }
        // Shared "Common" bundle that sits beside the apps.
        if let Some(p) = self.program_files_adobe().and_then(|p| find_child(&p, "Common")) {
            out.push(p);
        }
        // Machine-wide app data (Camera Raw, Lightroom presets, PINF, ...).
        if let Some(p) = find_child(&self.base, "ProgramData").and_then(|p| find_child(&p, "Adobe")) {
            out.push(p);
        }
        // Installed fonts (Adobe Clean + the fonts Adobe requests). Without these,
        // dwrite returns NULL -> AdobeOwl AV -> deadlock/crash on new-doc.
        if let Some(p) = find_child(&self.base, "windows").and_then(|p| find_child(&p, "Fonts")) {
            out.push(p);
        }
        out
    }
}

pub fn folder_name(dir: &Path) -> String {
    dir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()
}

/// The app's program in its folder `dir`, if it is there.
pub fn find_exe(dir: &Path, app: &App) -> Option<PathBuf> {
    app.exe.split('/').try_fold(dir.to_path_buf(), |d, c| find_child(&d, c)).filter(|p| p.is_file())
}

/// Case-insensitive single-level child lookup (Windows trees copied onto a
/// case-sensitive Linux FS may vary in case).
pub fn find_child(dir: &Path, name: &str) -> Option<PathBuf> {
    let exact = dir.join(name);
    if exact.exists() {
        return Some(exact);
    }
    let want = name.to_lowercase();
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .find(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().to_lowercase() == want)
                .unwrap_or(false)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(tag: &str, files: &[&str]) -> PathBuf {
        let root = std::env::temp_dir().join(format!("mudhut-source-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for f in files {
            let p = root.join("Program Files/Adobe").join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, b"MZ").unwrap();
        }
        root
    }

    #[test]
    fn the_newest_folder_with_the_program_is_taken() {
        let ps = crate::catalog::find("photoshop").unwrap();
        let mut files = vec![
            "Adobe Photoshop 2027/Presets/left.abr",
            "Adobe Photoshop (Beta)/Photoshop.exe",
            "Adobe Photoshop 2025/Photoshop.exe",
            "Adobe Photoshop 2026/photoshop.EXE",
            "Adobe Photoshop CC 2019/Photoshop.exe",
            "Adobe Photoshop Elements 2028/PhotoshopElementsEditor.exe",
        ];
        for _ in 0..files.len() {
            files.rotate_left(1);
            let root = tree("newest", &files);
            let src = Source::discover(&root).unwrap();
            let names: Vec<String> = src.app_dirs(&ps).iter().map(|d| folder_name(d)).collect();
            assert_eq!(
                names,
                ["Adobe Photoshop 2026", "Adobe Photoshop 2025", "Adobe Photoshop CC 2019", "Adobe Photoshop (Beta)"]
            );
            assert_eq!(src.app_dir(&ps).map(|d| folder_name(&d)).as_deref(), Some("Adobe Photoshop 2026"));
            let acq = crate::windows::acquire(Some(&root), Some("photoshop"), false).unwrap();
            assert!(acq.notes[0].contains("Adobe Photoshop 2026"), "{:?}", acq.notes);
            assert!(acq.notes[0].contains("Adobe Photoshop 2025"), "names what was left: {:?}", acq.notes);
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn a_hand_made_copy_of_the_folder_is_not_preferred() {
        // Explorer names a copied folder in the language of Windows.
        let root = tree("handmade", &[
            "Adobe Photoshop 2026/Photoshop.exe",
            "Adobe Photoshop 2026 - Copy/Photoshop.exe",
            "Adobe Photoshop 2026 — копия/Photoshop.exe",
        ]);
        let ps = crate::catalog::find("photoshop").unwrap();
        let src = Source::discover(&root).unwrap();
        assert_eq!(src.app_dirs(&ps).len(), 3);
        assert_eq!(src.app_dir(&ps).map(|d| folder_name(&d)).as_deref(), Some("Adobe Photoshop 2026"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_leftover_folder_is_not_an_install() {
        let root = tree("leftover", &["Adobe After Effects 2025/Support Files/Plug-ins/x.aex"]);
        let ae = crate::catalog::find("aftereffects").unwrap();
        let src = Source::discover(&root).unwrap();
        assert_eq!(src.app_dir(&ae), None);
        let e = crate::windows::acquire(Some(&root), Some("aftereffects"), false).err().unwrap().to_string();
        assert!(e.contains("AfterFX.exe") && e.contains("Adobe After Effects 2025"), "{e}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
