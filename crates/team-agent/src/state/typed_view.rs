//! Borrow the original ordered document; interpret fields only when requested.
use serde_json::{Map, Value};

pub(crate) struct RuntimeStateView<'a> {
    pub(crate) root: &'a Value,
}

impl<'a> RuntimeStateView<'a> {
    /// All fields, including unknown keys and explicit nulls, in wire order.
    pub(crate) fn team(&self, key: &str) -> Option<&'a Map<String, Value>> {
        self.root.get("teams")?.get(key)?.as_object()
    }

    /// Depth belongs to the selected team; the caller decides its default.
    pub(crate) fn team_depth(&self, key: &str) -> Option<u64> {
        self.team(key)?.get("team_depth")?.as_u64()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::projection::project_top_level_view;
    use serde_json::json;

    #[test]
    fn borrowed_fields_match_the_canonical_fixture() -> Result<(), Box<dyn std::error::Error>> {
        let root: Value = serde_json::from_str(include_str!("testdata/state-rich.canonical.json"))?;
        let view = RuntimeStateView { root: &root };
        let key = "team-bug084";
        let fields = view.team(key).ok_or("missing fixture team")?;
        let raw = root["teams"][key].as_object().ok_or("not a team object")?;
        assert!(std::ptr::eq(fields, raw));
        assert_eq!(fields.get("team_depth"), None);
        assert_eq!(view.team_depth(key), None);
        Ok(())
    }

    #[test]
    fn depth_matches_projected_reads_without_root_fallback(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root = json!({"team_depth": 99, "teams": {
            "ext": {"z-last": {"unknown": [3, null]}, "team_depth": null, "a-first": true},
            "missing": {}, "string": {"team_depth": "5"}, "negative": {"team_depth": -1},
            "float": {"team_depth": 3.5}, "valid": {"team_depth": 5},
            "zero": {"team_depth": 0}, "max": {"team_depth": u64::MAX}, "malformed": []
        }});
        let view = RuntimeStateView { root: &root };
        assert_eq!(view.team("missing").and_then(|t| t.get("team_depth")), None);
        let fields = view.team("ext").ok_or("missing extension fixture")?;
        assert_eq!(fields.get("team_depth"), Some(&Value::Null));
        assert_eq!(fields.get("z-last"), Some(&json!({"unknown": [3, null]})));
        assert!(fields
            .keys()
            .map(String::as_str)
            .eq(["z-last", "team_depth", "a-first"]));
        let teams = root["teams"].as_object().ok_or("missing teams")?;
        for key in teams.keys().map(String::as_str).chain(["absent"]) {
            let projected = project_top_level_view(&root, key);
            assert_eq!(
                view.team_depth(key),
                projected.get("team_depth").and_then(Value::as_u64),
                "{key}"
            );
        }
        Ok(())
    }
}
