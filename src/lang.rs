//! Which language to install an Adobe app in (2026-10-19).
//!
//! Creative Cloud on Windows installs apps in the operating system's display language when Adobe
//! offers the app in it, and in English otherwise. Mud Hut installed everything in `en_US`. Here:
//! an explicit `--lang` wins; else the DESKTOP language (the one the user reads their desktop in,
//! gettext's order: LANGUAGE, LC_ALL, LC_MESSAGES, LANG); else `en_US`. An update keeps the
//! language Adobe's own record (hdpim.db `InstallLang`) says the app was installed in.
//!
//! Matching against what Adobe offers for the app (the `[installLanguage]==xx_YY` conditions in
//! its manifest): the exact locale; else the same language in another region, preferring the
//! language's home region (de_AT -> de_DE, pt_PT -> pt_BR when there is no pt_PT) or the one
//! `nearest` names (en_AU -> en_GB); else en_US.
//! ⚠️ The region fallback is OUR rule, not something read out of Creative Cloud.

use anyhow::{bail, Result};

use crate::feed::Manifest;

/// Every language Creative Cloud installs its own components in: the `InstallLang` list hdpim.db records for
/// COSY, CCXP, UXPW and UAM (lab prefix, 2026-10-19). An app whose manifest has NO language-specific packages
/// (Audition: one `-mul` package carries every language) is offered in these; the installer is told which.
pub const ADOBE_LOCALES: &[&str] = &[
    "cs_CZ", "da_DK", "de_DE", "el_GR", "en_AE", "en_GB", "en_IL", "en_US", "es_ES", "es_MX", "fi_FI", "fil_PH",
    "fr_CA", "fr_FR", "fr_MA", "hi_IN", "hu_HU", "id_ID", "it_IT", "ja_JP", "ko_KR", "ms_MY", "nb_NO", "nl_NL",
    "pl_PL", "pt_BR", "ro_RO", "ru_RU", "sv_SE", "th_TH", "tr_TR", "uk_UA", "vi_VN", "zh_CN", "zh_TW",
];

/// The languages this manifest's packages are offered in, sorted ("de_DE", "en_US", ...).
pub fn available(manifest: &Manifest) -> Vec<String> {
    let mut out: Vec<String> = manifest
        .packages
        .package
        .iter()
        .flat_map(|p| p.condition.split("&&"))
        .filter_map(|c| c.trim().strip_prefix("[installLanguage]==").map(|l| l.trim().to_string()))
        .filter(|l| !l.is_empty())
        .collect();
    out.sort();
    out.dedup();
    out
}

/// The desktop's language as an Adobe-style locale ("de_DE"), or None for C/POSIX/unset.
pub fn desktop_language() -> Option<String> {
    desktop_from(|v| std::env::var(v).ok())
}

fn desktop_from(get: impl Fn(&str) -> Option<String>) -> Option<String> {
    // gettext: LANGUAGE is a priority list, honored unless the locale itself is C/POSIX.
    let locale = ["LC_ALL", "LC_MESSAGES", "LANG"].iter().find_map(|v| get(v).filter(|s| !s.is_empty()));
    let is_c = |s: &str| matches!(normalize(s).as_deref(), None);
    if let Some(list) = get("LANGUAGE").filter(|s| !s.is_empty()) {
        if !locale.as_deref().map(is_c).unwrap_or(true) {
            if let Some(first) = list.split(':').find_map(normalize) {
                return Some(first);
            }
        }
    }
    locale.and_then(|s| normalize(&s))
}

/// "de_DE.UTF-8@euro" -> "de_DE", "de" -> "de", "C"/"POSIX"/"" -> None.
fn normalize(s: &str) -> Option<String> {
    let base = s.split(['.', '@']).next().unwrap_or("").trim();
    if base.is_empty() || base == "C" || base == "POSIX" {
        return None;
    }
    let mut parts = base.splitn(2, ['_', '-']);
    let lang = parts.next()?.to_ascii_lowercase();
    if lang.is_empty() || !lang.chars().all(|c| c.is_ascii_alphabetic()) {
        return None;
    }
    Some(match parts.next() {
        Some(region) if !region.is_empty() => format!("{lang}_{}", region.to_ascii_uppercase()),
        _ => lang,
    })
}

/// The locales to try first for a desktop language Adobe does not list, where the language's home
/// region does not say it. Adobe's own names: en_US is "English (North America)", en_GB "English
/// (International)"; en_AE and en_IL are the editions for Arabic and Hebrew text.
fn nearest(desktop: &str) -> &'static [&'static str] {
    match desktop.split_once('_').unwrap_or((desktop, "")) {
        ("en", "" | "CA" | "PH") => &["en_US", "en_GB"],
        ("en", _) => &["en_GB", "en_US"],
        ("zh", "HK" | "MO") => &["zh_TW"],
        ("nn" | "no", _) => &["nb_NO"],
        _ => &[],
    }
}

/// The locale to install, and a sentence saying why (for the log and `--json` output).
pub fn choose(requested: Option<&str>, desktop: Option<&str>, available: &[String]) -> Result<(String, String)> {
    let all: Vec<String>;
    let available = if available.is_empty() {
        all = ADOBE_LOCALES.iter().map(|s| s.to_string()).collect();
        &all[..]
    } else {
        available
    };
    if let Some(r) = requested {
        let want = normalize(r).unwrap_or_else(|| r.to_string());
        if available.iter().any(|a| *a == want) {
            return Ok((want.clone(), format!("{want} (requested)")));
        }
        bail!("this app is not offered in '{r}'. Adobe offers it in: {}", available.join(", "));
    }
    if let Some(d) = desktop {
        if available.iter().any(|a| a == d) {
            return Ok((d.to_string(), format!("{d} (the desktop language)")));
        }
        let lang = d.split('_').next().unwrap_or(d);
        let home = format!("{lang}_{}", lang.to_ascii_uppercase());
        let near = nearest(d);
        let same: Vec<&String> = available.iter().filter(|a| a.split('_').next() == Some(lang)).collect();
        let pick = near
            .iter()
            .chain([&home.as_str()])
            .find_map(|n| available.iter().find(|a| a == n))
            .or(same.first().copied());
        if let Some(pick) = pick {
            return Ok((pick.clone(), format!("{pick} (closest to the desktop language {d})")));
        }
    }
    let why = match desktop {
        Some(d) => format!("en_US (Adobe does not offer this app in the desktop language {d})"),
        None => "en_US (no desktop language set)".to_string(),
    };
    Ok(("en_US".into(), why))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn langs(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn locale_strings_normalize() {
        assert_eq!(normalize("de_DE.UTF-8").as_deref(), Some("de_DE"));
        assert_eq!(normalize("sr_RS@latin").as_deref(), Some("sr_RS"));
        assert_eq!(normalize("pt-br").as_deref(), Some("pt_BR"));
        assert_eq!(normalize("fr").as_deref(), Some("fr"));
        assert_eq!(normalize("C.UTF-8"), None);
        assert_eq!(normalize("POSIX"), None);
        assert_eq!(normalize(""), None);
    }

    #[test]
    fn desktop_language_follows_gettext_order() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string())
        };
        assert_eq!(desktop_from(env(&[("LANG", "de_DE.UTF-8")])).as_deref(), Some("de_DE"));
        assert_eq!(desktop_from(env(&[("LANG", "en_US.UTF-8"), ("LC_MESSAGES", "fr_FR.UTF-8")])).as_deref(), Some("fr_FR"));
        assert_eq!(desktop_from(env(&[("LANG", "en_US.UTF-8"), ("LC_ALL", "ja_JP.UTF-8")])).as_deref(), Some("ja_JP"));
        assert_eq!(desktop_from(env(&[("LANG", "de_DE.UTF-8"), ("LANGUAGE", "nl:en_US")])).as_deref(), Some("nl"));
        // LANGUAGE is ignored under the C locale (gettext's rule).
        assert_eq!(desktop_from(env(&[("LANG", "C.UTF-8"), ("LANGUAGE", "nl")])), None);
        assert_eq!(desktop_from(env(&[])), None);
    }

    #[test]
    fn choice_exact_then_same_language_then_english() {
        let a = langs(&["de_DE", "en_GB", "en_US", "fr_CA", "fr_FR", "pt_BR"]);
        assert_eq!(choose(None, Some("de_DE"), &a).unwrap().0, "de_DE");
        assert_eq!(choose(None, Some("de_AT"), &a).unwrap().0, "de_DE");
        assert_eq!(choose(None, Some("fr_BE"), &a).unwrap().0, "fr_FR");
        assert_eq!(choose(None, Some("fr_CA"), &a).unwrap().0, "fr_CA");
        assert_eq!(choose(None, Some("pt_PT"), &a).unwrap().0, "pt_BR");
        assert_eq!(choose(None, Some("en_GB"), &a).unwrap().0, "en_GB");
        assert_eq!(choose(None, Some("nl"), &a).unwrap().0, "en_US");
        assert_eq!(choose(None, Some("nl_NL"), &a).unwrap().0, "en_US");
        assert_eq!(choose(None, None, &a).unwrap().0, "en_US");
        assert_eq!(choose(Some("fr_FR"), Some("de_DE"), &a).unwrap().0, "fr_FR");
        assert!(choose(Some("xx_XX"), None, &a).is_err());
        // Not the first in Adobe's alphabetical list (en_AE), nor the other script (zh_CN).
        for d in ["en_AU", "en_NZ", "en_IE", "en_IN", "en_ZA"] {
            assert_eq!(choose(None, Some(d), &[]).unwrap().0, "en_GB", "{d}");
        }
        for d in ["en", "en_CA", "en_PH"] {
            assert_eq!(choose(None, Some(d), &[]).unwrap().0, "en_US", "{d}");
        }
        assert_eq!(choose(None, Some("en_AE"), &[]).unwrap().0, "en_AE");
        assert_eq!(choose(None, Some("en_AU"), &langs(&["de_DE", "en_AE", "en_US"])).unwrap().0, "en_US");
        assert_eq!(choose(None, Some("zh_HK"), &[]).unwrap().0, "zh_TW");
        assert_eq!(choose(None, Some("zh_MO"), &[]).unwrap().0, "zh_TW");
        assert_eq!(choose(None, Some("zh_SG"), &[]).unwrap().0, "zh_CN");
        assert_eq!(choose(None, Some("nn_NO"), &[]).unwrap().0, "nb_NO");
        assert_eq!(choose(None, Some("no_NO"), &[]).unwrap().0, "nb_NO");
        // One package carries every language (Audition): Adobe's own list applies.
        assert_eq!(choose(None, Some("de_AT"), &[]).unwrap().0, "de_DE");
        assert_eq!(choose(Some("ja_JP"), None, &[]).unwrap().0, "ja_JP");
        assert!(choose(Some("xx_XX"), None, &[]).is_err());
    }
}
