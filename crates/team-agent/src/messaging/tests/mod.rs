#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use super::*;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::model::ids::TeamKey;
use crate::transport::{PaneId, PaneInfo, SessionName, WindowName};

// ── test scaffolding ────────────────────────────────────────────────────

/// Unique throwaway workspace dir (DB / event-log writes never leak between tests).
fn tmp_ws(tag: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!("ta-rs-msg-{tag}-{n}-{}", std::process::id()));
    std::fs::create_dir_all(&p).unwrap();
    p
}

/// A `CommsSelftestDriver` mock that asserts the §84 / MUST-NOT-13 mechanical gate:
/// ZERO provider SDK clients on the selftest path. `provider_sdk_calls` MUST stay all-0.
struct ZeroSdkDriver {
    run_id: Option<String>,
    calls: ProviderSdkCalls,
}
impl CommsSelftestDriver for ZeroSdkDriver {
    fn run_id(&self) -> Option<String> {
        self.run_id.clone()
    }
    fn provider_sdk_calls(&self) -> ProviderSdkCalls {
        self.calls
    }
    fn receiver_binding(&self, _ws: &Path, _team: Option<&TeamKey>) -> serde_json::Value {
        serde_json::json!({
            "status": "pass",
            "verifies": "binding_consistency",
            "proof": "state_read",
            "state_read_observed": true,
            "mismatches": [],
        })
    }
}

fn json(v: serde_json::Value) -> serde_json::Value {
    v
}

mod basic;
mod leader_channel;
mod runtime;
mod wave2;
