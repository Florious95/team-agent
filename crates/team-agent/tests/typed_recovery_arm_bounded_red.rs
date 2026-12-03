//! RED contract — 0.5.57 typed-state car · batch D
//! Explicit typed recovery arm: any deliberate retry of a parked
//! (submitted-awaiting-receipt) or exhaustion-terminal row MUST go
//! through a typed API that answers all three at-least-once questions:
//!
//!   Q1 (触发频率):  triggered by an explicit incident / operator
//!                   action, NOT by every boot/attach.
//!   Q2 (集合大小):  bounded by incident_id scope; NEVER an O(history)
//!                   scan of the whole table.
//!   Q3 (幂等预算):  attempt budget + age (created_at) + owner_epoch
//!                   bounds; expired items are refused.
//!
//! LINEAGE:
//! - Baseline: 5b847e4 (0.5.56 tested tip).
//! - Distillation §3.1 Recovery block (RetryBlocked / RetrySubmittedExplicit)
//!   + §3.3#3 (null result / old epoch / incident_before boundaries) +
//!   §3.3#5 (Submitted→Delivered irreversibility).
//! - at-least-once three questions (canonical, leader-signed
//!   msg_d3861e8991a8 + verifier-signed
//!   at-least-once-three-questions-criteria.md).
//! - 0.5.56 explicitly deferred the "genuinely lost submit" recovery path
//!   to 0.5.57's typed recovery arm; baseline has NO such surface, so
//!   every tooth here is red by construction.
//!
//! STATUS (P0-W1 oracle repair, register row CL13): the typed recovery arm was
//! never built, so teeth 1-5 of the original plan (API exists; incident id plus
//! operator reason; incident-bounded scope; attempt/age/epoch budget; within-budget
//! positive control) were never written and are not claimed here. The one live
//! tooth is the ownership boundary below.
//!
//! NEGATIVE CONTROL:
//!   `no_recovery_arm_disguised_as_claim_or_attach` — no `fn claim*` / `fn attach*`
//!   in `src/leader/` may take a `RetrySubmittedExplicit` parameter and execute
//!   recovery inline as part of claim/attach. Recovery is a SEPARATE owner;
//!   claim/attach may only publish an incident. Every such signature is checked,
//!   not only the first one in each file.

#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use std::fs;
use std::path::{Path, PathBuf};

use serial_test::serial;

fn crate_src() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src")
}

fn walk_texts(root: &Path) -> Vec<(PathBuf, String)> {
    let mut out = Vec::new();
    fn go(dir: &Path, out: &mut Vec<(PathBuf, String)>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                go(&p, out);
            } else if p.extension().and_then(|s| s.to_str()) == Some("rs") {
                if let Ok(t) = fs::read_to_string(&p) {
                    out.push((p, t));
                }
            }
        }
    }
    go(root, &mut out);
    out
}

fn any_file_contains<F: Fn(&str) -> bool>(pred: F) -> Option<PathBuf> {
    walk_texts(&crate_src())
        .into_iter()
        .find(|(_, t)| pred(t))
        .map(|(p, _)| p)
}

// ---------------------------------------------------------------------------
// Tooth 6 — negative control: no recovery arm disguised inside claim/attach
// ---------------------------------------------------------------------------

#[test]
#[serial(env)]
fn no_recovery_arm_disguised_as_claim_or_attach() {
    // A file inside src/leader/**/*.rs must NOT define a function whose
    // name mentions `claim` or `attach` AND takes a
    // `RetrySubmittedExplicit` parameter (which would collapse
    // control-plane and recovery ownership again).
    let leader = crate_src().join("leader");
    let mut violations: Vec<String> = Vec::new();
    for (p, t) in walk_texts(&leader) {
        // Look for `fn claim_...(...RetrySubmittedExplicit...)` or
        // `fn attach_...(...RetrySubmittedExplicit...)` — cheap
        // heuristic; the shape is unambiguous in Rust source.
        for func_kw in ["fn claim", "fn attach"] {
            for (idx, _) in t.match_indices(func_kw) {
                // The whole signature: up to the body `{` or a trait item's `;`.
                let end = t[idx..]
                    .find(['{', ';'])
                    .map_or(t.len(), |d| idx + d);
                let sig = &t[idx..end];
                if sig.contains("RetrySubmittedExplicit") {
                    let name = sig.split(['(', '<']).next().unwrap_or(sig).trim();
                    violations.push(format!("{}: {name}", p.display()));
                }
            }
        }
    }
    // Baseline: leader/ has no such symbol at all, so this tooth is
    // GREEN by construction. It is included to LOCK the ownership
    // boundary — the typed refactor must not "helpfully" fold
    // recovery back into claim/attach.
    assert!(
        violations.is_empty(),
        "recovery arm parameter found in claim/attach signatures inside leader/: {:?}. \
         §3.2 requires claim/attach to only publish an incident; the recovery owner \
         consumes it separately.",
        violations
    );
}
