//! A native conversation is a deterministic frame transducer. The host owns
//! transport, deadlines, process identity and persistence.
use serde_json::Value;

pub mod acp;

pub trait Dialect: Send {
    fn open(&mut self) -> Vec<Value>;
    fn submit(&mut self, token: &str, text: &str) -> Result<Vec<Value>, String>;
    fn receive(&mut self, frame: &Value) -> Result<Vec<Event>, String>;
    fn idle(&self) -> bool;
    fn kind(&self, frame: &Value) -> &'static str;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Write(Value),
    Ready {
        session: String,
        model: Option<String>,
    },
    Accepted {
        token: String,
    },
    Rejected {
        token: String,
        reason: String,
    },
    Finished {
        token: String,
        outcome: String,
    },
    Failed {
        reason: String,
    },
}
