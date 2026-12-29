// SPDX-License-Identifier: Apache-2.0
//! `mudhut remove cinema-4d --prefix P`: take Cinema 4D out of a prefix whose After Effects brought
//! it in (Neutron Discussion #68, 2026-12-14: "Surely I can uninstall it, I have after effects on my
//! windows machine which has no Cinema 4D and it has posed no issues for me. [...] it would be nice
//! to be able to remove it.").
//!
//! Cinema 4D comes in through After Effects' optional module `AEFT-maxon` ("Cinema 4D by Maxon",
//! `RequiresUserConsent` in Adobe's manifest; Mud Hut up to 0.3.14 installed it with every After
//! Effects). The module puts Maxon's installer into Adobe's folder as a custom hook
//! (`Common Files\Adobe\Keyfiles\AfterEffects\<major>\CustomHook\win\Cinema 4D Installer.exe`,
//! about 500 MB), which installs `C:\Program Files\Maxon Cinema 4D <year>` (about 1.3 GB) with its
//! own Uninstall key and Start-menu shortcuts. Two owners, so two steps, each with its owner's tool:
//!
//! 1. Maxon Cinema 4D: Maxon's own uninstaller, `uninstall.exe --mode unattended` (BitRock
//!    InstallBuilder; Maxon documents the flag). It needs a display even unattended: with none it
//!    exits 1 after deleting `uninstall.exe`/`uninstall.dat` and nothing else (lab 2026-12-14), so
//!    Mud Hut refuses to start it without one. With a display it removes the folder, its Uninstall
//!    and `Software\Maxon` keys, the Start-menu shortcuts and its thumbnail shell extension (lab:
//!    6 seconds, exit 0). Only when the uninstaller is gone (that failed run) does Mud Hut remove
//!    exactly what it would have (see [`fallback`]).
//! 2. Adobe's module: HDPIM's own module uninstall (`hdpimUnInstallProduct` with
//!    `<Modules><Module><Id>AEFT-maxon</Id>`), which runs the module's uninstall .pimx (the hook
//!    files) and drops the module from Adobe's record. An update keeps exactly the recorded modules,
//!    so it does not bring Cinema 4D back.
//!
//! Then `neutron prefix provision`, as after every Mud Hut change (menu entries). After Effects
//! keeps its Cineware plug-in, which then reports that Cinema 4D is not installed, as on Windows.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::{json, Value};

use crate::failure::{Failure, EX_FAIL};
use crate::output::Emitter;

/// The names `mudhut remove` takes for Cinema 4D.
pub fn is_cinema_4d(app: &str) -> bool {
    matches!(app.to_ascii_lowercase().as_str(), "cinema-4d" | "cinema4d" | "c4d")
}

/// One Maxon Cinema 4D install, from its Uninstall key in `system.reg`.
#[derive(Clone, Debug, PartialEq)]
struct C4d {
    /// The Uninstall subkey name ("Maxon Cinema 4D f4a96052..."); Maxon uses the same name under
    /// `HKLM\Software\Maxon`.
    key: String,
    display_name: String,
    version: String,
    /// `InstallLocation`, a Windows path.
    location: String,
}

/// A registry string as `system.reg` stores it (`\\` and `\"` escaped).
fn reg_unescape(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    let mut it = v.chars();
    while let Some(c) = it.next() {
        if c == '\\' {
            if let Some(n) = it.next() {
                out.push(n);
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Maxon Cinema 4D installs: Uninstall keys with Publisher "Maxon" and a DisplayName that starts
/// with "Maxon Cinema 4D". Any other Maxon product (Maxon App, Red Giant) is not touched.
fn installs_in(system_reg: &str) -> Vec<C4d> {
    const UNINSTALL: &str = "[software\\\\microsoft\\\\windows\\\\currentversion\\\\uninstall\\\\";
    let mut out = Vec::new();
    let mut cur: Option<(String, Vec<(String, String)>)> = None;
    let finish = |cur: &mut Option<(String, Vec<(String, String)>)>, out: &mut Vec<C4d>| {
        if let Some((key, vals)) = cur.take() {
            let get = |k: &str| vals.iter().find(|(n, _)| n.eq_ignore_ascii_case(k)).map(|(_, v)| v.clone()).unwrap_or_default();
            let (name, publisher, location) = (get("DisplayName"), get("Publisher"), get("InstallLocation"));
            if publisher.eq_ignore_ascii_case("Maxon") && name.starts_with("Maxon Cinema 4D") && !location.is_empty() {
                out.push(C4d { key, display_name: name, version: get("DisplayVersion"), location });
            }
        }
    };
    for line in system_reg.lines() {
        if line.starts_with('[') {
            finish(&mut cur, &mut out);
            if line.to_ascii_lowercase().starts_with(UNINSTALL) {
                let key = line[UNINSTALL.len()..].rsplit_once(']').map(|(k, _)| k).unwrap_or("");
                if !key.contains("\\\\") {
                    cur = Some((reg_unescape(key), vec![]));
                }
            }
        } else if let Some((_, vals)) = cur.as_mut() {
            if let Some(rest) = line.strip_prefix('"') {
                if let Some((name, value)) = rest.split_once("\"=\"") {
                    vals.push((name.to_string(), reg_unescape(value.trim_end_matches('"'))));
                }
            }
        }
    }
    finish(&mut cur, &mut out);
    out
}

/// The folder may be removed by the fallback only if it is a "Maxon Cinema 4D..." folder directly
/// under a Program Files folder: an odd InstallLocation never leads to a wider delete.
fn safe_location(location: &str) -> bool {
    let l = location.trim_end_matches(['\\', '/']).replace('/', "\\");
    let mut parts = l.split('\\');
    let (drive, pf, leaf, more) = (parts.next(), parts.next(), parts.next(), parts.next());
    drive.is_some_and(|d| d.len() == 2 && d.ends_with(':'))
        && pf.is_some_and(|p| p.eq_ignore_ascii_case("Program Files") || p.eq_ignore_ascii_case("Program Files (x86)"))
        && leaf.is_some_and(|f| f.starts_with("Maxon Cinema 4D"))
        && more.is_none()
}

fn dir_bytes(p: &Path) -> u64 {
    fn walk(d: &Path, n: &mut u64) {
        let Ok(rd) = std::fs::read_dir(d) else { return };
        for e in rd.flatten() {
            match e.file_type() {
                Ok(t) if t.is_dir() => walk(&e.path(), n),
                Ok(t) if t.is_file() => *n += e.metadata().map(|m| m.len()).unwrap_or(0),
                _ => {}
            }
        }
    }
    let mut n = 0;
    walk(p, &mut n);
    n
}

fn gb(b: u64) -> String {
    format!("{:.1} GB", b as f64 / 1e9)
}

/// An After Effects record with the Cinema 4D module, and the hook folder Adobe's module put there.
#[derive(Clone, Debug)]
struct Module {
    product: crate::hdpimdb::Product,
    /// `[AdobeCommon]\Keyfiles\AfterEffects\26\CustomHook\win` resolved to the prefix.
    hook: Option<PathBuf>,
}

fn modules_in(prefix: &Path, db: &crate::hdpimdb::Db) -> Vec<Module> {
    db.products
        .iter()
        .filter(|p| p.sap == "AEFT" && p.modules().iter().any(|m| m == crate::feed::CINEMA_4D_MODULE))
        .map(|p| {
            let hook = p
                .package_meta
                .values()
                .find(|m| m.get("Module").map(String::as_str) == Some(crate::feed::CINEMA_4D_MODULE))
                .and_then(|m| m.get("TargetFolderList"))
                .map(|t| crate::hdpimdb::replace_ci(t, "[AdobeCommon]", r"C:\Program Files\Common Files\Adobe"))
                .and_then(|w| crate::hdpimdb::win_to_prefix(prefix, &w));
            Module { product: p.clone(), hook }
        })
        .collect()
}

/// Start-menu shortcuts under `Programs\Maxon` that point into `dir` (the .lnk holds the target as
/// ANSI or UTF-16 text). Used by the fallback only.
fn shortcuts_into(prefix: &Path, dir_win: &str) -> Vec<PathBuf> {
    let root = prefix.join("drive_c/ProgramData/Microsoft/Windows/Start Menu/Programs/Maxon");
    let want = dir_win.trim_end_matches('\\').to_ascii_lowercase();
    let want16: Vec<u8> = want.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
    let mut out = Vec::new();
    let mut stack = vec![root];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x.eq_ignore_ascii_case("lnk")) {
                let bytes = std::fs::read(&p).unwrap_or_default().to_ascii_lowercase();
                let has = |n: &[u8]| !n.is_empty() && bytes.windows(n.len()).any(|w| w == n);
                if has(want.as_bytes()) || has(&want16) {
                    out.push(p);
                }
            }
        }
    }
    out.sort();
    out
}

/// Remove empty folders from `dir` up to (and including) `Programs\Maxon`.
fn prune_empty(prefix: &Path, dir: &Path) {
    let stop = prefix.join("drive_c/ProgramData/Microsoft/Windows/Start Menu/Programs");
    let mut d = dir.to_path_buf();
    while d.starts_with(&stop) && d != stop {
        if std::fs::remove_dir(&d).is_err() {
            break;
        }
        match d.parent() {
            Some(p) => d = p.to_path_buf(),
            None => break,
        }
    }
}

fn reg_text(prefix: &Path) -> String {
    std::fs::read(prefix.join("system.reg")).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default()
}

fn run_bounded(mut cmd: std::process::Command, limit: Duration) -> Result<Option<std::process::ExitStatus>> {
    let mut child = cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .context("starting wine")?;
    let until = Instant::now() + limit;
    loop {
        if let Some(s) = child.try_wait()? {
            return Ok(Some(s));
        }
        if Instant::now() >= until {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// The uninstaller is missing but the folder is still there (the state a display-less run of
/// Maxon's uninstaller leaves). Remove what Maxon's uninstaller removes, nothing more: the
/// thumbnail shell extension's registration (`regsvr32 /u`, while its DLL is still there), the
/// install folder, the Uninstall key and `HKLM\Software\Maxon\<same key>`, and the Start-menu
/// shortcuts that point into the folder. Returns what was removed.
fn fallback(em: &Emitter, cfg: &crate::hdpim::Config, prefix: &Path, c: &C4d, dir: &Path) -> Result<Vec<String>> {
    if !safe_location(&c.location) {
        return Err(Failure::new(
            "not-removable",
            EX_FAIL,
            format!("{} has no uninstaller and an unexpected folder ({}); Mud Hut does not delete it. Nothing else was changed.",
                    c.display_name, c.location),
        )
        .with("prefix_changed", false)
        .into());
    }
    em.note(&format!("{}'s uninstaller is missing; removing its folder, registry keys and shortcuts", c.display_name));
    let mut done = Vec::new();
    let thumb = format!(r"{}\resource\libs\win64\win_thumbnail.dll", c.location.trim_end_matches('\\'));
    if dir.join("resource/libs/win64/win_thumbnail.dll").is_file() {
        let _ = run_bounded(crate::hdpim::wine(cfg, prefix, &["regsvr32", "/u", "/s", &thumb]), Duration::from_secs(60));
        done.push(format!("unregistered {thumb}"));
    }
    std::fs::remove_dir_all(dir).with_context(|| format!("removing {}", dir.display()))?;
    done.push(c.location.clone());
    for key in [
        format!(r"HKLM\Software\Microsoft\Windows\CurrentVersion\Uninstall\{}", c.key),
        format!(r"HKLM\Software\Maxon\{}", c.key),
    ] {
        let st = run_bounded(crate::hdpim::wine(cfg, prefix, &["reg", "delete", &key, "/f"]), Duration::from_secs(60))?;
        if st.is_some_and(|s| s.success()) {
            done.push(key);
        }
    }
    for lnk in shortcuts_into(prefix, &c.location) {
        if std::fs::remove_file(&lnk).is_ok() {
            done.push(lnk.display().to_string());
            if let Some(d) = lnk.parent() {
                prune_empty(prefix, d);
            }
        }
    }
    Ok(done)
}

/// What is there to remove: Maxon's installs, and After Effects' record of the add-on.
fn find(prefix: &Path) -> Result<(Vec<(C4d, PathBuf)>, Vec<Module>)> {
    let installs = installs_in(&reg_text(prefix))
        .into_iter()
        .filter_map(|c| crate::hdpimdb::win_to_prefix(prefix, &c.location).map(|d| (c, d)))
        .collect();
    let db = crate::hdpimdb::Db::read(prefix)?.unwrap_or(crate::hdpimdb::Db { products: vec![] });
    Ok((installs, modules_in(prefix, &db)))
}

pub fn cmd_remove(em: &Emitter, prefix: &Path, dry_run: bool) -> Result<()> {
    if !prefix.join("drive_c").is_dir() {
        return Err(Failure::new("bad-prefix", crate::failure::EX_BADPREFIX,
                                format!("{} is not a prefix (no drive_c)", prefix.display())).into());
    }
    let (mut installs, mut modules) = find(prefix)?;
    if installs.is_empty() && modules.is_empty() {
        return Err(Failure::new("not-installed", EX_FAIL, "Cinema 4D is not installed in this prefix. Nothing was changed.")
            .with("prefix_changed", false)
            .with("app", "cinema-4d")
            .into());
    }

    let plan_installs: Vec<Value> = installs
        .iter()
        .map(|(c, d)| json!({"name": c.display_name, "version": c.version, "dir": c.location, "bytes": dir_bytes(d),
                             "uninstaller": d.join("uninstall.exe").is_file()}))
        .collect();
    let plan_modules: Vec<Value> = modules
        .iter()
        .map(|m| json!({"app": "aftereffects", "version": m.product.build().unwrap_or(&m.product.codex), "module": crate::feed::CINEMA_4D_MODULE,
                        "hook_dir": m.hook.as_ref().map(|h| h.display().to_string()),
                        "hook_bytes": m.hook.as_deref().map(dir_bytes).unwrap_or(0)}))
        .collect();
    let total: u64 = plan_installs.iter().chain(&plan_modules).map(|v| v["bytes"].as_u64().or(v["hook_bytes"].as_u64()).unwrap_or(0)).sum();
    if dry_run {
        em.result(&json!({"ok": true, "dry_run": true, "app": "cinema-4d", "prefix": prefix,
                          "would_remove": {"cinema_4d": plan_installs, "after_effects_module": plan_modules}, "bytes": total}));
        if !em.is_json() {
            for (c, d) in &installs {
                outln!("would remove {} {} ({}, {}) with {}", c.display_name, c.version, c.location, gb(dir_bytes(d)),
                       if d.join("uninstall.exe").is_file() { "Maxon's uninstaller" } else { "Mud Hut (its uninstaller is missing)" });
            }
            for m in &modules {
                outln!("would remove the Cinema 4D add-on from After Effects {} with Adobe's uninstaller ({} installer copy)",
                       m.product.build().unwrap_or(&m.product.codex), gb(m.hook.as_deref().map(dir_bytes).unwrap_or(0)));
            }
            outln!("After Effects stays; only its Cineware and Cinema 4D features need Cinema 4D");
        }
        return Ok(());
    }

    // Maxon's uninstaller needs a display even in unattended mode; without one it deletes itself
    // and stops. Refuse before anything is changed.
    let needs_display = installs.iter().any(|(_, d)| d.join("uninstall.exe").is_file());
    let has_display = ["WAYLAND_DISPLAY", "DISPLAY"].iter().any(|v| std::env::var_os(v).is_some_and(|s| !s.is_empty()));
    if needs_display && !has_display {
        return Err(Failure::new(
            "no-display",
            EX_FAIL,
            "Maxon's uninstaller needs your desktop session (it opens a window even when it asks nothing). \
             Run this from a terminal on your desktop. Nothing was changed.",
        )
        .with("prefix_changed", false)
        .into());
    }

    let mut lock = crate::state::lock(prefix, "remove")?;
    crate::update::quiesce(em, prefix)?;
    if crate::update::finish_cut_off(em, prefix, &mut lock)? {
        // An update of After Effects that was cut off was undone first: its record may have other modules.
        (installs, modules) = find(prefix)?;
        if installs.is_empty() && modules.is_empty() {
            return Err(Failure::new("not-installed", EX_FAIL,
                                    "The last update of After Effects had stopped before it finished and was undone. Cinema 4D is not \
                                     installed in this prefix now, so there was nothing to remove.")
                .with("prefix_changed", true)
                .with("app", "cinema-4d")
                .into());
        }
    }
    let cfg = crate::hdpim::discover(&crate::download::repo_tools_dir()?, crate::download::accc_packages_dir(em)?, Some(prefix))?;
    let mut removed: Vec<Value> = Vec::new();

    for (c, dir) in &installs {
        let uninstaller = dir.join("uninstall.exe");
        let mut how = "maxon-uninstaller";
        let mut extra = Vec::new();
        if uninstaller.is_file() {
            em.progress("remove", 20, &format!("removing {} with Maxon's uninstaller", c.display_name));
            let exe = format!(r"{}\uninstall.exe", c.location.trim_end_matches('\\'));
            let st = run_bounded(crate::hdpim::wine(&cfg, prefix, &[&exe, "--mode", "unattended"]), Duration::from_secs(900))?;
            crate::hdpim::wineserver_wait_bounded(&cfg, prefix, Duration::from_secs(60), em);
            let ok = st.is_some_and(|s| s.success());
            if dir.exists() && dir.join("uninstall.exe").is_file() {
                return Err(Failure::new(
                    "uninstaller-failed",
                    EX_FAIL,
                    format!("Maxon's uninstaller did not remove {} ({}). Adobe's record was not changed. \
                             Run `mudhut remove cinema-4d` again; if it fails again, report it.",
                            c.display_name,
                            match st { Some(s) => s.to_string(), None => "stopped after 15 minutes".into() }),
                )
                .with("prefix_changed", !ok)
                .into());
            }
            if dir.exists() {
                // It ran part-way and deleted itself (as without a display): finish its job.
                how = "maxon-uninstaller+mudhut";
                extra = fallback(em, &cfg, prefix, c, dir)?;
            }
        } else {
            how = "mudhut";
            extra = fallback(em, &cfg, prefix, c, dir)?;
        }
        let key_left = installs_in(&reg_text(prefix)).iter().any(|x| x.key == c.key);
        if key_left {
            let key = format!(r"HKLM\Software\Microsoft\Windows\CurrentVersion\Uninstall\{}", c.key);
            let _ = run_bounded(crate::hdpim::wine(&cfg, prefix, &["reg", "delete", &key, "/f"]), Duration::from_secs(60));
            crate::hdpim::wineserver_wait_bounded(&cfg, prefix, Duration::from_secs(60), em);
            extra.push(key);
        }
        removed.push(json!({"name": c.display_name, "version": c.version, "dir": c.location, "removed_by": how, "also_removed": extra}));
    }

    let ae = crate::catalog::find("aftereffects").context("aftereffects in the catalog")?;
    for m in &modules {
        let p = &m.product;
        let build = p.build().unwrap_or(&p.codex).to_string();
        em.progress("remove", 60, &format!("removing the Cinema 4D add-on from After Effects {build} with Adobe's uninstaller"));
        let platform = p.meta.get("Platform").cloned().unwrap_or_else(|| "win64".into());
        let base = p.base().unwrap_or_default().to_string();
        let dir = std::env::temp_dir().join(format!("mudhut-uninstall-module-{}-{}", std::process::id(), p.codex));
        let xml = crate::driver::write_uninstall_modules_xml(&dir, "After Effects", &p.sap, &p.codex, &base, &platform,
                                                             &[crate::feed::CINEMA_4D_MODULE.to_string()])?;
        let expect = crate::hdpim::Expect { sap: p.sap.clone(), base, build: Some(build.clone()),
                                            without_module: Some(crate::feed::CINEMA_4D_MODULE.to_string()),
                                            with_modules: vec![] };
        let r = crate::hdpim::run_hdpim(em, &cfg, prefix, crate::hdpim::Op::Uninstall, &xml, &dir, &expect, &ae);
        let _ = std::fs::remove_dir_all(&dir);
        r?;
        removed.push(json!({"app": "aftereffects", "version": build, "module": crate::feed::CINEMA_4D_MODULE,
                            "hook_dir": m.hook.as_ref().map(|h| h.display().to_string()),
                            "hook_left": m.hook.as_ref().is_some_and(|h| h.exists())}));
    }

    em.progress("provision", 80, "neutron prefix provision");
    let provisioned = crate::install::provision_quiet(prefix, crate::update::stamped_wine(prefix).as_deref()).is_ok();
    em.result(&json!({"ok": true, "app": "cinema-4d", "prefix": prefix, "removed": removed, "bytes": total, "provisioned": provisioned}));
    if !em.is_json() {
        outln!("removed Cinema 4D from {} ({} freed); After Effects stays (its Cineware and Cinema 4D features need Cinema 4D){}",
               prefix.display(), gb(total),
               if provisioned { "" } else { "; `neutron prefix provision` failed, so a menu entry may remain" });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As a Mud Hut After Effects 26.3 prefix has it (lab plugins/ae, 2026-12-14), plus a Maxon App
    /// key that must not be picked and an Adobe key.
    const REG: &str = r#"WINE REGISTRY Version 2

[Software\\Maxon\\Maxon Cinema 4D f4a960524c541648658c2ab2e1f9f5dcf13ef8f82835940926af072d835a0ea0] 1788476129
"Location"="C:\\Program Files\\Maxon Cinema 4D 2026"

[Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\AEFT_26_3] 1788476129
"DisplayName"="Adobe After Effects 2026"
"Publisher"="Adobe Inc."
"InstallLocation"="C:\\Program Files\\Adobe\\Adobe After Effects 2026"

[Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\Maxon Cinema 4D f4a960524c541648658c2ab2e1f9f5dcf13ef8f82835940926af072d835a0ea0] 1788476129
#time=1dd3bf7513aebbc
"DisplayIcon"="C:\\Program Files\\Maxon Cinema 4D 2026/Cinema 4D.exe"
"DisplayName"="Maxon Cinema 4D 2026"
"DisplayVersion"="2026.2.0"
"EstimatedSize"=dword:0014306d
"InstallLocation"="C:\\Program Files\\Maxon Cinema 4D 2026"
"Publisher"="Maxon"
"UninstallString"="\"C:\\Program Files\\Maxon Cinema 4D 2026\\uninstall.exe\""

[Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\Maxon App] 1788476129
"DisplayName"="Maxon App"
"InstallLocation"="C:\\Program Files\\Maxon\\App"
"Publisher"="Maxon"
"#;

    #[test]
    fn names() {
        for n in ["cinema-4d", "Cinema4D", "c4d"] {
            assert!(is_cinema_4d(n), "{n}");
        }
        assert!(!is_cinema_4d("aftereffects"));
    }

    #[test]
    fn finds_only_maxon_cinema_4d() {
        let v = installs_in(REG);
        assert_eq!(v.len(), 1, "{v:?}");
        assert_eq!(v[0].key, "Maxon Cinema 4D f4a960524c541648658c2ab2e1f9f5dcf13ef8f82835940926af072d835a0ea0");
        assert_eq!(v[0].display_name, "Maxon Cinema 4D 2026");
        assert_eq!(v[0].version, "2026.2.0");
        assert_eq!(v[0].location, r"C:\Program Files\Maxon Cinema 4D 2026");
        assert!(installs_in("").is_empty());
    }

    #[test]
    fn the_fallback_deletes_only_a_cinema_4d_folder_under_program_files() {
        assert!(safe_location(r"C:\Program Files\Maxon Cinema 4D 2026"));
        assert!(safe_location(r"C:\Program Files\Maxon Cinema 4D 2026\"));
        assert!(safe_location(r"D:\Program Files (x86)\Maxon Cinema 4D R25"));
        for bad in [r"C:\Program Files", r"C:\Program Files\Maxon", r"C:\", r"C:\Program Files\Adobe\Maxon Cinema 4D 2026",
                    r"C:\Program Files\Maxon Cinema 4D 2026\..", r"C:\Users\x\Maxon Cinema 4D", ""] {
            // "..": the leaf is "Maxon Cinema 4D 2026" but a fourth part follows.
            assert!(!safe_location(bad), "{bad}");
        }
    }

    #[test]
    fn shortcuts_are_matched_by_their_target() {
        let p = std::env::temp_dir().join(format!("mudhut-c4d-lnk-{}", std::process::id()));
        let sm = p.join("drive_c/ProgramData/Microsoft/Windows/Start Menu/Programs/Maxon/Maxon Cinema 4D");
        std::fs::create_dir_all(&sm).unwrap();
        let utf16: Vec<u8> = r"C:\Program Files\Maxon Cinema 4D 2026\Cinema 4D.exe".encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        std::fs::write(sm.join("Maxon Cinema 4D 2026.lnk"), [b"L\0\0\0".as_slice(), &utf16].concat()).unwrap();
        std::fs::write(sm.join("Commandline 2026.lnk"), b"L\0\0\0 c:\\program files\\maxon cinema 4d 2026\\Commandline.exe").unwrap();
        std::fs::write(sm.join("Other.lnk"), b"L\0\0\0 C:\\Program Files\\Maxon Cinema 4D 2025\\Cinema 4D.exe").unwrap();
        let got = shortcuts_into(&p, r"C:\Program Files\Maxon Cinema 4D 2026");
        let names: Vec<String> = got.iter().map(|x| x.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(names, vec!["Commandline 2026.lnk", "Maxon Cinema 4D 2026.lnk"]);
        for g in &got {
            std::fs::remove_file(g).unwrap();
        }
        prune_empty(&p, &sm);
        assert!(sm.exists(), "a folder with another shortcut stays");
        std::fs::remove_file(sm.join("Other.lnk")).unwrap();
        prune_empty(&p, &sm);
        assert!(!p.join("drive_c/ProgramData/Microsoft/Windows/Start Menu/Programs/Maxon").exists());
        assert!(p.join("drive_c/ProgramData/Microsoft/Windows/Start Menu/Programs").exists(), "Programs itself stays");
        let _ = std::fs::remove_dir_all(&p);
    }

    #[test]
    fn the_module_is_found_in_adobes_record() {
        use std::collections::BTreeMap;
        let mut meta = BTreeMap::new();
        meta.insert("BaseVersion".to_string(), "26.0".to_string());
        meta.insert("BuildVersion".to_string(), "26.3.0.87".to_string());
        meta.insert("modules".to_string(), "AEFT-ObjectMask,AEFT-OptionalHEVCCodec,AEFT-maxon".to_string());
        let mut pm = BTreeMap::new();
        let mut maxon = BTreeMap::new();
        maxon.insert("Module".to_string(), "AEFT-maxon".to_string());
        maxon.insert("TargetFolderList".to_string(), r"[AdobeCommon]\Keyfiles\AfterEffects\26\CustomHook\win".to_string());
        pm.insert("AdobeAfterEffects26AllTrial_maxon".to_string(), maxon);
        let with = crate::hdpimdb::Product { sap: "AEFT".into(), codex: "26.3".into(), family: "64Bit".into(), status: 1,
                                             meta: meta.clone(), packages: BTreeMap::new(), package_meta: pm };
        let mut meta2 = meta.clone();
        meta2.insert("modules".to_string(), "AEFT-ObjectMask,AEFT-OptionalHEVCCodec".to_string());
        let without = crate::hdpimdb::Product { sap: "AEFT".into(), codex: "27.0".into(), family: "64Bit".into(), status: 1,
                                                meta: meta2, packages: BTreeMap::new(), package_meta: BTreeMap::new() };
        let db = crate::hdpimdb::Db { products: vec![with, without] };
        let p = Path::new("/pfx");
        let m = modules_in(p, &db);
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].product.codex, "26.3");
        assert_eq!(m[0].hook.as_deref(), Some(Path::new("/pfx/drive_c/Program Files/Common Files/Adobe/Keyfiles/AfterEffects/26/CustomHook/win")));
    }

    // Every job that changes the prefix first settles an update that was cut off (update::finish_cut_off), and this one
    // then looks again: the record it puts back can have other modules than the half-updated one.
    #[test]
    fn a_cut_off_update_is_undone_before_anything_is_removed() {
        let p = std::env::temp_dir().join(format!("mudhut-c4d-cutoff-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        let rel = "drive_c/Program Files/Adobe/Adobe After Effects 2026";
        let exe = p.join(rel).join("Support Files/AfterFX.exe");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        let record = |build: &str, modules: &str| {
            crate::hdpimdb::tests::make_db(&p.join(crate::hdpimdb::DB_REL),
                                           &[("AEFT", build, &[("BaseVersion", "26.0"), ("BuildVersion", build), ("modules", modules)], &[])]);
        };
        std::fs::write(&exe, b"old exe").unwrap();
        record("26.3.0.87", "AEFT-ObjectMask");
        crate::snapshot::create(&p, "aftereffects", "AEFT", Some("26.3.0.87"), Some("26.5.0.89"),
                                crate::snapshot::scope(&p, rel, None, &[])).unwrap();
        std::fs::write(&exe, b"half new exe").unwrap();
        record("26.3.0.87", "AEFT-ObjectMask,AEFT-maxon");
        let e = cmd_remove(&Emitter::new(true), &p, false).unwrap_err();
        let f = e.downcast_ref::<Failure>().unwrap();
        assert_eq!((f.code, f.message.contains("was undone")), ("not-installed", true), "{}", f.message);
        assert_eq!(std::fs::read(&exe).unwrap(), b"old exe");
        assert_eq!(crate::snapshot::list(&p)[0].1.state, "rolled-back");
        let _ = std::fs::remove_dir_all(&p);
    }
}
