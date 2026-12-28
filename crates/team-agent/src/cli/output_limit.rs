//! Final, redacted stdout for the two discovery commands.
use super::{emit, CmdOutput, CmdResult, ExitCode, LocateArgs};
use serde_json::{json, Map, Value};
use std::cmp::Reverse;
use std::collections::BTreeMap;

const LIMIT: usize = 8192;
const MAX_REASONS: usize = 16;

/// Keep the exact bytes measured here for write_result, including its final newline.
pub(super) struct Rendered {
    pub result: CmdResult,
    pub text: Option<String>,
}

impl Rendered {
    pub fn new(result: CmdResult) -> Self {
        let text = emit(&result.output, result.as_json);
        Self { result, text }
    }

    pub fn oversized(&self) -> bool {
        self.text
            .as_ref()
            .is_some_and(|text| text.len() + 1 > LIMIT)
    }
}

#[derive(Default)]
pub(super) struct Counts {
    total: usize,
    counts: Map<String, Value>,
    reasons: Map<String, Value>,
    lines: String,
}

impl Counts {
    pub fn add<'a>(&mut self, label: &str, items: impl Iterator<Item = Option<&'a str>>) {
        let mut counts = BTreeMap::new();
        let mut count = 0;
        let mut other = 0;
        for reason in items {
            count += 1;
            let Some(reason) = reason else { continue };
            let key = reason.split(':').next().unwrap_or_default();
            if (label == "kept" && key == "LIVE")
                || (!key.is_empty()
                    && key.len() <= 64
                    && key
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'))
            {
                *counts.entry(key).or_insert(0) += 1;
            } else {
                other += 1;
            }
        }
        if count == 0 {
            if matches!(label, "endpoints" | "unavailable") {
                self.lines.push_str(&format!("{label}: 0\n"));
            }
            return;
        }
        self.total += count;
        self.counts.insert(label.into(), json!(count));
        self.lines.push_str(&format!("{label}: {count}"));
        other += counts.remove("other").unwrap_or(0);
        let mut ranked: Vec<_> = counts.into_iter().collect();
        ranked.sort_unstable_by_key(|&(key, n)| (Reverse(n), key));
        if ranked.len() > MAX_REASONS {
            other += ranked.drain(MAX_REASONS..).map(|(_, n)| n).sum::<usize>();
        }
        if other > 0 {
            ranked.push(("other", other));
            ranked.sort_unstable_by_key(|&(key, n)| (Reverse(n), key));
        }
        if !ranked.is_empty() {
            let reasons: Map<_, _> = ranked
                .iter()
                .map(|&(key, n)| (key.into(), json!(n)))
                .collect();
            self.reasons.insert(label.into(), Value::Object(reasons));
            let parts = ranked
                .iter()
                .map(|(key, n)| format!("{key}: {n}"))
                .collect::<Vec<_>>();
            self.lines.push_str(&format!(" ({})", parts.join(", ")));
        }
        self.lines.push('\n');
    }

    pub fn refuse(self, as_json: bool, mut fields: Value, hidden: &str, action: &str) -> Rendered {
        let error = format!(
            "Output too large: {} entries, over the {LIMIT}-byte limit. Nothing is listed.",
            self.total
        );
        let mut result = if as_json {
            fields["ok"] = json!(false);
            fields["reason"] = json!("output_too_large");
            fields["limit_bytes"] = json!(LIMIT);
            fields["match_count"] = json!(self.total);
            fields["counts"] = Value::Object(self.counts);
            fields["reasons"] = Value::Object(self.reasons);
            fields["error"] = json!(error);
            fields["action"] = json!(action);
            CmdResult::from_json(fields, true)
        } else {
            CmdResult::human(format!("{error}\n{}{hidden}{action}", self.lines))
        };
        result.exit = ExitCode::Error;
        Rendered::new(result)
    }

    pub fn pruned(self, as_json: bool, dir: &str, exit: ExitCode) -> Rendered {
        let mut result = if as_json {
            CmdResult::from_json(
                json!({
                    "ok": exit == ExitCode::Ok,
                    "registry_dir": dir,
                    "prune": {"dry_run":false, "report_omitted":"output_too_large",
                        "limit_bytes":LIMIT, "counts": self.counts, "reasons":self.reasons},
                }),
                true,
            )
        } else {
            CmdResult::human(format!(
                "dry_run: false\n{}Items omitted: the full report is over the {LIMIT}-byte limit.",
                self.lines
            ))
        };
        result.exit = exit;
        let mut rendered = Rendered::new(result);
        // An invalid HOME alone can exceed the limit even with no registrations.
        if rendered.oversized() {
            if let CmdOutput::Json(value) = &mut rendered.result.output {
                value["registry_dir"] = json!("~/.team-agent/leaders");
                return Rendered::new(rendered.result);
            }
        }
        rendered
    }
}

pub(super) fn locate(value: Value, args: &LocateArgs) -> Rendered {
    let full = Rendered::new(CmdResult::from_json(value, args.json));
    if !full.oversized() {
        return full;
    }
    let CmdOutput::Json(value) = &full.result.output else {
        return full;
    };
    let mut counts = Counts::default();
    for label in ["endpoints", "unavailable"] {
        counts.add(
            label,
            value[label]
                .as_array()
                .into_iter()
                .flatten()
                .map(|row| row["delivery_error"].as_str()),
        );
    }
    let mut fields = json!({});
    let mut hidden = String::new();
    if let Some(seats) = value.get("hidden") {
        fields["hidden"] = seats.clone();
        hidden = format!(
            "hidden: ended_team_seats {}, stopped_seats {}\n",
            seats["ended_team_seats"], seats["stopped_seats"]
        );
    }
    let flag = if args.all { " --all" } else { "" };
    let action = format!("Narrow with team-agent locate{flag} --search TEXT, or add --team NAME.");
    counts.refuse(args.json, fields, &hidden, &action)
}
