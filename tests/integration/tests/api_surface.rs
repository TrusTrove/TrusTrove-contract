extern crate std;

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

/// Issue #1016 (Rust-side pin for the same manifest CI checks with
/// `scripts/check_api_surface.py --check`): the reviewed public API surface
/// snapshot at `scripts/fixtures/api_surface.txt` must keep listing the
/// load-bearing entry points of the escrow, invoice, pool, and registry
/// contracts, with each section sorted so the manifest stays deterministic.
/// A required entry point disappearing from the manifest — the drift the
/// snapshot exists to catch — fails here under `cargo test --workspace`
/// even before the Python checker runs.
fn load_manifest() -> BTreeMap<String, Vec<String>> {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../scripts/fixtures/api_surface.txt");
    let text =
        fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
    let mut surface: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut current: Option<String> = None;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(section) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            current = Some(section.to_string());
            surface.entry(section.to_string()).or_default();
        } else if let Some(section) = &current {
            surface
                .get_mut(section)
                .expect("section inserted above")
                .push(line.to_string());
        }
    }
    surface
}

#[test]
fn api_surface_manifest_pins_required_entry_points() {
    let surface = load_manifest();

    // Exactly the four contracts named by issue #1016, each non-empty.
    let mut contracts: Vec<&str> = surface.keys().map(String::as_str).collect();
    contracts.sort_unstable();
    assert_eq!(contracts, ["escrow", "invoice", "pool", "registry"]);

    // Determinism: signatures within each section stay sorted.
    for (contract, signatures) in &surface {
        assert!(
            !signatures.is_empty(),
            "{contract} section must not be empty"
        );
        let mut sorted = signatures.clone();
        sorted.sort();
        assert_eq!(&sorted, signatures, "{contract} section must be sorted");
    }

    // Load-bearing entry points other contracts (and indexers) call across
    // contract boundaries; losing any of them breaks the protocol wiring.
    let required: &[(&str, &str)] = &[
        ("escrow", "lock("),
        ("escrow", "release_to_pool("),
        ("escrow", "get_history("),
        ("escrow", "handle_default("),
        ("invoice", "create("),
        ("invoice", "repay("),
        ("invoice", "trigger_default("),
        ("invoice", "mark_funded("),
        ("pool", "deposit("),
        ("pool", "fund_invoice("),
        ("pool", "handle_default("),
        ("pool", "withdraw("),
        ("pool", "receive_repayment("),
        ("registry", "register_issuer("),
        ("registry", "register_buyer("),
        ("registry", "verify_profile("),
        ("registry", "is_verified("),
    ];
    for (contract, prefix) in required {
        let signatures = &surface[*contract];
        assert!(
            signatures.iter().any(|s| s.starts_with(prefix)),
            "{contract} manifest section must still export an entry point starting with {prefix}"
        );
    }
}
