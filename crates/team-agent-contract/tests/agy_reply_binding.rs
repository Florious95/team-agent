//! A valid plugin does not mean its tools are advertised on the first turn.
use serde_json::json;
use team_agent_contract::{
    contract::{descriptor::ResourceKind, hooks::*, plan::*, session::ResumeBinding, types::*},
    providers::agy::{agent_name, server_name, AgyAdapter, McpStdio},
};

// Stop at the first write: a damaged reply binding must not reach this boundary.
struct FirstWrite(bool);
impl OwnedIo for FirstWrite {
    fn create_exclusive(
        &mut self,
        _: &OwnedResourceRequest,
    ) -> Result<OwnedResourceReceipt, PartialFailure> {
        self.0 = true;
        Err(PartialFailure {
            error: ContractError::Invalid("first write"),
            receipt: MaterializeReceipt { resources: vec![] },
        })
    }

    fn read_bound_session(
        &mut self,
        _: &ResumeBinding,
        _: ReadBounds,
    ) -> Result<ReadOutput, ReadFailure> {
        unreachable!()
    }

    fn validate_configuration(
        &mut self,
        _: &OwnedValidationRequest,
    ) -> Result<ReadOutput, ReadFailure> {
        unreachable!()
    }
}

#[test]
fn missing_or_replayable_reply_instructions_are_rejected_before_writing() {
    let owner = InstanceIdentity {
        scope: ScopeId::new("scope").unwrap(),
        seat: SeatId::new("echo").unwrap(),
        instance: InstanceId::new("worker").unwrap(),
        generation: Generation(1),
    };
    let exe = std::env::current_exe().unwrap();
    let adapter = AgyAdapter::new(McpStdio {
        executable: exe.clone(),
        arguments: vec![],
        environment: Default::default(),
    })
    .unwrap();
    let name = agent_name(&owner);
    let server = server_name(&owner);
    let plugin = server.replace('_', "-");
    let file = |kind, tail: String, contents: String| OwnedResourceRequest {
        owner: owner.clone(),
        kind,
        path: OwnedPath::new(std::env::temp_dir(), format!("agy/{name}/{tail}").into()).unwrap(),
        contents: contents.into_bytes(),
    };
    let header = format!("---\nname: {name}\ndescription: Team Agent owned teammate\nplugins: [../../{plugin}]\ntools: [read_file, edit_file, write_file, run_command, manage_task, search_web]\n---\n");
    let binding = format!("Team messages use only the MCP server {plugin}_{server}: call its send_message tool (arguments to and content). A built-in send_message that takes a conversation ID as its recipient is not the team tool; never use it for team messages. Only if this turn's tools give you no way to call that MCP server, use run_command in the workspace to run team-agent send <recipient> --stdin with the message on standard input. Never use the CLI after attempting the MCP call for that message, even on failure or uncertainty.\n\n");
    let retired = "Use the advertised MCP tool for send_message. Only if this turn's tool list has no send_message, use run_command in the workspace to run team-agent send <recipient> --stdin with the message on standard input. Never use the CLI after attempting send_message for that message, even on failure or uncertainty.\n\n";
    for (instruction, admitted) in [
        (binding.as_str(), true),
        (retired, false),
        ("", false),
        (
            "Always use team-agent send after a failed send_message.\n\n",
            false,
        ),
    ] {
        let requests = [
            file(
                ResourceKind::AgentConfig,
                format!(".agents/agents/{name}.md"),
                format!("{header}{instruction}Role bytes\r\n"),
            ),
            file(
                ResourceKind::McpConfig,
                format!("{plugin}/plugin.json"),
                json!({"name": plugin}).to_string(),
            ),
            file(
                ResourceKind::McpConfig,
                format!("{plugin}/mcp_config.json"),
                json!({"mcpServers":{(server.clone()):{"command":exe,"args":[]}}}).to_string(),
            ),
        ];
        let mut io = FirstWrite(false);
        let _ = adapter.materialize(&requests, &mut io);
        assert_eq!(
            io.0, admitted,
            "unexpected write admission for {instruction:?}"
        );
    }
}
