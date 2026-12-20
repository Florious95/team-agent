#![cfg(unix)]

use team_agent::contract_runtime::registry::{declared, descriptor, same_provider};

#[test]
fn agy_public_row_matches_its_canonical_seat_at_restart() {
    assert_eq!(declared("agy").unwrap().identity.id, "agy_tui");
    assert!(same_provider("agy", "agy_tui"));
    assert!(same_provider("agy_tui", "agy"));
    assert_eq!(descriptor("agy").unwrap().identity.aliases, &["agy"]);
    for other in ["AGY", "antigravity", "grok_build", "codex_tui"] {
        assert!(!same_provider("agy_tui", other));
    }
}

#[test]
fn existing_alias_and_declaration_only_keys_stay_distinct() {
    assert!(same_provider("grok", "grok_build"));
    for (name, canonical) in [("codex", "codex_tui"), ("cursor_agent", "cursor")] {
        assert_eq!(declared(name).unwrap().identity.id, canonical);
        assert!(!same_provider(name, canonical));
    }
}
