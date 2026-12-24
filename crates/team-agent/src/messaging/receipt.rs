//! A prior submission is history, not proof of a new live delivery.
use crate::inbox_store::{RecordRef, DEDUPE_WINDOW};
use serde::{ser::SerializeMap, Serialize, Serializer};
use serde_json::json;

pub(crate) enum SubmissionPhase {
    Prior(String), // Preserve unknown phases written by other versions.
    NotAttempted,
    Physical,
    NativePending,
    Accepted,
    Uncertain,
}
impl SubmissionPhase {
    pub(crate) fn as_str(&self) -> &str {
        match self {
            Self::Prior(value) => value,
            Self::NotAttempted => "not_attempted",
            Self::Physical => "physical",
            Self::NativePending => "native_pending",
            Self::Accepted => "accepted",
            Self::Uncertain => "uncertain",
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Delivery {
    Physical,
    Native,
}

// Keep the order in which diagnostics were observed on the original wire.
pub(crate) enum Diagnostic {
    NoRetry,
    RescueScheduled,
    SessionNotReobserved,
    ObservationWarning(String),
    Pane(String),
    Dialect(String),
    RecoveryAction(String),
    DeliveryError(String),
    SubmissionStateError(String),
}

pub(crate) struct SendReceipt {
    recipient: String,
    id: String,
    reference: RecordRef,
    duplicate: bool,
    bare: bool,
    pub(crate) ok: bool,
    pub(crate) contract_accepted: Option<bool>,
    pub(crate) rpc_route:&'static str,
    pub(crate) rpc_disposition: Option<String>,
    pub(crate) lock_error: Option<String>,
    pub(crate) submission: Option<SubmissionPhase>,
    delivery: Option<Delivery>,
    reported: bool,
    diagnostics: Vec<Diagnostic>,
}

impl SendReceipt {
    pub(crate) fn stored(
        recipient: &str,
        id: &str,
        reference: &RecordRef,
        duplicate: bool,
        bare: bool,
    ) -> Self {
        Self {
            recipient: recipient.into(),
            id: id.into(),
            reference: reference.clone(),
            duplicate,
            bare,
            ok: !bare,
            contract_accepted: None,
            rpc_route:"pi_rpc",rpc_disposition: None,
            lock_error: None,
            submission: None,
            delivery: None,
            reported: false,
            diagnostics: Vec::new(),
        }
    }
    pub(crate) fn delivered(&mut self, delivery: Delivery, reported: bool) {
        self.delivery = Some(delivery);
        self.reported = reported;
        self.submission = Some(match delivery {
            Delivery::Physical => SubmissionPhase::Physical,
            Delivery::Native => SubmissionPhase::Accepted,
        });
        self.ok = true;
    }
    pub(crate) fn accepted(&self) -> bool {
        matches!(self.delivery, Some(Delivery::Native)) || self.contract_accepted == Some(true)
    }
    pub(crate) fn note(&mut self, note: Diagnostic) {
        if matches!(note, Diagnostic::NoRetry)
            && self
                .diagnostics
                .iter()
                .any(|n| matches!(n, Diagnostic::NoRetry))
        {
            return;
        }
        self.diagnostics.push(note);
    }
}

/// Report metadata belongs to the original request, not the durable delivery outcome.
pub(crate) trait ReportFields {
    fn write_report<M: SerializeMap>(&self, wire: &mut M) -> Result<(), M::Error>;
}
pub(crate) struct ReceiptWire<'a, R>(pub &'a SendReceipt, pub &'a R);
impl<R: ReportFields> Serialize for ReceiptWire<'_, R> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let r = self.0;
        let status = if r.delivery.is_none() {
            "stored"
        } else if r.reported {
            "reported"
        } else {
            "sent"
        };
        let mut wire = serializer.serialize_map(None)?;
        wire.serialize_entry("ok", &r.ok)?;
        wire.serialize_entry("status", status)?;
        wire.serialize_entry("stored", &true)?;
        wire.serialize_entry("recipient", &r.recipient)?;
        wire.serialize_entry("message_id", &r.id)?;
        wire.serialize_entry("accepted", &r.accepted().then_some(true))?;
        if r.contract_accepted.is_some() { wire.serialize_entry("route", "contract_executor")?; }
        let show_route = r.rpc_disposition.is_some();
        #[cfg(unix)]
        let show_route = show_route || team_agent_contract::providers::structured_leaf(r.rpc_route).is_some();
        if show_route {
            wire.serialize_entry("route", r.rpc_route)?;
        }
        if let Some(disposition) = &r.rpc_disposition {
            wire.serialize_entry("disposition", disposition)?;
        }
        wire.serialize_entry("duplicate", &r.duplicate)?;
        wire.serialize_entry("live", &r.delivery.is_some())?;
        wire.serialize_entry("record_ref", &r.reference)?;
        wire.serialize_entry("dedupe_key", &r.reference.token())?;
        wire.serialize_entry("anonymous_dedupe_window", &DEDUPE_WINDOW)?;
        if r.bare {
            wire.serialize_entry("framing", "bare")?;
        }
        self.1.write_report(&mut wire)?;
        if let Some(error) = &r.lock_error {
            wire.serialize_entry("delivery_error", error)?;
        }
        if let Some(phase) = &r.submission {
            wire.serialize_entry("submission", phase.as_str())?;
        }
        if let Some(delivery) = r.delivery {
            wire.serialize_entry(
                "delivery",
                match delivery {
                    Delivery::Physical => "physical",
                    Delivery::Native => "native",
                },
            )?;
        }
        for note in &r.diagnostics {
            match note {
                Diagnostic::RescueScheduled => wire.serialize_entry("rescue", "scheduled")?,
                Diagnostic::NoRetry => wire.serialize_entry("retry_allowed", &false)?,
                Diagnostic::SessionNotReobserved => {
                    wire.serialize_entry("session_binding", "not_reobserved")?
                }
                Diagnostic::ObservationWarning(text) => {
                    wire.serialize_entry("session_observation_warning", text)?
                }
                Diagnostic::Pane(id) => wire.serialize_entry("pane_id", id)?,
                Diagnostic::Dialect(name) => wire.serialize_entry("dialect", name)?,
                Diagnostic::RecoveryAction(text) => wire.serialize_entry("action", text)?,
                Diagnostic::DeliveryError(text) => wire.serialize_entry("delivery_error", text)?,
                Diagnostic::SubmissionStateError(text) => {
                    wire.serialize_entry("submission_state_error", text)?
                }
            }
        }
        wire.end()
    }
}

/// The resolver holds its typed diagnostics until its serde projection is requested.
pub(crate) trait RefusedTarget: Serialize {
    fn target(&self) -> &str;
    fn reason(&self) -> &str;
    fn message(&self) -> &str;
}

pub(crate) struct Refusal<'a, T> {
    first: &'a T,
    invalid: &'a [T],
    not_attempted: &'a [String],
}
impl<'a, T: RefusedTarget> Refusal<'a, T> {
    pub(crate) fn from_invalid(invalid: &'a [T], not_attempted: &'a [String]) -> Option<Self> {
        Some(Self {
            first: invalid.first()?,
            invalid,
            not_attempted,
        })
    }
}
impl<T: RefusedTarget> Serialize for Refusal<'_, T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let first = self.first;
        let code = first.reason();
        let exception: String = code
            .split('_')
            .map(|word| {
                let mut chars = word.chars();
                chars
                    .next()
                    .map(|first| first.to_uppercase().collect::<String>() + chars.as_str())
                    .unwrap_or_default()
            })
            .collect();
        let hint = format!(
            "No targets were attempted. {} Correct invalid_targets before retrying.",
            first.message()
        );
        let mut wire = json!({"ok":false,"status":"refused","reason":code,"error_code":code,"exc_type":exception,
            "message":first.message(),"error":first.message(),"requested_name":first.target(),
            "invalid_targets":self.invalid.iter().map(T::target).collect::<Vec<_>>(),
            "invalid_reasons":self.invalid.iter().map(T::message).collect::<Vec<_>>(),"invalid_details":self.invalid,
            "not_attempted":self.not_attempted,"stored":false,"accepted":null,"hint":hint,"action":hint});
        // The first single-target envelope is unchanged; batch fields are additive.
        if let Some(fields) = wire["invalid_details"][0].as_object().cloned() {
            for (key, field) in fields {
                if key != "target" {
                    wire[key] = field;
                }
            }
        }
        wire.serialize(serializer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    impl ReportFields for () {
        fn write_report<M: SerializeMap>(&self, _: &mut M) -> Result<(), M::Error> {
            Ok(())
        }
    }
    #[test]
    fn a_prior_submission_is_not_a_new_delivery() {
        let reference = RecordRef {
            segment: 1,
            seq: 2,
            offset: 3,
            length: 4,
            checksum: "ab".into(),
        };
        for phase in ["physical", "accepted", "future_phase"] {
            let mut receipt = SendReceipt::stored("seat", "id", &reference, true, false);
            receipt.submission = Some(SubmissionPhase::Prior(phase.into()));
            let wire = json!(ReceiptWire(&receipt, &()));
            assert_eq!(wire["submission"], phase);
            assert_eq!(wire["live"], false);
            assert_eq!(wire["accepted"], serde_json::Value::Null);
            assert!(wire.get("delivery").is_none());
            assert_eq!(wire["dedupe_key"], "ss1:1:2:3:4:ab");
        }
    }
    #[test]
    fn report_fields_render_from_the_request_in_wire_order() {
        use crate::station::send::Request;
        let reference = RecordRef {
            segment: 1,
            seq: 2,
            offset: 3,
            length: 4,
            checksum: "ab".into(),
        };
        let mut receipt = SendReceipt::stored("seat", "id", &reference, false, false);
        receipt.lock_error = Some("locked".into());
        receipt.submission = Some(SubmissionPhase::NotAttempted);
        let envelope = json!({"task_id":["opaque", 1]});
        let request = Request {
            workspace: std::path::Path::new("."),
            team: Some("team"),
            to: "seat",
            content: "",
            task_id: None,
            message_id: None,
            presentation: &Default::default(),
            mailbox: false,
            envelope: Some(&envelope),
        };
        let wire = json!(ReceiptWire(&receipt, &request));
        assert_eq!(wire["task_id"], envelope["task_id"]);
        assert_eq!(wire["agent_id"], serde_json::Value::Null);
        assert_eq!(wire["presentation"], json!(request.presentation));
        let keys: Vec<_> = wire
            .as_object()
            .into_iter()
            .flat_map(|o| o.keys().map(String::as_str))
            .collect();
        assert_eq!(
            keys,
            [
                "ok",
                "status",
                "stored",
                "recipient",
                "message_id",
                "accepted",
                "duplicate",
                "live",
                "record_ref",
                "dedupe_key",
                "anonymous_dedupe_window",
                "task_id",
                "agent_id",
                "presentation",
                "delivery_error",
                "submission"
            ]
        );
    }

    #[test]
    fn delivery_requires_native_proof_to_claim_acceptance() {
        let reference = RecordRef {
            segment: 1,
            seq: 2,
            offset: 3,
            length: 4,
            checksum: "ab".into(),
        };
        for (delivery, name, phase, accepted) in [
            (
                Delivery::Physical,
                "physical",
                "physical",
                serde_json::Value::Null,
            ),
            (Delivery::Native, "native", "accepted", json!(true)),
        ] {
            let mut receipt = SendReceipt::stored("seat", "id", &reference, false, false);
            receipt.delivered(delivery, true);
            let wire = json!(ReceiptWire(&receipt, &()));
            assert_eq!(
                (wire["delivery"].as_str(), wire["submission"].as_str()),
                (Some(name), Some(phase))
            );
            assert_eq!(wire["status"], "reported");
            assert_eq!(wire["live"], true);
            assert_eq!(wire["accepted"], accepted);
        }
    }
}
