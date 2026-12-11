//! Protocol observations for an existing native seat.
use super::{
    backend::{Backend, BackendError},
    registry,
};
use std::time::Duration;
use team_agent_contract::contract::{delivery::InputSurface, probe::*, types::*};
use team_agent_contract::host::{
    clock::{Clock, RealClock},
    process::verify_native_ancestry,
};
use team_agent_contract::orchestration::{physical::*, store::*, supervisor::*};
use team_agent_contract::runtime::probes::*;

pub(super) fn protocol(
    backend: &mut Backend,
    seat: &SeatRecord,
    clock: &RealClock,
) -> Result<ProtocolSnapshot, BackendError> {
    collect(backend, seat, clock, true)
}

/// Status distinguishes a ready MCP server from a physically confirmed worker.
pub(crate) fn status_worker_readiness(backend: &mut Backend, id: &str, row: &serde_json::Value) -> Result<(bool, bool), BackendError> {
    let Some(seat) = backend.store.seat(&SeatId::new(id)?)? else { return Ok((false, false)); };
    if !matches!(seat.status, SeatStatus::Starting | SeatStatus::Ready)
        || row["contract_scope"].as_str() != Some(seat.identity.scope.as_str())
        || row["contract_instance"].as_str() != Some(seat.identity.instance.as_str())
        || row["generation"].as_u64() != Some(seat.identity.generation.0)
    {
        return Ok((false, false));
    }
    let protocol = host_send_protocol(backend, &seat, &RealClock::new())?;
    if matches!(protocol.server.outcome, ProbeOutcome::Observed(s) if s.initialize_response_written && s.tools_list_response_written) {
        return Ok((true, true));
    }

    // A committed resume plus its still-live replacement proves spawn, not a new MCP handshake.
    let Some(session) = seat.session.as_ref().filter(|session| row["status"] == "running"
        && session.source == seat.identity && row["session_id"].as_str() == Some(session.native_session.as_str()))
    else { return Ok((false, false)); };
    let preserved = backend.store.creation_receipt(&seat.identity.seat, Some(&seat.identity))?.is_some_and(|receipt|
        receipt.kind == TransactionKind::Restart && receipt.outcome == Outcome::Committed
        && receipt.native_launch == Some(Operation::Resume)
        && receipt.parent.as_ref().and_then(|parent| parent.session.as_ref())
            .is_some_and(|source| source.native_session == session.native_session));
    let spawned = preserved && super::backend::validate_delivery_target(
        &backend.binding, &seat, Duration::from_secs(2),
    ).is_ok();
    Ok((false, spawned))
}

pub(super) fn host_send_protocol(backend: &mut Backend, seat: &SeatRecord, clock: &RealClock) -> Result<ProtocolSnapshot, BackendError> {
    collect(backend, seat, clock, false)
}

fn collect(backend: &mut Backend, seat: &SeatRecord, clock: &RealClock, include_binding: bool) -> Result<ProtocolSnapshot, BackendError> {
    let target = seat.physical.as_ref().ok_or(BackendError::Metadata)?;
    let active: Vec<_> = backend
        .store
        .connections(&seat.identity)?
        .into_iter()
        .filter(|record| {
            !record.closed
                && record.identity == seat.identity
                && record.server_key == seat.server_key
                && record.binding_key == seat.binding_key
                && record.native_process == target.process
                && verify_native_ancestry(&record.process, &record.native_process).is_ok()
        })
        .collect();
    if active.len() != 1 {
        return Ok(collect_protocol(
            target,
            &seat.identity.instance,
            &seat.server_key,
            &[],
            clock.now(),
            Duration::from_secs(2),
        ));
    }
    let connection = &active[0];
    let facts = backend
        .store
        .connection_facts(&seat.identity, &connection.connection)?;
    let mut events = Vec::new();
    // T3a is connection state, sampled against BOTH captured process births.
    // Completed server writes are never promoted to client discovery.
    for (fact, protocol) in [
        (
            "initialize_response_written",
            ProtocolFact::InitializeResponseWritten {
                server_instance: connection.connection.clone(),
            },
        ),
        (
            "tools_list_response_written",
            ProtocolFact::ToolsListResponseWritten {
                server_instance: connection.connection.clone(),
            },
        ),
    ] {
        if facts.iter().any(|value| value == fact) {
            events.push(ProtocolEvent {
                scope: target.scope(
                    events.len() as u64,
                    clock.now(),
                    Duration::from_secs(2),
                    "live-owned-stdio-state",
                ),
                fact: protocol,
            });
        }
    }
    if include_binding && registry::provider(seat.provider.as_str())?.uses_tool_roundtrips() {
        let session = seat.session.as_ref().ok_or(BackendError::Metadata)?;
        if target.identity() != &seat.identity || target.binding != seat.binding_key
            || target.provider != seat.provider || target.native != seat.native
            || target.native_session.as_ref() != Some(&session.native_session)
            || session.source != seat.identity || session.provider != seat.provider
            || session.native != seat.native || session.cwd != target.cwd
        {
            return Err(ContractError::Mismatch("native roundtrip current binding").into());
        }
        // The core returns only per-tool invocation + actual successful
        // write/flush pairs for THIS captured connection and generation.
        // Server list writes or another connection's facts cannot qualify.
        let tools = backend.store.completed_connection_tools(&seat.identity, &connection.connection)?;
        if !tools.is_empty() {
            events.push(ProtocolEvent {
                scope: target.scope(events.len() as u64, clock.now(), Duration::from_secs(2),
                    "live-native-tool-roundtrip-ledger"),
                fact: ProtocolFact::ClientBound {
                    server_instance: connection.connection.clone(),
                    evidence: ClientBindingEvidence {
                        server_key: seat.server_key.clone(), tools,
                        source: ClientBindingSource::NativeToolRoundtrip,
                    },
                },
            });
        }
    }
    Ok(collect_protocol(
        target,
        &connection.connection,
        &seat.server_key,
        &events,
        clock.now(),
        Duration::from_secs(2),
    ))
}

// Messaging and result presentation are owned by station::send, not this
// lifecycle observer. No historical outbox item is replayed on a tick.
