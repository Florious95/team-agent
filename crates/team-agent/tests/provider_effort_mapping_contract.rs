//! The existing six-level mapper remains the single parsing, wire and admission policy.
use team_agent::model::enums::ProviderEffort;

const LEVELS: [(ProviderEffort, &str); 6] = [
    (ProviderEffort::Low, "low"), (ProviderEffort::Medium, "medium"),
    (ProviderEffort::High, "high"), (ProviderEffort::XHigh, "xhigh"),
    (ProviderEffort::Max, "max"), (ProviderEffort::Ultra, "ultra"),
];

#[test]
fn effort_mapping_keeps_all_six_wire_values_and_trim_only_parsing() {
    for (effort, wire) in LEVELS {
        assert_eq!(effort.as_str(), wire);
        assert_eq!(ProviderEffort::parse(wire), Some(effort));
        assert_eq!(ProviderEffort::parse(&format!(" \n{wire}\t")), Some(effort));
        assert_eq!(serde_json::to_string(&effort).unwrap(), format!("\"{wire}\""));
        assert_eq!(serde_json::from_str::<ProviderEffort>(&format!("\"{wire}\"")).unwrap(), effort);
        assert_eq!(ProviderEffort::parse(&wire.to_uppercase()), None);
    }
    for raw in ["", " ", "turbo", "x-high", "medium-high", "high/low"] {
        assert_eq!(ProviderEffort::parse(raw), None);
    }
}
