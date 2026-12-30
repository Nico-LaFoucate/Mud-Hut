// SPDX-License-Identifier: Apache-2.0
//! The builds list: which Adobe builds have a known problem on Neutron (`blocked`), which need a
//! newer runtime (`min_runtime`), and which Creative Cloud package to install with (`accc`).
//! `ledger/verified.json`, signed with Ed25519 in minisign's format (`verified.json.minisig`); the
//! public key (`ledger/verified.pub`) is compiled in.
//!
//! Users get Adobe's newest build, with no word about whether Neutron tested it (the owner's
//! decision, 2026-12-29; it replaces the "hold" policy of C70 and C110). The list is the emergency
//! stop: a blocked build is skipped, and the newest one that is not blocked is taken. Its
//! `verified` entries no longer decide which build is offered; only their `min_runtime` counts.
//!
//! Load order, highest serial wins among the lists whose signature checks out:
//! the network copy (`$MUDHUT_VERIFIED_URL`, else the published raw GitHub file; one short try,
//! skipped offline), the cached copy (`$XDG_CACHE_HOME/mudhut/verified.json`), and the copy
//! compiled into this binary (the floor). A list with a bad or missing signature, or with a lower
//! serial than one already seen, is never used: it can neither block a build nor lift a block.
//!
//! A runtime a build needs is also needed by every later build of the same base version, so a new
//! Adobe release needs no entry of its own. It is written per base (`min_runtime`), per build
//! (`runtimes`), or in a `verified` entry.
//!
//! Format:
//! ```json
//! {"schema":1,"serial":3,"updated":"…","draft":false,
//!  "accc":{"version":"6.11.0.478.6","url":"https://ccmdls.adobe.com/…/ACCCx6_11_0_478_6.zip","md5":"…"},
//!  "apps":{"PHSP":{"27.0":{"verified":[{"build":"27.11.0.26","build_guid":"…","min_runtime":"11.10-130",
//!                                        "date":"2026-10-16","source":"…"}],
//!                         "min_runtime":"11.10-130",
//!                         "runtimes":[{"build":"27.12.0.9","min_runtime":"11.10-206"}],
//!                         "blocked":[{"build":"27.12.0.3","reason":"…","issue":"…"}]}}}}
//! ```

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};

const BUNDLED: &str = include_str!("../ledger/verified.json");
const BUNDLED_SIG: &str = include_str!("../ledger/verified.json.minisig");
const PUBLIC_KEY: &str = include_str!("../ledger/verified.pub");
const DEFAULT_URL: &str = "https://raw.githubusercontent.com/Nico-LaFoucate/Mud-Hut/main/ledger/verified.json";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Entry {
    pub build: String,
    #[serde(default)]
    pub build_guid: Option<String>,
    #[serde(default)]
    pub min_runtime: Option<String>,
    #[serde(default)]
    pub date: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Blocked {
    pub build: String,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub issue: Option<String>,
}

impl Blocked {
    /// The reason as a sentence, also when the list gives none.
    pub fn why(&self) -> &str {
        if self.reason.trim().is_empty() { "It does not work yet." } else { self.reason.trim() }
    }
}

/// The Creative Cloud package (ACCCx) Mud Hut installs with: Adobe's installer engine and desktop
/// components. Named here so a newer one, once clean-room tested, reaches every Mud Hut without a
/// Mud Hut release (his call, 2026-10-25); `download::accc_pin` falls back to the one compiled in.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Accc {
    pub version: String,
    /// Adobe's own address for the zip (https on *.adobe.com, or it is not used).
    pub url: String,
    pub md5: String,
    #[serde(default)]
    pub date: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Base {
    #[serde(default)]
    pub verified: Vec<Entry>,
    #[serde(default)]
    pub blocked: Vec<Blocked>,
    /// The oldest runtime for every build of this base.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_runtime: Option<String>,
    /// The oldest runtime from a build on. A Mud Hut older than this field ignores both.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub runtimes: Vec<Runtime>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Runtime {
    pub build: String,
    pub min_runtime: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct List {
    pub schema: u32,
    pub serial: u64,
    #[serde(default)]
    pub updated: String,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub default_policy: String,
    /// The Creative Cloud package to install with (absent: the one compiled in). A Mud Hut older
    /// than 0.3.6 ignores this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accc: Option<Accc>,
    /// SAP code -> base version -> builds.
    #[serde(default)]
    pub apps: BTreeMap<String, BTreeMap<String, Base>>,
}

/// The list in use and where it came from (the contract's `verified_list` object).
#[derive(Debug, Clone, Serialize)]
pub struct Loaded {
    #[serde(skip)]
    pub list: List,
    /// "network" | "cache" | "bundled".
    pub source: String,
    pub serial: u64,
    /// "valid" for the list in use. ("invalid" only if even the bundled copy failed, a build bug;
    /// then nothing is blocked.)
    pub signature: String,
    pub draft: bool,
    /// A copy that was turned down, and why ("network: bad signature", "network: older serial").
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub rejected: Vec<String>,
}

fn public_key() -> Option<minisign_verify::PublicKey> {
    minisign_verify::PublicKey::decode(PUBLIC_KEY).ok()
}

/// Parse `json` if `sig` is a valid signature of exactly those bytes by the compiled-in key.
pub fn check(json: &[u8], sig: &str) -> Result<List, String> {
    let pk = public_key().ok_or("the public key compiled into Mud Hut is unreadable")?;
    let s = minisign_verify::Signature::decode(sig).map_err(|e| format!("unreadable signature ({e})"))?;
    pk.verify(json, &s, false).map_err(|e| format!("bad signature ({e})"))?;
    serde_json::from_slice::<List>(json).map_err(|e| format!("unreadable list ({e})"))
}

fn cache_paths() -> Option<(PathBuf, PathBuf)> {
    let d = crate::download::xdg_dir("XDG_CACHE_HOME", ".cache").ok()?.join("mudhut");
    Some((d.join("verified.json"), d.join("verified.json.minisig")))
}

fn fetch(url: &str) -> Result<Vec<u8>, String> {
    if let Some(path) = url.strip_prefix("file://") {
        return std::fs::read(path).map_err(|e| e.to_string());
    }
    let agent = crate::net::quick_agent(Duration::from_secs(5), Duration::from_secs(15));
    let resp = agent
        .get(url)
        .set("User-Agent", crate::ledger::MUDHUT_USER_AGENT)
        .call()
        .map_err(|e| e.to_string())?;
    let mut b = Vec::new();
    use std::io::Read;
    resp.into_reader().take(4 << 20).read_to_end(&mut b).map_err(|e| e.to_string())?;
    Ok(b)
}

/// Load the best list. `offline`: never touch the network.
pub fn load(offline: bool) -> Loaded {
    let url = std::env::var("MUDHUT_VERIFIED_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
    load_with(offline, cache_paths(), &url)
}

fn load_with(offline: bool, cache: Option<(PathBuf, PathBuf)>, url: &str) -> Loaded {
    let mut rejected = Vec::new();
    let mut best: Option<(List, &'static str)> = None;
    let consider = |l: List, src: &'static str, best: &mut Option<(List, &'static str)>, rejected: &mut Vec<String>| {
        match best {
            Some((b, _)) if l.serial < b.serial => rejected.push(format!("{src}: older serial {} than {}", l.serial, b.serial)),
            Some((b, _)) if l.serial == b.serial => {}
            _ => *best = Some((l, src)),
        }
    };
    match check(BUNDLED.as_bytes(), BUNDLED_SIG) {
        Ok(l) => consider(l, "bundled", &mut best, &mut rejected),
        Err(e) => rejected.push(format!("bundled: {e}")),
    }
    if let Some((cj, cs)) = &cache {
        if let (Ok(j), Ok(s)) = (std::fs::read(cj), std::fs::read_to_string(cs)) {
            match check(&j, &s) {
                Ok(l) => consider(l, "cache", &mut best, &mut rejected),
                Err(e) => rejected.push(format!("cache: {e}")),
            }
        }
    }
    if !offline {
        match (fetch(url), fetch(&format!("{url}.minisig"))) {
            (Ok(j), Ok(s)) => match check(&j, &String::from_utf8_lossy(&s)) {
                Ok(l) => {
                    let newer = best.as_ref().map(|(b, _)| l.serial > b.serial).unwrap_or(true);
                    if newer {
                        if let Some((cj, cs)) = &cache {
                            if let Some(d) = cj.parent() {
                                let _ = std::fs::create_dir_all(d);
                            }
                            let _ = std::fs::write(cj, &j);
                            let _ = std::fs::write(cs, &s);
                        }
                    }
                    consider(l, "network", &mut best, &mut rejected);
                }
                Err(e) => rejected.push(format!("network: {e}")),
            },
            // Unreachable or not published (the repository is private until hardware tests): not
            // a rejection, just no network copy.
            _ => {}
        }
    }
    match best {
        Some((list, src)) => Loaded {
            source: src.to_string(),
            serial: list.serial,
            signature: "valid".into(),
            draft: list.draft,
            list,
            rejected,
        },
        None => Loaded { list: List::default(), source: "bundled".into(), serial: 0, signature: "invalid".into(), draft: false, rejected },
    }
}

impl List {
    fn base(&self, sap: &str, base: &str) -> Option<&Base> {
        self.apps.get(sap)?.iter().find(|(b, _)| crate::version::eq(b, base)).map(|(_, v)| v)
    }
    /// The oldest runtime `build` runs on, if the list names one: the highest of its base's and of
    /// every entry for this build or an earlier one.
    pub fn min_runtime(&self, sap: &str, base: &str, build: &str) -> Option<&str> {
        let b = self.base(sap, base)?;
        let from = |x: &str| crate::version::cmp(x, build) != std::cmp::Ordering::Greater;
        let verified = b.verified.iter().filter(|e| from(&e.build)).filter_map(|e| e.min_runtime.as_deref());
        let named = b.runtimes.iter().filter(|r| from(&r.build)).map(|r| r.min_runtime.as_str());
        b.min_runtime.as_deref().into_iter().chain(verified).chain(named).reduce(|x, y| if crate::updates::runtime_at_least(x, y) { x } else { y })
    }
    pub fn blocked(&self, sap: &str, base: &str, build: &str) -> Option<&Blocked> {
        self.base(sap, base)?.blocked.iter().find(|e| crate::version::eq(&e.build, build))
    }
    pub fn blocks(&self, c: &crate::feed::Candidate) -> Option<&Blocked> {
        self.blocked(&c.sap, &c.base(), &c.product_version)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bundled_list_is_signed_by_the_compiled_in_key() {
        let l = check(BUNDLED.as_bytes(), BUNDLED_SIG).expect("bundled list must verify");
        assert!(l.serial >= 1);
        assert!(l.accc.is_some() && l.apps.contains_key("PHSP"));
    }

    #[test]
    fn a_runtime_can_be_required_without_a_verified_entry() {
        let l: List = serde_json::from_str(r#"{"schema":1,"serial":9,"apps":{
            "PHSP":{"28.0":{"min_runtime":"11.10-200","runtimes":[{"build":"28.1.0.12","min_runtime":"11.10-240"}]}},
            "LRCC":{"1.0":{"verified":[{"build":"9.6.202609231659"},{"build":"10.0.202610291525","min_runtime":"11.10-206"}]}}}}"#).unwrap();
        assert_eq!(l.min_runtime("PHSP", "28.0", "28.0.0.20"), Some("11.10-200"), "the base's");
        assert_eq!(l.min_runtime("PHSP", "28.0", "28.1.0.12"), Some("11.10-240"));
        assert_eq!(l.min_runtime("PHSP", "28.0", "28.2.0.1"), Some("11.10-240"), "a later build needs it too");
        assert_eq!(l.min_runtime("PHSP", "27.0", "27.11.0.26"), None);
        // The entries written before this field.
        assert_eq!(l.min_runtime("LRCC", "1.0", "9.6.202609231659"), None);
        for new in ["10.0.202610291525", "10.0.1.202611180600", "10.1.202612041746"] {
            assert_eq!(l.min_runtime("LRCC", "1.0", new), Some("11.10-206"), "{new}");
        }
    }

    #[test]
    fn a_tampered_list_is_rejected() {
        let tampered = BUNDLED.replace("27.11.0.26", "27.12.0.99");
        assert!(check(tampered.as_bytes(), BUNDLED_SIG).is_err(), "edited bytes must not verify");
        assert!(check(BUNDLED.as_bytes(), "untrusted comment: x\nnot base64\n").is_err());
        assert!(check(BUNDLED.as_bytes(), "").is_err(), "a missing signature must not verify");
    }

    #[test]
    fn a_bad_network_copy_never_replaces_the_good_one() {
        let dir = std::env::temp_dir().join(format!("mudhut-verified-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("verified.json");
        let serial = |s: &str| s.lines().find(|l| l.contains("\"serial\"")).unwrap().to_string();
        let raised = BUNDLED.replace(&serial(BUNDLED), "  \"serial\": 99,");
        assert_ne!(raised, BUNDLED, "the test must actually raise the serial");
        std::fs::write(&fake, raised).unwrap();
        std::fs::copy(concat!(env!("CARGO_MANIFEST_DIR"), "/ledger/verified.json.minisig"), dir.join("verified.json.minisig")).unwrap();
        let cache = Some((dir.join("cache/verified.json"), dir.join("cache/verified.json.minisig")));
        let l = load_with(false, cache.clone(), &format!("file://{}", fake.display()));
        assert_eq!(l.source, "bundled", "a higher serial with a bad signature must lose: {:?}", l.rejected);
        assert_eq!(l.signature, "valid");
        assert!(l.rejected.iter().any(|r| r.starts_with("network: bad signature")), "{:?}", l.rejected);
        assert!(!dir.join("cache/verified.json").exists(), "a rejected copy must not be cached");
        // A correctly signed network copy is taken and cached.
        let good = dir.join("good.json");
        std::fs::write(&good, BUNDLED).unwrap();
        std::fs::write(dir.join("good.json.minisig"), BUNDLED_SIG).unwrap();
        let l2 = load_with(false, cache.clone(), &format!("file://{}", good.display()));
        assert_eq!(l2.serial, serde_json::from_str::<List>(BUNDLED).unwrap().serial);
        // Equal serial to the bundled copy: the bundled one is kept (no reason to switch).
        assert_eq!(l2.source, "bundled");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
