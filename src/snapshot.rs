// SPDX-License-Identifier: Apache-2.0
//! Rollback snapshots for updates: `<prefix>/.mudhut/snapshots/<id>/`.
//!
//! What a snapshot holds (taken right before the update changes anything, with the prefix's wine
//! session ended so the registry files are complete):
//! - TREES, put back whole by rename: the app folder; every folder Adobe's record says the
//!   app's packages install into (`TargetFolderList`), when it belongs to this app (not a shared
//!   root such as `Common Files\Adobe` itself); Adobe's installer records `caps\` and
//!   `Installers\` (hdpim.db and the per-package uninstall lists).
//! - FILES under shared roots, one by one, from Adobe's own uninstall lists (`.pimx` DeleteFile
//!   entries): e.g. Photoshop's Support package writes into `Common Files\Adobe` itself, which
//!   also holds every other app's files, so only Photoshop's files are kept.
//! - the registry: `system.reg`, `user.reg`, `userdef.reg`.
//! - the user's preference folders (Adobe marks them `isUserPreferences`): kept so they can be
//!   put back if a failed update removed them; never written over newer ones.
//! Not included: documents, projects, media caches, downloaded AI models outside the app's own
//! folders, and SIGN-IN. Adobe keeps the signed-in account in Wine's Credential Manager (inside
//! `user.reg`) and in its own files under `AppData\Local\Adobe` (NGL, OOBE, licflags). Those files
//! are never in a snapshot, and whenever `user.reg` is put back, the Credential Manager sections
//! currently in the prefix are kept (`keep_current_sections`), so a rollback can never sign the
//! user out or bring back an older account.
//!
//! How: on btrfs and XFS every file is a reflink (`FICLONE`), so a snapshot of a 10 GB app takes
//! seconds and almost no space until the update rewrites files. Elsewhere it is a real copy when
//! the disk has room (and the update is refused with `snapshot-space`, exit 6, when it does not).
//! Never `cp --reflink=auto`: it silently falls back to a full copy and can fill the disk.
//!
//! Rollback order: a snapshot can be put back only while no later update of the same prefix is
//! still in place (newest first), because `caps\`, `Installers\` and the registry are shared by
//! every app in the prefix. `rollback --with-later` puts the later ones back first ([`Copies::plan`]).

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::hdpimdb::{Db, Product};

pub const HIVES: &[&str] = &["system.reg", "user.reg", "userdef.reg"];

/// FICLONE from linux/fs.h: _IOW(0x94, 9, int).
const FICLONE: libc::c_ulong = 0x4004_9409;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    /// Prefix-relative path ("drive_c/Program Files/Adobe/Adobe Photoshop 2026").
    pub rel: String,
    /// "tree" | "file" | "prefs".
    pub kind: String,
    /// It existed before the update (if not, rollback removes what the update created there).
    pub existed: bool,
    pub files: u64,
    pub bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Meta {
    pub schema: u32,
    pub id: String,
    pub created: String,
    pub created_secs: u64,
    pub app: String,
    pub sap: String,
    pub from: Option<String>,
    pub to: Option<String>,
    /// "reflink" | "copy".
    pub mode: String,
    /// "creating" | "pre-update" | "committed" | "rolled-back" | "rollback-failed" (a restore began
    /// and did not reach its end) | "app-removed" (its app was uninstalled since, or copied in anew
    /// over a half-finished update).
    pub state: String,
    pub mudhut: String,
    pub entries: Vec<Entry>,
    pub hives: Vec<String>,
    /// When the update stopped writing (seconds): what changed in the app folder later is the
    /// user's. Only needed without the list of files `commit` keeps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settled: Option<u64>,
}

/// When a copy is put back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum When {
    /// By the update that failed, with the prefix held since the copy was made: nothing in it is
    /// the user's, so everything goes back to how it was (all the registry files too).
    Now,
    /// Later (`mudhut rollback`, or an update that was cut off): the apps may have been used since.
    /// `user.reg` stays, and what the user put into the app folder is kept.
    Later,
}

impl When {
    /// The text a registry file gets. `saved`: before the update. `after`: when it finished, if
    /// that was kept. None: leave the file alone.
    fn hive(self, h: &str, saved: Vec<u8>, after: Option<Vec<u8>>, current: &[u8], sap: &str) -> Option<Vec<u8>> {
        let whole = |t: &[u8]| t.starts_with(b"WINE REGISTRY");
        match (self, h) {
            // Sign-in is never rolled back: keep the Credential Manager sections that are in the
            // prefix now (an account signed in after the snapshot stays signed in).
            (When::Now, "user.reg") => Some(keep_current_sections(&saved, current, CREDENTIAL_MANAGER)),
            (When::Now, _) => Some(saved),
            // The user's own settings; only a file a power loss emptied is put back.
            (When::Later, "user.reg") => (whole(&saved) && !whole(current)).then_some(saved),
            (When::Later, _) if whole(&saved) && whole(current) => Some(undo_update(&saved, after.as_deref(), current, sap)),
            // Never a saved file that is damaged itself over one that is whole.
            (When::Later, _) => whole(&saved).then_some(saved),
        }
    }
}

impl Meta {
    /// Its update, or putting it back, did not reach its end: the prefix may be between two
    /// versions and this copy is the way out.
    pub fn unfinished(&self) -> bool {
        self.state == "pre-update" || self.state == "rollback-failed"
    }
}

pub fn root(prefix: &Path) -> PathBuf {
    crate::state::dir(prefix).join("snapshots")
}

/// Everything Mud Hut keeps in `.mudhut` spells `drive_c` as `C`, so nothing that looks for prefixes
/// (a folder holding `drive_c`) can mistake a snapshot, or the files set aside, for one.
pub fn stored(rel: impl AsRef<Path>) -> PathBuf {
    let rel = rel.as_ref();
    rel.strip_prefix("drive_c").map(|r| Path::new("C").join(r)).unwrap_or_else(|_| rel.to_path_buf())
}

fn meta_path(dir: &Path) -> PathBuf {
    dir.join("snapshot.json")
}

pub fn write_meta(dir: &Path, m: &Meta) -> Result<()> {
    write_whole(&meta_path(dir), &serde_json::to_vec_pretty(m)?)
}

/// Replace `path` with `bytes` so that it is always whole: written beside it, flushed to the disk,
/// then renamed over it. A full disk or a power loss leaves the old file.
fn write_whole(path: &Path, bytes: &[u8]) -> Result<()> {
    let path = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let tmp = path.with_file_name(format!("{}.part", path.file_name().unwrap_or_default().to_string_lossy()));
    let r = (|| -> std::io::Result<()> {
        let mut f = fs::File::create(&tmp)?;
        std::io::Write::write_all(&mut f, bytes)?;
        if let Ok(m) = fs::metadata(&path) {
            f.set_permissions(m.permissions())?;
        }
        f.sync_all()?;
        fs::rename(&tmp, &path)
    })();
    if r.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    r.with_context(|| format!("writing {}", path.display()))
}

pub fn list(prefix: &Path) -> Vec<(PathBuf, Meta)> {
    let mut out: Vec<(PathBuf, Meta)> = fs::read_dir(root(prefix))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let d = e.path();
            let m: Meta = serde_json::from_str(&fs::read_to_string(meta_path(&d)).ok()?).ok()?;
            Some((d, m))
        })
        .collect();
    out.sort_by_key(|(_, m)| m.created_secs);
    out
}

// ---------------------------------------------------------------- scope

/// The prefix's Windows user ("nuck", "steamuser"): the one folder under drive_c/users that is
/// not Public.
pub(crate) fn prefix_user(prefix: &Path) -> Option<String> {
    fs::read_dir(prefix.join("drive_c/users")).ok()?.flatten().find_map(|e| {
        let n = e.file_name().to_string_lossy().to_string();
        (n != "Public" && e.path().is_dir()).then_some(n)
    })
}

/// Resolve an Adobe path token (`[AdobeCommon]\...`, `[INSTALLDIR]\...`, or a plain `C:\...`) to
/// a prefix-relative path. None for tokens we do not know (left out of the snapshot).
pub fn resolve(token_path: &str, install_dir: Option<&str>, user: &str) -> Option<String> {
    let p = token_path.trim().replace('/', "\\");
    let (tok, rest) = match p.strip_prefix('[') {
        Some(t) => {
            let i = t.find(']')?;
            (Some(t[..i].to_ascii_lowercase()), t[i + 1..].trim_start_matches('\\').to_string())
        }
        None => (None, String::new()),
    };
    let win: String = match tok.as_deref() {
        None => p.clone(),
        Some(t) => {
            let base = match t {
                "installdir" => install_dir?.to_string(),
                "adobecommon" => "C:\\Program Files\\Common Files\\Adobe".into(),
                "adobeprogramfiles" => "C:\\Program Files\\Adobe".into(),
                "programfiles" => "C:\\Program Files".into(),
                "programfilesx86" => "C:\\Program Files (x86)".into(),
                "commonfiles" => "C:\\Program Files\\Common Files".into(),
                "commonfilesx86" => "C:\\Program Files (x86)\\Common Files".into(),
                "userroamingappdata" => format!("C:\\users\\{user}\\AppData\\Roaming"),
                "userlocalappdata" => format!("C:\\users\\{user}\\AppData\\Local"),
                "userdocuments" => format!("C:\\users\\{user}\\Documents"),
                "shareddocuments" => "C:\\users\\Public\\Documents".into(),
                "sharedapplicationdata" | "commonappdata" => "C:\\ProgramData".into(),
                _ => return None,
            };
            if rest.is_empty() { base } else { format!("{}\\{rest}", base.trim_end_matches('\\')) }
        }
    };
    // A path recorded on Windows names the Windows user; inside the prefix it is ours.
    let mut parts: Vec<String> = win.split('\\').filter(|c| !c.is_empty()).map(str::to_string).collect();
    if parts.first().map(|d| d.eq_ignore_ascii_case("C:")) != Some(true) {
        return None;
    }
    parts[0] = "drive_c".into();
    if parts.len() > 2 && parts[1].eq_ignore_ascii_case("users") && !parts[2].eq_ignore_ascii_case("Public") {
        parts[2] = user.to_string();
    }
    Some(parts.join("/"))
}

/// Folders that hold more than one app's files: never put back whole.
fn shared_roots(user: &str) -> Vec<String> {
    let mut v: Vec<String> = [
        "drive_c",
        "drive_c/Program Files",
        "drive_c/Program Files (x86)",
        "drive_c/Program Files/Adobe",
        "drive_c/Program Files (x86)/Adobe",
        "drive_c/Program Files/Common Files",
        "drive_c/Program Files/Common Files/Adobe",
        "drive_c/Program Files (x86)/Common Files",
        "drive_c/Program Files (x86)/Common Files/Adobe",
        "drive_c/ProgramData",
        "drive_c/ProgramData/Adobe",
        "drive_c/users",
        "drive_c/users/Public",
        "drive_c/users/Public/Documents",
        "drive_c/users/Public/Documents/Adobe",
        "drive_c/windows",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    for sub in ["", "/AppData", "/AppData/Roaming", "/AppData/Roaming/Adobe", "/AppData/Local", "/AppData/Local/Adobe", "/Documents", "/Documents/Adobe"] {
        v.push(format!("drive_c/users/{user}{sub}"));
    }
    v
}

fn eq_ci(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

fn inside(path: &str, dir: &str) -> bool {
    path.len() > dir.len() && path[..dir.len()].eq_ignore_ascii_case(dir) && path.as_bytes()[dir.len()] == b'/'
}

/// Parsed `.pimx` commands: (DeleteFile targets, recursive DeleteDirectory targets, user-pref dirs).
fn pimx_targets(path: &Path) -> (Vec<String>, Vec<String>, Vec<String>) {
    let Ok(text) = fs::read_to_string(path) else { return (vec![], vec![], vec![]) };
    let (mut files, mut dirs, mut prefs) = (vec![], vec![], vec![]);
    for el in text.split('<').skip(1) {
        let tag = el.split(|c: char| c.is_whitespace() || c == '/' || c == '>').next().unwrap_or("");
        let Some(i) = el.find("target=\"") else { continue };
        let t = &el[i + 8..];
        let Some(j) = t.find('"') else { continue };
        let target = t[..j].replace("&amp;", "&").replace("&apos;", "'").replace("&quot;", "\"");
        let user_pref = el.contains("isUserPreferences=\"true\"");
        match tag {
            "DeleteFile" if !user_pref => files.push(target),
            "DeleteDirectory" if user_pref => prefs.push(target),
            "DeleteDirectory" if el.contains("isRecursiveDelete=\"true\"") => dirs.push(target),
            _ => {}
        }
    }
    (files, dirs, prefs)
}

/// What to keep for an update of `product` (and of the dependency records in `deps`) in the
/// app folder `app_dir_rel`.
pub fn scope(prefix: &Path, app_dir_rel: &str, product: Option<&Product>, deps: &[&Product]) -> Vec<Entry> {
    let user = prefix_user(prefix).unwrap_or_else(|| "user".into());
    let shared = shared_roots(&user);
    let mut trees: BTreeSet<String> = BTreeSet::new();
    let mut files: BTreeSet<String> = BTreeSet::new();
    let mut prefs: BTreeSet<String> = BTreeSet::new();
    trees.insert(app_dir_rel.to_string());
    trees.insert("drive_c/Program Files (x86)/Common Files/Adobe/caps".into());
    trees.insert("drive_c/Program Files (x86)/Common Files/Adobe/Installers".into());
    let mut add_product = |p: &Product, trees: &mut BTreeSet<String>| {
        let idir = p.install_dir();
        for meta in p.package_meta.values() {
            if let Some(list) = meta.get("TargetFolderList") {
                for t in list.split(',') {
                    if let Some(rel) = resolve(t, idir, &user) {
                        if !shared.iter().any(|s| eq_ci(s, &rel)) {
                            trees.insert(rel);
                        }
                    }
                }
            }
            if let Some(pimx) = meta.get("UninstallPIMX").and_then(|w| crate::hdpimdb::win_to_prefix(prefix, w)) {
                let (fs_, ds, ps) = pimx_targets(&pimx);
                for d in ds.iter().filter_map(|d| resolve(d, idir, &user)) {
                    if !shared.iter().any(|s| eq_ci(s, &d)) {
                        trees.insert(d);
                    }
                }
                for f in fs_.iter().filter_map(|f| resolve(f, idir, &user)) {
                    files.insert(f);
                }
                for d in ps.iter().filter_map(|d| resolve(d, idir, &user)) {
                    prefs.insert(d);
                }
            }
        }
    };
    if let Some(p) = product {
        add_product(p, &mut trees);
        // All speech-to-text packs, also one a new build brings into another folder and one added after
        // the update: a rollback leaves none that the earlier record does not have.
        if let Some(d) = crate::speechpacks::packs_folder(&p.sap, p.base().unwrap_or_default()).filter(|d| !prefix.join(d).is_symlink()) {
            trees.insert(d);
        }
    }
    for d in deps {
        add_product(d, &mut trees);
    }
    // Preference folders are handled on their own (restored only if missing), never as trees.
    trees.retain(|t| !prefs.iter().any(|p| eq_ci(p, t) || inside(t, p) || inside(p, t)));
    // Keep only the outermost trees.
    let all: Vec<String> = trees.iter().cloned().collect();
    trees.retain(|t| !all.iter().any(|o| inside(t, o)));
    // Nested preference folders: the outermost one covers the rest.
    let pall: Vec<String> = prefs.iter().cloned().collect();
    prefs.retain(|p| !pall.iter().any(|o| inside(p, o)));
    // Files inside a tree -- or AT a tree's path: Adobe can list one path both as a target folder
    // and as an uninstall file (CCXP's Vulcan\specifiers\ccxprocess_hd.xml, 2026-10-17) -- are
    // already covered. A path listed twice made rollback put it back, then move it aside again
    // and fail (exit 8, half rolled back).
    files.retain(|f| {
        !trees.iter().any(|t| eq_ci(f, t) || inside(f, t)) && !prefs.iter().any(|p| eq_ci(f, p) || inside(f, p))
    });
    // One entry per path, ignoring case (Windows paths).
    let mut seen: BTreeSet<String> = BTreeSet::new();
    trees.retain(|t| seen.insert(t.to_lowercase()));
    files.retain(|f| seen.insert(f.to_lowercase()));
    prefs.retain(|p| seen.insert(p.to_lowercase()));
    let mut out: Vec<Entry> = trees.into_iter().map(|rel| Entry { rel, kind: "tree".into(), existed: false, files: 0, bytes: 0 }).collect();
    out.extend(files.into_iter().map(|rel| Entry { rel, kind: "file".into(), existed: false, files: 0, bytes: 0 }));
    out.extend(prefs.into_iter().map(|rel| Entry { rel, kind: "prefs".into(), existed: false, files: 0, bytes: 0 }));
    out
}

// ---------------------------------------------------------------- copy / clone

/// Whether reflinks work between `a_dir` and files under it (probe with a scratch file).
pub fn reflink_works(dir: &Path) -> bool {
    let a = dir.join(".mudhut-reflink-probe-a");
    let b = dir.join(".mudhut-reflink-probe-b");
    let ok = (|| -> std::io::Result<bool> {
        fs::write(&a, b"probe")?;
        let src = fs::File::open(&a)?;
        let dst = fs::File::create(&b)?;
        Ok(unsafe { libc::ioctl(dst.as_raw_fd(), FICLONE as _, src.as_raw_fd()) } == 0)
    })()
    .unwrap_or(false);
    let _ = fs::remove_file(&a);
    let _ = fs::remove_file(&b);
    ok
}

fn clone_file(src: &Path, dst: &Path, reflink: bool) -> std::io::Result<u64> {
    let meta = fs::symlink_metadata(src)?;
    if meta.file_type().is_symlink() {
        let t = fs::read_link(src)?;
        let _ = fs::remove_file(dst);
        std::os::unix::fs::symlink(t, dst)?;
        return Ok(0);
    }
    if reflink {
        let s = fs::File::open(src)?;
        let d = fs::OpenOptions::new().write(true).create(true).truncate(true).open(dst)?;
        if unsafe { libc::ioctl(d.as_raw_fd(), FICLONE as _, s.as_raw_fd()) } != 0 {
            let e = std::io::Error::last_os_error();
            // On another drive (a Documents folder linked there): a real copy.
            if e.raw_os_error() != Some(libc::EXDEV) {
                return Err(e);
            }
            fs::copy(src, dst)?;
        }
    } else {
        fs::copy(src, dst)?;
    }
    fs::set_permissions(dst, fs::Permissions::from_mode(meta.mode() & 0o7777))?;
    let times = [
        libc::timespec { tv_sec: meta.atime(), tv_nsec: meta.atime_nsec() },
        libc::timespec { tv_sec: meta.mtime(), tv_nsec: meta.mtime_nsec() },
    ];
    let c = std::ffi::CString::new(dst.as_os_str().as_encoded_bytes()).unwrap_or_default();
    unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), libc::AT_SYMLINK_NOFOLLOW) };
    Ok(meta.len())
}

/// Copy (or clone) `src` -> `dst`, a file or a whole tree. Returns (files, bytes).
fn copy_any(src: &Path, dst: &Path, reflink: bool) -> Result<(u64, u64)> {
    let meta = fs::symlink_metadata(src).with_context(|| format!("reading {}", src.display()))?;
    if !meta.is_dir() {
        if let Some(p) = dst.parent() {
            fs::create_dir_all(p)?;
        }
        let b = clone_file(src, dst, reflink).with_context(|| format!("copying {}", src.display()))?;
        return Ok((1, b));
    }
    let (mut n, mut bytes) = (0u64, 0u64);
    for e in walkdir::WalkDir::new(src).follow_links(false) {
        let e = e?;
        let rel = e.path().strip_prefix(src).unwrap_or(e.path());
        let to = dst.join(rel);
        if e.file_type().is_dir() {
            fs::create_dir_all(&to)?;
            let _ = fs::set_permissions(&to, fs::Permissions::from_mode(e.metadata()?.mode() & 0o7777));
        } else {
            if let Some(p) = to.parent() {
                fs::create_dir_all(p)?;
            }
            bytes += clone_file(e.path(), &to, reflink).with_context(|| format!("copying {}", e.path().display()))?;
            n += 1;
        }
    }
    Ok((n, bytes))
}

/// Rename `src` to `dst`, copying when they are on different drives. `dst` never holds a part.
fn move_any(src: &Path, dst: &Path) -> Result<()> {
    match fs::rename(src, dst) {
        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
            let tmp = free_name(&dst.with_file_name(format!("{}.mudhut-part", dst.file_name().unwrap_or_default().to_string_lossy())));
            let r = copy_any(src, &tmp, false).and_then(|_| Ok(fs::rename(&tmp, dst)?));
            if r.is_err() {
                let _ = if tmp.is_dir() { fs::remove_dir_all(&tmp) } else { fs::remove_file(&tmp) };
                return r;
            }
            if fs::symlink_metadata(src)?.is_dir() { fs::remove_dir_all(src)? } else { fs::remove_file(src)? }
            Ok(())
        }
        r => Ok(r?),
    }
}

/// An app folder or Adobe's records: what a rollback must be able to put back whole.
fn is_program_tree(e: &Entry) -> bool {
    e.kind == "tree" && e.rel.to_ascii_lowercase().starts_with("drive_c/program files")
}

/// Refuse a folder that cannot be kept and put back: a link (the copy would hold the link, not the
/// app) or one on another drive than the copies (putting it back is a rename).
pub fn check_place(prefix: &Path, entries: &[Entry]) -> Result<()> {
    let home = fs::metadata(crate::state::dir(prefix)).or_else(|_| fs::metadata(prefix))?.dev();
    for e in entries.iter().filter(|e| is_program_tree(e)) {
        let path = prefix.join(&e.rel);
        let link = fs::symlink_metadata(&path).is_ok_and(|m| m.is_symlink());
        let away = path.ancestors().find_map(|a| fs::metadata(a).ok()).is_some_and(|m| m.dev() != home);
        if link || away {
            bail!(crate::failure::Failure::new(
                "snapshot-linked",
                crate::failure::EX_FAIL,
                format!(
                    "{} is {}, so a copy for rolling back cannot be kept. Move the folder itself back into the prefix, \
                     or turn off the rollback copy in the update settings. Nothing was changed.",
                    path.display(),
                    if link { "a link to another folder" } else { "on another drive than the prefix" }
                ),
            )
            .with("prefix_changed", false));
        }
    }
    Ok(())
}

/// Logical size of a file or tree (for the copy-mode space check).
pub fn size_of(path: &Path) -> u64 {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => walkdir::WalkDir::new(path).into_iter().flatten().filter_map(|e| e.metadata().ok()).filter(|m| m.is_file()).map(|m| m.len()).sum(),
        Ok(m) => m.len(),
        Err(_) => 0,
    }
}

/// Files (links too, as `copy_any` counts them) and their bytes.
fn count(path: &Path) -> (u64, u64) {
    walkdir::WalkDir::new(path).follow_links(false).into_iter().flatten().filter(|e| !e.file_type().is_dir()).fold((0, 0), |(n, b), e| {
        (n + 1, b + if e.file_type().is_file() { e.metadata().map(|m| m.len()).unwrap_or(0) } else { 0 })
    })
}

pub fn free_bytes(path: &Path) -> Option<u64> {
    let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).ok()?;
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    (unsafe { libc::statvfs(c.as_ptr(), &mut s) } == 0).then(|| s.f_bavail as u64 * s.f_frsize as u64)
}

// ---------------------------------------------------------------- create / restore

/// Take a snapshot of `entries` + the hives. The prefix's wine session must be ended (the
/// caller quiesces it). `mode`: None = reflink if possible, else copy if space allows. A copy
/// that fails half-way is deleted: the update has changed nothing yet.
pub fn create(prefix: &Path, app: &str, sap: &str, from: Option<&str>, to: Option<&str>, entries: Vec<Entry>) -> Result<(PathBuf, Meta)> {
    let now = crate::clock::now_secs();
    let id = format!("{}-{}-{}", crate::clock::stamp(now), sap, from.unwrap_or("unknown"));
    let dir = root(prefix).join(&id);
    check_place(prefix, &entries)?;
    let r = create_in(prefix, &dir, id, now, app, sap, from, to, entries);
    if r.is_err() {
        let _ = fs::remove_dir_all(&dir);
    }
    r.map(|m| (dir, m))
}

#[allow(clippy::too_many_arguments)]
fn create_in(prefix: &Path, dir: &Path, id: String, now: u64, app: &str, sap: &str, from: Option<&str>, to: Option<&str>, entries: Vec<Entry>) -> Result<Meta> {
    fs::create_dir_all(dir.join("files")).with_context(|| format!("creating {}", dir.display()))?;
    let reflink = reflink_works(dir);
    if !reflink {
        let need: u64 = entries.iter().map(|e| size_of(&prefix.join(&e.rel))).sum::<u64>()
            + HIVES.iter().map(|h| size_of(&prefix.join(h))).sum::<u64>();
        let free = free_bytes(dir).unwrap_or(0);
        let margin = 2u64 << 30;
        if free < need + margin {
            return Err(crate::failure::Failure::new(
                "snapshot-space",
                crate::failure::EX_DISK,
                format!(
                    "There is not enough free disk space to keep a copy for rolling back ({:.1} GB needed, {:.1} GB free). \
                     Free some space, or turn off the rollback copy in the update settings. Nothing was changed.",
                    (need + margin) as f64 / 1e9,
                    free as f64 / 1e9
                ),
            )
            .with("prefix_changed", false)
            .into());
        }
    }
    let mut meta = Meta {
        schema: 1,
        id,
        created: crate::clock::rfc3339(now),
        created_secs: now,
        app: app.into(),
        sap: sap.into(),
        from: from.map(str::to_string),
        to: to.map(str::to_string),
        mode: if reflink { "reflink" } else { "copy" }.into(),
        state: "creating".into(),
        mudhut: env!("CARGO_PKG_VERSION").into(),
        entries: vec![],
        hives: vec![],
        settled: None,
    };
    write_meta(dir, &meta)?;
    for mut e in entries {
        let src = prefix.join(&e.rel);
        e.existed = fs::symlink_metadata(&src).is_ok();
        if e.existed {
            let (n, b) = copy_any(&src, &dir.join("files").join(stored(&e.rel)), reflink)?;
            e.files = n;
            e.bytes = b;
        }
        meta.entries.push(e);
    }
    fs::create_dir_all(dir.join("hives"))?;
    for h in HIVES {
        let src = prefix.join(h);
        if src.is_file() {
            copy_any(&src, &dir.join("hives").join(h), false)?;
            meta.hives.push(h.to_string());
        }
    }
    // The copy has to be on the disk before its record says that it is complete: after a power loss
    // it is what the next job puts back.
    if let Ok(d) = fs::File::open(dir) {
        unsafe { libc::syncfs(d.as_raw_fd()) };
    }
    meta.state = "pre-update".into();
    write_meta(dir, &meta)?;
    Ok(meta)
}

/// Size and modification time: a file with both unchanged was not touched.
type Stamp = (u64, i64, i64);

fn stamp(m: &fs::Metadata) -> Stamp {
    (m.len(), m.mtime(), m.mtime_nsec())
}

/// Adobe's own records (`caps`, `Installers`) and speech-to-text packs: nothing in them is the user's.
fn is_record(e: &Entry) -> bool {
    let rel = e.rel.to_ascii_lowercase();
    rel.ends_with("/common files/adobe/caps") || rel.ends_with("/common files/adobe/installers") || rel.ends_with("/speechesl")
}

/// The folders the user may have put files into (plug-ins, scripts, presets).
fn app_trees(meta: &Meta) -> impl Iterator<Item = (usize, &Entry)> {
    meta.entries.iter().enumerate().filter(|(_, e)| e.kind == "tree" && !is_record(e))
}

fn after_path(dir: &Path) -> PathBuf {
    dir.join("after").join("files.json")
}

/// The registry files whose state after the update is kept (`user.reg` is never put back later).
const AFTER_HIVES: &[&str] = &["system.reg", "userdef.reg"];

/// The update finished: the copy becomes what `mudhut rollback` puts back. The files the app
/// folders hold now are listed beside it, with the machine-wide registry as it is now, so a
/// rollback weeks later can tell the update's files and keys from the ones that came since.
pub fn commit(prefix: &Path, dir: &Path, meta: &mut Meta) -> Result<()> {
    let mut files: BTreeMap<String, Stamp> = BTreeMap::new();
    for (_, e) in app_trees(meta) {
        let tree = prefix.join(&e.rel);
        for f in walkdir::WalkDir::new(&tree).follow_links(false).into_iter().flatten().filter(|f| !f.file_type().is_dir()) {
            if let (Ok(r), Ok(m)) = (f.path().strip_prefix(prefix), f.metadata()) {
                files.insert(r.to_string_lossy().to_lowercase(), stamp(&m));
            }
        }
    }
    let list = after_path(dir);
    fs::create_dir_all(list.parent().unwrap_or(dir))?;
    write_whole(&list, &serde_json::to_vec(&files)?)?;
    for h in AFTER_HIVES.iter().filter(|h| prefix.join(h).is_file()) {
        copy_any(&prefix.join(h), &dir.join("after").join(h), false)?;
    }
    meta.settled = Some(crate::clock::now_secs());
    meta.state = "committed".into();
    write_meta(dir, meta)
}

/// Remember when each update that was cut off stopped writing: the last line of its log. Call it
/// with the job lock held, before the log is written again.
pub fn note_cut_off(prefix: &Path) {
    let Some(at) = fs::metadata(crate::state::log_path(prefix)).ok().map(|m| m.mtime().max(0) as u64) else { return };
    for (dir, mut m) in list(prefix) {
        if m.state == "pre-update" && m.settled.is_none() {
            m.settled = Some(at.max(m.created_secs));
            let _ = write_meta(&dir, &m);
        }
    }
}

/// `rel` inside `dir`, each part spelled as it is there when only its case differs (Windows names).
fn find_ci(dir: &Path, rel: &Path) -> PathBuf {
    let mut cur = dir.to_path_buf();
    for part in rel.components() {
        let exact = cur.join(part);
        let want = part.as_os_str().to_string_lossy().to_lowercase();
        cur = if fs::symlink_metadata(&exact).is_ok() {
            exact
        } else {
            fs::read_dir(&cur).into_iter().flatten().flatten().map(|e| e.path())
                .find(|p| p.file_name().is_some_and(|n| n.to_string_lossy().to_lowercase() == want))
                .unwrap_or(exact)
        };
    }
    cur
}

/// Before the replaced version (moved aside in `trash`) is deleted: keep what the user put into or
/// changed in the app folders since the update. Files the update did not bring and the earlier
/// version does not have go back into their folder; the rest goes to `.mudhut/kept/<id>/`. Without
/// the list from `commit` nobody can tell which new files are the user's, so all go there.
fn keep_user_files(prefix: &Path, dir: &Path, meta: &Meta, trash: &Path) -> Result<Vec<String>> {
    let after: Option<BTreeMap<String, Stamp>> = fs::read(after_path(dir)).ok().and_then(|b| serde_json::from_slice(&b).ok());
    let settled = meta.settled.unwrap_or(meta.created_secs) as i64;
    let kept = crate::state::dir(prefix).join("kept").join(&meta.id);
    let aside = |from: &Path, to: PathBuf| -> Result<()> {
        fs::create_dir_all(to.parent().unwrap_or(&kept))?;
        move_any(from, &free_name(&to)).with_context(|| format!("keeping {}", to.display()))
    };
    let moved: Vec<(String, PathBuf)> = fs::read_dir(trash)?.flatten().map(|e| (e.file_name().to_string_lossy().to_string(), e.path())).collect();
    let (mut back, mut set_aside) = (0usize, 0usize);
    for (i, e) in app_trees(meta) {
        let cur = prefix.join(&e.rel);
        for (_, old) in moved.iter().filter(|(n, p)| (*n == format!("e{i}") || n.starts_with(&format!("e{i}-"))) && p.is_dir()) {
            let files: Vec<walkdir::DirEntry> = walkdir::WalkDir::new(old).follow_links(false).into_iter().filter_map(|f| f.ok()).filter(|f| !f.file_type().is_dir()).collect();
            for f in files {
                let (r, m) = (f.path().strip_prefix(old)?, f.metadata()?);
                let to = find_ci(&cur, r);
                let there = fs::symlink_metadata(&to).ok();
                if there.as_ref().is_some_and(|t| stamp(t) == stamp(&m)) {
                    continue; // the earlier version has the same file
                }
                let into_kept = match after.as_ref().map(|a| a.get(&Path::new(&e.rel).join(r).to_string_lossy().to_lowercase())) {
                    Some(Some(s)) if *s == stamp(&m) => continue, // the update's own
                    Some(None) => there.is_some(),
                    Some(Some(_)) => true,
                    None if there.is_some() && m.ctime() <= settled => continue,
                    None => true,
                };
                if !into_kept && to.parent().is_some_and(|p| fs::create_dir_all(p).is_ok()) && move_any(f.path(), &to).is_ok() {
                    back += 1;
                } else {
                    aside(f.path(), kept.join(stored(&e.rel)).join(r))?;
                    set_aside += 1;
                }
            }
        }
    }
    // Set aside by an older Mud Hut whose restore was cut off: which folder is which is not known.
    for (n, p) in moved.iter().filter(|(n, _)| !n.starts_with('e')) {
        aside(p, kept.join(n))?;
        set_aside += 1;
    }
    let mut notes = Vec::new();
    if back > 0 {
        notes.push(format!("files added to the app folder since the update were put back into it: {back}"));
    }
    if set_aside > 0 {
        notes.push(if after.is_some() {
            format!("files changed since the update are kept in {} ({set_aside})", kept.display())
        } else {
            format!(
                "files of the replaced version that the earlier one does not have, or that were changed since, are kept in {} ({set_aside}). \
                 Take plug-ins, scripts and presets of your own from there; delete the folder when you do not need it",
                kept.display()
            )
        });
    }
    Ok(notes)
}

/// Delete the copies that were never finished (Mud Hut was stopped while it made them): the update
/// they were for had changed nothing yet, so they have no use, and on a disk without reflinks each
/// is several GB. The caller holds the prefix's job lock, so none is being made now.
pub fn clear_incomplete(prefix: &Path) -> Vec<String> {
    let mut removed = Vec::new();
    for e in fs::read_dir(root(prefix)).into_iter().flatten().flatten() {
        let d = e.path();
        if !d.is_dir() {
            continue;
        }
        // A record that is there but cannot be read is left alone: the copy may be whole.
        let useless = match fs::read_to_string(meta_path(&d)) {
            Ok(t) => serde_json::from_str::<Meta>(&t).is_ok_and(|m| m.state == "creating"),
            Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        };
        if useless && fs::remove_dir_all(&d).is_ok() {
            removed.push(e.file_name().to_string_lossy().to_string());
        }
    }
    removed
}

/// Where Wine keeps Windows Credential Manager entries (Adobe's signed-in account among them),
/// as a section header prefix in `user.reg`.
pub const CREDENTIAL_MANAGER: &[u8] = b"[Software\\\\Wine\\\\Credential Manager";

/// A Wine registry file as (what is before the first section, the sections).
fn sections(text: &[u8]) -> (Vec<u8>, Vec<Vec<u8>>) {
    let mut pre = Vec::new();
    let mut out: Vec<Vec<u8>> = Vec::new();
    for line in text.split_inclusive(|&b| b == b'\n') {
        if line.first() == Some(&b'[') {
            out.push(Vec::new());
        }
        match out.last_mut() {
            Some(sec) => sec.extend_from_slice(line),
            None => pre.extend_from_slice(line),
        }
    }
    (pre, out)
}

/// `system.reg` with one update of `sap` undone and everything else as it is now: programs, plug-ins
/// and fonts installed since keep their keys. With `after` (the file when the update finished), a
/// section nobody touched since goes back to `before`, and a section changed since stays. Without
/// it (copies made by a Mud Hut up to 0.3.14, updates that were cut off) only Adobe's sections and
/// the app's own Uninstall keys go back, and every section that is gone comes back.
fn undo_update(before: &[u8], after: Option<&[u8]>, current: &[u8], sap: &str) -> Vec<u8> {
    fn key(sec: &[u8]) -> Vec<u8> {
        let head = sec.split(|&b| b == b'\n').next().unwrap_or_default();
        head[..head.iter().rposition(|&b| b == b']').unwrap_or(head.len())].to_ascii_lowercase()
    }
    // The values alone: the header's and `#time`'s times change without them.
    fn values(sec: &[u8]) -> Vec<&[u8]> {
        sec.split(|&b| b == b'\n').skip(1).filter(|l| !l.starts_with(b"#time=") && !l.trim_ascii().is_empty()).collect()
    }
    let own_key = format!("\\\\uninstall\\\\{}_", sap.to_lowercase()).into_bytes();
    let has = |k: &[u8], what: &[u8]| k.windows(what.len()).any(|w| w == what);
    let map = |t: &[u8]| -> BTreeMap<Vec<u8>, Vec<u8>> { sections(t).1.into_iter().map(|s| (key(&s), s)).collect() };
    let (mut b, a) = (map(before), after.map(map));
    let (pre, now) = sections(current);
    let mut out = pre;
    let mut put = |sec: &[u8]| {
        if !out.ends_with(b"\n") {
            out.push(b'\n');
        }
        out.extend_from_slice(sec);
    };
    for sec in &now {
        let k = key(sec);
        let old = b.remove(&k);
        let undo = match &a {
            Some(a) => a.get(&k).is_some_and(|a| values(a) == values(sec)),
            None => has(&k, &own_key) || (old.is_some() && has(&k, b"adobe")),
        };
        match (undo, old) {
            (false, _) => put(sec),
            (true, Some(old)) => put(&old),
            (true, None) => {} // the update created it
        }
    }
    // Sections that are gone now: back when the update removed them, not when something did since.
    for (k, old) in b {
        if a.as_ref().is_none_or(|a| !a.contains_key(&k)) {
            put(&old);
        }
    }
    out
}

/// A Wine registry file with every section whose header starts with `prefix` taken from
/// `current` instead of `saved`. Sections are a header line `[Key\\Path] <time>` plus the lines
/// up to the next header; Wine reads them in any order. Bytes are kept as they are.
pub fn keep_current_sections(saved: &[u8], current: &[u8], prefix: &[u8]) -> Vec<u8> {
    let (pre, saved_secs) = sections(saved);
    let (_, cur_secs) = sections(current);
    let is_match = |sec: &[u8]| sec.starts_with(prefix);
    let mut out = pre;
    for sec in saved_secs.iter() {
        if !is_match(sec) {
            out.extend_from_slice(sec);
        }
    }
    for sec in cur_secs.iter() {
        if is_match(sec) {
            if !out.ends_with(b"\n") {
                out.push(b'\n');
            }
            out.extend_from_slice(sec);
        }
    }
    out
}

/// `path`, or `path-2`, `path-3`... when something is there already.
pub fn free_name(path: &Path) -> PathBuf {
    let mut p = path.to_path_buf();
    let mut n = 1;
    while fs::symlink_metadata(&p).is_ok() {
        n += 1;
        p = path.with_file_name(format!("{}-{n}", path.file_name().unwrap_or_default().to_string_lossy()));
    }
    p
}

/// Put a snapshot back (`when`: see [`When`]). Returns notes for the user. The prefix's wine session
/// must be ended. Consumes the snapshot's trees (they are renamed into place).
///
/// It can be run again after it was cut off or failed: what it moves aside goes to
/// `.mudhut/trash/<id>/e<entry number>` under a name that is still free, so a second run never
/// meets the first one's folders there, and entries that are back already are left alone.
pub fn restore(prefix: &Path, dir: &Path, meta: &mut Meta, when: When) -> Result<Vec<String>> {
    let mut notes = Vec::new();
    // A Mud Hut up to 0.3.14 kept only the link of an app folder that is one.
    if let Some(e) = meta.entries.iter().find(|e| is_program_tree(e) && dir.join("files").join(stored(&e.rel)).is_symlink()) {
        bail!(crate::failure::Failure::new(
            "snapshot-linked",
            crate::failure::EX_FAIL,
            format!(
                "{} is a link to another folder, and the copy holds only that link, not the app. The earlier version cannot be put back.",
                prefix.join(&e.rel).display()
            ),
        )
        .with("prefix_changed", false));
    }
    let trash = crate::state::dir(prefix).join("trash").join(&meta.id);
    fs::create_dir_all(&trash)?;
    // Said before anything moves: a run that fails or is cut off is then taken up again by
    // `mudhut rollback` or the next update. (A full disk may refuse this; the renames still work.)
    if meta.settled.is_none() {
        meta.settled = match (when, meta.state.as_str()) {
            (When::Now, _) => Some(crate::clock::now_secs()),
            // Its record was written last when the update finished.
            (_, "committed") => fs::metadata(meta_path(dir)).ok().map(|m| m.mtime().max(0) as u64),
            _ => None,
        };
    }
    meta.state = "rollback-failed".into();
    let _ = write_meta(dir, meta);
    for (i, e) in meta.entries.iter().enumerate() {
        let cur = prefix.join(&e.rel);
        let snap = dir.join("files").join(stored(&e.rel));
        match e.kind.as_str() {
            "prefs" => {
                // Only when the failed update removed it: never over newer settings.
                if e.existed && fs::symlink_metadata(&cur).is_err() && fs::symlink_metadata(&snap).is_ok() {
                    if let Some(p) = cur.parent() {
                        fs::create_dir_all(p)?;
                    }
                    move_any(&snap, &cur).with_context(|| format!("restoring {}", e.rel))?;
                    notes.push(format!("restored the preference folder {}", e.rel));
                }
            }
            _ => {
                // A snapshot taken before paths were de-duplicated can list one path twice; the
                // first entry already put it back. Never move it aside again.
                if e.existed && fs::symlink_metadata(&snap).is_err() {
                    notes.push(format!("{} was already restored", e.rel));
                    continue;
                }
                if fs::symlink_metadata(&cur).is_ok() {
                    let t = free_name(&trash.join(format!("e{i}")));
                    move_any(&cur, &t).with_context(|| format!("moving aside {}", e.rel))?;
                }
                if e.existed {
                    if let Some(p) = cur.parent() {
                        fs::create_dir_all(p)?;
                    }
                    move_any(&snap, &cur).with_context(|| format!("restoring {}", e.rel))?;
                }
            }
        }
    }
    if when == When::Later {
        notes.extend(keep_user_files(prefix, dir, meta, &trash)?);
    }
    // Every folder is back: free what the failed or replaced version took before the registry is
    // written (a full disk is a common reason to be here).
    let _ = fs::remove_dir_all(&trash);
    for h in HIVES {
        let s = dir.join("hives").join(h);
        if !s.is_file() {
            continue;
        }
        let saved = fs::read(&s).with_context(|| format!("reading the saved {h}"))?;
        let current = fs::read(prefix.join(h)).unwrap_or_default();
        if let Some(text) = when.hive(h, saved, fs::read(dir.join("after").join(h)).ok(), &current, &meta.sap) {
            write_whole(&prefix.join(h), &text).with_context(|| format!("restoring {h}"))?;
        }
    }
    meta.state = "rolled-back".into();
    write_meta(dir, meta)?;
    Ok(notes)
}

/// The snapshot `mudhut rollback` puts back: the newest one that can be, of `app` or with the id
/// `id` when given. One whose earlier restore failed can be tried again.
pub fn pick(prefix: &Path, app: Option<&str>, id: Option<&str>) -> Option<(PathBuf, Meta)> {
    list(prefix).into_iter().rev().find(|(_, m)| {
        !app_gone(prefix, m) && (m.state == "committed" || m.unfinished()) && id.map(|s| s == m.id).unwrap_or(true) && app.map(|a| a == m.app).unwrap_or(true)
    })
}

/// Why a version cannot be put back: a short code for `check-updates`, the apps it is about, and the
/// sentence for the terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoWay {
    /// "rollback-changed" (another app was installed or removed since) | "between-copies" (another app
    /// was updated since without a copy that is still kept) | "copy-missing" | "copy-damaged" | "snapshot-linked".
    pub code: &'static str,
    pub apps: Vec<String>,
    pub message: String,
}

impl NoWay {
    fn new(code: &'static str, app: &str, message: String) -> Self {
        NoWay { code, apps: vec![app.to_string()], message }
    }
    pub fn failure(&self) -> crate::failure::Failure {
        crate::failure::Failure::new(self.code, crate::failure::EX_FAIL, format!("{} Nothing was changed.", self.message))
            .with("apps", serde_json::json!(self.apps))
            .with("prefix_changed", false)
    }
}

/// A copy to put back, with its folder.
pub type Step = (PathBuf, Meta);

/// The copies of a prefix and the records in them, each record read at most once.
pub struct Copies {
    prefix: PathBuf,
    steps: Vec<Step>,
    now: Option<Db>,
    before: RefCell<BTreeMap<String, Option<Db>>>,
}

impl Copies {
    pub fn read(prefix: &Path) -> Self {
        let now = Db::read(prefix).ok().flatten();
        Copies { prefix: prefix.into(), steps: list(prefix), now, before: RefCell::default() }
    }

    /// What `mudhut rollback --with-later` puts back so that `version` of `app` (one yearly version of
    /// it) goes back to the one before: every later update first, newest first, then its own. Reads
    /// only records, no app folder. None: no update of this install to `version` is kept.
    pub fn way_back(&self, app: &str, sap: &str, version: &str) -> Option<Result<Vec<Step>, NoWay>> {
        let major = Some(crate::version::major(version));
        let of = |v: &Option<String>| v.as_deref().map(crate::version::major);
        let (_, m) = self.steps.iter().rev().find(|(_, m)| {
            m.app == app && m.sap == sap && m.from.is_some() && (of(&m.from) == major || of(&m.to) == major) && (m.state == "committed" || m.state == "rollback-failed")
        })?;
        // A finished update's copy is the way back only from the build that update installed.
        if m.state == "committed" && !m.to.as_deref().is_some_and(|to| crate::version::eq(to, version)) {
            return None;
        }
        Some(self.plan(m))
    }

    /// Every step from now back to before `target`, newest first, each checked against what the steps
    /// before it leave behind. Nothing is changed.
    pub fn plan(&self, target: &Meta) -> Result<Vec<Step>, NoWay> {
        let at = self.steps.iter().position(|(_, m)| m.id == target.id).unwrap_or(0);
        let steps: Vec<Step> = self.steps[at..].iter().filter(|(_, m)| m.state == "committed" || m.unfinished()).rev().cloned().collect();
        let mut now = self.now.clone();
        for (dir, m) in &steps {
            let name = app_name(&m.app);
            let gone = || NoWay::new("copy-missing", name, format!("The copy of the earlier version of {name} is no longer complete."));
            for e in m.entries.iter().filter(|e| e.existed && e.kind == "tree") {
                let kept = dir.join("files").join(stored(&e.rel));
                if is_program_tree(e) && kept.is_symlink() {
                    return Err(NoWay::new("snapshot-linked", name, format!("The folder of {name} was a link when its copy was made, so the copy holds no app.")));
                }
                // A restore that stopped has moved some back already.
                if m.state != "rollback-failed" && fs::symlink_metadata(&kept).is_err() {
                    return Err(gone());
                }
            }
            let recorded = m.entries.iter().any(|e| is_record(e) && e.rel.to_ascii_lowercase().ends_with("/caps"));
            let before = if recorded { self.before(dir, m) } else { now.clone() };
            if recorded && before.is_none() && now.is_some() {
                return Err(gone());
            }
            if let (Some(b), Some(n)) = (&before, &now) {
                let mut changes = changes(b, n, m);
                if m.state == "committed" && !n.products.iter().any(|p| is_own(m, p)) {
                    changes.push(Change { name: crate::catalog::find(&m.app).map_or("The app", |a| a.name), label: m.to.as_deref().map(crate::version::label).unwrap_or_default(), what: "{} was removed", updated: false });
                }
                if !changes.is_empty() {
                    let mut apps: Vec<String> = changes.iter().map(|c| c.name.to_string()).collect();
                    apps.dedup();
                    let said: Vec<String> = changes.iter().map(Change::said).collect();
                    let code = if changes.iter().all(|c| c.updated) { "between-copies" } else { "rollback-changed" };
                    return Err(NoWay { code, apps, message: format!(
                        "{} after the update of {name}, and no copy covers that. All Adobe apps in a prefix share one install record, so putting the earlier {name} back would damage it.",
                        crate::busy::name_list(&said)) });
                }
            }
            now = before;
        }
        Ok(steps)
    }

    /// Adobe's record as the step leaves it: in the copy, or in the prefix once it was moved back.
    fn before(&self, dir: &Path, m: &Meta) -> Option<Db> {
        self.before.borrow_mut().entry(m.id.clone()).or_insert_with(|| {
            let caps = m.entries.iter().find(|e| is_record(e) && e.rel.to_ascii_lowercase().ends_with("/caps"))?;
            let db = dir.join("files").join(stored(&caps.rel)).join("hdpim.db");
            if db.is_file() {
                return crate::hdpimdb::read_file(&db).ok();
            }
            if !caps.existed {
                return Some(Db { products: vec![] });
            }
            (m.state == "rollback-failed").then(|| Db::read(&self.prefix).ok().flatten()).flatten()
        }).clone()
    }
}

fn app_name(id: &str) -> &str {
    crate::catalog::find(id).map(|a| a.name).unwrap_or(id)
}

/// Before the first step: every copy still holds what was put into it, and there is room to write.
/// (`plan` only looks whether the folders are there; this counts their files.)
pub fn check_copies(prefix: &Path, steps: &[Step]) -> Result<()> {
    for (dir, m) in steps.iter().filter(|(_, m)| m.state != "rollback-failed") {
        let name = app_name(&m.app);
        for e in m.entries.iter().filter(|e| e.existed && e.kind != "prefs") {
            let (files, bytes) = count(&dir.join("files").join(stored(&e.rel)));
            if (files, bytes) != (e.files, e.bytes) {
                bail!(NoWay::new("copy-damaged", name, format!("The copy of the earlier version of {name} is not as it was made ({}: {files} files, {bytes} bytes; it had {}, {}).", e.rel, e.files, e.bytes)).failure());
            }
        }
    }
    // The folders are renamed; only the registry files are written.
    let hives: u64 = HIVES.iter().map(|h| size_of(&prefix.join(h))).sum();
    let (need, free) = (2 * hives + (64 << 20), free_bytes(prefix).unwrap_or(u64::MAX));
    if free < need {
        bail!(crate::failure::Failure::new("disk-space", crate::failure::EX_DISK, format!(
            "There is not enough free disk space to go back ({} MB needed, {} MB free). Nothing was changed.", need >> 20, free >> 20))
            .with("prefix_changed", false));
    }
    Ok(())
}

/// Whether a record of Adobe's is the install `meta` belongs to (yearly versions sit side by side).
fn is_own(meta: &Meta, p: &Product) -> bool {
    let major = |v: &Option<String>| v.as_deref().map(crate::version::major);
    let at = Some(crate::version::major(p.build().unwrap_or(&p.codex)));
    p.sap == meta.sap && (major(&meta.from) == at || major(&meta.to) == at)
}

/// The app of a finished update is no longer in Adobe's record: it was removed since.
fn app_gone(prefix: &Path, meta: &Meta) -> bool {
    meta.state == "committed" && matches!(Db::read(prefix), Ok(Some(db)) if !db.products.iter().any(|p| is_own(meta, p)))
}

/// Adobe's uninstaller removed `product`: its copies are never put back again. Those of finished updates
/// are deleted: such a copy is as big as the app (13 GB for Premiere Pro), so removing the app would
/// free nothing. One of an update that was cut off stays, marked: it may hold files the prefix lacks.
pub fn retire(prefix: &Path, product: &Product) {
    for (dir, mut m) in list(prefix) {
        if is_own(&m, product) && (m.state == "committed" || m.unfinished()) {
            let finished = m.state == "committed";
            m.state = "app-removed".into();
            if write_meta(&dir, &m).is_ok() && finished {
                let _ = fs::remove_dir_all(&dir);
            }
        }
    }
    if let (Some(app), Some(build)) = (crate::catalog::apps().into_iter().find(|a| a.sap == product.sap), product.build()) {
        let mut st = crate::state::read_state(prefix);
        st.app_removed(app.id, &product.sap, build);
        let _ = crate::state::write_state(prefix, &st);
    }
}

/// A complete copy of the app was put into its folder `app` (from Windows): an update of it that was
/// cut off and could not be undone is over. Its copy would otherwise be put back over the new one as
/// soon as nothing else stands in the way.
pub fn replaced(prefix: &Path, app: &Path) {
    let Ok(rel) = app.strip_prefix(prefix) else { return };
    let rel = rel.to_string_lossy();
    for (dir, mut m) in list(prefix) {
        if m.unfinished() && m.entries.iter().any(|e| is_program_tree(e) && eq_ci(&e.rel, &rel)) {
            m.state = "app-removed".into();
            let _ = write_meta(&dir, &m);
        }
    }
}

/// Adobe's record as it was before the update: in the copy, or already swapped with the prefix's by
/// a restore that was cut off.
fn other_record(prefix: &Path, dir: &Path, meta: &Meta) -> Option<Db> {
    let (i, caps) = meta.entries.iter().enumerate().find(|(_, e)| is_record(e) && e.rel.to_ascii_lowercase().ends_with("/caps"))?;
    let trash = crate::state::dir(prefix).join("trash").join(&meta.id).join(format!("e{i}"));
    for db in [dir.join("files").join(stored(&caps.rel)), trash].iter().map(|d| d.join("hdpim.db")).filter(|d| d.is_file()) {
        return crate::hdpimdb::read_file(&db).ok();
    }
    (!caps.existed).then(|| Db { products: vec![] })
}

/// The Adobe apps installed, removed or updated in the prefix since the copy was made, as
/// "After Effects 26.5 was installed". Putting the copy back would take Adobe's record of them away
/// (or bring back one of an app that is gone). Empty when nothing did, or it cannot be told.
pub fn changed_since(prefix: &Path, dir: &Path, meta: &Meta) -> Vec<String> {
    let (Some(then), Ok(Some(now))) = (other_record(prefix, dir, meta), Db::read(prefix)) else { return vec![] };
    changes(&then, &now, meta).iter().map(Change::said).collect()
}

struct Change {
    name: &'static str,
    label: String,
    what: &'static str,
    /// Updated (not installed or removed).
    updated: bool,
}

impl Change {
    fn said(&self) -> String {
        match self.what {
            "again" => format!("{} was changed again, to {},", self.name, self.label),
            w => format!("{} {}", self.name, w.replace("{}", &self.label)),
        }
    }
}

/// How the Adobe apps in the record `now` differ from the record `then`, made before the update `meta`.
fn changes(then: &Db, now: &Db, meta: &Meta) -> Vec<Change> {
    let apps = crate::catalog::apps();
    let rows = |db: &Db| -> BTreeMap<(&'static str, String), (String, bool)> {
        db.products
            .iter()
            .filter_map(|p| {
                let name = apps.iter().find(|a| a.sap == p.sap)?.name;
                let build = p.build().unwrap_or(&p.codex).to_string();
                Some(((name, p.base().unwrap_or(&p.codex).to_string()), (build, is_own(meta, p))))
            })
            .collect()
    };
    let (then, now) = (rows(then), rows(now));
    let mut out = Vec::new();
    let mut add = |name, build: &str, what, updated| out.push(Change { name, label: crate::version::label(build), what, updated });
    for ((name, base), (build, own)) in &now {
        if *own {
            if meta.state == "committed" && meta.to.as_deref().is_some_and(|t| !crate::version::eq(t, build)) {
                add(*name, build, "again", true);
            }
            continue;
        }
        match then.get(&(*name, base.clone())) {
            None => add(*name, build, "{} was installed", false),
            Some((b, _)) if !crate::version::eq(b, build) => add(*name, build, "was updated to {}", true),
            Some(_) => {}
        }
    }
    for ((name, base), (build, own)) in &then {
        if !own && !now.contains_key(&(*name, base.clone())) {
            add(*name, build, "{} was removed", false);
        }
    }
    out
}

/// What to do with an unfinished copy ([`Meta::unfinished`]) before the prefix is changed again.
#[derive(Debug, PartialEq, Eq)]
pub enum CutOff {
    /// The prefix is as the update left it: put the copy back.
    PutBack,
    /// The app is at the update's version or a later one after all, with this state for the copy.
    Finished(&'static str),
    /// Other Adobe apps changed since (see [`changed_since`]): putting it back would damage them.
    Changed(Vec<String>),
}

pub fn cut_off(prefix: &Path, dir: &Path, meta: &Meta) -> CutOff {
    // A restore that was cut off: did it move anything, and did it get as far as Adobe's record?
    let begun = fs::read_dir(crate::state::dir(prefix).join("trash").join(&meta.id)).is_ok_and(|mut d| d.next().is_some());
    let record_back = meta.entries.iter().any(|e| {
        e.existed && is_record(e) && e.rel.to_ascii_lowercase().ends_with("/caps") && fs::symlink_metadata(dir.join("files").join(stored(&e.rel))).is_err()
    });
    if (record_back || !begun) && has_new_version(prefix, meta) {
        return CutOff::Finished(if record_back { "rolled-back" } else { "committed" });
    }
    match changed_since(prefix, dir, meta) {
        since if since.is_empty() => CutOff::PutBack,
        since => CutOff::Changed(since),
    }
}

/// Adobe's record has the app at `meta.to` or later (it is written last), and its program file agrees.
fn has_new_version(prefix: &Path, meta: &Meta) -> bool {
    let (Some(to), Some(cat), Ok(Some(db))) = (&meta.to, crate::catalog::find(&meta.app), Db::read(prefix)) else { return false };
    db.products.iter().filter(|p| is_own(meta, p)).any(|p| {
        let build = p.build().unwrap_or(&p.codex);
        let exe = p.base().and_then(|b| crate::hdpim::installed_exe_for(prefix, &cat, &p.sap, b));
        crate::version::cmp(build, to).is_ge()
            && exe.is_some_and(|x| crate::pe::file_version_string(&x).is_none_or(|v| crate::version::key(&v).get(..2) == crate::version::key(build).get(..2)))
    })
}

/// Refuse a rollback that would undo more than its own update.
pub fn check_unchanged(prefix: &Path, dir: &Path, meta: &Meta) -> Result<()> {
    let since = changed_since(prefix, dir, meta);
    if since.is_empty() {
        return Ok(());
    }
    let name = crate::catalog::find(&meta.app).map(|a| a.name).unwrap_or(&meta.app);
    bail!(crate::failure::Failure::new(
        "rollback-changed",
        crate::failure::EX_FAIL,
        format!(
            "{} after this update of {name}. All Adobe apps in a prefix share one install record, so putting the earlier \
             {name} back would damage that. Nothing was changed. An app that was installed since can be removed first \
             (`mudhut remove`), then the rollback works.",
            crate::busy::name_list(&since)
        ),
    )
    .with("prefix_changed", false))
}

/// Whether `id` may be rolled back now: no later snapshot of this prefix is still in place.
pub fn check_order(prefix: &Path, meta: &Meta) -> Result<()> {
    for (_, m) in list(prefix) {
        if m.created_secs > meta.created_secs && (m.state == "committed" || m.unfinished()) && !app_gone(prefix, &m) {
            bail!(crate::failure::Failure::new(
                "rollback-order",
                crate::failure::EX_FAIL,
                format!(
                    "{} was updated after this ({} {}). Roll that update back first, then this one.",
                    crate::catalog::find(&m.app).map(|a| a.name).unwrap_or(&m.app),
                    m.from.clone().unwrap_or_default(),
                    m.to.clone().map(|t| format!("-> {t}")).unwrap_or_default()
                ),
            )
            .with("prefix_changed", false));
        }
    }
    Ok(())
}

/// Delete snapshots: of `app`'s older committed ones (after a successful update), or all
/// committed/rolled-back ones beyond the newest `keep` per app and yearly version (`snapshots --prune`). An
/// unfinished one (its update was cut off, or putting it back failed) is never pruned, except by a
/// later update of the same yearly version that finished (`except`). Returns what was removed.
pub fn prune(prefix: &Path, app: Option<&str>, keep: usize, except: Option<&str>) -> Vec<String> {
    let mut removed = Vec::new();
    let all = list(prefix);
    let done = all.iter().map(|(_, m)| m).find(|m| Some(m.id.as_str()) == except && !m.unfinished());
    let major = |m: &Meta| m.to.as_deref().map(crate::version::major);
    // Yearly versions sit side by side, and each has its own way back.
    let installs: BTreeSet<(String, String, Option<u64>)> = all.iter().map(|(_, m)| (m.app.clone(), m.sap.clone(), major(m).map(|v| v as u64))).collect();
    let outdated = |m: &Meta| done.is_some_and(|d| d.sap == m.sap && major(d) == major(m) && d.created_secs > m.created_secs);
    // After an update (`except`) only the copies of that very install are gone through.
    let of_done = |i: &(String, String, Option<u64>)| done.is_none_or(|d| d.sap == i.1 && major(d).map(|v| v as u64) == i.2);
    for i in installs.iter().filter(|i| app.is_none_or(|x| x == i.0) && of_done(i)) {
        let mine: Vec<&(PathBuf, Meta)> = all.iter().filter(|(_, m)| m.app == i.0 && m.sap == i.1 && major(m).map(|v| v as u64) == i.2 && (!m.unfinished() || outdated(m)) && m.state != "creating").collect();
        let n = mine.len();
        for (d, m) in mine.into_iter().take(n.saturating_sub(keep)) {
            if Some(m.id.as_str()) == except {
                continue;
            }
            if fs::remove_dir_all(d).is_ok() {
                removed.push(m.id.clone());
            }
        }
    }
    removed
}

/// Is `dir` (an entry) unchanged since the snapshot? Used by tests.
#[cfg(test)]
fn same_inode(a: &Path, b: &Path) -> bool {
    match (fs::metadata(a), fs::metadata(b)) {
        (Ok(x), Ok(y)) => x.ino() == y.ino() && x.dev() == y.dev(),
        _ => false,
    }
}

/// The records an update of `sap`/`base` should keep: the product and its recorded
/// dependencies (by `product_reference_info` is not read; the caller names the deps).
pub fn records<'a>(db: Option<&'a Db>, sap: &str, base: &str) -> Option<&'a Product> {
    db?.product(sap, base)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_resolve_into_the_prefix_and_take_our_user() {
        let u = "steamuser";
        assert_eq!(resolve("[AdobeCommon]\\Adobe Photoshop 2026\\AddOnModules", None, u).unwrap(), "drive_c/Program Files/Common Files/Adobe/Adobe Photoshop 2026/AddOnModules");
        assert_eq!(resolve("[INSTALLDIR]\\Locales\\en_US", Some("C:\\Program Files\\Adobe\\Adobe Photoshop 2026"), u).unwrap(), "drive_c/Program Files/Adobe/Adobe Photoshop 2026/Locales/en_US");
        assert_eq!(resolve("[InstallDir]\\Support Files", Some("C:\\Program Files\\Adobe\\Adobe Illustrator 2026"), u).unwrap(), "drive_c/Program Files/Adobe/Adobe Illustrator 2026/Support Files");
        assert_eq!(resolve("[UserRoamingAppData]\\Adobe\\Premiere Pro\\26.0", None, u).unwrap(), "drive_c/users/steamuser/AppData/Roaming/Adobe/Premiere Pro/26.0");
        // A Windows path recorded on another machine names that machine's user.
        assert_eq!(resolve("C:\\users\\nuck\\AppData\\Roaming\\Adobe\\x.log", None, u).unwrap(), "drive_c/users/steamuser/AppData/Roaming/Adobe/x.log");
        assert_eq!(resolve("[SharedDocuments]\\Adobe\\Premiere Pro\\26.0\\Tutorial", None, u).unwrap(), "drive_c/users/Public/Documents/Adobe/Premiere Pro/26.0/Tutorial");
        assert!(resolve("[SomethingNew]\\x", None, u).is_none());
        assert!(resolve("D:\\Adobe\\x", None, u).is_none());
    }

    fn fixture() -> PathBuf {
        let p = std::env::temp_dir().join(format!("mudhut-snap-{}-{}", std::process::id(), rand_suffix()));
        let _ = fs::remove_dir_all(&p);
        let app = p.join("drive_c/Program Files/Adobe/Adobe Audition 2026");
        fs::create_dir_all(app.join("Plug-ins")).unwrap();
        fs::write(app.join("Adobe Audition.exe"), b"old exe").unwrap();
        fs::write(app.join("Plug-ins/third-party.aex"), b"user plugin").unwrap();
        fs::create_dir_all(p.join("drive_c/Program Files (x86)/Common Files/Adobe/caps")).unwrap();
        fs::write(p.join("drive_c/Program Files (x86)/Common Files/Adobe/caps/hdpim.db"), b"old db").unwrap();
        fs::create_dir_all(p.join("drive_c/users/me/AppData/Roaming/Adobe/Audition/26.0")).unwrap();
        fs::write(p.join("drive_c/users/me/AppData/Roaming/Adobe/Audition/26.0/prefs.txt"), b"prefs").unwrap();
        fs::write(p.join("system.reg"), b"old system").unwrap();
        fs::write(p.join("user.reg"), b"old user").unwrap();
        p
    }

    fn rand_suffix() -> u128 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    }

    #[test]
    fn snapshot_then_failed_update_then_restore() {
        let p = fixture();
        let app_rel = "drive_c/Program Files/Adobe/Adobe Audition 2026";
        let mut entries = scope(&p, app_rel, None, &[]);
        entries.push(Entry { rel: "drive_c/users/me/AppData/Roaming/Adobe/Audition/26.0".into(), kind: "prefs".into(), existed: false, files: 0, bytes: 0 });
        entries.push(Entry { rel: "drive_c/Program Files/Common Files/Adobe/Startup Scripts CC/au.dat".into(), kind: "file".into(), existed: false, files: 0, bytes: 0 });
        let (dir, mut meta) = create(&p, "audition", "AUDT", Some("26.3.0.79"), Some("26.5.0.82"), entries).unwrap();
        assert_eq!(meta.state, "pre-update");
        assert!(meta.entries.iter().find(|e| e.rel == app_rel).unwrap().existed);
        // The "update" rewrites the exe, adds a file, deletes the prefs, writes a shared file.
        let app = p.join(app_rel);
        fs::write(app.join("Adobe Audition.exe"), b"NEW exe").unwrap();
        fs::write(app.join("new-in-26.5.dll"), b"x").unwrap();
        fs::write(p.join("drive_c/Program Files (x86)/Common Files/Adobe/caps/hdpim.db"), b"new db").unwrap();
        fs::remove_dir_all(p.join("drive_c/users/me/AppData/Roaming/Adobe/Audition/26.0")).unwrap();
        fs::create_dir_all(p.join("drive_c/Program Files/Common Files/Adobe/Startup Scripts CC")).unwrap();
        fs::write(p.join("drive_c/Program Files/Common Files/Adobe/Startup Scripts CC/au.dat"), b"new").unwrap();
        fs::write(p.join("system.reg"), b"new system").unwrap();
        fs::write(p.join("user.reg"), b"new user").unwrap();
        let notes = restore(&p, &dir, &mut meta, When::Now).unwrap();
        assert_eq!(fs::read(app.join("Adobe Audition.exe")).unwrap(), b"old exe");
        assert!(!app.join("new-in-26.5.dll").exists(), "files the update added are gone");
        assert_eq!(fs::read(app.join("Plug-ins/third-party.aex")).unwrap(), b"user plugin");
        assert_eq!(fs::read(p.join("drive_c/Program Files (x86)/Common Files/Adobe/caps/hdpim.db")).unwrap(), b"old db");
        assert_eq!(fs::read(p.join("drive_c/users/me/AppData/Roaming/Adobe/Audition/26.0/prefs.txt")).unwrap(), b"prefs");
        assert!(!p.join("drive_c/Program Files/Common Files/Adobe/Startup Scripts CC/au.dat").exists(), "a shared file the update created is removed");
        assert_eq!(fs::read(p.join("system.reg")).unwrap(), b"old system");
        assert_eq!(fs::read(p.join("user.reg")).unwrap(), b"old user");
        assert!(notes.iter().any(|n| n.contains("preference folder")));
        assert_eq!(meta.state, "rolled-back");
        let _ = fs::remove_dir_all(&p);
    }

    #[test]
    fn manual_rollback_keeps_the_users_registry_and_newer_prefs() {
        let p = fixture();
        let prefs = "drive_c/users/me/AppData/Roaming/Adobe/Audition/26.0";
        let entries = vec![
            Entry { rel: "drive_c/Program Files/Adobe/Adobe Audition 2026".into(), kind: "tree".into(), existed: false, files: 0, bytes: 0 },
            Entry { rel: prefs.into(), kind: "prefs".into(), existed: false, files: 0, bytes: 0 },
        ];
        let (dir, mut meta) = create(&p, "audition", "AUDT", Some("a"), Some("b"), entries).unwrap();
        fs::write(p.join(prefs).join("prefs.txt"), b"changed after the update").unwrap();
        fs::write(p.join("user.reg"), b"user settings since").unwrap();
        restore(&p, &dir, &mut meta, When::Later).unwrap();
        assert_eq!(fs::read(p.join(prefs).join("prefs.txt")).unwrap(), b"changed after the update");
        assert_eq!(fs::read(p.join("user.reg")).unwrap(), b"user settings since");
        let _ = fs::remove_dir_all(&p);
    }

    #[test]
    fn restore_survives_a_path_listed_twice() {
        // A snapshot from before de-duplication: the same file as a "tree" and as a "file".
        let p = fixture();
        let rel = "drive_c/Program Files/Common Files/Adobe/Vulcan/specifiers/ccxprocess_hd.xml";
        fs::create_dir_all(p.join(rel).parent().unwrap()).unwrap();
        fs::write(p.join(rel), b"before").unwrap();
        let entries = vec![
            Entry { rel: rel.into(), kind: "tree".into(), existed: false, files: 0, bytes: 0 },
            Entry { rel: rel.into(), kind: "file".into(), existed: false, files: 0, bytes: 0 },
        ];
        let (dir, mut meta) = create(&p, "premiere", "PPRO", Some("25.3.0.84"), Some("25.6.6.5"), entries).unwrap();
        fs::write(p.join(rel), b"after the update").unwrap();
        let notes = restore(&p, &dir, &mut meta, When::Now).unwrap();
        assert_eq!(fs::read(p.join(rel)).unwrap(), b"before");
        assert!(notes.iter().any(|n| n.contains("already restored")), "{notes:?}");
        assert_eq!(meta.state, "rolled-back");
        let _ = fs::remove_dir_all(&p);
    }

    #[test]
    fn a_restore_that_was_cut_off_can_be_finished() {
        let p = fixture();
        let app = "drive_c/Program Files/Adobe/Adobe Audition 2026";
        let caps = "drive_c/Program Files (x86)/Common Files/Adobe/caps";
        let (dir, mut meta) = create(&p, "audition", "AUDT", Some("26.3.0.79"), Some("26.5.0.82"), scope(&p, app, None, &[])).unwrap();
        fs::write(p.join(app).join("Adobe Audition.exe"), b"NEW exe").unwrap();
        fs::write(p.join(caps).join("hdpim.db"), b"new db").unwrap();
        // The first run put `caps` back and was then killed. Both spellings of what it moved
        // aside: today's (by entry) and the one before (counted from 1).
        let i = meta.entries.iter().position(|e| e.rel == caps).unwrap();
        let trash = crate::state::dir(&p).join("trash").join(&meta.id);
        fs::create_dir_all(&trash).unwrap();
        copy_any(&p.join(caps), &trash.join("1"), false).unwrap();
        fs::rename(p.join(caps), trash.join(format!("e{i}"))).unwrap();
        fs::rename(dir.join("files").join(stored(caps)), p.join(caps)).unwrap();
        // ...and a name the next entries would take is in use as well.
        for n in 0..meta.entries.len() {
            fs::create_dir_all(trash.join(format!("e{n}/x"))).unwrap();
        }
        restore(&p, &dir, &mut meta, When::Now).unwrap();
        assert_eq!(fs::read(p.join(app).join("Adobe Audition.exe")).unwrap(), b"old exe");
        assert_eq!(fs::read(p.join(caps).join("hdpim.db")).unwrap(), b"old db");
        assert_eq!(meta.state, "rolled-back");
        assert!(!trash.exists());
        let _ = fs::remove_dir_all(&p);
    }

    #[test]
    fn a_registry_file_that_cannot_be_written_stays_whole() {
        let p = fixture();
        let app = "drive_c/Program Files/Adobe/Adobe Audition 2026";
        let (dir, mut meta) = create(&p, "audition", "AUDT", Some("a"), Some("b"), scope(&p, app, None, &[])).unwrap();
        for h in ["system.reg", "user.reg"] {
            fs::write(p.join(h), b"the registry now").unwrap();
        }
        for h in ["system.reg", "user.reg"] {
            // Nothing can be written beside it (what a full disk does to the write).
            fs::create_dir_all(p.join(format!("{h}.part"))).unwrap();
            assert!(restore(&p, &dir, &mut meta, When::Now).is_err());
            assert_eq!(fs::read(p.join(h)).unwrap(), b"the registry now", "{h}");
            assert!(!crate::state::dir(&p).join("trash").join(&meta.id).exists(), "the space is freed before {h} is written");
            fs::remove_dir(p.join(format!("{h}.part"))).unwrap();
        }
        restore(&p, &dir, &mut meta, When::Now).unwrap();
        assert_eq!(fs::read(p.join("user.reg")).unwrap(), b"old user");
        let _ = fs::remove_dir_all(&p);
    }

    #[test]
    fn a_restore_that_failed_once_can_be_tried_again() {
        let p = fixture();
        let app = "drive_c/Program Files/Adobe/Adobe Audition 2026";
        let (dir, mut meta) = create(&p, "audition", "AUDT", Some("a"), Some("b"), scope(&p, app, None, &[])).unwrap();
        fs::write(p.join(app).join("Adobe Audition.exe"), b"NEW exe").unwrap();
        fs::create_dir_all(p.join("system.reg.part")).unwrap();
        assert!(restore(&p, &dir, &mut meta, When::Now).is_err());
        assert_eq!(list(&p)[0].1.state, "rollback-failed", "on disk too, whoever asked for it");
        assert!(prune(&p, None, 0, None).is_empty(), "the only way back is not pruned");
        fs::remove_dir(p.join("system.reg.part")).unwrap();
        let (dir, mut meta) = pick(&p, Some("audition"), None).expect("`mudhut rollback` finds it");
        restore(&p, &dir, &mut meta, When::Now).unwrap();
        assert_eq!(fs::read(p.join(app).join("Adobe Audition.exe")).unwrap(), b"old exe");
        assert_eq!(fs::read(p.join("system.reg")).unwrap(), b"old system");
        assert!(pick(&p, Some("audition"), None).is_none(), "used up");
        let _ = fs::remove_dir_all(&p);
    }

    #[test]
    fn a_copy_that_was_not_finished_does_not_stay() {
        let p = fixture();
        let app = "drive_c/Program Files/Adobe/Adobe Audition 2026";
        let e = || scope(&p, app, None, &[]);
        // A file that cannot be copied: the copy fails and leaves nothing.
        let locked = p.join(app).join("unreadable.dat");
        fs::write(&locked, b"x").unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0)).unwrap();
        assert!(create(&p, "audition", "AUDT", Some("a"), Some("b"), e()).is_err());
        assert_eq!(fs::read_dir(root(&p)).unwrap().count(), 0, "a failed copy is deleted");
        fs::remove_file(&locked).unwrap();
        // Killed while copying: its record still says so, or was never written.
        let (dir, mut meta) = create(&p, "audition", "AUDT", Some("a"), Some("b"), e()).unwrap();
        meta.state = "creating".into();
        write_meta(&dir, &meta).unwrap();
        fs::create_dir_all(root(&p).join("no-record/files")).unwrap();
        // These two are kept: a finished copy, and one whose record cannot be read.
        let (good, _) = create(&p, "photoshop", "PHSP", Some("c"), Some("d"), e()).unwrap();
        fs::create_dir_all(root(&p).join("unreadable/files")).unwrap();
        fs::write(root(&p).join("unreadable/snapshot.json"), b"").unwrap();
        let mut gone = clear_incomplete(&p);
        gone.sort();
        assert_eq!(gone, vec![meta.id.clone(), "no-record".to_string()]);
        assert!(good.is_dir() && root(&p).join("unreadable").is_dir() && !dir.exists());
        let _ = fs::remove_dir_all(&p);
    }

    #[test]
    fn the_way_back_is_the_one_of_that_yearly_version_and_only_while_it_works() {
        let p = std::env::temp_dir().join(format!("mudhut-wayback-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        let rel = |y: &str| format!("drive_c/Program Files/Adobe/Adobe Premiere Pro {y}");
        let record = |rows: &[(&str, &str, &str)]| {
            let metas: Vec<[(&str, &str); 2]> = rows.iter().map(|(_, base, b)| [("BaseVersion", *base), ("BuildVersion", *b)]).collect();
            let rows: Vec<_> = rows.iter().zip(&metas).map(|((sap, _, b), m)| (*sap, *b, &m[..], &[][..])).collect();
            let _ = fs::remove_file(p.join(crate::hdpimdb::DB_REL));
            crate::hdpimdb::tests::make_db(&p.join(crate::hdpimdb::DB_REL), &rows);
        };
        for y in ["2026", "2027"] {
            fs::create_dir_all(p.join(rel(y))).unwrap();
            fs::write(p.join(rel(y)).join("Adobe Premiere Pro.exe"), y).unwrap();
        }
        let update = |y: &str, from: &str, to: &str| {
            let (d, mut m) = create(&p, "premiere", "PPRO", Some(from), Some(to), scope(&p, &rel(y), None, &[])).unwrap();
            commit(&p, &d, &mut m).unwrap();
            m.id
        };
        let back = |v: &str| Copies::read(&p).way_back("premiere", "PPRO", v).map(|r| r.map(|s| s.into_iter().map(|(_, m)| m.id).collect::<Vec<_>>()).map_err(|n| (n.code, n.apps)));
        record(&[("PPRO", "26.0", "26.5.1.2"), ("PPRO", "27.0", "27.0.0.40")]);
        let y26 = update("2026", "26.5.1.2", "26.5.2.5");
        record(&[("PPRO", "26.0", "26.5.2.5"), ("PPRO", "27.0", "27.0.0.40")]);
        assert_eq!((back("26.5.2.5"), back("27.0.0.40")), (Some(Ok(vec![y26.clone()])), None), "2027 was not updated");
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let y27 = update("2027", "27.0.0.40", "27.0.1.4");
        record(&[("PPRO", "26.0", "26.5.2.5"), ("PPRO", "27.0", "27.0.1.4")]);
        // 2027 was updated later: for 2026 to go back it goes back first, not the other way round.
        assert_eq!((back("26.5.2.5"), back("27.0.1.4")), (Some(Ok(vec![y27.clone(), y26.clone()])), Some(Ok(vec![y27.clone()]))));
        assert_eq!(back("27.0.2.9"), None, "not the build that update installed");
        // Another app installed since: `mudhut rollback` refuses, so there is no way back.
        record(&[("PPRO", "26.0", "26.5.2.5"), ("PPRO", "27.0", "27.0.1.4"), ("AEFT", "26.0", "26.5.0.89")]);
        assert_eq!(back("27.0.1.4"), Some(Err(("rollback-changed", vec!["After Effects".into()]))));
        // Updated since without a copy.
        record(&[("PPRO", "26.0", "26.5.4.3"), ("PPRO", "27.0", "27.0.1.4")]);
        assert_eq!(back("27.0.1.4"), Some(Err(("between-copies", vec!["Premiere Pro".into()]))));
        // The later one was removed.
        record(&[("PPRO", "26.0", "26.5.2.5")]);
        assert!(matches!(back("26.5.2.5"), Some(Err(("rollback-changed", _)))), "{:?}", back("26.5.2.5"));
        record(&[("PPRO", "26.0", "26.5.2.5"), ("PPRO", "27.0", "27.0.1.4")]);
        assert_eq!(back("27.0.1.4"), Some(Ok(vec![y27.clone()])));
        // A copy with fewer files than were put into it is only found by counting.
        let steps = Copies::read(&p).way_back("premiere", "PPRO", "26.5.2.5").unwrap().unwrap();
        check_copies(&p, &steps).unwrap();
        fs::remove_file(root(&p).join(&y27).join("files").join(stored(rel("2027"))).join("Adobe Premiere Pro.exe")).unwrap();
        let e = check_copies(&p, &steps).unwrap_err();
        assert_eq!(crate::failure::find(&e).unwrap().code, "copy-damaged", "{e:#}");
        // The kept folder is gone.
        fs::remove_dir_all(root(&p).join(&y27).join("files")).unwrap();
        assert_eq!(back("27.0.1.4"), Some(Err(("copy-missing", vec!["Premiere Pro".into()]))));
        assert_eq!(back("26.5.2.5"), Some(Err(("copy-missing", vec!["Premiere Pro".into()]))), "in the middle: nothing is started");
        // The next update of 2026 does not take the copy of 2027 away.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let again = update("2026", "26.5.2.5", "26.5.4.3");
        assert_eq!(prune(&p, Some("premiere"), 1, Some(&again)), [y26]);
        assert!(root(&p).join(&y27).is_dir());
        let _ = fs::remove_dir_all(&p);
    }

    /// Premiere Pro 2026 and 2027, then After Effects were updated; one of them is removed.
    #[test]
    fn removing_an_updated_app_says_what_can_still_go_back() {
        let old = [("PPRO", "26.0", "26.5.1.2"), ("PPRO", "27.0", "27.0.0.40"), ("AEFT", "27.0", "27.0.0.10")];
        let new = [("PPRO", "26.0", "26.5.2.5"), ("PPRO", "27.0", "27.0.1.4"), ("AEFT", "27.0", "27.0.1.2")];
        for gone in [2, 1] {
            let p = std::env::temp_dir().join(format!("mudhut-removed-{gone}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            let write = |rows: &[(&str, &str, &str)]| {
                let _ = fs::remove_file(p.join(crate::hdpimdb::DB_REL));
                record(&p, rows);
            };
            let (mut now, mut dirs) = (old, vec![]);
            write(&now);
            for i in 0..3 {
                let app = if i == 2 { "aftereffects" } else { "premiere" };
                let rel = format!("drive_c/Program Files/Adobe/{app} {i}");
                fs::create_dir_all(p.join(&rel)).unwrap();
                fs::write(p.join(&rel).join("app.exe"), "x").unwrap();
                let id = format!("copy{i}");
                let d = root(&p).join(&id);
                let mut m = create_in(&p, &d, id, 1000 + i as u64, app, old[i].0, Some(old[i].2), Some(new[i].2), scope(&p, &rel, None, &[])).unwrap();
                now[i] = new[i];
                write(&now);
                commit(&p, &d, &mut m).unwrap();
                dirs.push(d);
            }
            let back = |i: usize| {
                let app = if i == 2 { "aftereffects" } else { "premiere" };
                Copies::read(&p).way_back(app, new[i].0, new[i].2).map(|r| r.map(|s| s.into_iter().map(|(_, m)| m.id).collect::<Vec<_>>()).map_err(|n| (n.code, n.apps)))
            };
            assert_eq!(back(0), Some(Ok(vec!["copy2".into(), "copy1".into(), "copy0".into()])));
            let mut st = crate::state::State::default();
            st.history = (0..3).map(|i| crate::state::LastUpdate { app: if i == 2 { "aftereffects" } else { "premiere" }.into(), state: "updated".into(), from: Some(old[i].2.into()), to: Some(new[i].2.into()), ..Default::default() }).collect();
            st.add_went_back("premiere", "PPRO", "27.0.1.4");
            crate::state::write_state(&p, &st).unwrap();

            let db = Db::read(&p).unwrap().unwrap();
            let left: Vec<_> = (0..3).filter(|i| *i != gone).map(|i| new[i]).collect();
            write(&left);
            retire(&p, db.product(new[gone].0, new[gone].1).unwrap());
            assert_eq!((0..3).map(|i| dirs[i].is_dir()).collect::<Vec<_>>(), (0..3).map(|i| i != gone).collect::<Vec<_>>(), "the other yearly version keeps its copy");
            let name = if gone == 2 { "After Effects" } else { "Premiere Pro" };
            for i in (0..3).filter(|i| *i != gone) {
                // Every copy that is left was made while the app was there: it holds the record of it.
                assert_eq!(back(i), Some(Err(("rollback-changed", vec![name.into()]))), "{gone} removed, {i}");
            }
            assert_eq!(back(gone), None);
            let st = crate::state::read_state(&p);
            assert_eq!(st.went_back.is_empty(), gone == 1);
            // Installed again in that very build: nobody updated that one.
            assert!(!st.updated_to(if gone == 2 { "aftereffects" } else { "premiere" }, new[gone].2) && st.updated_to("premiere", new[0].2));
            // Updated after the removal: that app can go back.
            let d = root(&p).join("copy9");
            let mut m = create_in(&p, &d, "copy9".into(), 2000, "premiere", "PPRO", Some(new[0].2), Some("26.5.4.3"), scope(&p, "drive_c/Program Files/Adobe/premiere 0", None, &[])).unwrap();
            let mut rows = left.clone();
            rows[0].2 = "26.5.4.3";
            write(&rows);
            commit(&p, &d, &mut m).unwrap();
            assert_eq!(Copies::read(&p).way_back("premiere", "PPRO", "26.5.4.3").map(|r| r.map(|s| s.len()).map_err(|n| n.code)), Some(Ok(1)));
            let _ = fs::remove_dir_all(&p);
        }
    }

    #[test]
    fn an_app_folder_that_is_a_link_is_refused_not_half_kept() {
        let p = fixture();
        let app = "drive_c/Program Files/Adobe/Adobe Audition 2026";
        let real = p.join("another-drive");
        fs::rename(p.join(app), &real).unwrap();
        std::os::unix::fs::symlink(&real, p.join(app)).unwrap();
        let e = create(&p, "audition", "AUDT", Some("a"), Some("b"), scope(&p, app, None, &[])).unwrap_err();
        assert_eq!(crate::failure::find(&e).unwrap().code, "snapshot-linked", "{e:#}");
        assert!(list(&p).is_empty());
        // A copy an older Mud Hut made of it holds the link: never reported as put back.
        fs::remove_file(p.join(app)).unwrap();
        fs::create_dir_all(p.join(app)).unwrap();
        let (dir, mut meta) = create(&p, "audition", "AUDT", Some("a"), Some("b"), scope(&p, app, None, &[])).unwrap();
        for d in [p.join(app), dir.join("files").join(stored(app))] {
            fs::remove_dir(&d).unwrap();
            std::os::unix::fs::symlink(&real, &d).unwrap();
        }
        fs::write(real.join("Adobe Audition.exe"), b"half updated").unwrap();
        assert!(restore(&p, &dir, &mut meta, When::Now).is_err());
        assert_eq!(meta.state, "pre-update");
        let _ = fs::remove_dir_all(&p);
    }

    #[test]
    fn folders_on_another_drive() {
        let p = fixture();
        let away = PathBuf::from("/dev/shm").join(p.file_name().unwrap());
        if fs::create_dir_all(away.join("Adobe/Adobe Audition 2026")).is_err()
            || fs::metadata(&away).unwrap().dev() == fs::metadata(&p).unwrap().dev()
        {
            return; // this machine has no second drive to test with
        }
        // The user's Documents linked to it: kept and put back by copying.
        fs::create_dir_all(away.join("Docs/Adobe/Audition")).unwrap();
        fs::write(away.join("Docs/Adobe/Audition/p.txt"), b"mine").unwrap();
        fs::write(away.join("Docs/Adobe/shared.txt"), b"before").unwrap();
        std::os::unix::fs::symlink(away.join("Docs"), p.join("drive_c/users/me/Documents")).unwrap();
        let docs = "drive_c/users/me/Documents/Adobe";
        let entry = |rel: String, kind: &str| Entry { rel, kind: kind.into(), existed: false, files: 0, bytes: 0 };
        let entries = vec![entry(format!("{docs}/Audition"), "prefs"), entry(format!("{docs}/shared.txt"), "file")];
        let (dir, mut meta) = create(&p, "audition", "AUDT", Some("a"), Some("b"), entries).unwrap();
        fs::remove_dir_all(away.join("Docs/Adobe/Audition")).unwrap();
        fs::write(away.join("Docs/Adobe/shared.txt"), b"after").unwrap();
        restore(&p, &dir, &mut meta, When::Now).unwrap();
        assert_eq!(fs::read(p.join(docs).join("Audition/p.txt")).unwrap(), b"mine");
        assert_eq!(fs::read(p.join(docs).join("shared.txt")).unwrap(), b"before");
        // The whole Adobe folder linked to it: refused before anything is copied.
        fs::remove_dir_all(p.join("drive_c/Program Files/Adobe")).unwrap();
        std::os::unix::fs::symlink(away.join("Adobe"), p.join("drive_c/Program Files/Adobe")).unwrap();
        let e = check_place(&p, &scope(&p, "drive_c/Program Files/Adobe/Adobe Audition 2026", None, &[])).unwrap_err();
        assert!(format!("{e:#}").contains("on another drive"), "{e:#}");
        let _ = fs::remove_dir_all(&p);
        let _ = fs::remove_dir_all(&away);
    }

    /// An update of the fixture's Audition: a new program file, a changed one of Adobe's, one more.
    fn updated(p: &Path) -> (PathBuf, PathBuf, Meta) {
        let rel = "drive_c/Program Files/Adobe/Adobe Audition 2026";
        let app = p.join(rel);
        fs::write(app.join("Plug-ins/script.jsx"), b"mine, v1").unwrap();
        let (dir, meta) = create(p, "audition", "AUDT", Some("26.3.0.79"), Some("26.5.0.82"), scope(p, rel, None, &[])).unwrap();
        fs::write(app.join("Adobe Audition.exe"), b"NEW exe").unwrap();
        fs::write(app.join("new-in-26.5.dll"), b"x").unwrap();
        (app, dir, meta)
    }

    #[test]
    fn a_later_rollback_keeps_what_the_user_added() {
        let p = fixture();
        let (app, dir, mut meta) = updated(&p);
        commit(&p, &dir, &mut meta).unwrap();
        // Weeks later: a new plug-in (its folder spelled another way), a new preset, a changed script.
        fs::create_dir_all(app.join("plug-ins/Mine")).unwrap();
        fs::write(app.join("plug-ins/Mine/mine.8bf"), b"plug-in").unwrap();
        fs::create_dir_all(app.join("Presets")).unwrap();
        fs::write(app.join("Presets/look.xml"), b"preset").unwrap();
        fs::write(app.join("Plug-ins/script.jsx"), b"mine, version 2").unwrap();
        let notes = restore(&p, &dir, &mut meta, When::Later).unwrap();
        assert_eq!(fs::read(app.join("Adobe Audition.exe")).unwrap(), b"old exe");
        assert!(!app.join("new-in-26.5.dll").exists(), "the newer version's own file is gone");
        assert_eq!(fs::read(app.join("Plug-ins/Mine/mine.8bf")).unwrap(), b"plug-in", "in the folder the app reads");
        assert_eq!(fs::read(app.join("Presets/look.xml")).unwrap(), b"preset");
        assert_eq!(fs::read(app.join("Plug-ins/script.jsx")).unwrap(), b"mine, v1");
        let kept = crate::state::dir(&p).join("kept").join(&meta.id);
        assert_eq!(fs::read(kept.join("C/Program Files/Adobe/Adobe Audition 2026/Plug-ins/script.jsx")).unwrap(), b"mine, version 2");
        assert_eq!(walkdir::WalkDir::new(&kept).into_iter().flatten().filter(|e| e.file_type().is_file()).count(), 1);
        assert!(notes.iter().any(|n| n.contains(&kept.display().to_string())), "{notes:?}");
        let _ = fs::remove_dir_all(&p);
    }

    #[test]
    fn without_a_list_of_the_updates_files_the_new_ones_are_kept_aside() {
        // Copies made before `commit` kept that list, and updates that were cut off.
        for state in ["committed", "pre-update"] {
            let p = fixture();
            let (app, dir, mut meta) = updated(&p);
            meta.state = state.into();
            write_meta(&dir, &meta).unwrap();
            fs::write(crate::state::log_path(&p), b"{}\n").unwrap();
            note_cut_off(&p);
            let mut meta = list(&p)[0].1.clone();
            std::thread::sleep(std::time::Duration::from_millis(1100));
            fs::write(app.join("Plug-ins/mine.8bf"), b"plug-in").unwrap();
            fs::write(app.join("Plug-ins/script.jsx"), b"mine, version 2").unwrap();
            restore(&p, &dir, &mut meta, When::Later).unwrap();
            assert_eq!(fs::read(app.join("Adobe Audition.exe")).unwrap(), b"old exe");
            let kept = crate::state::dir(&p).join("kept").join(&meta.id).join("C/Program Files/Adobe/Adobe Audition 2026");
            assert_eq!(fs::read(kept.join("Plug-ins/mine.8bf")).unwrap(), b"plug-in", "{state}");
            assert_eq!(fs::read(kept.join("Plug-ins/script.jsx")).unwrap(), b"mine, version 2", "{state}");
            assert!(!kept.join("Adobe Audition.exe").exists(), "{state}: the replaced program file is not kept");
            let _ = fs::remove_dir_all(&p);
        }
    }

    /// Adobe's record in `p`, as (SAP code, base, build) rows.
    fn record(p: &Path, rows: &[(&str, &str, &str)]) {
        let metas: Vec<[(&str, &str); 2]> = rows.iter().map(|(_, base, build)| [("BaseVersion", *base), ("BuildVersion", *build)]).collect();
        let rows: Vec<_> = rows.iter().zip(&metas).map(|((sap, _, build), m)| (*sap, *build, &m[..], &[][..])).collect();
        crate::hdpimdb::tests::make_db(&p.join(crate::hdpimdb::DB_REL), &rows);
    }

    #[test]
    fn a_rollback_never_takes_a_later_apps_record_away() {
        let p = fixture();
        let app = "drive_c/Program Files/Adobe/Adobe Audition 2026";
        let old = ("AUDT", "26.0", "26.3.0.79");
        let new = ("AUDT", "26.0", "26.5.0.82");
        let pr = ("PPRO", "26.0", "26.3.0.93");
        record(&p, &[old, pr]);
        let (dir, mut meta) = create(&p, "audition", "AUDT", Some(old.2), Some(new.2), scope(&p, app, None, &[])).unwrap();
        // A dependency of the update's own is no reason to refuse.
        record(&p, &[new, pr, ("ACR", "18.0", "18.5.0.9")]);
        commit(&p, &dir, &mut meta).unwrap();
        check_unchanged(&p, &dir, &meta).unwrap();
        let refused = |rows: &[(&str, &str, &str)], why: &str| {
            record(&p, rows);
            let e = check_unchanged(&p, &dir, &meta).unwrap_err();
            assert_eq!(crate::failure::find(&e).unwrap().code, "rollback-changed");
            assert!(format!("{e:#}").contains(why), "{e:#}");
        };
        refused(&[new, pr, ("AEFT", "26.0", "26.5.0.89")], "After Effects 26.5 was installed after this update of Audition");
        refused(&[new], "Premiere Pro 26.3 was removed");
        refused(&[new, ("PPRO", "26.0", "26.5.2.5")], "Premiere Pro was updated to 26.5.2");
        refused(&[new, pr, ("AUDT", "27.0", "27.0.0.67")], "Audition 27.0 was installed");
        refused(&[("AUDT", "26.0", "26.6.0.3"), pr], "Audition was changed again, to 26.6");
        assert!(pick(&p, Some("audition"), None).is_some());
        // Removed since: its copy is not offered any more, and does not hold up older ones.
        record(&p, &[pr]);
        assert!(pick(&p, None, None).is_none());
        let mut older = meta.clone();
        older.created_secs -= 10;
        check_order(&p, &older).unwrap();
        // Removed by Mud Hut: also not after the app is installed again.
        record(&p, &[new, pr]);
        let db = Db::read(&p).unwrap().unwrap();
        retire(&p, db.product("PPRO", "26.0").unwrap());
        assert!(pick(&p, None, None).is_some(), "another app's copy");
        assert!(dir.is_dir());
        // Of an update that was cut off: marked, not deleted.
        let cut = root(&p).join("cut-off");
        fs::create_dir_all(&cut).unwrap();
        write_meta(&cut, &Meta { id: "cut-off".into(), state: "rollback-failed".into(), ..meta.clone() }).unwrap();
        retire(&p, db.product("AUDT", "26.0").unwrap());
        assert!(pick(&p, None, None).is_none());
        assert!(!dir.exists(), "it would keep the app's size on disk");
        assert!(cut.is_dir());
        let _ = fs::remove_dir_all(&p);
    }

    #[test]
    fn a_later_rollback_keeps_the_registry_of_programs_installed_since() {
        let sec = |k: &str, v: &str| format!("[{k}] 1\n#time=1\n\"V\"=\"{v}\"\n\n");
        let hive = |s: &[(&str, &str)]| format!("WINE REGISTRY Version 2\n\n{}", s.iter().map(|(k, v)| sec(k, v)).collect::<String>());
        let (run, un) = ("Software\\\\Adobe\\\\Audition", "Software\\\\Microsoft\\\\Windows\\\\CurrentVersion\\\\Uninstall\\\\AUDT_26");
        let (old_un, new_un) = (format!("{un}_3"), format!("{un}_5"));
        let before = hive(&[(run, "26.3"), (&old_un, "26.3"), ("Software\\\\Fonts", "a"), ("Software\\\\Tool", "1")]);
        let after = hive(&[(run, "26.5"), (&new_un, "26.5"), ("Software\\\\Fonts", "a"), ("Software\\\\Tool", "1")]);
        // Since: a font, a new program, and Tool was uninstalled.
        let now = hive(&[(run, "26.5"), (&new_un, "26.5"), ("Software\\\\Fonts", "a, b"), ("Software\\\\FL", "x")]).replace("] 1\n#time=1\n", "] 9\n#time=9\n");
        for listed in [true, false] {
            let p = fixture();
            fs::write(p.join("system.reg"), &before).unwrap();
            let (_, dir, mut meta) = updated(&p);
            fs::write(p.join("system.reg"), &after).unwrap();
            if listed {
                commit(&p, &dir, &mut meta).unwrap();
            }
            fs::write(p.join("system.reg"), &now).unwrap();
            restore(&p, &dir, &mut meta, When::Later).unwrap();
            let t = fs::read_to_string(p.join("system.reg")).unwrap();
            assert!(t.contains("\"26.3\"") && !t.contains("\"26.5\""), "the update is undone ({listed}): {t}");
            assert!(t.contains(&old_un) && !t.contains(&new_un), "{t}");
            assert!(t.contains("\"a, b\"") && t.contains("\\FL]"), "what came since stays ({listed}): {t}");
            assert_eq!(t.contains("\\Tool]"), !listed, "{t}");
            assert!(t.starts_with("WINE REGISTRY Version 2\n"));
            let _ = fs::remove_dir_all(&p);
        }
    }

    #[test]
    fn a_damaged_saved_registry_never_replaces_a_whole_one() {
        let p = fixture();
        let (_, dir, mut meta) = updated(&p);
        let now = "WINE REGISTRY Version 2\n\n[Software\\\\FL] 1\n\"V\"=\"x\"\n\n";
        for h in HIVES {
            fs::write(p.join(h), now).unwrap();
            // What a power loss right after the copy was made can leave of it.
            fs::write(dir.join("hives").join(h), b"").unwrap();
        }
        restore(&p, &dir, &mut meta, When::Later).unwrap();
        for h in HIVES {
            assert_eq!(fs::read_to_string(p.join(h)).unwrap(), now, "{h}");
        }
        let _ = fs::remove_dir_all(&p);
    }

    #[test]
    fn hive_restore_keeps_the_current_sign_in() {
        let saved = b"WINE REGISTRY Version 2\n;; All keys relative to \\\\User\\\\S-1\n\n#arch=win64\n\n\
[Software\\\\Adobe\\\\Photoshop] 1\n\"Pref\"=\"old\"\n\n\
[Software\\\\Wine\\\\Credential Manager] 1\n\"EncryptionKey\"=hex:01\n\n";
        let current = b"WINE REGISTRY Version 2\n\n\
[Software\\\\Adobe\\\\Photoshop] 2\n\"Pref\"=\"new\"\n\n\
[Software\\\\Wine\\\\Credential Manager] 2\n\"EncryptionKey\"=hex:01\n\n\
[Software\\\\Wine\\\\Credential Manager\\\\Generic: Adobe User Info(Part1)] 2\n\"Blob\"=hex:aa\n\n";
        let m = super::keep_current_sections(saved, current, super::CREDENTIAL_MANAGER);
        let t = String::from_utf8(m).unwrap();
        // the saved app preference comes back...
        assert!(t.contains("\"Pref\"=\"old\""), "{t}");
        assert!(!t.contains("\"Pref\"=\"new\""), "{t}");
        // ...but the sign-in is the current one, and is there exactly once
        assert!(t.contains("Generic: Adobe User Info(Part1)] 2"), "{t}");
        assert_eq!(t.matches("[Software\\\\Wine\\\\Credential Manager] ").count(), 1, "{t}");
        assert!(t.starts_with("WINE REGISTRY Version 2\n;; All keys"), "{t}");
    }

    #[test]
    fn rollback_is_newest_first_and_prune_keeps_pre_update() {
        let p = fixture();
        let e = || vec![Entry { rel: "drive_c/Program Files/Adobe/Adobe Audition 2026".into(), kind: "tree".into(), existed: false, files: 0, bytes: 0 }];
        let (d1, mut m1) = create(&p, "audition", "AUDT", Some("1"), Some("2"), e()).unwrap();
        m1.state = "committed".into();
        write_meta(&d1, &m1).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let (d2, mut m2) = create(&p, "photoshop", "PHSP", Some("3"), Some("4"), e()).unwrap();
        m2.state = "committed".into();
        write_meta(&d2, &m2).unwrap();
        let err = check_order(&p, &m1).unwrap_err();
        assert!(format!("{err:#}").contains("Photoshop was updated after this"), "{err:#}");
        assert!(check_order(&p, &m2).is_ok());
        let (_d3, _m3) = create(&p, "audition", "AUDT", Some("2"), Some("5"), e()).unwrap(); // pre-update
        let removed = prune(&p, None, 0, None);
        assert_eq!(removed.len(), 2, "both committed pruned: {removed:?}");
        assert_eq!(list(&p).len(), 1, "the pre-update one stays");
        let _ = fs::remove_dir_all(&p);
    }

    #[test]
    fn scope_skips_shared_roots_and_nests() {
        let p = fixture();
        let mut prod = crate::hdpimdb::Product {
            sap: "PHSP".into(), codex: "27.8".into(), family: "64Bit".into(), status: 1,
            meta: Default::default(), packages: Default::default(), package_meta: Default::default(),
        };
        prod.meta.insert("InstallDir".into(), "C:\\Program Files\\Adobe\\Adobe Photoshop 2026".into());
        let mut core = std::collections::BTreeMap::new();
        core.insert("TargetFolderList".into(), "[INSTALLDIR],[INSTALLDIR]\\Locales\\en_US,[AdobeCommon]\\Adobe Photoshop 2026\\AddOnModules".to_string());
        prod.package_meta.insert("Core".into(), core);
        let mut support = std::collections::BTreeMap::new();
        support.insert("TargetFolderList".into(), "[AdobeCommon]".to_string());
        prod.package_meta.insert("Support".into(), support);
        let s = scope(&p, "drive_c/Program Files/Adobe/Adobe Photoshop 2026", Some(&prod), &[]);
        let trees: Vec<&str> = s.iter().filter(|e| e.kind == "tree").map(|e| e.rel.as_str()).collect();
        assert!(trees.contains(&"drive_c/Program Files/Common Files/Adobe/Adobe Photoshop 2026/AddOnModules"));
        assert!(!trees.contains(&"drive_c/Program Files/Common Files/Adobe"), "a shared root is never a tree: {trees:?}");
        assert!(!trees.iter().any(|t| t.ends_with("Locales/en_US")), "nested in the app folder: {trees:?}");
        let _ = fs::remove_dir_all(&p);
        let _ = same_inode(&p, &p);
    }
}
