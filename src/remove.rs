// SPDX-License-Identifier: Apache-2.0
//! `mudhut remove <app> --prefix P`: remove one Adobe app from a prefix with Adobe's own uninstaller,
//! as Creative Cloud's "Remove" does (Neutron Discussion #70, 2026-12-10: "Seems neither Neutron CLI
//! nor Collider offer a way to uninstall installed programs, whether Creative Apps or extra Apps.").
//!
//! Adobe's engine (HDPIM, `hdpimUnInstallProduct`) removes what Adobe's record (`hdpim.db`) says it
//! installed, with `DeleteUserPreferences=false`: the user's settings, presets and plug-ins stay, the
//! Creative Cloud default. The same function `install --remove-previous` uses (download.rs
//! `uninstall_product`). Then `neutron prefix provision`, as after an install or update: it is the
//! only writer of the apps' menu entries and now removes the entry of an app that is gone.
//!
//! Mud Hut deletes no folder itself. A copy without Adobe's record (copied from Windows, inventory
//! `adopt-needed`) cannot be removed by Adobe's uninstaller and is refused with its folder named.

use std::path::Path;

use anyhow::Result;
use serde_json::{json, Value};

use crate::failure::{Failure, EX_FAIL};
use crate::output::Emitter;

/// The year in an Adobe app folder ("Adobe Media Encoder 2026" -> 2026).
fn year_in(path: &str) -> Option<String> {
    path.split(|c: char| !c.is_ascii_digit())
        .find(|t| t.len() == 4 && (t.starts_with("19") || t.starts_with("20")))
        .map(str::to_string)
}

/// One installed version of the app as Adobe's record has it.
#[derive(Clone, Debug)]
pub(crate) struct Target {
    pub(crate) product: crate::hdpimdb::Product,
    pub(crate) build: String,
    pub(crate) year: Option<String>,
    /// The app folder (Windows path) from the record's AppLaunch.
    pub(crate) dir: Option<String>,
}

impl Target {
    pub(crate) fn from(p: &crate::hdpimdb::Product) -> Target {
        let launch = p.app_launch();
        let dir = launch.as_deref().and_then(|l| l.rsplit_once('\\').map(|(d, _)| d.to_string()));
        Target {
            product: p.clone(),
            build: p.build().unwrap_or(&p.codex).to_string(),
            year: launch.as_deref().and_then(year_in),
            dir,
        }
    }

    /// `--version` names it: its year ("2026"), major ("26"), build ("26.5.2.2") or codex ("26.5").
    pub(crate) fn matches(&self, v: &str) -> bool {
        let v = v.trim();
        self.year.as_deref() == Some(v)
            || crate::version::eq(&self.build, v)
            || crate::version::eq(&self.product.codex, v)
            || v.parse::<u64>().is_ok_and(|m| m < 1000 && crate::version::major(&self.build) == m)
    }

    pub(crate) fn label(&self) -> String {
        match &self.year {
            Some(y) => format!("{y} ({})", self.build),
            None => self.build.clone(),
        }
    }
}

/// Pick what to remove. Err when nothing matches, a copy without Adobe's record is named, or
/// several versions are installed and none was named (ambiguous: nothing is removed).
fn choose(
    cat: &crate::catalog::App,
    name: &str,
    records: &[Target],
    copies: &[crate::inventory::InstalledApp],
    version: Option<&str>,
) -> Result<Target> {
    let copied = |c: &crate::inventory::InstalledApp| {
        Failure::new(
            "not-removable",
            EX_FAIL,
            format!(
                "{name} {} was copied without Adobe's records, so Adobe's uninstaller cannot remove it. \
                 Mud Hut does not delete folders it cannot account for; nothing was changed. Its folder: {}",
                c.version.clone().unwrap_or_default(),
                c.install_dir.display()
            ),
        )
        .with("prefix_changed", false)
        .with("dir", c.install_dir.display().to_string())
        .into()
    };
    let picked: Vec<&Target> = match version {
        Some(v) => records.iter().filter(|t| t.matches(v)).collect(),
        None => records.iter().collect(),
    };
    // One version with Adobe's record beside a copied one: "remove Premiere Pro" could mean either; say which.
    if version.is_none() && picked.len() == 1 && !copies.is_empty() {
        let copied_list: Vec<String> = copies.iter().map(|c| format!("{} (copied without Adobe's records; it cannot be removed this way)",
            c.year.map(|y| y.to_string()).or_else(|| c.version.clone()).unwrap_or_default())).collect();
        return Err(Failure::new(
            "ambiguous",
            EX_FAIL,
            format!("{name} is installed more than once here: {}, and {}. Say which with --version (e.g. --version {}). Nothing was changed.",
                    picked[0].label(), copied_list.join(", "), picked[0].year.clone().unwrap_or_else(|| picked[0].build.clone())),
        )
        .with("prefix_changed", false)
        .into());
    }
    match picked.len() {
        1 => Ok(picked[0].clone()),
        0 => {
            let copy = copies.iter().find(|c| match version {
                Some(v) => c.year.map(|y| y.to_string()).as_deref() == Some(v.trim())
                    || c.version.as_deref().is_some_and(|b| crate::version::eq(b, v) || b.split('.').next() == Some(v.trim())),
                None => true,
            });
            if let Some(c) = copy {
                return Err(copied(c));
            }
            Err(Failure::new(
                "not-installed",
                EX_FAIL,
                match version {
                    Some(v) => format!(
                        "{name} {v} is not installed in this prefix{}. Nothing was changed.",
                        if records.is_empty() { String::new() } else {
                            format!(" (installed: {})", records.iter().map(Target::label).collect::<Vec<_>>().join(", "))
                        }
                    ),
                    None => format!("{name} is not installed in this prefix. Nothing was changed."),
                },
            )
            .with("prefix_changed", false)
            .with("app", cat.id)
            .into())
        }
        _ => Err(Failure::new(
            "ambiguous",
            EX_FAIL,
            format!(
                "{name} is installed more than once here: {}. Say which with --version (e.g. --version {}). Nothing was changed.",
                picked.iter().map(|t| t.label()).collect::<Vec<_>>().join(", "),
                picked[0].year.clone().unwrap_or_else(|| picked[0].build.clone())
            ),
        )
        .with("prefix_changed", false)
        .with("versions", json!(picked.iter().map(|t| t.build.clone()).collect::<Vec<_>>()))
        .into()),
    }
}

pub fn cmd_remove(em: &Emitter, app: &str, prefix: &Path, version: Option<&str>, dry_run: bool) -> Result<()> {
    if !prefix.join("drive_c").is_dir() {
        return Err(Failure::new("bad-prefix", crate::failure::EX_BADPREFIX,
                                format!("{} is not a prefix (no drive_c)", prefix.display())).into());
    }
    let cat = crate::catalog::find(app).ok_or_else(|| {
        Failure::new("unknown-app", EX_FAIL, format!("unknown app {app:?} (`mudhut apps` lists them)"))
    })?;
    let name = cat.name.trim_end_matches(" (experimental)").to_string();
    let find = || -> Result<(Target, Value)> {
        let db = crate::hdpimdb::Db::read(prefix)?.unwrap_or(crate::hdpimdb::Db { products: vec![] });
        let records: Vec<Target> = db.products_for(cat.sap).into_iter().map(Target::from).collect();
        let copies: Vec<crate::inventory::InstalledApp> = crate::inventory::inventory(&prefix.display().to_string())
            .map(|inv| inv.apps.into_iter().filter(|a| a.id == cat.id && a.managed_by == crate::inventory::Managed::AdoptNeeded).collect())
            .unwrap_or_default();
        let t = choose(&cat, &name, &records, &copies, version)?;
        let what = json!({"version": t.build, "codex": t.product.codex, "year": t.year, "dir": t.dir});
        Ok((t, what))
    };
    let (mut target, mut what) = find()?;
    if dry_run {
        em.result(&json!({"ok": true, "dry_run": true, "app": cat.id, "prefix": prefix, "would_remove": what,
                          "settings_kept": true}));
        if !em.is_json() {
            outln!("would remove {name} {} from {} with Adobe's uninstaller (settings kept)", target.label(), prefix.display());
        }
        return Ok(());
    }

    // Held as install and update hold it: `neutron launch` refuses meanwhile, and no other Mud Hut
    // job runs in the prefix. Then every Adobe app closed and the session ended (update's rule).
    let mut lock = crate::state::lock(prefix, "remove")?;
    crate::update::quiesce(em, prefix)?;
    if crate::update::finish_cut_off(em, prefix, &mut lock)? {
        (target, what) = find()?;
    }
    let cfg = crate::hdpim::discover(&crate::download::repo_tools_dir()?, crate::download::accc_packages_dir(em)?, Some(prefix))?;
    em.progress("remove", 20, &format!("removing {name} {} with Adobe's uninstaller (your settings stay)", target.label()));
    crate::download::uninstall_product(em, &cfg, prefix, &cat, &name, &target.product)?;

    // What Adobe's uninstaller left in the app folder (files the user made there) stays; say so.
    let left = target
        .dir
        .as_deref()
        .and_then(|d| crate::hdpimdb::win_to_prefix(prefix, d))
        .map(app_root)
        .filter(|p| p.exists() && !drop_our_leftovers(p))
        .map(|p| p.display().to_string());
    em.progress("provision", 80, "neutron prefix provision");
    let provisioned = crate::install::provision_quiet(prefix, crate::update::stamped_wine(prefix).as_deref()).is_ok();
    let mut removed: Value = what;
    removed["removed"] = json!(true);
    if let Some(l) = &left {
        removed["left_in_place"] = json!(l);
    }
    em.result(&json!({"ok": true, "app": cat.id, "prefix": prefix, "removed": [removed], "settings_kept": true,
                      "provisioned": provisioned}));
    if !em.is_json() {
        outln!("removed {name} {} from {} (your settings stay){}", target.label(), prefix.display(),
               if provisioned { "" } else { "; `neutron prefix provision` failed, so its menu entry may remain" });
        if let Some(l) = left {
            outln!("Adobe's uninstaller left files in {l}; Mud Hut does not delete them");
        }
    }
    Ok(())
}

/// The app's own folder in `Program Files/Adobe`: Adobe's record names the folder of the program file,
/// which for After Effects and Illustrator is further down.
fn app_root(dir: std::path::PathBuf) -> std::path::PathBuf {
    let named = |p: Option<&Path>, n: &str| p.and_then(Path::file_name).is_some_and(|f| f.to_string_lossy().eq_ignore_ascii_case(n));
    let root = dir.ancestors().find(|a| named(a.parent(), "Adobe") && named(a.parent().and_then(Path::parent), "Program Files"));
    root.map(Path::to_path_buf).unwrap_or(dir)
}

/// Deletes the app folder when all that is left in it is empty folders and what Neutron put or wrote
/// there (Premiere Pro's `dxvk.conf`, vkd3d-proton's shader cache). True when it is gone.
fn drop_our_leftovers(dir: &Path) -> bool {
    let ours = |n: &str| n == "dxvk.conf" || n.starts_with("vkd3d-proton.cache");
    let only_ours = walkdir::WalkDir::new(dir).follow_links(false).into_iter().all(|e| {
        e.is_ok_and(|e| e.file_type().is_dir() || (e.file_type().is_file() && ours(&e.file_name().to_string_lossy())))
    });
    !dir.is_symlink() && only_ours && std::fs::remove_dir_all(dir).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_with_only_our_files_goes_and_one_with_the_users_stays() {
        let top = std::env::temp_dir().join(format!("mudhut-left-{}", std::process::id()));
        let dir = top.join("Program Files/Adobe/Adobe After Effects 2027");
        std::fs::create_dir_all(dir.join("Support Files/Plug-ins")).unwrap();
        // The folder Adobe's record names may be gone already.
        assert_eq!(app_root(dir.join("Support Files")), dir);
        assert_eq!(app_root(dir.clone()), dir);
        assert_eq!(app_root(top.join("Apps/Premiere")), top.join("Apps/Premiere"), "installed somewhere else");
        std::fs::write(dir.join("dxvk.conf"), "").unwrap();
        std::fs::write(dir.join("Support Files/vkd3d-proton.cache.write"), "").unwrap();
        let mine = dir.join("Support Files/Plug-ins/mine.aex");
        std::fs::write(&mine, "x").unwrap();
        assert!(!drop_our_leftovers(&dir));
        assert!(dir.join("dxvk.conf").is_file() && mine.is_file(), "nothing goes when the folder stays");
        std::fs::remove_file(&mine).unwrap();
        assert!(drop_our_leftovers(&dir));
        assert!(!dir.exists() && top.join("Program Files/Adobe").is_dir());
        let _ = std::fs::remove_dir_all(&top);
    }

    use std::collections::BTreeMap;

    fn product(codex: &str, build: &str, year: &str) -> crate::hdpimdb::Product {
        let mut meta = BTreeMap::new();
        meta.insert("BaseVersion".to_string(), format!("{}.0", codex.split('.').next().unwrap()));
        meta.insert("BuildVersion".to_string(), build.to_string());
        meta.insert("InstallDir".to_string(), "C:\\Program Files\\Adobe".to_string());
        meta.insert("AppLaunch".to_string(), format!("[INSTALLDIR]\\Adobe Media Encoder {year}\\Adobe Media Encoder.exe"));
        crate::hdpimdb::Product { sap: "AME".into(), codex: codex.into(), family: String::new(), status: 0, meta,
                                  packages: BTreeMap::new(), package_meta: BTreeMap::new() }
    }

    fn ame() -> crate::catalog::App {
        crate::catalog::find("mediaencoder").expect("mediaencoder in the catalog")
    }

    fn err_code(e: anyhow::Error) -> &'static str {
        e.downcast_ref::<Failure>().map(|f| f.code).unwrap_or("?")
    }

    #[test]
    fn one_version_installed_is_chosen_without_a_version() {
        let recs = vec![Target::from(&product("26.5", "26.5.2.2", "2026"))];
        let t = choose(&ame(), "Media Encoder", &recs, &[], None).unwrap();
        assert_eq!((t.build.as_str(), t.year.as_deref()), ("26.5.2.2", Some("2026")));
        assert_eq!(t.dir.as_deref(), Some("C:\\Program Files\\Adobe\\Adobe Media Encoder 2026"));
    }

    #[test]
    fn two_versions_need_a_version_and_any_spelling_picks_one() {
        let recs = vec![Target::from(&product("26.5", "26.5.2.2", "2026")), Target::from(&product("27.1", "27.1.0.40", "2027"))];
        assert_eq!(err_code(choose(&ame(), "Media Encoder", &recs, &[], None).unwrap_err()), "ambiguous");
        for v in ["2027", "27", "27.1.0.40", "27.1"] {
            assert_eq!(choose(&ame(), "Media Encoder", &recs, &[], Some(v)).unwrap().build, "27.1.0.40", "{v}");
        }
        assert_eq!(err_code(choose(&ame(), "Media Encoder", &recs, &[], Some("2025")).unwrap_err()), "not-installed");
    }

    #[test]
    fn nothing_installed_is_not_installed() {
        assert_eq!(err_code(choose(&ame(), "Media Encoder", &[], &[], None).unwrap_err()), "not-installed");
    }

    #[test]
    fn year_from_a_folder() {
        assert_eq!(year_in("C:\\Program Files\\Adobe\\Adobe Audition 2026\\Adobe Audition.exe").as_deref(), Some("2026"));
        assert_eq!(year_in("C:\\Program Files\\Adobe\\Adobe Lightroom Classic\\Lightroom.exe"), None);
    }
}
