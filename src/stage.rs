// SPDX-License-Identifier: Apache-2.0
//! Put files copied from a Windows install into a prefix (the `windows` method's staging step).
//!
//! Windows file names ignore case, the prefix's file system does not: a copied folder goes into the
//! folder the prefix already has under any spelling, never beside it.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// Folders Neutron and Mud Hut look up by this exact spelling. A new prefix gets them so, however
/// the source spells them.
const SPELLINGS: &[&str] =
    &["Fonts", "Program Files", "Program Files (x86)", "ProgramData", "Common Files", "Adobe", "Common"];

/// Where `rel` (a path on the Windows drive) goes in the prefix.
pub fn dest(prefix: &Path, rel: &Path) -> PathBuf {
    let mut cur = prefix.join("drive_c");
    for (i, comp) in rel.components().enumerate() {
        let name = comp.as_os_str().to_string_lossy();
        if i == 0 && name.eq_ignore_ascii_case("windows") {
            // A Windows disk says `Windows`; Wine's and Neutron's folder is always `windows`.
            cur.push("windows");
            continue;
        }
        let want = SPELLINGS.iter().find(|s| name.eq_ignore_ascii_case(s)).copied().unwrap_or(&name);
        cur = crate::source::find_child(&cur, want).unwrap_or_else(|| cur.join(want));
    }
    cur
}

/// What a folder holds already, found whatever the case.
struct Present {
    dir: PathBuf,
    names: HashMap<String, OsString>,
}

impl Present {
    fn of(dir: &Path) -> Present {
        let names = fs::read_dir(dir)
            .map(|rd| rd.flatten().map(|e| (e.file_name().to_string_lossy().to_lowercase(), e.file_name())).collect())
            .unwrap_or_default();
        Present { dir: dir.to_path_buf(), names }
    }

    fn target(&self, name: &OsStr) -> PathBuf {
        let exact = self.dir.join(name);
        if exact.exists() {
            return exact;
        }
        self.names.get(&name.to_string_lossy().to_lowercase()).map(|n| self.dir.join(n)).unwrap_or(exact)
    }
}

/// Copy `src` (a file or a folder) to `dst`. `tick` is told the size of each file once it is there.
pub fn copy(src: &Path, dst: &Path, tick: &mut dyn FnMut(u64)) -> Result<()> {
    if src.is_file() {
        let len = src.metadata()?.len();
        let already = fs::metadata(dst).map(|m| m.len() == len).unwrap_or(false);
        if !already {
            fs::copy(src, dst).with_context(|| format!("copy {}", src.display()))?;
        }
        tick(len);
        return Ok(());
    }
    fs::create_dir_all(dst).with_context(|| format!("creating {}", dst.display()))?;
    let present = Present::of(dst);
    for entry in fs::read_dir(src).with_context(|| format!("reading {}", src.display()))? {
        let entry = entry?;
        let ft = entry.file_type()?;
        // symlinks and other node types are ignored (Adobe Windows trees have none)
        if ft.is_dir() || ft.is_file() {
            copy(&entry.path(), &present.target(&entry.file_name()), tick)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An empty folder for one test.
    fn root(tag: &str) -> PathBuf {
        let r = std::env::temp_dir().join(format!("mudhut-stage-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&r);
        fs::create_dir_all(&r).unwrap();
        r
    }

    fn put(base: &Path, files: &[(&str, &str)]) {
        for (rel, text) in files {
            let p = base.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, text).unwrap();
        }
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into()).collect();
        v.sort();
        v
    }

    fn stage_photoshop(source: &Path, prefix: &Path) {
        let em = crate::output::Emitter::new(true);
        let acq = crate::windows::acquire(Some(source), Some("photoshop"), false).unwrap();
        crate::install::stage(&em, prefix, &acq).unwrap();
    }

    // A real Windows disk spells it `Windows`; so may every other folder.
    #[test]
    fn windows_spellings_join_the_prefixs_own_folders() {
        for existing in [true, false] {
            let r = root(&format!("case-{existing}"));
            let (src, prefix) = (r.join("c"), r.join("prefix"));
            put(&src, &[
                ("Windows/Fonts/x.ttf", "font"),
                ("Program Files/ADOBE/Adobe Photoshop 2026/Photoshop.exe", "MZ"),
                ("Program Files/Common Files/Adobe/Plug-Ins/CC/new.8bi", "new"),
            ]);
            if existing {
                put(&prefix, &[
                    ("drive_c/windows/system32/ntdll.dll", "wine"),
                    ("drive_c/Program Files/Common Files/Adobe/plug-ins/cc/own.8bi", "own"),
                ]);
            }
            stage_photoshop(&src, &prefix);
            let c = prefix.join("drive_c");
            assert_eq!(fs::read_to_string(c.join("windows/Fonts/x.ttf")).unwrap(), "font");
            assert_eq!(names(&c), ["Program Files", "windows"]);
            assert!(c.join("Program Files/Adobe/Adobe Photoshop 2026/Photoshop.exe").is_file());
            let shared = c.join("Program Files/Common Files/Adobe");
            assert_eq!(names(&shared).len(), 1, "one plug-in folder: {:?}", names(&shared));
            if existing {
                assert_eq!(names(&shared.join("plug-ins/cc")), ["new.8bi", "own.8bi"]);
            }
            let _ = fs::remove_dir_all(&r);
        }
    }
}
