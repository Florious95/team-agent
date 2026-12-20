//! First input can start a lazy plugin. It cannot stand in for a handshake.
use std::time::Duration;
use team_agent_contract::{
    contract::{delivery::DeliveryEffect, session::CwdIdentity, types::*},
    host::clock::RealClock,
    orchestration::store::*,
    providers::{agy, codex},
    runtime::delivery::BootstrapCommit,
};

#[test]
fn only_the_lazy_plugin_opts_in_not_an_eager_worker() {
    let executable = std::env::current_exe().unwrap();
    let lazy = agy::AgyAdapter::new(agy::McpStdio {
        executable: executable.clone(),
        arguments: vec![],
        environment: Default::default(),
    })
    .unwrap();
    let eager = codex::CodexAdapter::new(codex::McpStdio {
        executable,
        arguments: vec![],
        environment: Default::default(),
    })
    .unwrap();
    assert!(lazy
        .hooks()
        .interaction
        .require("agy")
        .unwrap()
        .defers_mcp_until_first_input());
    assert!(!eager
        .hooks()
        .interaction
        .require("codex")
        .unwrap()
        .defers_mcp_until_first_input());
}

#[test]
fn first_input_reservation_is_durable_fenced_and_does_not_create_a_connection() {
    let root = std::env::temp_dir().canonicalize().unwrap().join(format!(
        "agy-first-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let scope = ScopeId::new("owner").unwrap();
    let endpoint = "first-input";
    let mut store = ContractStore::create(&root, scope.clone(), endpoint).unwrap();
    let owner = store
        .propose_identity(&SeatId::new("echo").unwrap())
        .unwrap();
    let seat = SeatRecord {
        identity: owner.clone(),
        provider: ProviderId::new(agy::ID).unwrap(),
        native: NativeIdentity {
            version: "1.5.22".into(),
            harness: "agy".into(),
            ui: "tui".into(),
            platform: Platform::MacOs,
            executable_sha256: Digest([1; 32]),
        },
        cwd: CwdIdentity {
            path: root.clone(),
            identity: Digest([2; 32]),
        },
        endpoint: endpoint.into(),
        pane: "%1".into(),
        binding_key: "binding".into(),
        profile: agy::interaction::PROFILE.into(),
        server_key: agy::server_name(&owner),
        evidence_kind: EvidenceKind::Fixture,
        status: SeatStatus::Ready,
        process: None,
        physical: None,
        session: None,
        resources: vec![],
        workspace_resources: vec![],
        bootstrap_used: false,
    };
    // Exercise the store transaction only. No fixture can authorize a physical paste.
    let mut op = OperationRecord {
        id: OperationId::new("launch").unwrap(),
        kind: TransactionKind::Startup,
        target: seat,
        parent: None,
        phase: Phase::F0Preflight,
        pending: None,
        spawn_observation: None,
        native_launch: Some(Operation::Fresh),
        resources: vec![],
        effect: DeliveryEffect::NoEffect,
        outcome: Outcome::Running,
        preserved: vec![],
        failure: None,
        recovery_failure: None,
        stop_receipt: None,
    };
    SeatAuthority::begin(&mut store, &op).unwrap();
    op.outcome = Outcome::Committed;
    op.phase = Phase::F5Receipt;
    SeatAuthority::save(&mut store, &op, true).unwrap();
    let clock = RealClock::new();
    let deadline = Duration::from_secs(30);
    let attempt = AttemptId::new("first").unwrap();
    let mut stale = owner.clone();
    stale.generation.0 += 1;
    assert!(store.consume(&stale, &attempt, &clock, deadline).is_err());
    assert!(store
        .consume(&owner, &attempt, &clock, Duration::ZERO)
        .is_err());
    assert!(!store.assert_current(&owner).unwrap().bootstrap_used);
    let mut competitor = ContractStore::open(&root, scope.clone(), endpoint).unwrap();
    store.consume(&owner, &attempt, &clock, deadline).unwrap();
    let other = AttemptId::new("second").unwrap();
    assert!(competitor
        .consume(&owner, &other, &clock, deadline)
        .is_err());
    let mut reopened = ContractStore::open(&root, scope, endpoint).unwrap();
    assert!(reopened.assert_current(&owner).unwrap().bootstrap_used);
    assert!(reopened
        .consume(&owner, &attempt, &clock, deadline)
        .is_err());
    assert!(reopened.connections(&owner).unwrap().is_empty());
    std::fs::remove_dir_all(root).unwrap();
}
