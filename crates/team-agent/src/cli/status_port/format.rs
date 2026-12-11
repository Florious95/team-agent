//!
use serde_json::Value;

/// `status.approvals(workspace, agent_id)`(JSON)/`format_approvals`(人读)。
pub fn format_approvals(value: &Value) -> String {
    let approvals = value
        .get("approvals")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let incomplete = value.pointer("/scan/uninspected_agents").and_then(Value::as_array)
        .map(|ids| ids.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ")).unwrap_or_default();
    if approvals.is_empty() && incomplete.is_empty() {
        return "No pending approvals.".to_string();
    }
    let mut lines = approvals
        .iter()
        .map(|approval| {
            let agent = approval
                .get("agent_id")
                .and_then(Value::as_str)
                .unwrap_or("-");
            let kind = approval
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let prompt = approval
                .get("prompt")
                .and_then(Value::as_str)
                .or_else(|| approval.get("subject").and_then(Value::as_str))
                .unwrap_or("-");
            format!("{agent}: {kind} {prompt}")
        })
        .collect::<Vec<_>>();
    if !incomplete.is_empty() { lines.push(format!("Approval scan incomplete: could not inspect {incomplete}.")); }
    lines.join("\n")
}
