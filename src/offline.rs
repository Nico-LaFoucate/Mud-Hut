// SPDX-License-Identifier: Apache-2.0
//! `--method offline`: install from a pre-downloaded Adobe offline package.
//!
//! A package is Adobe's ESD products layout — what `mudhut install <app> --method
//! download --keep-download` leaves in its cache dir (and what a Set-up.exe offline
//! bundle carries in its `products/` dir): `<dir>/<SAP>/Application.json` + the
//! payload zips, for the product and each dependency component.
//!
//! Resolution is FULLY LOCAL: the manifests are read from the package, never
//! the network. The install itself is the same HDPIM decrypt engine `download`
//! uses ([`crate::download::hdpim_install_and_provision`]) — offline packages
//! are encrypted, so they cannot be copy-staged like `windows`.
//!
//! `--source` is a directory holding the `<SAP>/` payload dirs (or its parent
//! with a `products/` child). It does **not** need to be writable: a read-only
//! source (a mounted ISO, a read-only share) is detected and the driver XML is
//! written to a scratch dir with absolute `<EsdDirectory>` paths instead, so a
//! ~10 GiB copy is never required. Verified against a real HDPIM install.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

use crate::catalog;
use crate::feed::{Build, DownloadPlan, Manifest};
use crate::output::Emitter;

/// Resolve the products dir of an offline package: the dir itself, or a
/// `products/` child (the Set-up.exe bundle layout). A dir qualifies when at
/// least one catalog app's `<SAP>/Application.json` is staged in it.
pub fn products_dir(source: &Path) -> Option<PathBuf> {
    fn holds_package(d: &Path) -> bool {
        catalog::apps().iter().any(|a| d.join(a.sap).join("Application.json").is_file())
    }
    // Breadth-first, shallowest match wins. Our own staging produces `<dir>` or
    // `<dir>/products`, but an ISO authored by someone else can nest them (e.g.
    // "Adobe CC 2026/products/PHSP"), and the user picked the ISO, not the
    // subdirectory. Bounded on depth and entries so a large tree cannot stall
    // the scan Collider runs on every source selection.
    //
    // The entry budget scales with the depth limit on purpose: a deeper search
    // visits more directories, so too small a budget would be hit before the
    // extra depth is ever reached and the limit would buy nothing. These are
    // stat calls on directory entries only, so the walk stays fast.
    const MAX_DEPTH: u32 = 4;
    const MAX_ENTRIES: u32 = 2048;
    let mut queue = std::collections::VecDeque::from([(source.to_path_buf(), 0u32)]);
    let mut seen = 0u32;
    while let Some((dir, depth)) = queue.pop_front() {
        if holds_package(&dir) {
            return Some(dir);
        }
        if depth >= MAX_DEPTH || seen > MAX_ENTRIES {
            continue;
        }
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            seen += 1;
            if seen > MAX_ENTRIES {
                break;
            }
            if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                queue.push_back((e.path(), depth + 1));
            }
        }
    }
    None
}

/// `install --method offline`: verify the staged package for `app` is complete,
/// then run the HDPIM decrypt-install into `prefix`. No network access.
pub fn install(
    em: &Emitter,
    app: Option<&str>,
    source: Option<&Path>,
    prefix: &Path,
    dry_run: bool,
    opts: &crate::feed::PlanOpts,
) -> Result<()> {
    let app_id = app.context(
        "`--method offline` installs one app at a time — pass an app id (e.g. photoshop)",
    )?;
    let cat = catalog::find(app_id)
        .with_context(|| format!("unknown app '{app_id}' (see `mudhut apps`)"))?;
    let source =
        source.context("--source is required for --method offline (a package dir or an .iso)")?;

    // A .iso/.img is mounted read-only right here, so selecting an ISO just works.
    // `_mount` is the teardown guard: it must stay alive for the whole install,
    // because dropping it unmounts the image out from under HDPIM.
    let (root, _mount) = crate::iso::resolve_source(source)?;
    if _mount.is_some() {
        em.note(&format!("mounted {} at {}", source.display(), root.display()));
    }

    let products = products_dir(&root).with_context(|| {
        format!(
            "{} is not an offline package (no <SAP>/Application.json found)",
            source.display()
        )
    })?;

    // A kept download can be another job's too (README): it must not be deleted under this install.
    let _held = crate::cacheuse::hold_source(&products);

    // Local manifest resolve (the package is the source of truth — no feed).
    let (manifest, build) = read_manifest(&products, cat.sap, app_id).with_context(|| {
        format!("{} is not staged in this package ({})", cat.name, products.display())
    })?;
    em.progress(
        "resolve",
        30,
        &format!("local manifest · {} {} ({})", build.sap, build.product_version, build.platform),
    );
    // The language is chosen among what the PACKAGE staged, not what Adobe offers: an offline
    // package holds the languages it was made with.
    let (lang, why) =
        staged_language(opts.language.as_deref(), crate::lang::desktop_language().as_deref(), &manifest, &build, &products)?;
    em.note(&format!("install language: {why}"));
    let mut plan = crate::feed::plan_with(&build, &manifest, &lang, opts);
    let mut extra = crate::speechpacks::Extra::new(&cat, prefix, &build, &manifest, &plan, opts)?;
    extra.only_from(&products);
    if plan.packages.is_empty() {
        bail!("the staged {} manifest lists no {lang} packages", cat.name);
    }

    // The DriverInfo dependency list must match what is ACTUALLY staged. A
    // dependency counts as staged only when its manifest AND every one of its
    // planned payloads is present.
    //
    // ⛔ `Application.json` alone is NOT sufficient evidence. A staged package
    // carries manifests for components whose payloads were deliberately never
    // fetched, and keying off the manifest re-admits exactly those: ACR ships delta
    // zips that were not downloaded. (CCXP's `CCXProcess-LaunchAgent.zip` is NOT
    // macOS-only: its condition is `[OSProcessorFamily]==64-bit`. Error 182, "not
    // present in ESD Mode", came from planning win32-labeled add-ons as a 32-bit
    // machine; see feed::condition_matches.) The proven Driver_core.xml omits both. Keying off the
    // manifest made the install die on a completeness check for files that are
    // not supposed to exist.
    let mut skipped: Vec<String> = Vec::new();
    let mut kept = Vec::with_capacity(plan.dependencies.len());
    for dep in std::mem::take(&mut plan.dependencies) {
        if !products.join(&dep.sap).join("Application.json").is_file() {
            continue; // not in this package at all
        }
        let (dm, db) = read_manifest(&products, &dep.sap, &dep.sap.to_lowercase())
            .with_context(|| format!("reading staged dependency {}", dep.sap))?;
        let missing = missing_packages(&crate::feed::plan(&db, &dm, &plan.language), &products);
        if missing.is_empty() {
            kept.push(dep);
        } else {
            skipped.push(format!("{} ({} payload(s) not staged)", dep.sap, missing.len()));
        }
    }
    plan.dependencies = kept;

    // The PRODUCT's own payloads are not optional — an incomplete product is a
    // broken package and must fail here, not deep inside HDPIM.
    let missing = missing_packages(&plan, &products);
    if !missing.is_empty() {
        let shown: Vec<&str> = missing.iter().take(5).map(|s| s.as_str()).collect();
        bail!(
            "offline package incomplete — {} {} payload file(s) missing (e.g. {})",
            missing.len(),
            cat.name,
            shown.join(", ")
        );
    }
    if !skipped.is_empty() {
        em.note(&format!("skipping partially staged dependency: {}", skipped.join(", ")));
    }
    em.progress("resolve", 100, &format!("package verified · {} dep(s) staged", plan.dependencies.len()));

    em.note(&format!(
        "install {} {} ({}) + {} dep(s) from {}",
        cat.name,
        plan.product_version,
        plan.sap,
        plan.dependencies.len(),
        products.display()
    ));

    if dry_run {
        em.note(&format!(
            "(dry run) package complete — would HDPIM-install {} into {}",
            cat.name,
            prefix.display()
        ));
        if em.is_json() {
            let mut result = serde_json::json!({
                "ok": true,
                "dry_run": true,
                "method": "offline",
                "app": cat.id,
                "product_version": plan.product_version,
                "dependencies": plan.dependencies.iter().map(|d| d.sap.clone()).collect::<Vec<_>>(),
                "packages_verified": true,
                "prefix": prefix.display().to_string(),
            });
            extra.report(em, &mut result, true);
            em.result(&result);
        } else {
            extra.report(em, &mut serde_json::json!({}), true);
        }
        return Ok(());
    }

    let mut lock = crate::state::lock(prefix, "install")?;
    crate::update::finish_cut_off(em, prefix, &mut lock)?;

    // WHERE THE DRIVER XML GOES, and why it is a choice rather than a constraint.
    //
    // HDPIM resolves a RELATIVE <EsdDirectory> (`./PHSP`) against the directory the
    // driver XML itself lives in -- NOT the process CWD. So with relative paths the
    // XML must be co-located with the <SAP>/ payload dirs; a scratch dir (even with
    // CWD=products) makes HDPIM fail at start with error 103, looking for
    // <scratch>/PHSP. That is the proven, long-standing download layout.
    //
    // It also means relative paths force a WRITE into the package -- which is the
    // only reason read-only media (a mounted ISO, a read-only share) was ever a
    // problem. Nothing is written to the media itself by the install; it was our own
    // path choice. An ABSOLUTE <EsdDirectory> lifts that: the XML can live in a
    // scratch dir and point at the payloads wherever they are. `InstallDir` in the
    // same XML has always been absolute, so the schema is not relative-only.
    //
    // Default stays relative (the proven path). Absolute is used when the package is
    // read-only, or when forced with MUDHUT_ESD_ABSOLUTE=1 to A/B the two on the same
    // package.
    let force_abs =
        std::env::var_os("MUDHUT_ESD_ABSOLUTE").is_some_and(|v| v != "0" && !v.is_empty());
    let writable = is_writable(&products);
    let mut scratch: Option<PathBuf> = None;

    let driver_xml = if force_abs || !writable {
        let dir = std::env::temp_dir().join(format!("mudhut-driver-{}", std::process::id()));
        fs::create_dir_all(&dir)
            .with_context(|| format!("creating scratch dir {}", dir.display()))?;
        em.note(&format!(
            "driver XML -> {} with ABSOLUTE EsdDirectory ({})",
            dir.display(),
            if writable { "forced by MUDHUT_ESD_ABSOLUTE" } else { "package dir is read-only" }
        ));
        let x = crate::driver::write_driver_xml_in(&plan, &dir, Some(products.as_path()))
            .with_context(|| format!("writing driver.xml into {}", dir.display()))?;
        scratch = Some(dir);
        x
    } else {
        crate::driver::write_driver_xml(&plan, &products).with_context(|| {
            format!("writing driver.xml into {}", products.display())
        })?
    };

    let r = crate::download::hdpim_install_and_provision(
        em, &cat, &plan, &driver_xml, &products, prefix, "offline", None, &mut extra,
    );
    if let Some(dir) = scratch {
        let _ = fs::remove_dir_all(dir);
    }
    r
}

/// The language to install from the package, and why. The manifest names every language Adobe offers
/// the app in; a package often holds the files of only one of them.
fn staged_language(
    requested: Option<&str>,
    desktop: Option<&str>,
    manifest: &Manifest,
    build: &Build,
    products: &Path,
) -> Result<(String, String)> {
    let offered = crate::lang::available(manifest);
    let is_language_file =
        |path: &str| manifest.packages.package.iter().any(|p| p.path == path && p.condition.contains("[installLanguage]"));
    let staged: Vec<String> = offered
        .iter()
        .filter(|l| {
            let mut plan = crate::feed::plan(build, manifest, l);
            plan.packages.retain(|p| is_language_file(&p.path));
            missing_packages(&plan, products).is_empty()
        })
        .cloned()
        .collect();
    if staged.is_empty() {
        // One package for every language, or none of them here (reported as incomplete).
        return crate::lang::choose(requested, desktop, &offered);
    }
    if requested.is_some() {
        return crate::lang::choose(requested, None, &staged).map_err(|_| {
            anyhow::anyhow!(
                "this package does not contain the app in '{}'. It contains: {}",
                requested.unwrap_or_default(),
                staged.join(", ")
            )
        });
    }
    let (wanted, why) = crate::lang::choose(None, desktop, &offered)?;
    if staged.contains(&wanted) {
        return Ok((wanted, why));
    }
    let (near, _) = crate::lang::choose(None, desktop, &staged)?;
    let lang = if staged.contains(&near) { near } else { staged[0].clone() };
    let why = format!("{lang} (this package does not contain the app in {wanted}; it contains: {})", staged.join(", "));
    Ok((lang, why))
}

/// Read a component's staged `Application.json`, returning the typed manifest
/// plus a [`Build`] assembled from the manifest's own Platform/BuildGuid fields
/// (the fields `download` gets from the product feed — here fully local).
pub(crate) fn read_manifest(products: &Path, sap: &str, app_id: &str) -> Result<(Manifest, Build)> {
    let p = products.join(sap).join("Application.json");
    let raw = fs::read_to_string(&p).with_context(|| format!("reading {}", p.display()))?;
    let manifest: Manifest =
        serde_json::from_str(&raw).with_context(|| format!("parsing {}", p.display()))?;
    // Platform + BuildGuid live in the raw manifest, outside the typed subset.
    let v: serde_json::Value =
        serde_json::from_str(&raw).with_context(|| format!("parsing {}", p.display()))?;
    let platform =
        v.get("Platform").and_then(|x| x.as_str()).unwrap_or("win64").to_string();
    let build_guid =
        v.get("BuildGuid").and_then(|x| x.as_str()).unwrap_or_default().to_string();
    let build = Build {
        app_id: app_id.to_string(),
        sap: sap.to_string(),
        feed_version: manifest.product_version.clone(),
        product_version: manifest.product_version.clone(),
        platform,
        build_guid,
        verified: None,
        newest: None,
    };
    Ok((manifest, build))
}

/// The planned payload files NOT present under `<products>/<SAP>/`.
fn missing_packages(plan: &DownloadPlan, products: &Path) -> Vec<String> {
    plan.packages
        .iter()
        .filter_map(|p| {
            let file = p.path.rsplit('/').next().unwrap_or(p.path.as_str());
            let path = products.join(&p.sap).join(file);
            if path.is_file() {
                None
            } else {
                Some(format!("{}/{}", p.sap, file))
            }
        })
        .collect()
}

/// Whether `dir` can be written to. Not fatal: a read-only package is installed
/// via an absolute `EsdDirectory` instead (see the write site above).
fn is_writable(dir: &Path) -> bool {
    let probe = dir.join(".mudhut-write-probe");
    match fs::write(&probe, b"") {
        Ok(()) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A package made with some of the app's languages: (its folder, manifest, build).
    fn package(tag: &str, staged: &[&str]) -> (PathBuf, Manifest, Build) {
        let dir = std::env::temp_dir().join(format!("mudhut-offline-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("PHSP")).unwrap();
        let mut packages = vec![serde_json::json!({"PackageName": "Core", "Type": "core", "Path": "/x/Core.zip"})];
        for l in ["de_DE", "en_US", "fr_FR"] {
            packages.push(serde_json::json!({"PackageName": format!("Lang-{l}"), "Path": format!("/x/Lang-{l}.zip"),
                "Condition": format!("[OSProcessorFamily]==64-bit && [installLanguage]=={l}")}));
        }
        let app = serde_json::json!({"ProductVersion": "27.8.0.13", "SAPCode": "PHSP", "Platform": "win64",
            "Packages": {"Package": packages}});
        fs::write(dir.join("PHSP/Application.json"), app.to_string()).unwrap();
        fs::write(dir.join("PHSP/Core.zip"), b"x").unwrap();
        for l in staged {
            fs::write(dir.join(format!("PHSP/Lang-{l}.zip")), b"x").unwrap();
        }
        let (m, b) = read_manifest(&dir, "PHSP", "photoshop").unwrap();
        (dir, m, b)
    }

    #[test]
    fn the_language_is_one_the_package_holds() {
        let (dir, m, b) = package("en", &["en_US"]);
        let pick = |want: Option<&str>, desktop: Option<&str>| staged_language(want, desktop, &m, &b, &dir);
        let (lang, why) = pick(None, Some("de_DE")).unwrap();
        assert_eq!(lang, "en_US");
        assert!(why.contains("de_DE"), "says what is missing: {why}");
        assert_eq!(missing_packages(&crate::feed::plan(&b, &m, &lang), &dir), Vec::<String>::new());
        assert_eq!(pick(Some("en_US"), Some("de_DE")).unwrap().0, "en_US");
        let e = pick(Some("de_DE"), None).err().expect("refused").to_string();
        assert!(e.contains("de_DE") && e.contains("en_US"), "{e}");
        let _ = fs::remove_dir_all(&dir);

        // No English in it: the language it does hold, not a missing en_US.
        let (dir, m, b) = package("de", &["de_DE"]);
        assert_eq!(staged_language(None, Some("en_US"), &m, &b, &dir).unwrap().0, "de_DE");
        assert_eq!(staged_language(None, Some("nl_NL"), &m, &b, &dir).unwrap().0, "de_DE");
        let _ = fs::remove_dir_all(&dir);

        let (dir, m, b) = package("two", &["en_US", "fr_FR"]);
        assert_eq!(staged_language(None, Some("fr_CA"), &m, &b, &dir).unwrap().0, "fr_FR");
        let _ = fs::remove_dir_all(&dir);

        // No language package at all is an incomplete package, whatever the language.
        let (dir, m, b) = package("none", &[]);
        let lang = staged_language(None, Some("de_DE"), &m, &b, &dir).unwrap().0;
        assert_eq!(missing_packages(&crate::feed::plan(&b, &m, &lang), &dir).len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }
}
