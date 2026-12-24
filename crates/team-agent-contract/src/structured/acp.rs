//! Client side of Agent Client Protocol v1.
use super::{Dialect, Event};
use serde_json::{json, Value};
use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct Receipt {
    pub method: String,
    pub pointer: String,
}

#[derive(Clone, Debug, Default)]
pub struct Options {
    pub cwd: PathBuf,
    pub mcp_servers: Vec<Value>,
    pub meta: Option<Value>,
    pub preamble: Option<String>,
    pub resume: Option<String>,
    pub bypass: bool,
    pub receipt: Option<Receipt>,
}

struct Turn {
    token: String,
    accepted: bool,
}

enum Phase {
    New,
    Initialize,
    Session,
    Ready(String),
    Failed,
}

pub struct Acp {
    options: Options,
    phase: Phase,
    request: u64,
    turn: Option<Turn>,
}

impl Acp {
    pub fn new(options: Options) -> Self {
        Self {
            options,
            phase: Phase::New,
            request: 0,
            turn: None,
        }
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.request += 1;
        json!({"jsonrpc":"2.0","id":self.request,"method":method,"params":params})
    }

    fn fail(&mut self, reason: &str) -> Vec<Event> {
        self.phase = Phase::Failed;
        self.turn = None;
        vec![Event::Failed {
            reason: reason.into(),
        }]
    }

    fn initialize(&mut self, result: &Value) -> Vec<Event> {
        if result["protocolVersion"] != 1 {
            return self.fail("unsupported protocolVersion");
        }
        if !self.options.cwd.is_absolute() {
            return self.fail("cwd must be absolute");
        }
        let mut params = json!({"cwd":self.options.cwd,"mcpServers":self.options.mcp_servers});
        if let Some(meta) = &self.options.meta {
            params["_meta"] = meta.clone();
        }
        let method = if let Some(session) = &self.options.resume {
            if result["agentCapabilities"]["loadSession"] != true {
                return self.fail("loadSession not supported");
            }
            params["sessionId"] = json!(session);
            "session/load"
        } else {
            "session/new"
        };
        self.phase = Phase::Session;
        vec![Event::Write(self.request(method, params))]
    }

    fn ready(&mut self, result: &Value) -> Vec<Event> {
        let Some(session) = self
            .options
            .resume
            .clone()
            .or_else(|| result["sessionId"].as_str().map(str::to_owned))
            .filter(|s| !s.is_empty())
        else {
            return self.fail("missing sessionId");
        };
        self.phase = Phase::Ready(session.clone());
        let model = result["models"]["currentModelId"]
            .as_str()
            .map(str::to_owned);
        vec![Event::Ready { session, model }]
    }

    fn accept(&mut self, events: &mut Vec<Event>) {
        if let Some(turn) = &mut self.turn {
            if !turn.accepted {
                turn.accepted = true;
                events.push(Event::Accepted {
                    token: turn.token.clone(),
                });
            }
        }
    }

    fn response(&mut self, frame: &Value) -> Vec<Event> {
        if frame["id"] != self.request
            || frame.get("result").is_some() == frame.get("error").is_some()
        {
            return vec![];
        }
        if let Some(error) = frame.get("error") {
            let reason = error["message"]
                .as_str()
                .or_else(|| error.as_str())
                .unwrap_or("native protocol error")
                .to_owned();
            if matches!(self.phase, Phase::Initialize | Phase::Session) {
                return self.fail(&reason);
            }
            return match self.turn.take() {
                Some(Turn {
                    token,
                    accepted: true,
                }) => vec![Event::Finished {
                    token,
                    outcome: "error".into(),
                }],
                Some(Turn { token, .. }) => vec![Event::Rejected { token, reason }],
                None => vec![],
            };
        }
        let result = &frame["result"];
        match self.phase {
            Phase::Initialize => self.initialize(result),
            Phase::Session => self.ready(result),
            Phase::Ready(_) => {
                let mut events = vec![];
                if let Some(outcome) = result["stopReason"].as_str() {
                    self.accept(&mut events);
                    if let Some(turn) = self.turn.take() {
                        events.push(Event::Finished {
                            token: turn.token,
                            outcome: outcome.into(),
                        });
                    }
                }
                events
            }
            _ => vec![],
        }
    }

    fn permission(&self, id: &Value, params: &Value, current: bool) -> Event {
        let kind = if self.options.bypass {
            "allow_once"
        } else {
            "reject_once"
        };
        let option = params["options"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|o| current && o["kind"] == kind)
            .find_map(|o| o["optionId"].as_str());
        let outcome = match option {
            Some(option) => json!({"outcome":"selected","optionId":option}),
            None => json!({"outcome":"cancelled"}),
        };
        Event::Write(json!({"jsonrpc":"2.0","id":id,"result":{"outcome":outcome}}))
    }
}

impl Dialect for Acp {
    fn open(&mut self) -> Vec<Value> {
        if !matches!(self.phase, Phase::New) {
            return vec![];
        }
        self.phase = Phase::Initialize;
        vec![self.request("initialize", json!({"protocolVersion":1,
            "clientCapabilities":{"fs":{"readTextFile":false,"writeTextFile":false},"terminal":false}}))]
    }

    fn submit(&mut self, token: &str, text: &str) -> Result<Vec<Value>, String> {
        let Phase::Ready(session) = &self.phase else {
            return Err("not_ready".into());
        };
        if self.turn.is_some() {
            return Err("busy".into());
        }
        let text = match self.options.preamble.take() {
            Some(prefix) if self.options.resume.is_none() => format!("{prefix}\n\n{text}"),
            _ => text.to_owned(),
        };
        self.turn = Some(Turn {
            token: token.into(),
            accepted: false,
        });
        let params = json!({"sessionId":session,"prompt":[{"type":"text","text":text}]});
        Ok(vec![self.request("session/prompt", params)])
    }

    fn receive(&mut self, frame: &Value) -> Result<Vec<Event>, String> {
        let Some(method) = frame.get("method") else {
            return Ok(self.response(frame));
        };
        let params = &frame["params"];
        let current = matches!(&self.phase, Phase::Ready(s) if params["sessionId"] == *s)
            && ![frame, params, &params["update"]]
                .iter()
                .any(|v| v["_meta"]["isReplay"] == true);
        let mut events = vec![];
        if let Some(id) = frame.get("id") {
            if method == "session/request_permission" {
                if current {
                    self.accept(&mut events);
                }
                events.push(self.permission(id, params, current));
            } else {
                events.push(Event::Write(json!({"jsonrpc":"2.0","id":id,
                    "error":{"code":-32601,"message":"Method not found"}})));
            }
        } else if current
            && (matches!(self.kind(frame), "delta" | "tool")
                || self.options.receipt.as_ref().is_some_and(|r| {
                    method == r.method.as_str()
                        && params
                            .pointer(&r.pointer)
                            .and_then(Value::as_str)
                            .is_some_and(|v| !v.is_empty())
                }))
        {
            self.accept(&mut events);
        }
        Ok(events)
    }

    fn idle(&self) -> bool {
        matches!(self.phase, Phase::Ready(_)) && self.turn.is_none()
    }

    fn kind(&self, frame: &Value) -> &'static str {
        if frame.get("method").is_some() {
            if frame.get("id").is_some() {
                return "request";
            }
            if frame["method"] == "session/update" {
                return match frame["params"]["update"]["sessionUpdate"].as_str() {
                    Some("agent_message_chunk" | "agent_thought_chunk") => "delta",
                    Some("tool_call" | "tool_call_update" | "plan") => "tool",
                    _ => "activity",
                };
            }
        } else if frame.get("error").is_some() {
            return "error";
        } else if frame["result"]["stopReason"].is_string() {
            return "turn_complete";
        } else if frame.get("result").is_some() {
            return "response";
        }
        "activity"
    }
}
