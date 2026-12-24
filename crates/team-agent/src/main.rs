//! `team-agent` 二进制入口。

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned());
    let command = args.next();
    if command.as_deref() == Some("__node-return") {
        return team_agent::cli::run_node_return(&args.collect::<Vec<_>>()).map_err(anyhow::Error::msg);
    }
    #[cfg(unix)]
    if command.as_deref() == Some("__pi-launch-env") {
        return team_agent::tmux_backend::pi_launch_env(&args.collect::<Vec<_>>())
            .map_err(|_| anyhow::anyhow!("Pi launch environment not available"));
    }
    #[cfg(unix)]
    if matches!(command.as_deref(), Some("pi-rpc" | "__pi-rpc-relay")) {
        let args = args.collect::<Vec<_>>();
        let result = if command.as_deref() == Some("pi-rpc") {
            team_agent::pi_rpc::command(&args).map(|()| 0)
        } else {
            team_agent::pi_rpc::run(&args)
        };
        std::process::exit(result.unwrap_or_else(|error| {
            eprintln!("{}", error.chars().take(256).collect::<String>());
            1
        }));
    }
    if let Some(mode @ ("agenda-run" | "submit-owner" | "submit-executor")) = command.as_deref() {
        let mut workspace = None;
        let mut team = None;
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--workspace" if workspace.is_none() => {
                    workspace = args.next().map(std::path::PathBuf::from)
                }
                "--team" if team.is_none() => team = args.next(),
                other => return Err(anyhow::anyhow!("unknown {mode} argument: {other}")),
            }
        }
        let workspace =
            workspace.ok_or_else(|| anyhow::anyhow!("{mode} requires --workspace"))?;
        let team = team.ok_or_else(|| anyhow::anyhow!("{mode} requires --team"))?;
        use team_agent::station::agenda;
        match mode {
            "submit-owner" => agenda::run_submit_owner(&workspace, &team),
            "submit-executor" => agenda::run_submit_executor(&workspace, &team),
            _ => agenda::run(&workspace, &team),
        }.map_err(anyhow::Error::msg)?;
        return Ok(());
    }
    #[cfg(unix)]
    if matches!(command.as_deref(), Some("contract-mcp")) {
        team_agent::contract_runtime::mcp::run(&args.collect::<Vec<_>>())
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        return Ok(());
    }
    if matches!(command.as_deref(), Some("fake-worker")) {
        let mut workspace = None;
        let mut agent_id = None;
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--workspace" => workspace = args.next().map(std::path::PathBuf::from),
                "--agent-id" => agent_id = args.next(),
                other => return Err(anyhow::anyhow!("unknown fake-worker argument: {other}")),
            }
        }
        let workspace =
            workspace.ok_or_else(|| anyhow::anyhow!("fake-worker requires --workspace <path>"))?;
        let agent_id =
            agent_id.ok_or_else(|| anyhow::anyhow!("fake-worker requires --agent-id <id>"))?;
        let stdin = std::io::stdin();
        let stdout = std::io::stdout();
        team_agent::fake_worker::run(&workspace, &agent_id, stdin.lock(), stdout.lock())
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        return Ok(());
    }
    if matches!(command.as_deref(), Some("mcp-server" | "mcp-tool-once")) {
        let mut workspace = None;
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--workspace" => workspace = args.next().map(std::path::PathBuf::from),
                other => return Err(anyhow::anyhow!("unknown mcp-server argument: {other}")),
            }
        }
        // A resident server can outlive its cwd; its explicit workspace still applies.
        let workspace = workspace.map_or_else(std::env::current_dir, Ok)?;
        if command.as_deref() == Some("mcp-tool-once") {
            std::process::exit(team_agent::mcp_server::tool_once(&workspace)?);
        } else {
            team_agent::mcp_server::main(&workspace, &[])?;
        }
        return Ok(());
    }
    let cwd = std::env::current_dir();
    let code = team_agent::cli::run_os(std::env::args_os().skip(1), cwd.as_deref().ok());
    std::process::exit(code.code());
}
