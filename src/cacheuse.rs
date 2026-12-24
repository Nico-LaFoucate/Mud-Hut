// SPDX-License-Identifier: Apache-2.0
//! Who is using a download-cache folder (`$XDG_CACHE_HOME/mudhut/<SAP>-<build>-<platform>`).
//!
//! The folders are named by product, not by prefix, so jobs in two prefixes share them: the same
//! app, or two apps with a common component (Camera Raw). Mud Hut's job locks are per prefix, and
//! the first job to finish used to delete packages the other was still installing from, or had
//! ready while it waited for an app to be closed.
//!
//! Two `flock`s per folder, in `<cache>/locks/` (beside the folders, since those are deleted):
//! - `<folder>.use`: shared, held by every job from its first download into the folder until it
//!   ends. A folder is deleted only by a job that can take it exclusively: the last one using it.
//! - `<folder>.write`: exclusive, held only while one component is downloaded into the folder. A
//!   second job waits, then finds the packages there.
//!
//! A job that installs from a kept download (`--source` naming a folder of the cache) holds its
//! `.use` lock too (`hold_source`), so another job's cleanup does not take it away.
//!
//! The kernel drops both when the process dies, so a crash never leaves a stale lock. A cache on a
//! disk that has no file locks (some network homes) is used without them, as it always was.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::output::Emitter;

/// An open lock file, unlocked explicitly when dropped (see state.rs `Held`).
pub struct Flock(File);

impl Drop for Flock {
    fn drop(&mut self) {
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

impl Flock {
    fn open(folder: &Path, kind: &str) -> Result<Flock> {
        let name = folder.file_name().context("a cache folder has a name")?.to_string_lossy();
        let dir = folder.with_file_name("locks");
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let path = dir.join(format!("{name}.{kind}"));
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("opening {}", path.display()))?;
        Ok(Flock(f))
    }

    /// `flock`; false when `op` has LOCK_NB and another job holds it.
    fn lock(&self, op: libc::c_int) -> Result<bool> {
        loop {
            if unsafe { libc::flock(self.0.as_raw_fd(), op) } == 0 {
                return Ok(true);
            }
            let e = std::io::Error::last_os_error();
            match e.kind() {
                std::io::ErrorKind::Interrupted => continue,
                std::io::ErrorKind::WouldBlock => return Ok(false),
                _ => return Err(e).context("locking the download cache"),
            }
        }
    }
}

/// Keep other jobs from deleting the cache folder that holds `source`, for as long as the answer
/// lives. None when `source` is not in the download cache, which is the usual case.
pub fn hold_source(source: &Path) -> Option<Flock> {
    hold_in(&crate::download::cache_root()?, source)
}

fn hold_in(cache: &Path, source: &Path) -> Option<Flock> {
    let cache = cache.canonicalize().ok()?;
    let source = source.canonicalize().ok()?;
    let folder = cache.join(source.strip_prefix(&cache).ok()?.components().next()?);
    let f = Flock::open(&folder, "use").ok()?;
    f.lock(libc::LOCK_SH).ok()?;
    // Deleted by the job that held it until now: there is nothing left to hold.
    source.exists().then_some(f)
}

/// The cache folders one job uses (cache folder -> its shared lock).
#[derive(Default)]
pub struct InUse(BTreeMap<PathBuf, Flock>);

impl InUse {
    /// Mark the cache folder of `products` in use until this job ends, without downloading into it.
    pub fn hold(&mut self, em: &Emitter, products: &Path) -> Result<()> {
        let folder = products.parent().context("a products dir is inside its cache folder")?;
        if !self.0.contains_key(folder) {
            let f = Flock::open(folder, "use")?;
            // Waits only while another job deletes the folder.
            if let Err(e) = f.lock(libc::LOCK_SH) {
                em.note(&format!("{e:#}; going on without a lock"));
            }
            self.0.insert(folder.to_path_buf(), f);
        }
        Ok(())
    }

    /// Start downloading a component into `products` (`<cache folder>/products`): marks the folder
    /// in use until this job ends, and waits while another job downloads into it. Keep the returned
    /// lock until the component is complete.
    pub fn begin(&mut self, em: &Emitter, products: &Path) -> Result<Flock> {
        self.hold(em, products)?;
        let folder = products.parent().context("a products dir is inside its cache folder")?;
        let w = Flock::open(folder, "write")?;
        let mut said = false;
        // An error is a disk without file locks (noted above): download without one.
        while !w.lock(libc::LOCK_EX | libc::LOCK_NB).unwrap_or(true) {
            if !said {
                em.progress("download", 0, "Another Mud Hut job is downloading the same packages. Waiting for it to finish.");
                said = true;
            }
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
        Ok(w)
    }

    /// Take over the folders of `other`, another app of the same job: one lock per folder.
    pub fn absorb(&mut self, other: InUse) {
        self.0.extend(other.0);
    }

    /// The job is done: delete the folders it used, except one another job is still using (that job
    /// deletes it when it ends) and one that holds a `keep` path, the user's own `--source`.
    pub fn remove(self, em: &Emitter, keep: &[PathBuf]) {
        let keep: Vec<PathBuf> = keep.iter().map(|k| k.canonicalize().unwrap_or_else(|_| k.clone())).collect();
        for (folder, used) in self.0 {
            let real = folder.canonicalize().unwrap_or_else(|_| folder.clone());
            if keep.iter().any(|k| k.starts_with(&real)) {
                continue;
            }
            // Our own shared lock becomes an exclusive one, or is given up.
            // On a disk without file locks nobody can be asked: delete, as before the locks.
            match used.lock(libc::LOCK_EX | libc::LOCK_NB).unwrap_or(true) {
                true => match std::fs::remove_dir_all(&folder) {
                    Ok(()) => em.note(&format!("removed the download cache {}", folder.display())),
                    Err(e) => em.note(&format!("could not remove {}: {e}", folder.display())),
                },
                false => em.note(&format!("kept the download cache {}: another job is using it", folder.display())),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cache(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("mudhut-cacheuse-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A job that has downloaded one package into the folder.
    fn job(products: &Path) -> InUse {
        let mut u = InUse::default();
        let w = u.begin(&Emitter::new(true), products).unwrap();
        std::fs::create_dir_all(products).unwrap();
        std::fs::write(products.join("Core.zip"), b"x").unwrap();
        drop(w);
        u
    }

    #[test]
    fn a_folder_another_job_uses_is_kept_until_that_job_is_done() {
        let d = cache("a");
        let (em, products) = (Emitter::new(true), d.join("PHSP-27.11.0.26-win64/products"));
        let (first, second) = (job(&products), job(&products));
        first.remove(&em, &[]);
        assert!(products.join("Core.zip").is_file(), "the other job still installs from it");
        second.remove(&em, &[]);
        assert!(!d.join("PHSP-27.11.0.26-win64").exists(), "the last one removes it");
        // And a later job starts over in it.
        job(&products).remove(&em, &[]);
        assert!(!products.exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn one_job_can_use_a_folder_for_two_apps() {
        let d = cache("b");
        let (em, products) = (Emitter::new(true), d.join("ACR-18.0-win64/products"));
        let mut u = job(&products);
        drop(u.begin(&em, &products).unwrap());
        u.remove(&em, &[]);
        assert!(!products.exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_kept_download_named_as_the_source_is_never_removed() {
        let d = cache("c");
        let products = d.join("PHSP-27.8.0.13-win64/products");
        job(&products).remove(&Emitter::new(true), &[d.join("elsewhere"), products.clone()]);
        assert!(products.join("Core.zip").is_file());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_kept_download_another_job_installs_from_is_not_removed_under_it() {
        let d = cache("e");
        let (em, products) = (Emitter::new(true), d.join("PHSP-27.8.0.13-win64/products"));
        let first = job(&products);
        let link = d.with_extension("link");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&products, &link).unwrap();
        let source = hold_in(&d, &link).expect("the source is in the cache");
        first.remove(&em, &[]);
        assert!(products.join("Core.zip").is_file(), "an install from this folder is still running");
        drop(source);
        job(&products).remove(&em, &[]);
        assert!(!products.exists());
        // Gone, or the user's own folder somewhere else: nothing to hold.
        assert!(hold_in(&d, &products).is_none());
        assert!(hold_in(&d.join("locks"), &d).is_none());
        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn two_apps_of_one_job_share_a_component_folder() {
        let d = cache("f");
        let products = d.join("ACR-18.0-win64/products");
        let mut all = InUse::default();
        all.absorb(job(&products));
        all.absorb(job(&products));
        all.remove(&Emitter::new(true), &[]);
        assert!(!products.exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_second_download_into_the_folder_waits_for_the_first() {
        let d = cache("d");
        let products = d.join("PHSP-27.11.0.26-win64/products");
        let mut first = InUse::default();
        let writing = first.begin(&Emitter::new(true), &products).unwrap();
        let p = products.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let t = std::thread::spawn(move || {
            let mut second = InUse::default();
            let _w = second.begin(&Emitter::new(true), &p).unwrap();
            tx.send(()).unwrap();
        });
        assert!(rx.recv_timeout(std::time::Duration::from_millis(400)).is_err(), "it must wait");
        drop(writing);
        rx.recv_timeout(std::time::Duration::from_secs(20)).expect("then it goes on");
        t.join().unwrap();
        let _ = std::fs::remove_dir_all(&d);
    }
}
