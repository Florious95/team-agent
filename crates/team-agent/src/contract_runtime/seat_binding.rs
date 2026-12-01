//! Identity evidence in a persisted seat row, not authorization to run an executor.

use super::registry;
use crate::provider::wire::is_retired_provider;
use serde_json::Value;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SeatBinding {
    Legacy,
    Retired,
    ContractSeed,
    ContractRecorded,
    ContractIncomplete,
}

impl SeatBinding {
    pub(crate) fn decode(row: &Value) -> Self {
        let provider = row.get("provider").and_then(Value::as_str).unwrap_or("pi");
        let instance = row.get("contract_instance");
        // A present (even null) scope or instance claims contract ownership.
        if row["runtime_family"] != "contract"
            && row.get("contract_scope").is_none()
            && instance.is_none()
        {
            return if is_retired_provider(provider) {
                Self::Retired
            } else {
                Self::Legacy
            };
        }
        if row["status"] == "paused" && instance.is_none_or(Value::is_null) {
            return Self::ContractSeed;
        }
        // This is an intent fence, not proof of a live store or valid authority.
        // Declaration-only aliases cannot supply a recorded runtime identity.
        if instance
            .and_then(Value::as_str)
            .is_some_and(|id| !id.is_empty())
            && registry::descriptor(provider).is_some()
        {
            return Self::ContractRecorded;
        }
        Self::ContractIncomplete
    }
}

#[cfg(test)]
mod tests {
    use super::SeatBinding::{self, *};
    use crate::contract_runtime::{framework, registry};
    use serde_json::{json, Value};

    #[test]
    fn markerless_retirement_is_not_contract_ownership() {
        for provider in ["codex", "codex_cli", " CODEX-CLI ", "cursor_agent", "agent"] {
            assert_eq!(SeatBinding::decode(&json!({"provider":provider})), Retired);
            assert_eq!(
                SeatBinding::decode(&json!({"provider":provider, "contract_scope":null})),
                ContractIncomplete
            );
        }
        for provider in ["pi", "cursor", "grok", "unknown"] {
            assert_eq!(SeatBinding::decode(&json!({"provider":provider})), Legacy);
        }
    }

    #[test]
    fn row_shapes_match_the_framework_and_original_intent_predicates() {
        // Cross product: absence vs null, wrong types, empty vs whitespace IDs,
        // descriptor vs declaration aliases, and paused with/without an instance.
        let mut rows = vec![json!({})];
        for (key, values) in [
            (
                "provider",
                json!([
                    null,
                    7,
                    "pi",
                    "cursor",
                    "grok",
                    "codex",
                    "cursor_agent",
                    "unknown"
                ]),
            ),
            ("runtime_family", json!([null, "contract", "other"])),
            ("contract_scope", json!([null, 7, "scope"])),
            (
                "contract_instance",
                json!([null, 7, false, {}, [], "", " ", "abc"]),
            ),
            ("status", json!([null, 7, "paused", "stopped"])),
        ] {
            for index in 0..rows.len() {
                for value in values.as_array().unwrap() {
                    let mut row = rows[index].clone();
                    row[key] = value.clone();
                    rows.push(row);
                }
            }
        }
        rows.extend([Value::Null, json!(false), json!("bad"), json!([])]);
        for row in rows {
            let binding = SeatBinding::decode(&row);
            let provider = row.get("provider").and_then(Value::as_str).unwrap_or("pi");
            let marked = framework::is_contract(&row);
            assert_eq!(!matches!(binding, Legacy | Retired), marked, "{row}");
            assert_eq!(
                binding == Retired,
                !marked && super::is_retired_provider(provider),
                "{row}"
            );
            assert_eq!(
                binding == ContractSeed,
                framework::is_paused_unstarted(&row),
                "{row}"
            );
            // B0 intent::runtime::has_native_incarnation, before that consumer delegated here.
            let native = registry::descriptor(provider).is_some()
                && row
                    .get("contract_instance")
                    .and_then(Value::as_str)
                    .is_some_and(|id| !id.is_empty());
            assert_eq!(binding == ContractRecorded, native, "{row}");
        }
    }

    #[test]
    fn decoded_rosters_match_framework_any_and_nonempty_all() {
        let retired = json!({"provider":"codex"});
        let seed = json!({"runtime_family":"contract", "status":"paused"});
        let incomplete = json!({"contract_scope":null});
        let recorded = json!({"provider":"cursor", "contract_instance":"i"});
        for state in [
            Value::Null,
            json!({}),
            json!({"agents":null}),
            json!({"agents":[]}),
            json!({"agents":{}}),
            json!({"agents":{"a":null, "b":retired}}),
            json!({"agents":{"a":seed, "b":incomplete, "c":recorded}}),
            json!({"agents":{"a":retired, "b":incomplete}}),
        ] {
            let decoded: Vec<_> = state["agents"]
                .as_object()
                .into_iter()
                .flat_map(|agents| agents.values())
                .map(SeatBinding::decode)
                .collect();
            let contracts = decoded
                .iter()
                .filter(|b| !matches!(b, Legacy | Retired))
                .count();
            assert_eq!(contracts != 0, framework::has_contract(&state), "{state}");
            assert_eq!(
                contracts != 0 && contracts == decoded.len(),
                framework::only_contract(&state),
                "{state}"
            );
        }
    }
}
