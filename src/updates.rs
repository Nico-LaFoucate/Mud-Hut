// SPDX-License-Identifier: Apache-2.0
//! `mudhut check-updates`: which Adobe updates exist for the apps in one or more prefixes.
//!
//! Safe on a timer and beside open apps: it never runs wine and never writes into a prefix
//! (only under `$XDG_CACHE_HOME/mudhut/`). Offline is a status, not an error: the cached feed
//! answers, `online:false`, exit 0.
//!
//! Per installed app (see `inventory`), against every build Adobe's feed lists for its SAP code:
//! - `update`: an in-place update, i.e. a newer build with the SAME base version (Adobe's own
//!   identity for "the same product": Photoshop 27.8 -> 27.11, Premiere 26.3 -> 26.5.2,
//!   Lightroom Classic 15.4 -> 15.6): the newest one that is not blocked by the signed list
//!   (`verified`), which is what `mudhut update` takes.
//! - `new_major`: the newest build of a higher major with a different base (a new yearly
//!   version, installed beside the old one with `install --version`), blocked ones skipped.
//! - `blocked`: the builds newer than those two that are blocked, each with its reason.
//! - `installed.blocked_reason`: the installed build itself is blocked. Nothing is forced; `notes`
//!   says so with the way back, and `installed.rollback` whether `mudhut rollback` has one.
//! Legacy, kept so that a Collider up to 0.1.26 takes the newest build without a question:
//! `update.verified` and `new_major.verified` (always true), `newer_unverified` (always null).
//! A copy from Windows is never blocked (operator decision, 2026-10-16): with Windows' records it
//! updates like an HDPIM install, without them it is adopted first (`update.adopt:true`).

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{json, Value};

use crate::feed::Candidate;
use crate::feedcache::{self, Mode};
use crate::inventory::{InstalledApp, Managed};
use crate::output::Emitter;

/// Apps tied together by Dynamic Link; updating one suggests the others (`related`).
pub const DYNAMIC_LINK: &[&str] = &["premiere", "aftereffects", "mediaencoder", "audition"];

pub struct CheckOpts {
    pub prefixes: Vec<String>,
    pub all_prefixes: bool,
    pub apps: Vec<String>,
    pub max_age: Duration,
    pub refresh: bool,
    pub offline: bool,
    pub cached: bool,
}

/// The prefixes neutron knows (`neutron --json prefix list`), one authority for the list.
pub fn neutron_prefixes() -> Result<Vec<String>> {
    let out = std::process::Command::new("neutron")
        .args(["--json", "prefix", "list"])
        .stderr(std::process::Stdio::null())
        .output()
        .map_err(|_| crate::failure::Failure::new("neutron-missing", crate::failure::EX_DEP, "The `neutron` command was not found. Run `neutron setup`."))?;
    let v: Value = serde_json::from_slice(&out.stdout).map_err(|_| {
        crate::failure::Failure::new(
            "neutron-too-old",
            crate::failure::EX_DEP,
            "This version of Neutron cannot list its prefixes. Run `neutron update`, or pass --prefix.",
        )
    })?;
    Ok(v["prefixes"].as_array().map(|a| a.iter().filter_map(|p| p["path"].as_str().map(str::to_string)).collect()).unwrap_or_default())
}

/// The installed build and base an app should be compared from. With Adobe's record that is
/// the record; a copy without one is matched to the feed build it is (by its exe version, else
/// its codex version), which also gives its base.
pub fn installed_identity(a: &InstalledApp, cands: &[Candidate]) -> (Option<String>, Option<String>, Option<Candidate>) {
    if a.managed_by != Managed::AdoptNeeded {
        return (a.version.clone(), a.base.clone(), cands.iter().find(|c| a.version.as_deref().map(|v| crate::version::eq(v, &c.product_version)).unwrap_or(false)).cloned());
    }
    let by_exe = a.sources.exe_version.as_deref().and_then(|v| cands.iter().find(|c| crate::version::eq(v, &c.product_version)));
    let by_codex = a.codex.as_deref().and_then(|v| cands.iter().find(|c| c.feed_version == v));
    if let Some(c) = by_exe.or(by_codex) {
        return (Some(c.product_version.clone()), Some(c.base()), Some(c.clone()));
    }
    // Not in the feed any more: keep what is known; the base is the one shared by the builds of
    // the same major (or the only base the product has, as for Lightroom Classic's 8.3).
    let v = a.version.clone();
    let mut bases: Vec<String> = cands.iter().map(|c| c.base()).collect();
    bases.dedup();
    let base = if bases.len() == 1 {
        Some(bases[0].clone())
    } else {
        v.as_deref().and_then(|v| cands.iter().find(|c| crate::version::major(&c.product_version) == crate::version::major(v)).map(|c| c.base()))
    };
    (v, base, None)
}

/// Adobe installs yearly versions side by side, so a newer yearly version is offered once per app:
/// on its newest installed year, and not at all when that year is installed already.
fn newer_year_installed(apps: &[InstalledApp], a: &InstalledApp, v: &str) -> bool {
    apps.iter().any(|o| {
        o.sap == a.sap
            && (o.version.as_deref().map(|ov| crate::version::major(ov) > crate::version::major(v)).unwrap_or(false)
                || matches!((o.year, a.year), (Some(x), Some(y)) if x > y))
    })
}

/// Bytes an update to `target` downloads: every package of its plan whose version differs from
/// the installed one (full packages; deltas are not counted).
fn changed_bytes(target: &crate::feed::DownloadPlan, installed: &std::collections::BTreeMap<String, String>) -> u64 {
    target.packages.iter().filter(|p| installed.get(&p.name).map(|v| !crate::version::eq(v, &p.version)).unwrap_or(true)).map(|p| p.bytes).sum()
}

/// The plan options for updating `a`: a recorded install keeps exactly its recorded modules;
/// a copy without a record gets the default set (everything but the speech packs).
pub fn update_plan_opts(a: &InstalledApp) -> crate::feed::PlanOpts {
    match a.managed_by {
        Managed::AdoptNeeded => crate::feed::PlanOpts { language: a.language.clone(), ..Default::default() },
        _ => crate::feed::PlanOpts { only_modules: Some(a.modules.clone()), language: a.language.clone(), ..Default::default() },
    }
}

fn plan_for(ledger: &crate::ledger::Ledger, c: &Candidate, app_id: &str, opts: &crate::feed::PlanOpts, offline: bool) -> Option<crate::feed::DownloadPlan> {
    let (m, _) = feedcache::manifest(ledger, &c.build_guid, offline)?;
    // The language the app was installed in (Adobe's record), as Creative Cloud keeps it on update.
    Some(crate::feed::plan_with(&c.to_build(app_id), &m, opts.language.as_deref().unwrap_or("en_US"), opts))
}

/// Bytes of every dependency the build names (an update stages them all, unchanged ones too:
/// HDPIM uninstalls a dependency the request leaves out). None when a manifest is missing.
fn deps_bytes(ledger: &crate::ledger::Ledger, deps_doc: Option<&str>, t: &crate::feed::DownloadPlan, offline: bool) -> Option<u64> {
    if t.dependencies.is_empty() {
        return Some(0);
    }
    let doc = roxmltree::Document::parse(deps_doc?).ok()?;
    let mut total = 0;
    for d in &t.dependencies {
        let c = ["win64", "win32"].iter().find_map(|plat| {
            let all = crate::feed::candidates_from_doc(&doc, &d.sap, plat);
            all.iter().find(|c| !d.base_version.is_empty() && crate::version::eq(&c.base(), &d.base_version)).cloned().or_else(|| all.first().cloned())
        })?;
        total += plan_for(ledger, &c, &d.sap.to_lowercase(), &crate::feed::PlanOpts::default(), offline)?.total_bytes;
    }
    Some(total)
}

/// Download size for an update (None when a manifest is not available): the whole planned build
/// plus every dependency it names. Files already on disk under another build are reused when
/// the update runs, so the real download can be smaller.
pub fn download_bytes(ledger: &crate::ledger::Ledger, deps_doc: Option<&str>, a: &InstalledApp, target: &Candidate, adopt_from: Option<&Candidate>, offline: bool) -> Option<u64> {
    let t = plan_for(ledger, target, &a.id, &update_plan_opts(a), offline)?;
    let deps = deps_bytes(ledger, deps_doc, &t, offline)?;
    // HDPIM's update needs every package of the build in its download folder (unchanged ones
    // too), so the download is the whole planned build; packages already on disk under another
    // build are reused when the update runs.
    if a.managed_by == Managed::AdoptNeeded {
        // Adoption installs the copied build through Adobe's installer first (the whole build),
        // then updates it.
        let from = adopt_from?;
        if from.build_guid == target.build_guid {
            return Some(t.total_bytes + deps);
        }
        let f = plan_for(ledger, from, &a.id, &crate::feed::PlanOpts::default(), offline)?;
        let same: u64 = t.packages.iter().filter(|p| f.packages.iter().any(|q| q.path == p.path)).map(|p| p.bytes).sum();
        return Some(f.total_bytes + t.total_bytes - same + deps);
    }
    Some(t.total_bytes + deps)
}

/// Bytes of the packages whose version changed (what is new in the build).
pub fn changed_download_bytes(ledger: &crate::ledger::Ledger, a: &InstalledApp, target: &Candidate, offline: bool) -> Option<u64> {
    let t = plan_for(ledger, target, &a.id, &update_plan_opts(a), offline)?;
    Some(changed_bytes(&t, &a.packages))
}

/// The prefix's runtime ("11.10-130") from its stamp, or None when no installed runtime matches.
pub fn prefix_runtime(prefix: &Path) -> Option<String> {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from)?;
    let wine = crate::hdpim::runtime_for_prefix(&home, prefix)?;
    let root = wine.parent()?.parent()?;
    std::fs::read_to_string(root.join("NEUTRON_WINE_VERSION")).ok().map(|s| s.trim().to_string())
}

/// "11.10-130" >= "11.10-128".
pub fn runtime_at_least(have: &str, want: &str) -> bool {
    let k = |s: &str| -> Vec<u64> { s.split(['.', '-']).map(|p| p.parse().unwrap_or(0)).collect() };
    k(have) >= k(want)
}

/// Why a build cannot run on the prefix's runtime (`have`), if the list says so.
pub fn needs_runtime(list: &crate::verified::List, sap: &str, base: &str, build: &str, have: Option<&str>) -> Option<String> {
    let (min, have) = (list.min_runtime(sap, base, build)?, have?);
    (!runtime_at_least(have, min)).then(|| format!("This version needs a newer Neutron. Run `neutron update` first (it needs {min}, this prefix has {have})."))
}

/// The builds of `cands` a prefix with `iv` (base `base`) can go to.
struct Targets<'a> {
    /// Same base: an update.
    update: Option<&'a Candidate>,
    /// A newer yearly version.
    new_major: Option<&'a Candidate>,
    /// Newer than those, but blocked, newest first.
    blocked: Vec<&'a Candidate>,
}

fn targets<'a>(cands: &'a [Candidate], list: &crate::verified::List, iv: Option<&str>, base: Option<&str>) -> Targets<'a> {
    let (Some(v), Some(b)) = (iv, base) else { return Targets { update: None, new_major: None, blocked: vec![] } };
    let newer = |a: &str, b: &str| crate::version::cmp(a, b) == std::cmp::Ordering::Greater;
    let same = |c: &Candidate| crate::version::eq(&c.base(), b);
    let is_update = |c: &Candidate| same(c) && newer(&c.product_version, v);
    let is_major = |c: &Candidate| !same(c) && crate::version::major(&c.product_version) > crate::version::major(v);
    let first = |want: &dyn Fn(&Candidate) -> bool| {
        cands.iter().filter(|c| want(c) && list.blocks(c).is_none()).max_by(|x, y| crate::version::cmp(&x.product_version, &y.product_version))
    };
    let (update, new_major) = (first(&is_update), first(&is_major));
    let over = |c: &Candidate, t: Option<&Candidate>| t.is_none_or(|t| newer(&c.product_version, &t.product_version));
    let blocked = cands
        .iter()
        .filter(|c| list.blocks(c).is_some() && ((is_update(c) && over(c, update)) || (is_major(c) && over(c, new_major))))
        .collect();
    Targets { update, new_major, blocked }
}

/// What to tell a user whose installed build is blocked: the reason and the way back.
fn blocked_note(name: &str, version: &str, why: &str, update: Option<&str>, rollback: Option<&str>) -> String {
    let mut s = format!("{name} {} has a known problem on Neutron: {why}", crate::version::label(version));
    if let Some(u) = update {
        s += &format!(" Version {} is available.", crate::version::label(u));
    }
    if let Some(cmd) = rollback {
        s += &format!(" To go back to the version before: {cmd}");
    }
    s
}

/// One prefix of the check result.
fn check_prefix(
    prefix: &str,
    ledger: &crate::ledger::Ledger,
    docs: &std::collections::BTreeMap<String, String>,
    deps_doc: Option<&str>,
    verified: &crate::verified::Loaded,
    only: &[String],
    offline: bool,
) -> Value {
    let inv = match crate::inventory::inventory(prefix) {
        Ok(i) => i,
        Err(e) => return json!({"prefix": prefix, "ok": false, "error": format!("{e:#}"), "apps": []}),
    };
    if !inv.ok {
        return json!({"prefix": prefix, "ok": false, "error": inv.error, "apps_running": [], "update_in_progress": null, "last_update": null, "apps": []});
    }
    let p = Path::new(prefix);
    let busy = crate::busy::scan(p);
    let (running, last) = crate::state::report(p);
    let runtime = prefix_runtime(p);
    let state = crate::state::read_state(p);
    let copies = crate::snapshot::Copies::read(p);

    // Candidates per SAP, parsed once.
    let mut rows: Vec<(InstalledApp, Value)> = Vec::new();
    for a in inv.apps.iter().filter(|a| only.is_empty() || only.contains(&a.id)) {
        let platform = ledger.app(&a.id).map(|la| ledger.platform_for(la).to_string()).unwrap_or_else(|| "win64".into());
        let cands: Vec<Candidate> = docs
            .get(&platform)
            .and_then(|x| roxmltree::Document::parse(x).ok().map(|d| crate::feed::candidates_from_doc(&d, &a.sap, &platform)))
            .unwrap_or_default();
        let (iv, base, adopt_from) = installed_identity(a, &cands);
        let list = &verified.list;
        let t = targets(&cands, list, iv.as_deref(), base.as_deref());
        let mut update = Value::Null;
        if let Some(t) = t.update {
            // Open apps do not block: the update downloads while they run and then waits for them
            // to close (0.3.6; `apps_running` still names them).
            let blocked_reason: Option<String> = if running.is_some() {
                Some("An update is already running in this prefix.".into())
            } else if !busy.installers.is_empty() {
                Some("Adobe's installer is running in this prefix. Wait for it to finish.".into())
            } else if let Some(why) = crate::hdpim::stamp_problem(p) {
                Some(why)
            } else if runtime.is_none() {
                Some("This prefix's Neutron runtime is not installed. Run `neutron update` first.".into())
            } else {
                needs_runtime(list, &a.sap, &t.base(), &t.product_version, runtime.as_deref())
            };
            update = json!({
                "kind": "in_place",
                "to": t.product_version,
                "label": crate::version::label(&t.product_version),
                "verified": true, // legacy
                "download_bytes": download_bytes(ledger, deps_doc, a, t, adopt_from.as_ref(), offline),
                "changed_bytes": changed_download_bytes(ledger, a, t, offline),
                "can_update": blocked_reason.is_none(),
                "blocked_reason": blocked_reason,
                "adopt": a.managed_by == Managed::AdoptNeeded,
                // `update --all` leaves it out; naming the app still updates it.
                "went_back": state.went_back_from(&a.sap, &t.product_version),
            });
        }
        // Yearly versions of the app: Photoshop 28 is 2027 when the 27 here is 2026.
        let year_of = |c: &Candidate| {
            let v = iv.as_deref().map(crate::version::major)?;
            Some(a.year? as u64 + crate::version::major(&c.product_version) - v)
        };
        let newer_year = iv.as_deref().is_some_and(|v| newer_year_installed(&inv.apps, a, v));
        let new_major = t.new_major.filter(|_| !newer_year).map_or(Value::Null, |c| {
            let year = year_of(c);
            json!({
                "year": year,
                "to": c.product_version,
                "label": year.map(|y| y.to_string()).unwrap_or_else(|| crate::version::label(&c.product_version)),
                "major": crate::version::major(&c.product_version),
                "verified": true, // legacy
            })
        });
        let blocked: Vec<Value> = t
            .blocked
            .iter()
            .map(|c| (*c, base.as_deref().is_some_and(|b| crate::version::eq(&c.base(), b))))
            .filter(|(_, same)| *same || !newer_year)
            .map(|(c, same)| {
                json!({
                    "to": c.product_version, "label": crate::version::label(&c.product_version),
                    "year": if same { None } else { year_of(c) },
                    "reason": list.blocks(c).map(|b| b.why()),
                })
            })
            .collect();
        let here = iv.as_deref().zip(base.as_deref()).and_then(|(v, b)| list.blocked(&a.sap, b, v));
        // The way back from the installed build: the copies to put back, its own last, or why not.
        let (back, no_way) = match iv.as_deref().and_then(|v| copies.way_back(&a.id, &a.sap, v)) {
            Some(Ok(steps)) => (Some(steps), None),
            Some(Err(no)) => (None, Some(json!({"code": no.code, "apps": no.apps}))),
            // Mud Hut updated it to this build, but the copy is gone or was turned off.
            None => (None, iv.as_deref().filter(|v| state.updated_to(&a.id, v)).map(|_| json!({"code": "no-copy", "apps": []}))),
        };
        let own = back.as_ref().and_then(|s| s.last()).map(|(_, m)| m);
        let along: Vec<Value> = back.iter().flat_map(|s| &s[..s.len() - 1]).map(|(_, m)| {
            let mut j = crate::update::step_json(m);
            j["year"] = json!(inv.apps.iter().find(|x| x.sap == m.sap && x.version.as_deref().zip(m.to.as_deref()).is_some_and(|(x, t)| crate::version::major(x) == crate::version::major(t))).and_then(|x| x.year));
            j
        }).collect();
        let mut notes = a.notes.clone();
        if let (Some(b), Some(v)) = (here, &iv) {
            let cmd = own.map(|m| format!("mudhut rollback --prefix '{prefix}' --snapshot {}{}", m.id, if along.is_empty() { "" } else { " --with-later" }));
            notes.push(blocked_note(&a.name, v, b.why(), t.update.map(|c| c.product_version.as_str()), cmd.as_deref()));
        }
        if iv.is_none() || base.is_none() {
            notes.push("The installed version could not be matched to one Adobe offers, so updates cannot be checked.".into());
        }
        let row = json!({
            "id": a.id, "name": a.name, "sap": a.sap,
            "installed": {
                "version": iv, "base": base, "year": a.year, "managed_by": a.managed_by,
                "label": iv.as_deref().map(crate::version::label), "dir": a.dir,
                "blocked_reason": here.map(|b| b.why()), "rollback": own.is_some(),
                // What `mudhut rollback --snapshot ID --with-later` puts back over it, now, and the
                // apps updated after it, which go back first.
                "rollback_to": own.map(|m| json!({
                    "version": m.from, "label": m.from.as_deref().map(crate::version::label),
                    "snapshot": m.id, "updated_at": m.created, "with": along,
                })),
                // It was updated and cannot go back: a short code, and the apps in the way.
                "rollback_blocked": no_way,
            },
            "update": update,
            "newer_unverified": null, // legacy
            "new_major": new_major,
            "blocked": blocked,
            "related": [],
            "notes": notes,
        });
        rows.push((a.clone(), row));
    }
    // Dynamic Link partners in this prefix that also have an update.
    let with_update: Vec<String> = rows.iter().filter(|(_, r)| !r["update"].is_null()).map(|(a, _)| a.id.clone()).collect();
    let apps: Vec<Value> = rows
        .into_iter()
        .map(|(a, mut r)| {
            if DYNAMIC_LINK.contains(&a.id.as_str()) {
                let rel: Vec<&String> = with_update.iter().filter(|id| *id != &a.id && DYNAMIC_LINK.contains(&id.as_str())).collect();
                r["related"] = json!(rel);
            }
            r
        })
        .collect();
    json!({
        "prefix": prefix,
        "ok": true,
        "apps_running": busy.apps,
        "update_in_progress": running,
        "last_update": last,
        "runtime": runtime,
        "apps": apps,
    })
}

pub fn cmd_check_updates(em: &Emitter, o: CheckOpts) -> Result<()> {
    let mut prefixes = o.prefixes.clone();
    if o.all_prefixes {
        prefixes.extend(neutron_prefixes()?);
    }
    if prefixes.is_empty() {
        if !o.all_prefixes {
            anyhow::bail!("pass --prefix (repeatable) or --all-prefixes");
        }
        // No Neutron prefixes yet: nothing is installed, so there is nothing to check and no reason to ask Adobe.
        if !em.is_json() {
            outln!("No Neutron prefixes found.");
        }
        em.result(&json!({ "ok": true, "schema": 1, "checked_at": crate::clock::now(), "prefixes": [] }));
        return Ok(());
    }
    let offline = o.offline || o.cached;
    let mode = if offline { Mode::Offline } else if o.refresh { Mode::Refresh } else { Mode::Normal };
    let ledger = crate::ledger::Ledger::load_quick(em, offline).context("loading the download ledger")?;
    let verified = crate::verified::load(offline);

    // One feed per platform the apps use.
    let mut platforms: Vec<String> = ledger.apps.values().map(|a| ledger.platform_for(a).to_string()).collect();
    platforms.sort();
    platforms.dedup();
    let mut docs = std::collections::BTreeMap::new();
    let (mut online, mut from_cache, mut feed_error, mut fetched_at) = (true, false, None::<String>, None::<u64>);
    let mut feed_error_detail = None::<String>;
    for plat in &platforms {
        let f = feedcache::feed(&ledger, plat, o.max_age, mode);
        online &= f.online;
        from_cache |= f.from_cache;
        if feed_error.is_none() {
            feed_error = f.error.clone();
            feed_error_detail = f.error_detail.clone();
        }
        fetched_at = match (fetched_at, f.fetched_at) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        if let Some(x) = f.xml {
            docs.insert(plat.clone(), x);
        }
    }
    // The shared components (Camera Raw, CCX, ...) are listed in the 32/64-bit feed.
    let deps_feed = feedcache::feed(&ledger, "win32,win64", o.max_age, mode);
    let now = crate::clock::now_secs();
    let next = match (online, fetched_at) {
        (true, Some(t)) => t + o.max_age.as_secs().max(60),
        _ => now + o.max_age.as_secs().clamp(60, 3600),
    };
    let rows: Vec<Value> = prefixes.iter().map(|p| check_prefix(p, &ledger, &docs, deps_feed.xml.as_deref(), &verified, &o.apps, offline)).collect();

    if !em.is_json() {
        if let Some(e) = &feed_error {
            outln!("{e}");
        }
        for r in &rows {
            outln!("{}", r["prefix"].as_str().unwrap_or(""));
            if let Some(e) = r["error"].as_str() {
                outln!("  {e}");
            }
            for a in r["apps"].as_array().into_iter().flatten() {
                let inst = a["installed"]["label"].as_str().unwrap_or("?");
                let up = &a["update"];
                let line = if up.is_null() {
                    "up to date".to_string()
                } else {
                    format!(
                        "{} available{}",
                        up["label"].as_str().unwrap_or(""),
                        match (up["blocked_reason"].as_str(), up["went_back"] == true) {
                            (Some(b), _) => format!(" — {b}"),
                            (None, true) => format!(" — you went back from it, so --all leaves it out (mudhut update {} installs it)", a["id"].as_str().unwrap_or("")),
                            _ => String::new(),
                        }
                    )
                };
                let major = a["new_major"]["label"].as_str().map(|l| format!("; {} {l} is out", a["name"].as_str().unwrap_or(""))).unwrap_or_default();
                outln!("  {:<16} {:<10} {line}{major}", a["id"].as_str().unwrap_or(""), inst);
                for b in a["blocked"].as_array().into_iter().flatten() {
                    outln!("  {:<16} {} is skipped: it has a known problem on Neutron: {}", "", b["label"].as_str().unwrap_or(""), b["reason"].as_str().unwrap_or(""));
                }
                for n in a["notes"].as_array().into_iter().flatten().filter_map(|n| n.as_str()) {
                    outln!("  {:<16} {n}", "");
                }
            }
        }
    }
    em.result(&json!({
        "ok": true,
        "schema": 1,
        "checked_at": crate::clock::now(),
        // When Adobe's product list was last fetched from Adobe (this run or an earlier one);
        // Collider shows it as "Last checked".
        "feed": {
            "fetched_at": fetched_at.map(crate::clock::rfc3339),
            "source": if from_cache { "cache" } else { "network" },
        },
        "online": online,
        "feed_error": feed_error,
        "feed_error_detail": feed_error_detail,
        "from_cache": from_cache,
        "next_check_after": crate::clock::rfc3339(next),
        "verified_list": verified,
        "policy": "newest",
        "prefixes": rows,
    }));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(v: &str, base: &str) -> Candidate {
        Candidate { sap: "FLPR".into(), feed_version: crate::version::label(v), product_version: v.into(), base_version: Some(base.into()), build_guid: format!("g{v}"), platform: "win64".into() }
    }

    fn adopt_app(exe: Option<&str>, codex: &str) -> InstalledApp {
        InstalledApp {
            id: "animate".into(), name: "Animate".into(), sap: "FLPR".into(), dir: "Adobe Animate 2024".into(),
            install_dir: "/x".into(), exe: None, year: Some(2024), version: Some(codex.into()), exact: false,
            codex: Some(codex.into()), base: None, build_guid: None, managed_by: Managed::AdoptNeeded, consistent: true,
            sources: crate::inventory::Sources { exe_version: exe.map(str::to_string), amt_codex: Some(codex.into()), ..Default::default() },
            packages: Default::default(), modules: vec![], language: None, notes: vec![],
        }
    }

    #[test]
    fn a_copy_without_records_is_matched_to_its_feed_build() {
        let cands = vec![cand("24.0.15.5", "24.0"), cand("24.0.10.14", "24.0"), cand("23.0.17.4", "23.0")];
        // by codex (AMT "24.0.10" = feed version "24.0.10")
        let (v, b, from) = installed_identity(&adopt_app(None, "24.0.10"), &cands);
        assert_eq!((v.as_deref(), b.as_deref()), (Some("24.0.10.14"), Some("24.0")));
        assert_eq!(from.unwrap().build_guid, "g24.0.10.14");
        // by exe version (zero-padding differences are equal)
        let (v, _, _) = installed_identity(&adopt_app(Some("24.0.10.14"), "x"), &cands);
        assert_eq!(v.as_deref(), Some("24.0.10.14"));
    }

    #[test]
    fn a_newer_year_already_installed_is_not_offered_again() {
        let mut y2025 = adopt_app(None, "25.6.6");
        (y2025.year, y2025.version) = (Some(2025), Some("25.6.6.005".into()));
        let mut y2026 = adopt_app(None, "26.5");
        (y2026.year, y2026.version) = (Some(2026), Some("26.5.0.82".into()));
        let apps = vec![y2025.clone(), y2026.clone()];
        assert!(newer_year_installed(&apps, &y2025, "25.6.6.005"));
        assert!(!newer_year_installed(&apps, &y2026, "26.5.0.82"));
        // Another app's newer year does not count.
        let mut other = y2026.clone();
        other.sap = "AUDT".into();
        assert!(!newer_year_installed(&[y2025.clone(), other], &y2025, "25.6.6.005"));
    }

    /// `check_prefix` on a prefix with one Photoshop 2026 (`installed`), against a feed with 2026 and
    /// 2027 builds and the builds list `phsp`.
    fn photoshop_row(name: &str, installed: &str, phsp: &str, updated_from: Option<&str>) -> Value {
        photoshop_row_in(name, installed, phsp, updated_from, None)
    }

    fn photoshop_row_in(name: &str, installed: &str, phsp: &str, updated_from: Option<&str>, went_back: Option<&str>) -> Value {
        let p = std::env::temp_dir().join(format!("mudhut-check-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        let dir = p.join("drive_c/Program Files/Adobe/Adobe Photoshop 2026");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Photoshop.exe"), b"exe").unwrap();
        let record = [("BaseVersion", "27.0"), ("BuildVersion", installed), ("InstallDir", "C:\\Program Files\\Adobe"),
                      ("AppLaunch", "[INSTALLDIR]\\Adobe Photoshop 2026\\Photoshop.exe")];
        crate::hdpimdb::tests::make_db(&p.join(crate::hdpimdb::DB_REL), &[("PHSP", &crate::version::label(installed), &record, &[])]);
        if let Some(from) = updated_from {
            let scope = crate::snapshot::scope(&p, "drive_c/Program Files/Adobe/Adobe Photoshop 2026", None, &[]);
            let (d, mut m) = crate::snapshot::create(&p, "photoshop", "PHSP", Some(from), Some(installed), scope).unwrap();
            crate::snapshot::commit(&p, &d, &mut m).unwrap();
        }
        if let Some(b) = went_back {
            let mut st = crate::state::State::default();
            st.add_went_back("photoshop", "PHSP", b);
            crate::state::write_state(&p, &st).unwrap();
        }
        let ledger = crate::ledger::Ledger::load_quick(&Emitter::new(true), true).unwrap();
        let platform = ledger.platform_for(ledger.app("photoshop").unwrap()).to_string();
        let products: String = [("28.0.0.20", "28.0"), ("27.11.2.48", "27.0"), ("27.11.1.21", "27.0"), ("27.11.0.26", "27.0")]
            .iter()
            .map(|(b, base)| format!(r#"<product id="PHSP" version="{}"><platforms><platform id="{platform}"><languageSet productVersion="{b}" baseVersion="{base}" buildGuid="test-{b}"/></platform></platforms></product>"#, crate::version::label(b)))
            .collect();
        let docs = [(platform, format!("<products>{products}</products>"))].into();
        let list = serde_json::from_str(&format!(r#"{{"schema":1,"serial":9,"apps":{{"PHSP":{phsp}}}}}"#)).unwrap();
        let loaded = crate::verified::Loaded { list, source: "bundled".into(), serial: 9, signature: "valid".into(), draft: false, rejected: vec![] };
        let r = check_prefix(p.to_str().unwrap(), &ledger, &docs, None, &loaded, &[], true);
        let _ = std::fs::remove_dir_all(&p);
        assert_eq!(r["apps"].as_array().map(Vec::len), Some(1), "{r}");
        r["apps"][0].clone()
    }

    #[test]
    fn the_newest_build_is_the_update_and_an_older_collider_reads_it_as_tested() {
        let r = photoshop_row("newest", "27.11.0.26", r#"{"27.0":{"verified":[{"build":"27.11.1.21"}]}}"#, None);
        assert_eq!((r["update"]["to"].as_str(), r["update"]["label"].as_str()), (Some("27.11.2.48"), Some("27.11.2")));
        assert_eq!((r["new_major"]["to"].as_str(), r["new_major"]["year"].as_u64(), r["new_major"]["major"].as_u64()), (Some("28.0.0.20"), Some(2027), Some(28)));
        assert_eq!(r["blocked"], json!([]));
        assert_eq!((&r["installed"]["blocked_reason"], &r["notes"]), (&Value::Null, &json!([])));
        // Collider 0.1.26 asks before a build that is not "verified", and offers "newer_unverified" beside it.
        assert_eq!((&r["update"]["verified"], &r["new_major"]["verified"], &r["newer_unverified"]), (&json!(true), &json!(true), &Value::Null));
    }

    #[test]
    fn a_blocked_newest_build_is_not_the_update() {
        let list = r#"{"27.0":{"blocked":[{"build":"27.11.2.48","reason":"It crashes at start."}]},"28.0":{"blocked":[{"build":"28.0.0.20","reason":"No window."}]}}"#;
        let r = photoshop_row("blocked", "27.11.0.26", list, None);
        assert_eq!(r["update"]["to"], "27.11.1.21");
        assert_eq!(r["new_major"], Value::Null);
        assert_eq!(r["blocked"], json!([
            {"to": "28.0.0.20", "label": "28.0", "year": 2027, "reason": "No window."},
            {"to": "27.11.2.48", "label": "27.11.2", "year": null, "reason": "It crashes at start."},
        ]));
        // Nothing else to go to: no update, and still the reason.
        let r = photoshop_row("blocked-only", "27.11.1.21", list, None);
        assert_eq!((&r["update"], r["blocked"].as_array().map(Vec::len)), (&Value::Null, Some(2)));
    }

    #[test]
    fn a_prefix_on_a_blocked_build_gets_the_reason_and_the_way_back() {
        let list = r#"{"27.0":{"blocked":[{"build":"27.11.1.21","reason":"It crashes at start."}]}}"#;
        let r = photoshop_row("on-blocked", "27.11.1.21", list, Some("27.11.0.26"));
        assert_eq!((&r["installed"]["blocked_reason"], &r["installed"]["rollback"]), (&json!("It crashes at start."), &json!(true)));
        let notes = r["notes"].as_array().unwrap();
        assert_eq!(notes.len(), 1, "once: {notes:?}");
        let n = notes[0].as_str().unwrap();
        assert!(n.starts_with("Photoshop 27.11.1 has a known problem on Neutron: It crashes at start. Version 27.11.2 is available. To go back"), "{n}");
        assert!(n.contains(&format!("--snapshot {}", r["installed"]["rollback_to"]["snapshot"].as_str().unwrap())), "{n}");
        assert!(n.contains("mudhut rollback --prefix '/"), "{n}");
        // The kept copy is of another update, or there is none: no way back is named.
        let r = photoshop_row("on-blocked-no-copy", "27.11.1.21", list, None);
        assert_eq!(r["installed"]["rollback"], false);
        assert!(!r["notes"][0].as_str().unwrap().contains("rollback"));
    }

    #[test]
    fn every_app_with_a_usable_copy_names_the_version_to_go_back_to() {
        let r = photoshop_row("way-back", "27.11.1.21", "{}", Some("27.11.0.26"));
        let to = &r["installed"]["rollback_to"];
        assert_eq!((&r["installed"]["rollback"], &to["version"], &to["label"]), (&json!(true), &json!("27.11.0.26"), &json!("27.11")));
        assert!(to["snapshot"].is_string() && to["updated_at"].is_string(), "{to}");
        assert_eq!((&to["with"], &r["installed"]["rollback_blocked"]), (&json!([]), &Value::Null));
        assert_eq!((&r["notes"], &r["update"]["went_back"]), (&json!([]), &json!(false)));
        let r = photoshop_row("no-way-back", "27.11.1.21", "{}", None);
        assert_eq!((&r["installed"]["rollback"], &r["installed"]["rollback_to"]), (&json!(false), &Value::Null));
        assert_eq!(r["installed"]["rollback_blocked"], Value::Null, "never updated here: nothing to say");
        // After going back, that build is still the update, marked; a newer one is not.
        let r = photoshop_row_in("went-back", "27.11.1.21", "{}", None, Some("27.11.2.48"));
        assert_eq!((&r["update"]["to"], &r["update"]["went_back"]), (&json!("27.11.2.48"), &json!(true)));
        let r = photoshop_row_in("went-back-older", "27.11.0.26", "{}", None, Some("27.11.1.21"));
        assert_eq!((&r["update"]["to"], &r["update"]["went_back"]), (&json!("27.11.2.48"), &json!(false)));
    }

    #[test]
    fn a_needed_runtime_is_named_without_a_verified_entry() {
        let l: crate::verified::List = serde_json::from_str(r#"{"schema":1,"serial":9,"apps":{"PHSP":{"28.0":{"min_runtime":"11.10-240"}}}}"#).unwrap();
        let why = needs_runtime(&l, "PHSP", "28.0", "28.1.0.12", Some("11.10-238")).expect("too old");
        assert!(why.contains("neutron update") && why.contains("11.10-240"), "{why}");
        assert_eq!(needs_runtime(&l, "PHSP", "28.0", "28.1.0.12", Some("11.10-240")), None);
        assert_eq!(needs_runtime(&l, "PHSP", "27.0", "27.11.0.26", Some("11.10-98")), None);
    }

    #[test]
    fn runtime_order() {
        assert!(runtime_at_least("11.10-130", "11.10-128"));
        assert!(!runtime_at_least("11.10-61", "11.10-128"));
        assert!(runtime_at_least("11.11-1", "11.10-130"));
    }

    /// Neutron Discussion #68: an After Effects that already has Cinema 4D keeps it through an update. The record
    /// HDPIM writes for an install with every module names AEFT-maxon; the update plan must download its package.
    #[test]
    fn an_update_of_a_recorded_after_effects_with_cinema_4d_keeps_it() {
        let m: crate::feed::Manifest = serde_json::from_str(r#"{
          "Name":"After Effects","SAPCode":"AEFT","ProductVersion":"26.5.0.89","BaseVersion":"26.0",
          "Packages":{"Package":[
            {"Type":"core","PackageName":"AdobeAfterEffects26AllTrial","DownloadSize":3000,"Path":"/a/core.zip","PackageVersion":"26.5.0.89"},
            {"Type":"non-core","PackageName":"AdobeAfterEffects26AllTrial-ObjectMask","DownloadSize":600,"Path":"/a/om.zip","PackageVersion":"26.5.0.89"},
            {"Type":"non-core","PackageName":"AdobeAfterEffects26AllTrial_maxon","DownloadSize":517,"Path":"/a/maxon.zip","PackageVersion":"26.5.0.89"}
          ]},
          "Modules":{"Module":[
            {"Id":"AEFT-ObjectMask","DeploymentType":"Deferred","ReferencePackages":{"ReferencePackage":["AdobeAfterEffects26AllTrial-ObjectMask"]}},
            {"Id":"AEFT-maxon","DeploymentType":"Deferred","RequiresUserConsent":true,"ReferencePackages":{"ReferencePackage":["AdobeAfterEffects26AllTrial_maxon"]}}
          ]}
        }"#).unwrap();
        let build = crate::feed::Build { app_id: "aftereffects".into(), sap: "AEFT".into(), feed_version: "26.5".into(),
            product_version: "26.5.0.89".into(), platform: "win64".into(), build_guid: "g".into(), offers: vec![] };
        let mut ae = adopt_app(None, "26.3");
        (ae.id, ae.sap, ae.managed_by) = ("aftereffects".into(), "AEFT".into(), Managed::Hdpim);
        let names = |ae: &InstalledApp| -> Vec<String> {
            crate::feed::plan_with(&build, &m, "en_US", &update_plan_opts(ae)).packages.into_iter().map(|p| p.name).collect()
        };
        ae.modules = vec!["AEFT-ObjectMask".into(), crate::feed::CINEMA_4D_MODULE.into()];
        assert!(names(&ae).iter().any(|n| n == "AdobeAfterEffects26AllTrial_maxon"), "{:?}", names(&ae));
        ae.modules = vec!["AEFT-ObjectMask".into()];   // after `mudhut remove cinema-4d`
        assert!(!names(&ae).iter().any(|n| n.ends_with("_maxon")), "{:?}", names(&ae));
    }
}
