//! Adapted from pepezin-ai VIctory-NVIDIA (foxhound) 672442b71.
//! All-build, startup-only pipeline exclusions; empty/unset means off.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

const HEAT_HAZE: &str = "731a39171b568298";

#[derive(Debug, PartialEq, Eq)]
enum Selector {
    Hash(String),
    Name(String),
}

fn parse(spec: &str) -> Vec<Selector> {
    spec.split(',').filter_map(|entry| {
        let entry = entry.trim();
        if entry.eq_ignore_ascii_case("heat-haze") {
            Some(Selector::Hash(HEAT_HAZE.into()))
        } else if entry.len() == 16 && entry.bytes().all(|b| b.is_ascii_hexdigit()) {
            Some(Selector::Hash(entry.to_ascii_lowercase()))
        } else {
            entry.strip_prefix("name:").map(str::trim).filter(|name| !name.is_empty())
                .map(|name| Selector::Name(name.into()))
        }
    }).collect()
}

fn matches(selectors: &[Selector], hash: &str, container: &[u8]) -> bool {
    selectors.iter().any(|selector| match selector {
        Selector::Hash(wanted) => hash == wanted,
        Selector::Name(name) => container.windows(name.len()).any(|w| w == name.as_bytes()),
    })
}

pub(super) fn named(shaders: &[std::sync::Arc<super::Shader>]) -> bool {
    static SELECTORS: OnceLock<Vec<Selector>> = OnceLock::new();
    let selectors = SELECTORS.get_or_init(|| parse(&std::env::var("VICTORY_LEAVE_OUT").unwrap_or_default()));
    if selectors.is_empty() { return false; }
    let found = shaders.iter().any(|s| matches(selectors, &s.hash, &s.container));
    if found { MATCHES.fetch_add(1, Relaxed); }
    found
}

static MATCHES: AtomicU64 = AtomicU64::new(0);

pub(crate) fn line(seconds: f64) {
    let matches = MATCHES.swap(0, Relaxed);
    if matches != 0 {
        tracing::info!("pipeline exclusion matches per second (VICTORY_LEAVE_OUT): {:.1} (pipeline decisions, not draws)", matches as f64 / seconds.max(f64::EPSILON));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_and_name_lists_are_explicit_and_empty_is_off() {
        for spec in ["", "0", "1", ", ,bad-hash,731a39171b56829z,name:"] {
            assert!(parse(spec).is_empty());
        }
        let selectors = parse(" 731A39171B568298 , name:PS_HeatHaze ");
        assert!(matches(&selectors, HEAT_HAZE, b""));
        assert!(matches(&selectors, "unrelated", b"prefix\0PS_HeatHaze\0suffix"));
        assert!(!matches(&selectors, "02384a60fda6f2d0", b"PS_Other"));
        assert_eq!(parse("heat-haze"), parse(HEAT_HAZE));
        assert_eq!(parse("HEAT-HAZE"), parse(HEAT_HAZE));
    }
}
