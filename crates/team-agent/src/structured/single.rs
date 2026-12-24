//! Single-flight prompts. Never store bodies or write authority in the backlog.
//! The control waiter has a deadline; the durable receipt outlives that waiter.
use super::{protocol::Probe, relay::Relay, Result, FAILED, INVALID, TIMEOUT};
use crate::{
    inbox_store::RecordRef,
    station::send::{rpc_submission, RpcSubmission},
};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    sync::{
        mpsc::{self, SyncSender},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use team_agent_contract::structured::Event;

const LIMIT: usize = 128;

struct Ticket {
    rid: String,
    id: String,
    reference: String,
}

#[derive(Default)]
struct Backlog {
    active: Option<u64>,
    waiting: BTreeMap<u64, Ticket>,
}

pub(super) struct Single {
    ready: Probe,
    pending: Mutex<Backlog>,
    pub eof_grace: Duration,
}

impl Single {
    pub fn new(ready: Probe, eof_grace: Duration) -> Self {
        Self {
            ready,
            pending: Mutex::default(),
            eof_grace,
        }
    }

    pub fn probe(&self) -> Result<Probe> {
        let pending = self.pending.lock().map_err(|_| FAILED)?;
        Ok(Probe {
            is_streaming: pending.active.is_some(),
            pending_message_count: pending.waiting.len() as u64,
            ..self.ready.clone()
        })
    }

    pub fn inject(
        &self,
        relay: &Arc<Relay>,
        rid: &str,
        id: &str,
        reference: &str,
        deadline: Instant,
    ) -> Result<Value> {
        if id.len() > 4096 || reference.len() > 1024 || relay.pipe.frozen() {
            return Err(INVALID.into());
        }
        let seq = RecordRef::parse(reference)?.seq;
        // A retry of the in-flight reference reads its existing sidecar;
        // it must not wait for the turn to release the submission lock.
        if self.pending.lock().map_err(|_| FAILED)?.active == Some(seq) {
            relay.verify()?;
            return Ok(json!({"prior":true}));
        }
        let ticket = Ticket {
            rid: rid.into(),
            id: id.into(),
            reference: reference.into(),
        };
        let Some(submit) = ticket.read(relay)? else {
            return Ok(json!({"prior":true}));
        };
        {
            let mut pending = self.pending.lock().map_err(|_| FAILED)?;
            if pending.active.is_some() {
                if pending.waiting.len() < LIMIT {
                    pending.waiting.entry(seq).or_insert(ticket);
                }
                return Err("busy".into());
            }
            pending.active = Some(seq);
        }
        let (tx, rx) = mpsc::sync_channel(1);
        let owner = relay.clone();
        thread::spawn(move || {
            let _ = ticket.run(&owner, submit, deadline, Some(&tx));
            drop(tx);
            // Exactly one consumer per active generation. Reopen the inbox
            // reference, lock and verify again for every first submission.
            while let Some(ticket) = owner.single.as_ref().and_then(Self::next) {
                if owner.pipe.failed() || owner.pipe.frozen() {
                    break;
                }
                let deadline = Instant::now() + TIMEOUT;
                if let Ok(Some(submit)) = ticket.read(&owner) {
                    let _ = ticket.run(&owner, submit, deadline, None);
                }
            }
        });
        rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|_| Err("uncertain".into()))
    }

    fn next(&self) -> Option<Ticket> {
        let mut pending = self.pending.lock().ok()?;
        if let Some((seq, ticket)) = pending.waiting.pop_first() {
            pending.active = Some(seq);
            Some(ticket)
        } else {
            pending.active = None;
            None
        }
    }
}

impl Ticket {
    fn read(&self, relay: &Relay) -> Result<Option<RpcSubmission>> {
        let inbox = relay.verify()?;
        let target = &relay.target;
        target.ready_for_input(relay.proof.pi, &inbox)?;
        rpc_submission(
            &inbox,
            &target.scope.agent,
            &self.id,
            &self.reference,
            &target.provenance(&inbox),
        )
    }

    fn run(
        &self,
        relay: &Arc<Relay>,
        submit: RpcSubmission,
        deadline: Instant,
        reply: Option<&SyncSender<Result<Value>>>,
    ) -> Result<()> {
        let submit = Arc::new(submit);
        let lock = submit.clone();
        let owner = relay.clone();
        let rid = self.rid.clone();
        let events = relay.pipe.submit(
            self.rid.clone(),
            submit.text.clone(),
            Box::new(move || {
                owner
                    .target
                    .ready_for_input(owner.proof.pi, &owner.verify()?)?;
                if Instant::now() >= deadline || owner.pipe.frozen() || owner.pipe.failed() {
                    return Err(FAILED.into());
                }
                lock.begin(&rid)
            }),
            deadline,
        )?;
        // A lost binding, disconnection or timeout never grants a second write.
        // Stay here until terminal evidence even when the sender has gone away.
        let mut accepted = false;
        for event in events {
            match event {
                Event::Failed { reason } => {
                    if !accepted {
                        submit.failed(&self.rid, &reason)?;
                        if let Some(tx) = reply {
                            let _ = tx.try_send(Err(reason));
                        }
                    }
                    break;
                }
                Event::Accepted { token } if token == self.rid => {
                    accepted = true;
                    let result = relay
                        .verify()
                        .and_then(|_| submit.accept(&token, "started"))
                        .map(|()| json!({"disposition":"started"}));
                    if let Some(tx) = reply {
                        let _ = tx.try_send(result);
                    }
                }
                Event::Rejected { token, .. } if token == self.rid => {
                    relay.verify()?;
                    submit.reject()?;
                    if let Some(tx) = reply {
                        let _ = tx.try_send(Err("rejected".into()));
                    }
                    break;
                }
                Event::Finished { token, .. } if token == self.rid => break,
                _ => {}
            }
        }
        Ok(())
    }
}
