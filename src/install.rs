// SPDX-License-Identifier: Apache-2.0
//! The install pipeline: **acquire -> stage -> provision**.
//!
//! The `windows` method produces an [`Acquisition`]: a base directory plus the set
//! of source paths to copy into `<prefix>/drive_c/...`, preserving the Windows
//! layout. This module owns planning, staging and the handoff to `neutron prefix
//! provision`. Staging is idempotent (files already present with the same contents are
//! skipped) so a re-run repairs a partial install rather than corrupting it.
//! `download` and `offline` run Adobe's installer engine instead
//! (`download::hdpim_install_and_provision`) and share only [`provision`].

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{bail, Context, Result};
use serde::Serialize;
use walkdir::WalkDir;

use crate::output::Emitter;

/// One app to copy: its catalog entry and its folder in the source.
pub struct AppCopy {
    pub app: crate::catalog::App,
    pub dir: PathBuf,
}

/// The product of the `acquire` step: bits on disk, ready to stage into a prefix.
/// Built by the `windows` method's copy discovery; consumed by [`run`].
pub struct Acquisition {
    /// Directory the item paths are relative to; `item_srcs` map to
    /// `<prefix>/drive_c/<path relative to base>`.
    pub base: PathBuf,
    /// Absolute source paths (dirs or files) to stage under `drive_c`.
    pub item_srcs: Vec<PathBuf>,
    /// App ids being installed (for reporting / the result event).
    pub app_ids: Vec<String>,
    /// The same apps with their folders. Every other item is shared between Adobe's apps.
    pub apps: Vec<AppCopy>,
    /// What to tell the user first: which folder is copied, and which others were found.
    pub notes: Vec<String>,
    /// Human/JSON description of where the bits came from (source path, "Adobe
    /// download", offline package path, ...).
    pub source_desc: String,
    /// A scratch dir (download/unpack or offline extraction) to remove once
    /// staging is done. `None` for `windows` (it copies straight from the source).
    pub scratch: Option<PathBuf>,
}

#[derive(Serialize)]
struct PlanItem {
    rel: String,
    bytes: u64,
    #[serde(skip)]
    src: PathBuf,
    #[serde(skip)]
    dst: PathBuf,
}

#[derive(Serialize)]
struct InstallResult {
    ok: bool,
    dry_run: bool,
    prefix: String,
    source: String,
    apps: Vec<String>,
    items: Vec<PlanItem>,
    total_bytes: u64,
    provisioned: bool,
    /// Why the prefix is not ready, when `provisioned` is false after a copy.
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
}

/// Stage an [`Acquisition`] into `prefix` and provision it (the `windows`
/// method). Always removes the acquisition's scratch dir on the way
/// out (success or failure).
pub fn run(em: &Emitter, prefix: &Path, acq: Acquisition, dry_run: bool) -> Result<()> {
    let scratch = acq.scratch.clone();
    let r = run_inner(em, prefix, acq, dry_run);
    if let Some(s) = scratch {
        let _ = fs::remove_dir_all(&s);
    }
    r
}

fn run_inner(em: &Emitter, prefix: &Path, acq: Acquisition, dry_run: bool) -> Result<()> {
    if acq.item_srcs.is_empty() {
        bail!("nothing to install (no items acquired)");
    }

    let (items, total_bytes) = plan_items(prefix, &acq);

    em.note(&format!(
        "{} app(s): {} — {} item(s), {:.1} GiB from {}",
        acq.app_ids.len(),
        acq.app_ids.join(", "),
        items.len(),
        total_bytes as f64 / (1u64 << 30) as f64,
        acq.source_desc,
    ));

    for n in &acq.notes {
        em.note(n);
    }

    if dry_run {
        for it in &items {
            em.note(&format!(
                "  would copy {:.2} GiB  {}",
                it.bytes as f64 / (1u64 << 30) as f64,
                it.rel
            ));
        }
        return finish(em, InstallResult {
            ok: true, dry_run: true, prefix: prefix.display().to_string(),
            source: acq.source_desc, apps: acq.app_ids, items, total_bytes,
            provisioned: false, message: None,
        });
    }

    // Stage into drive_c preserving the Windows layout.
    fs::create_dir_all(prefix.join("drive_c"))
        .with_context(|| format!("cannot create prefix at {}", prefix.display()))?;
    let mut lock = crate::state::lock(prefix, "install")?;
    crate::hdpim::refuse_if_busy(prefix)?;
    crate::update::finish_cut_off(em, prefix, &mut lock)?;

    stage(em, prefix, &acq)?;

    // Hand off to Neutron to make the prefix runnable (single source of truth).
    em.progress("provision", 100, "neutron prefix provision");
    let message = provision(prefix)?.map(|why| installed_but(&acq.apps.iter().map(|a| a.app.name).collect::<Vec<_>>(), &why));

    // Application-menu launchers, icons and file associations are written BY PROVISION
    // (`register_app_desktop_entries` in bin/neutron): one `neutron-<app>-<prefix slug>.desktop`
    // per app per prefix, pinned to the prefix's runtime, with the StartupWMClass wine advertises.
    //
    // 🚨 2026-09-18: Mud Hut used to write its OWN `mudhut-<app>.desktop` here, AFTER provision --
    // keyed on the app alone, unpinned, with no StartupWMClass, and claiming MIME defaults with
    // `xdg-mime default`. So every install ended with two launchers for the app, the second
    // install of an app into another prefix overwrote the first's entry, and the mudhut one stole
    // back the associations provision had just repaired -- until the NEXT provision retired it
    // again. Two writers of one file, one of them wrong. Mud Hut installs; the engine owns the
    // desktop identity.

    if message.is_some() {
        crate::failure::exit_after_result(crate::failure::EX_FAIL);
    }
    finish(em, InstallResult {
        ok: true, dry_run: false, prefix: prefix.display().to_string(),
        source: acq.source_desc, apps: acq.app_ids, items, total_bytes,
        provisioned: message.is_none(), message,
    })
}

/// The staging plan: each source path relative to the acquisition base.
fn plan_items(prefix: &Path, acq: &Acquisition) -> (Vec<PlanItem>, u64) {
    let mut items = Vec::new();
    let mut total_bytes = 0u64;
    for s in &acq.item_srcs {
        let rel = s.strip_prefix(&acq.base).unwrap_or(s);
        let dst = crate::stage::dest(prefix, rel);
        let bytes = dir_size(s);
        total_bytes += bytes;
        items.push(PlanItem { rel: rel.display().to_string(), bytes, src: s.clone(), dst });
    }
    (items, total_bytes)
}

/// Copy everything acquired into drive_c, preserving the Windows layout. What the prefix's other
/// apps rely on stays: Adobe's record gets the copied apps added, a shared file is replaced only by
/// a newer version, and whatever is replaced is kept in `<prefix>/.mudhut/replaced/`.
pub fn stage(em: &Emitter, prefix: &Path, acq: &Acquisition) -> Result<()> {
    let mut aside = crate::stage::Aside::new(prefix);
    let done = stage_items(em, prefix, acq, &mut aside);
    // Also when the copy stopped: some files can be aside already.
    if let Some(note) = aside.note() {
        em.note(&note);
    }
    done?;
    em.progress("copy", 100, "staged");
    Ok(())
}

fn stage_items(em: &Emitter, prefix: &Path, acq: &Acquisition, aside: &mut crate::stage::Aside) -> Result<()> {
    let (items, total_bytes) = plan_items(prefix, acq);
    let had_record = prefix.join(crate::hdpimdb::DB_REL).is_file();
    let mut copied = 0u64;
    let mut last_pct = u8::MAX;
    for it in &items {
        em.progress("copy", pct(copied, total_bytes), &it.rel);
        let mut tick = |len: u64| {
            copied += len;
            let p = pct(copied, total_bytes);
            if p != last_pct {
                last_pct = p;
                em.progress("copy", p, &it.rel);
            }
        };
        let others = if acq.apps.iter().any(|a| a.dir == it.src) {
            crate::stage::copy_app(prefix, &it.src, &it.dst, aside, &mut tick)
        } else {
            crate::stage::copy_shared(&it.src, &it.dst, aside, &mut tick).map(|()| None)
        }
        .with_context(|| format!("copying {}", it.rel))?;
        if let Some((n, first)) = others {
            em.note(&format!(
                "{n} file(s) in {} that are not from this copy were left in place, such as {first}",
                it.dst.display()
            ));
        }
    }
    for a in &acq.apps {
        let dir = crate::stage::dest(prefix, a.dir.strip_prefix(&acq.base).unwrap_or(&a.dir));
        if crate::source::find_exe(&dir, &a.app).is_none() {
            bail!("{} is not complete in the prefix: {} is missing from {}", a.app.name, a.app.exe, dir.display());
        }
    }
    for a in &acq.apps {
        crate::snapshot::replaced(prefix, &crate::stage::dest(prefix, a.dir.strip_prefix(&acq.base).unwrap_or(&a.dir)));
    }
    if had_record {
        for a in &acq.apps {
            if let Err(e) = crate::stage::record_app(prefix, &acq.base, a, aside) {
                em.note(&format!(
                    "Adobe's record in this prefix was kept as it was, but {} could not be added to it ({e:#}). The app is \
                     installed; its next update adds it.",
                    a.app.name
                ));
            }
        }
    }
    Ok(())
}

fn finish(em: &Emitter, r: InstallResult) -> Result<()> {
    if em.is_json() {
        em.result(&r);
    } else if r.dry_run {
        outln!("Dry run: {} app(s), {:.1} GiB planned into {}",
            r.apps.len(), r.total_bytes as f64 / (1u64 << 30) as f64, r.prefix);
    } else {
        outln!("Installed {} into {} ({}).",
            r.apps.join(", "), r.prefix,
            if r.provisioned { "provisioned" } else { "NOT provisioned" });
        if let Some(m) = &r.message {
            outln!("{m}");
        }
    }
    Ok(())
}

/// Run `neutron prefix provision <prefix>`: its log goes to OUR STDERR, its answer into a file. Our
/// stdout is the `--json` NDJSON stream Collider reads; a child's text there (Wine's, in the user's
/// language and code page) can break the reader (GitHub Neutron#11).
///
/// `Ok(None)`: the prefix is ready. `Ok(Some(why))`: it is not, in the CLI's own words. That is not
/// a failed install: the app is in the prefix, and only this step has to be repeated.
pub fn provision(prefix: &Path) -> Result<Option<String>> {
    provision_with(Path::new("neutron"), prefix)
}

pub(crate) fn provision_with(neutron: &Path, prefix: &Path) -> Result<Option<String>> {
    let mut cmd = Command::new(neutron);
    // An existing prefix keeps its runtime: installing an app must not move the prefix to another
    // runtime (that is `neutron update`'s job; `update` and `rollback` already pass it, see
    // `provision_quiet`). Without this the CLI provisions with its own default, which re-stamps
    // the prefix: measured 2026-10-17, `mudhut install photoshop` into a copy stamped for
    // 11.10-131 left it stamped for 11.10-132. An explicit $NEUTRON_WINE from the caller wins.
    if std::env::var_os("NEUTRON_WINE").is_none() {
        if let Some(home) = std::env::var_os("HOME") {
            if let Some(w) = crate::hdpim::runtime_for_prefix(Path::new(&home), prefix) {
                cmd.env("NEUTRON_WINE", w);
            }
        }
    }
    // A file, not a pipe: a Wine process that outlives the CLI would hold a pipe open.
    let dir = crate::state::logs_dir(prefix);
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let answer = dir.join(format!("provision-answer-{}.json", std::process::id()));
    let out = fs::File::create(&answer).with_context(|| format!("creating {}", answer.display()))?;
    let status = cmd.args(["--json", "prefix", "provision"]).arg(prefix).stdout(Stdio::from(out)).status();
    let text = fs::read(&answer).unwrap_or_default();
    let _ = fs::remove_file(&answer);
    let why = match status {
        Ok(st) if st.success() => return Ok(None),
        Ok(st) => reason_in(&String::from_utf8_lossy(&text))
            .unwrap_or_else(|| format!("the prefix is not ready: `neutron prefix provision` exited with {st}")),
        Err(e) => format!("the prefix is not ready: could not run `neutron` ({e})"),
    };
    // The CLI leaves this mark when a step failed, but not when it refused to start. With it, the
    // next `neutron update` and the next try of this install provision the prefix again.
    let _ = fs::write(prefix.join(PROVISION_INCOMPLETE), b"");
    Ok(Some(why))
}

/// The CLI's mark for a prefix whose provision did not finish (bin/neutron PROVISION_INCOMPLETE).
/// It takes the mark away itself once one did.
pub const PROVISION_INCOMPLETE: &str = ".neutron-provision-incomplete";

/// The `reason` of the CLI's answer, the last JSON object in its output.
fn reason_in(out: &str) -> Option<String> {
    let v: serde_json::Value = out.lines().rev().find_map(|l| serde_json::from_str(l.trim()).ok())
        .or_else(|| serde_json::from_str(out).ok())?;
    v["reason"].as_str().filter(|r| !r.is_empty()).map(str::to_string)
}

/// What an install says when the app went in and the provision after it did not finish.
pub(crate) fn installed_but(names: &[&str], why: &str) -> String {
    let names: Vec<String> = names.iter().map(|n| n.trim_end_matches(" (experimental)").to_string()).collect();
    format!("{} {} installed, but {why}", crate::busy::name_list(&names), if names.len() == 1 { "is" } else { "are" })
}

/// `neutron prefix provision <prefix>` with its output in `<prefix>/.mudhut/logs/` instead of
/// our stderr. An update must not depend on a terminal or pipe that may already be gone: the CLI
/// treats a broken stderr as "the reader left" and returns early, which would skip provisioning
/// without a word.
///
/// `wine`: run provision with THIS runtime (`$NEUTRON_WINE`, which the CLI takes first). An
/// update passes the prefix's own stamped runtime, so updating an app never moves the prefix to
/// another runtime (that is `neutron update`'s job). Measured without it: a copy stamped for
/// 11.10-132 ended its update stamped for the CLI's 11.10-130.
pub fn provision_quiet(prefix: &Path, wine: Option<&Path>) -> Result<()> {
    let dir = crate::state::logs_dir(prefix);
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let log = dir.join(format!("provision-{}.log", crate::clock::stamp(crate::clock::now_secs())));
    let f = fs::File::create(&log).with_context(|| format!("creating {}", log.display()))?;
    let f2 = f.try_clone()?;
    let mut cmd = Command::new("neutron");
    if let Some(w) = wine {
        cmd.env("NEUTRON_WINE", w);
    }
    let status = cmd
        .arg("prefix")
        .arg("provision")
        .arg(prefix)
        .stdin(Stdio::null())
        .stdout(Stdio::from(f))
        .stderr(Stdio::from(f2))
        .status()
        .context("could not run `neutron` (is the Neutron runtime installed?)")?;
    if !status.success() {
        bail!("`neutron prefix provision` exited with {status} (log: {})", log.display());
    }
    Ok(())
}

fn pct(done: u64, total: u64) -> u8 {
    if total == 0 {
        100
    } else {
        ((done.min(total) as f64 / total as f64) * 100.0) as u8
    }
}

fn dir_size(root: &Path) -> u64 {
    WalkDir::new(root)
        .into_iter()
        .flatten()
        .filter(|e| e.file_type().is_file())
        .filter_map(|e| e.metadata().ok())
        .map(|m| m.len())
        .sum()
}
