//! Claude Code's bidirectional stream-json protocol. A lifecycle notification
//! acknowledges one user UUID; neither replay nor completion proves admission.
use super::launch::{generation, uuid};
use crate::{
    providers::Session,
    structured::{Dialect, Event},
};
use serde_json::{json, Value};

enum Phase {
    New,
    Initializing,
    Idle,
    Pending {
        token: String,
        uuid: String,
        accepted: bool,
    },
    Failed,
}

struct Stream {
    generation: String,
    session: String,
    model: String,
    bypass: bool,
    phase: Phase,
    sequence: u64,
}

pub(super) fn dialect(s: &Session) -> Result<Box<dyn Dialect>, String> {
    let generation = generation(s);
    Ok(Box::new(Stream {
        session: s.resume.clone().unwrap_or_else(|| generation.clone()),
        generation,
        model: s.model.clone(),
        bypass: s.bypass,
        phase: Phase::New,
        sequence: 0,
    }))
}

impl Stream {
    fn fail(&mut self, reason: &str) -> Event {
        self.phase = Phase::Failed;
        Event::Failed {
            reason: reason.into(),
        }
    }

    fn initialize(&mut self, response: &Value) -> Event {
        if response["subtype"] != "success" {
            return self.fail(
                response["error"]
                    .as_str()
                    .unwrap_or("claude initialize failed"),
            );
        }
        // A role may supply a picker alias. Only Claude's own mapping on
        // this connection can resolve it to the concrete system/init model.
        if let Some(model) = response["response"]["models"]
            .as_array()
            .and_then(|rows| rows.iter().find(|m| m["value"] == self.model))
            .and_then(|row| row["resolvedModel"].as_str())
        {
            self.model = model.into();
        }
        self.phase = Phase::Idle;
        Event::Ready {
            session: self.session.clone(),
            model: None,
        }
    }

    fn answer(&self, frame: &Value) -> Event {
        let request = &frame["request"];
        let id = &frame["request_id"];
        let response = if request["subtype"] == "can_use_tool" {
            let decision = if self.bypass {
                json!({"behavior":"allow","updatedInput":request["input"]})
            } else {
                json!({"behavior":"deny","message":"Tool use requires explicit permission."})
            };
            json!({"subtype":"success","request_id":id,"response":decision})
        } else {
            json!({"subtype":"error","request_id":id,"error":"Unsupported control request"})
        };
        Event::Write(json!({"type":"control_response","response":response}))
    }
}

impl Dialect for Stream {
    fn open(&mut self) -> Vec<Value> {
        if !matches!(self.phase, Phase::New) {
            return vec![];
        }
        self.phase = Phase::Initializing;
        vec![
            json!({"type":"control_request","request_id":self.generation,
            "request":{"subtype":"initialize","hooks":{},"agents":{},"skills":[]}}),
        ]
    }

    fn submit(&mut self, token: &str, text: &str) -> Result<Vec<Value>, String> {
        match self.phase {
            Phase::Idle => {}
            Phase::Pending { .. } => return Err("busy".into()),
            _ => return Err("not_ready".into()),
        }
        self.sequence += 1;
        let uuid = uuid(&format!("{}:{}", self.generation, self.sequence));
        let frame = json!({"type":"user","session_id":self.session,"uuid":uuid,
            "message":{"role":"user","content":text},"parent_tool_use_id":null});
        self.phase = Phase::Pending {
            token: token.into(),
            uuid,
            accepted: false,
        };
        Ok(vec![frame])
    }

    fn receive(&mut self, frame: &Value) -> Result<Vec<Event>, String> {
        if matches!(self.phase, Phase::Failed) || frame["isReplay"] == true {
            return Ok(vec![]);
        }
        let kind = frame["type"].as_str().unwrap_or_default();
        if kind == "system" && frame["subtype"] == "init" {
            if frame["session_id"] != self.session {
                return Ok(vec![self.fail("claude session mismatch")]);
            }
            if frame["model"] != self.model {
                return Ok(vec![self.fail("claude model mismatch")]);
            }
        }
        if frame
            .get("session_id")
            .is_some_and(|id| id != &self.session)
        {
            return Ok(vec![]);
        }
        let event = match kind {
            "control_request" => self.answer(frame),
            "control_response"
                if matches!(self.phase, Phase::Initializing)
                    && frame["response"]["request_id"] == self.generation =>
            {
                self.initialize(&frame["response"])
            }
            "result" if matches!(self.phase, Phase::Initializing) && failed(frame) => {
                // A missing --resume session fails before initialize answers.
                let reason = frame["errors"][0]
                    .as_str()
                    .or_else(|| frame["result"].as_str())
                    .unwrap_or("claude startup failed");
                self.fail(reason)
            }
            "command_lifecycle" => {
                let Phase::Pending {
                    token,
                    uuid,
                    accepted,
                } = &mut self.phase
                else {
                    return Ok(vec![]);
                };
                if *accepted
                    || frame["command_uuid"] != *uuid
                    || !matches!(frame["state"].as_str(), Some("queued" | "started"))
                {
                    return Ok(vec![]);
                }
                *accepted = true;
                Event::Accepted {
                    token: token.clone(),
                }
            }
            "result" => {
                let Phase::Pending {
                    token,
                    uuid,
                    accepted: true,
                } = &self.phase
                else {
                    return Ok(vec![]);
                };
                if frame.get("command_uuid").is_some_and(|id| id != uuid) {
                    return Ok(vec![]);
                }
                let outcome = if failed(frame) { "error" } else { "success" };
                let event = Event::Finished {
                    token: token.clone(),
                    outcome: outcome.into(),
                };
                self.phase = Phase::Idle;
                event
            }
            _ => return Ok(vec![]),
        };
        Ok(vec![event])
    }

    fn idle(&self) -> bool {
        matches!(self.phase, Phase::Idle)
    }

    fn kind(&self, frame: &Value) -> &'static str {
        match frame["type"].as_str() {
            Some("control_request") => "request",
            Some("control_response") => "response",
            Some("result") if failed(frame) => "error",
            Some("result") => "turn_complete",
            Some("tool_use" | "tool_result") => "tool",
            Some("assistant" | "user")
                if frame["message"]["content"]
                    .as_array()
                    .is_some_and(|blocks| blocks.iter().any(is_tool)) =>
            {
                "tool"
            }
            Some("stream_event") if is_tool(&frame["event"]["content_block"]) => "tool",
            Some("stream_event") => "delta",
            _ => "activity",
        }
    }
}

fn is_tool(block: &Value) -> bool {
    matches!(block["type"].as_str(), Some("tool_use" | "tool_result"))
}

fn failed(result: &Value) -> bool {
    result["is_error"] == true
        || result["subtype"]
            .as_str()
            .is_some_and(|s| s.starts_with("error"))
}
