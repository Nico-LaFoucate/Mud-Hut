// SPDX-License-Identifier: Apache-2.0
//! `--method windows`: acquire by copying from an existing Windows install.
//!
//! Discovers the target app(s) + the shared Adobe runtime in the source tree and
//! returns them as an [`Acquisition`]; the shared `install::run` pipeline does the
//! staging + provisioning. No scratch dir — it stages straight from the source.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

use crate::catalog::{self, App};
use crate::install::{Acquisition, AppCopy};
use crate::source::{folder_name, Source};

pub fn acquire(source: Option<&Path>, app: Option<&str>, suite: bool) -> Result<Acquisition> {
    let source = source.context("--source is required for --method windows")?;
    let src = Source::discover(source)?;

    // Resolve the target apps.
    let targets: Vec<(App, PathBuf)> = if suite {
        catalog::apps()
            .into_iter()
            .filter_map(|a| src.app_dir(&a).map(|d| (a, d)))
            .collect()
    } else {
        let id = app.context("provide an app id (e.g. photoshop) or pass --suite")?;
        let a = catalog::find(id).with_context(|| format!("unknown app id: {id}"))?;
        let dir = src
            .app_dir(&a)
            .with_context(|| src.why_missing(&a))?;
        vec![(a, dir)]
    };
    if targets.is_empty() {
        bail!("no matching Adobe apps found in {}", src.root().display());
    }

    // The app dir(s) + the shared runtime, de-duplicated, relative to the source base.
    let base = src.root().to_path_buf();
    let mut item_srcs: Vec<PathBuf> = targets.iter().map(|(_, d)| d.clone()).collect();
    item_srcs.extend(src.shared_paths());
    item_srcs.sort();
    item_srcs.dedup();

    let notes = targets
        .iter()
        .map(|(a, d)| {
            let others: Vec<String> = src.app_dirs(a).iter().filter(|o| *o != d).map(|o| folder_name(o)).collect();
            let left = if others.is_empty() { String::new() } else { format!(" (not copied: {})", others.join(", ")) };
            format!("{}: copying \"{}\"{left}", a.name, folder_name(d))
        })
        .collect();
    let app_ids = targets.iter().map(|(a, _)| a.id.to_string()).collect();
    let apps = targets.into_iter().map(|(app, dir)| AppCopy { app, dir }).collect();

    Ok(Acquisition {
        source_desc: base.display().to_string(),
        base,
        item_srcs,
        app_ids,
        apps,
        notes,
        scratch: None,
    })
}
