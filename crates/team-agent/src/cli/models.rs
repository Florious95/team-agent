//! Read-only provider model catalog discovery for `team-agent models`.
use super::{CliError, CmdOutput, CmdResult, ExitCode, ModelsArgs};
use serde_json::{json, Value};
#[cfg(test)]
use std::path::Path;
#[cfg(test)]
use std::time::Duration;

#[cfg(test)]
const MAX_CATALOG_BYTES: u64 = 1024 * 1024;
type ModelRecord = crate::provider::model_catalog::ModelRecord;

pub fn cmd_models(args: &ModelsArgs) -> Result<CmdResult, CliError> {
    #[cfg(unix)]
    if let Some(descriptor) = crate::contract_runtime::registry::declared(&args.provider) {
        // A role's provider names its catalog: `agent` or `cursor-agent` is the
        // Cursor leaf; `codex` and `grok` are the Codex and Grok Build leaves.
        let args = ModelsArgs { provider: descriptor.identity.id.into(), ..args.clone() };
        return crate::contract_runtime::discovery::models(&args);
    }
    let records = match crate::provider::model_catalog::discover_model_catalog(&args.provider) {
        Ok(records) => records,
        Err(error) => {
            let message = error.message(&args.provider);
            let action = error.action(&args.provider);
            return Ok(failure_with_action(args, &message, &action));
        }
    };
    render_catalog(args, records)
}

pub(crate) fn narrow_catalog(args: &ModelsArgs, count: usize) -> Option<CmdResult> {
    if count <= 10 {
        return None;
    }
    let action = format!(
        "Narrow with team-agent models --provider {} --search <term>.",
        args.provider
    );
    Some(CmdResult::human(if args.json {
        json!({"schema_version":"models.v1", "ok":true, "provider":args.provider,
            "match_count":count, "models":[], "action":action})
        .to_string()
    } else {
        format!("{count} matches. {action}")
    }))
}

fn render_catalog(args: &ModelsArgs, all: Vec<ModelRecord>) -> Result<CmdResult, CliError> {
    let visible = args.search.as_deref().map_or_else(
        || all.clone(),
        |search| {
            all.iter()
                .filter(|model| crate::provider::model_catalog::model_matches(model, search))
                .cloned()
                .collect()
        },
    );
    if let Some(summary) = narrow_catalog(args, visible.len()) {
        return Ok(summary);
    }
    let current = if args.provider == "pi" {
        current_role_model(&all.iter().map(|model| model.id.clone()).collect::<Vec<_>>())
    } else {
        None
    };
    let entries: Vec<Value> = visible.iter().map(|model| json!({
        "role_model": model.id,
        "current": if args.provider == "pi" { json!(current.as_deref() == Some(model.id.as_str())) } else { Value::Null },
        "provider": model.provider,
        "vendor": model.vendor,
        "model_id": model.id,
        "display_name": model.display_name,
        "default": model.default,
        "aliases": model.aliases,
    })).collect();
    let provider = args.provider.as_str();
    let value = json!({
        "schema_version": "models.v1", "ok": true, "provider": provider, "models": entries,
        "auth": "ok", "auth_basis": "catalog_visibility", "current_role_model": current, "search": args.search,
    });
    if args.json {
        Ok(CmdResult {
            output: CmdOutput::Human(serde_json::to_string(&value)?),
            exit: ExitCode::Ok,
            as_json: false,
            preserve_json_order: true,
        })
    } else {
        let mut lines = vec![format!(
            "models.v1 | {provider} models (copyable model_id):"
        )];
        lines.push("PROVIDER VENDOR MODEL_ID DISPLAY_NAME CURRENT DEFAULT".to_string());
        lines.extend(visible.iter().map(|model| {
            format!(
                "{} {} {} {} {} {}",
                model.provider,
                model.vendor,
                model.id,
                model.display_name,
                if args.provider == "pi" {
                    (current.as_deref() == Some(model.id.as_str())).to_string()
                } else {
                    "—".to_string()
                },
                model
                    .default
                    .map_or_else(|| "—".to_string(), |value| value.to_string()),
            )
        }));
        lines.push(format!(
            "auth: ok (catalog_visibility); {} model(s)",
            visible.len()
        ));
        if visible.is_empty() {
            lines.push("No models matched. Try another --search term.".to_string());
        }
        Ok(CmdResult::human(lines.join("\n")))
    }
}

#[cfg(test)]
fn cmd_models_with(
    args: &ModelsArgs,
    program: &Path,
    timeout: Duration,
    max_bytes: u64,
) -> Result<CmdResult, CliError> {
    let bytes = match run_catalog(program, timeout, max_bytes) {
        Ok(bytes) => bytes,
        Err(message) => return Ok(failure(args, &message)),
    };
    let all = match crate::provider::model_catalog::parse_pi_catalog(&bytes).map_err(|error| error.message("pi")) {
        Ok(models) => models,
        Err(message) => return Ok(failure(args, &message)),
    };
    render_catalog(args, all)
}

#[cfg(test)]
fn failure(args: &ModelsArgs, message: &str) -> CmdResult {
    let action = if message.starts_with("unsupported model provider") {
        "choose a supported provider: pi, codex, claude, or claude_code".to_string()
    } else {
        let executable = match args.provider.as_str() {
            "codex" => "codex",
            "claude" | "claude_code" => "claude",
            _ => "pi",
        };
        format!("install or repair the PATH-first `{executable}` executable, then retry `team-agent models --provider {}`", args.provider)
    };
    failure_with_action(args, message, &action)
}

fn failure_with_action(args: &ModelsArgs, message: &str, action: &str) -> CmdResult {
    let value = json!({ "schema_version": "models.v1", "ok": false, "provider": args.provider, "auth": "not_ready", "auth_basis": "catalog_visibility", "models": Value::Array(Vec::new()), "current_role_model": Value::Null, "error": message, "action": action });
    if args.json {
        let text = serde_json::to_string(&value)
            .unwrap_or_else(|_| "{\"schema_version\":\"models.v1\",\"ok\":false}".to_string());
        CmdResult {
            output: CmdOutput::Human(text),
            exit: ExitCode::Error,
            as_json: false,
            preserve_json_order: true,
        }
    } else {
        CmdResult { output: CmdOutput::Human(format!("models.v1 | error: {message}\naction: {action}\nauth: not_ready (catalog_visibility)")), exit: ExitCode::Error, as_json: false, preserve_json_order: false }
    }
}
fn current_role_model(models: &[String]) -> Option<String> {
    current_role_model_from(
        models,
        std::env::var("PI_PROVIDER").ok().as_deref(),
        std::env::var("PI_MODEL").ok().as_deref(),
    )
}
fn current_role_model_from(
    models: &[String],
    provider: Option<&str>,
    model: Option<&str>,
) -> Option<String> {
    let exact = format!("{}/{}", provider?, model?);
    models
        .iter()
        .any(|candidate| candidate == &exact)
        .then_some(exact)
}

/// Injectable executable, deadline, and byte-limit boundary for deterministic tests.
#[cfg(test)]
fn run_catalog(program: &Path, timeout: Duration, max_bytes: u64) -> Result<Vec<u8>, String> {
    crate::lifecycle::launch::pi_mcp::run_pi_catalog(program, timeout, max_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Instant;

    #[cfg(unix)]
    static FIXTURE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

    #[cfg(unix)]
    #[test]
    fn real_dispatcher_child_helper() -> crate::TestResult {
        if std::env::var_os("TEAM_AGENT_MODELS_CHILD").is_none() {
            return Ok(());
        }
        let args: Vec<String> =
            serde_json::from_str(&std::env::var("TEAM_AGENT_MODELS_ARGS")?)?;
        println!("__TEAM_AGENT_MODELS_CLI_OUTPUT_v1__");
        use std::io::Write;
        std::io::stdout().flush()?;
        let exit = crate::cli::emit::run(&args, Path::new("/tmp"));
        std::process::exit(exit.code())
    }

    #[cfg(unix)]
    #[test]
    fn real_dispatcher_isolated_success_json_human_and_no_match() -> crate::TestResult {
        let pi = fixture("printf 'provider model\\nopenai-codex gpt-5.6-sol\\n'")?;
        let dir = pi.parent().ok_or("parent directory")?.to_path_buf();
        let run_child = |args: &[&str], model: &str| -> crate::TestResult<_> {
            Ok(std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "cli::models::tests::real_dispatcher_child_helper",
                    "--nocapture",
                ])
                .env("TEAM_AGENT_MODELS_CHILD", "1")
                .env(
                    "TEAM_AGENT_MODELS_ARGS",
                    serde_json::to_string(args)?,
                )
                .env("PATH", &dir)
                .env("PI_PROVIDER", "openai-codex")
                .env("PI_MODEL", model)
                .output()?)
        };
        let json = run_child(&["models", "--provider", "pi", "--json"], "gpt-5.6-sol")?;
        assert!(json.status.success());
        let output = String::from_utf8(json.stdout)?;
        let cli_output = output
            .split("__TEAM_AGENT_MODELS_CLI_OUTPUT_v1__\n")
            .nth(1)
            .ok_or("CLI output marker")?;
        let value: Value = serde_json::from_str(cli_output.trim())?;
        assert_eq!(value["schema_version"], "models.v1");
        assert_eq!(value["models"][0]["role_model"], "openai-codex/gpt-5.6-sol");
        assert_eq!(value["models"][0]["current"], true);
        let human = run_child(
            &["models", "--provider", "pi", "--search", "absent"],
            "missing",
        )?;
        assert!(human.status.success());
        let human_output = String::from_utf8(human.stdout)?;
        let text = human_output
            .split("__TEAM_AGENT_MODELS_CLI_OUTPUT_v1__\n")
            .nth(1)
            .ok_or("CLI output marker")?;
        assert!(
            text.contains("No models matched. Try another --search term.")
                && text.contains("auth: ok")
        );
        let null = run_child(&["models", "--provider", "pi", "--json"], "missing")?;
        let null_output = String::from_utf8(null.stdout)?;
        let null_cli = null_output
            .split("__TEAM_AGENT_MODELS_CLI_OUTPUT_v1__\n")
            .nth(1)
            .ok_or("CLI output marker")?;
        let null_value: Value = serde_json::from_str(null_cli.trim())?;
        assert!(null.status.success() && null_value["current_role_model"].is_null());
        std::fs::write(&pi, "#!/bin/sh\nprintf 'sensitive-stderr' >&2\nexit 7\n")?;
        let failed = run_child(&["models", "--provider", "pi", "--json"], "missing")?;
        assert!(!failed.status.success());
        let failed_output = String::from_utf8(failed.stdout)?;
        let failed_cli = failed_output
            .split("__TEAM_AGENT_MODELS_CLI_OUTPUT_v1__\n")
            .nth(1)
            .ok_or("CLI output marker")?;
        assert!(!failed_cli.contains("sensitive-stderr"));
        assert_eq!(
            std::fs::read_to_string(pi.with_extension("count"))?
                .lines()
                .count(),
            3
        );
        cleanup_fixture(&pi);
        Ok(())
    }

    #[test]
    fn current_model_is_deterministic() {
        let models = vec!["openai-codex/gpt-5.6-sol".into()];
        assert_eq!(
            current_role_model_from(&models, Some("openai-codex"), Some("gpt-5.6-sol")),
            Some("openai-codex/gpt-5.6-sol".into())
        );
        assert_eq!(
            current_role_model_from(&models, Some("openai-codex"), Some("other")),
            None
        );
        assert_eq!(
            current_role_model_from(&models, None, Some("gpt-5.6-sol")),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn search_survives_unrelated_spaced_model_ids() -> crate::TestResult {
        let catalog =
            include_str!("../lifecycle/tests/fixtures/pi_list_models_spaced_ids.stdout.txt");
        let path = fixture(&format!("printf '%s' '{catalog}'"))?;
        let result = cmd_models_with(
            &ModelsArgs {
                provider: "pi".into(),
                search: Some("gpt-5.6-luna".into()),
                json: true,
            },
            &path,
            Duration::from_secs(10),
            MAX_CATALOG_BYTES,
        )?;
        cleanup_fixture(&path);
        assert_eq!(result.exit, ExitCode::Ok);
        let CmdOutput::Human(text) = result.output else {
            return Err("expected JSON projection".into())
        };
        let value: Value = serde_json::from_str(&text)?;
        assert_eq!(value["ok"], true);
        assert_eq!(value["auth"], "ok");
        let models = value["models"].as_array().ok_or("array field")?;
        assert_eq!(models.len(), 2);
        assert_eq!(models[0]["role_model"], "openai-codex/gpt-5.6-luna");
        assert_eq!(models[1]["role_model"], "team-agent/gpt-5.6-luna");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn cursor_contract_catalog_uses_public_launcher_metadata_then_exact_ids() -> crate::TestResult {
        let program = fixture_program("cursor-agent", r#"
test "$#" = 1 || exit 9
case "$1" in
  --version) printf '%s\n' '2026.10.01-a1b2c3' ;;
  --list-models) exec /bin/cat "$TEAM_AGENT_MODELS_FIXTURE" ;;
  *) exit 9 ;;
esac"#)?;
        let mut cursor = CliFixture::new(program);
        let response = cursor.program.with_extension("stdout");
        std::fs::write(&response, include_bytes!("../../../team-agent-contract/tests/fixtures/cursor-2026.10.01-models.txt"))?;
        cursor.response = Some(response);
        let output = run_public_models_cli(&cursor.program, cursor.response.as_deref(),
            &["models", "--provider", "cursor", "--search", "gpt-5.6-luna-xhigh", "--json"])?;
        let text = public_cli_text(&output)?;
        let calls = std::fs::read_to_string(cursor.program.with_extension("count"))?;
        assert!(output.status.success(), "{text}");
        assert_eq!(calls, "1:--version\n1:--list-models\n");
        let value: Value = serde_json::from_str(text.trim())?;
        assert_eq!(value["provider"], "cursor");
        assert_eq!(value["auth"], "unknown");
        assert_eq!(value["source"]["schema"], "cursor-list-models-text-v1");
        assert_eq!(value["source"]["identity_scope"], "catalog_only");
        assert!(value["models"].as_array().ok_or("array field")?.iter().any(|row| row["model_id"] == "gpt-5.6-luna-xhigh"));
        assert!(value["models"].as_array().ok_or("array field")?.iter().all(|row| row["role_model"] == row["model_id"]));
        assert!(value["current_role_model"].is_null());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn grok_build_contract_catalog_runs_the_public_grok_found_on_path() -> crate::TestResult {
        // The public `grok` provider name declares the Grok Build leaf; both
        // names read the same contract catalog.
        for name in ["grok_build", "grok"] {
            let program = fixture_program("grok", r#"
test "$#" = 1 || exit 9
case "$1" in
  --version) printf '%s\n' 'grok 1.0.52 (0920c8169e27)' ;;
  models) exec /bin/cat "$TEAM_AGENT_MODELS_FIXTURE" ;;
  *) exit 9 ;;
esac"#)?;
            let mut grok = CliFixture::new(program);
            let response = grok.program.with_extension("stdout");
            std::fs::write(&response, include_bytes!("../provider/testdata/grok-models-authenticated.stdout"))?;
            grok.response = Some(response);
            let output = run_public_models_cli(&grok.program, grok.response.as_deref(),
                &["models", "--provider", name, "--json"])?;
            let text = public_cli_text(&output)?;
            let calls = std::fs::read_to_string(grok.program.with_extension("count")).unwrap_or_default();
            assert!(output.status.success(), "{name}: {text}");
            // Whatever `grok` PATH selects answers every probe; no install path is assumed.
            assert_eq!(calls, "1:--version\n1:models\n", "{name}");
            let value: Value = serde_json::from_str(text.trim())?;
            assert_eq!(value["provider"], "grok_build", "{name}");
            assert_eq!(value["source"]["executable"], grok.program.to_str().ok_or("UTF-8 path")?, "{name}");
            assert!(value["models"].as_array().ok_or("array field")?.iter().any(|row| row["model_id"] == "grok-4.7-build-fast"), "{name}");
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn every_cursor_provider_name_reads_the_contract_catalog_through_cursor_agent() -> crate::TestResult {
        use std::os::unix::fs::PermissionsExt;
        for name in ["cursor_agent", "cursor-agent", "agent"] {
            let mut cursor = CliFixture::new(fixture_program("cursor-agent", r#"
test "$#" = 1 || exit 9
case "$1" in
  --version) printf '%s\n' '2026.10.01-a1b2c3' ;;
  --list-models) exec /bin/cat "$TEAM_AGENT_MODELS_FIXTURE" ;;
  *) exit 9 ;;
esac"#)?);
            let response = cursor.program.with_extension("stdout");
            std::fs::write(&response, include_bytes!("../../../team-agent-contract/tests/fixtures/cursor-2026.10.01-models.txt"))?;
            cursor.response = Some(response);
            // The legacy binary name on PATH is never what runs.
            let legacy = cursor.program.parent().ok_or("parent directory")?.join("agent");
            std::fs::write(&legacy, "#!/bin/sh\nprintf 'called' > \"$0.called\"\nexit 9\n")?;
            std::fs::set_permissions(&legacy, std::fs::Permissions::from_mode(0o700))?;
            let output = run_public_models_cli(&cursor.program, cursor.response.as_deref(),
                &["models", "--provider", name, "--search", "gpt-5.6-luna-xhigh", "--json"])?;
            let text = public_cli_text(&output)?;
            assert!(output.status.success(), "{name}: {text}");
            assert_eq!(std::fs::read_to_string(cursor.program.with_extension("count"))?,
                "1:--version\n1:--list-models\n", "{name}");
            assert!(!legacy.with_extension("called").exists(), "{name}");
            let value: Value = serde_json::from_str(text.trim())?;
            assert_eq!(value["provider"], "cursor", "{name}");
            assert!(value["models"].as_array().ok_or("array field")?.iter().any(|row| row["model_id"] == "gpt-5.6-luna-xhigh"), "{name}");
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn cursor_contract_bad_version_has_no_legacy_entrypoint_fallback() -> crate::TestResult {
        use std::os::unix::fs::PermissionsExt;
        let cursor = CliFixture::new(fixture_program("cursor-agent", "printf '%s\\n' 'Cursor release unknown'")?);
        let legacy = cursor.program.parent().ok_or("parent directory")?.join("agent");
        std::fs::write(&legacy, "#!/bin/sh\nprintf 'called' > \"$0.called\"\nexit 9\n")?;
        std::fs::set_permissions(&legacy, std::fs::Permissions::from_mode(0o700))?;
        let output = run_public_models_cli(&cursor.program, None,
            &["models", "--provider", "cursor", "--json"])?;
        let text = public_cli_text(&output)?;
        assert!(!output.status.success(), "{text}");
        assert_eq!(std::fs::read_to_string(cursor.program.with_extension("count"))?, "1:--version\n");
        assert!(!legacy.with_extension("called").exists());
        let value: Value = serde_json::from_str(text.trim())?;
        assert_eq!(value["provider"], "cursor");
        assert_eq!(value["ok"], false);
        assert_eq!(value["models"], json!([]));
        assert!(value["error"].as_str().ok_or("string field")?.contains("Cursor release unknown"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn grok_failure_help_and_unsupported_action_are_publicly_diagnostic() -> crate::TestResult {
        let missing = CliFixture::new(fixture_program("not-grok", "exit 0")?);
        let output = run_public_models_cli(
            &missing.program,
            None,
            &["models", "--provider", "grok", "--json"],
        )?;
        let text = public_cli_text(&output)?;
        let value: Value = serde_json::from_str(text.trim())?;
        // `grok` reads the Grok Build leaf catalog; a missing PATH `grok` fails
        // closed there with no legacy catalog fallback.
        assert_eq!(value["ok"], false);
        assert_eq!(value["provider"], "grok_build", "{text}");
        assert_eq!(value["models"], json!([]), "{text}");
        assert!(
            value["error"]
                .as_str()
                .ok_or("string field")?
                .to_ascii_lowercase()
                .contains("grok"),
            "{text}"
        );
        assert!(crate::cli::emit::default_help().contains("grok"));
        assert!(crate::cli::spec::command_spec("models")
            .ok_or("missing command spec")?
            .usage
            .contains("grok"));

        let unsupported = run_public_models_cli(
            &missing.program,
            None,
            &["models", "--provider", "cloud", "--json"],
        )?;
        let unsupported_text = public_cli_text(&unsupported)?;
        let unsupported_value: Value = serde_json::from_str(unsupported_text.trim())?;
        drop(missing);
        assert!(!output.status.success());
        assert!(!unsupported.status.success());
        assert!(
            unsupported_value["action"]
                .as_str()
                .ok_or("string field")?
                .contains("grok"),
            "{unsupported_text}"
        );
        Ok(())
    }

    #[cfg(unix)]
    fn fixture(body: &str) -> crate::TestResult<std::path::PathBuf> {
        fixture_program("pi", body)
    }

    #[cfg(unix)]
    fn fixture_program(program: &str, body: &str) -> crate::TestResult<std::path::PathBuf> {
        let sequence = FIXTURE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let root = std::env::current_exe()?
            .parent().ok_or("fixture directory")?
            .join(format!(
                "team-agent-{program}-fixture-{}-{}-{sequence}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)?
                    .as_nanos()
            ));
        std::fs::create_dir(&root)?;
        let path = root.join(program);
        install_executable(
            &path,
            &format!("#!/bin/sh\nprintf '%s\\n' \"$#:$1\" >> \"$0.count\"\n{body}\n"),
        )?;
        Ok(path)
    }

    /// Linux refuses to exec an inode still open for writing anywhere (ETXTBSY),
    /// and a parallel test's fork can briefly inherit our write fd. Only a
    /// short-lived `cp` ever writes the executable, so no test thread holds it.
    #[cfg(unix)]
    fn install_executable(path: &Path, script: &str) -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let staged = path.with_extension("staged");
        std::fs::write(&staged, script)?;
        let copied = std::process::Command::new("/bin/cp")
            .arg(&staged)
            .arg(path)
            .status()?;
        assert!(
            copied.success(),
            "install fixture executable {}",
            path.display()
        );
        std::fs::remove_file(&staged)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
    }

    #[cfg(unix)]
    struct CliFixture {
        program: std::path::PathBuf,
        response: Option<std::path::PathBuf>,
    }

    #[cfg(unix)]
    impl CliFixture {
        fn new(program: std::path::PathBuf) -> Self {
            Self {
                program,
                response: None,
            }
        }
    }

    #[cfg(unix)]
    impl Drop for CliFixture {
        fn drop(&mut self) {
            cleanup_fixture(&self.program);
        }
    }

    #[cfg(unix)]
    fn run_public_models_cli(
        path: &Path,
        response: Option<&Path>,
        args: &[&str],
    ) -> crate::TestResult<std::process::Output> {
        let mut command = std::process::Command::new(std::env::current_exe()?);
        command
            .args([
                "--exact",
                "cli::models::tests::real_dispatcher_child_helper",
                "--nocapture",
            ])
            .env("TEAM_AGENT_MODELS_CHILD", "1")
            .env(
                "TEAM_AGENT_MODELS_ARGS",
                serde_json::to_string(args)?,
            )
            .env("PATH", path.parent().ok_or("fixture directory")?)
            .env_remove("PI_PROVIDER")
            .env_remove("PI_MODEL")
            .env_remove("TEAM_AGENT_MODELS_FIXTURE");
        if let Some(response) = response {
            command.env("TEAM_AGENT_MODELS_FIXTURE", response);
        }
        Ok(command.output()?)
    }

    #[cfg(unix)]
    fn public_cli_text(output: &std::process::Output) -> crate::TestResult<&str> {
        Ok(std::str::from_utf8(&output.stdout)?
            .split("__TEAM_AGENT_MODELS_CLI_OUTPUT_v1__\n")
            .nth(1)
            .ok_or("public CLI child output marker")?)
    }

    #[cfg(unix)]
    fn fixture_with_sidecars(body: &str) -> crate::TestResult<std::path::PathBuf> {
        let path = fixture(body)?;
        let script = std::fs::read_to_string(&path)?;
        let script = script.strip_prefix("#!/bin/sh\n").ok_or("fixture shebang")?;
        let script = format!(
            "#!/bin/sh\nprintf '1\\n' > \"$0.entered\" || :\n{script}body_status=$?\nprintf '1\\n' > \"$0.completed\" || :\nexit \"$body_status\"\n"
        );
        install_executable(&path, &script)?;
        Ok(path)
    }

    #[cfg(unix)]
    fn cleanup_fixture(path: &Path) {
        if let Some(directory) = path.parent() {
            let _ = std::fs::remove_dir_all(directory);
        }
    }

    #[cfg(unix)]
    fn native_timeout_fixture() -> std::path::PathBuf {
        let path = std::path::PathBuf::from(env!("TEAM_AGENT_MODELS_TIMEOUT_FIXTURE"));
        assert!(path.is_file(), "prebuilt models timeout fixture is missing");
        path
    }

    #[cfg(unix)]
    fn native_timeout_receipt() -> crate::TestResult<std::path::PathBuf> {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        Ok(std::path::PathBuf::from("/tmp").join(format!(
            "team-agent-models-timeout-{}-{stamp}.receipt",
            std::process::id()
        )))
    }

    #[cfg(unix)]
    fn with_native_mode<T>(
        mode: &str,
        action: impl FnOnce() -> T,
    ) -> crate::TestResult<(T, crate::lifecycle::launch::pi_mcp::PiCatalogTestObservation)> {
        let receipt = native_timeout_receipt()?;
        assert!(!receipt.exists());
        let result = crate::lifecycle::launch::pi_mcp::with_pi_catalog_test_observation(
            &receipt,
            Some(mode),
            action,
        )?;
        assert!(!receipt.exists());
        let _ = std::fs::remove_file(format!("{}.sock", receipt.display()));
        Ok(result)
    }

    #[cfg(unix)]
    fn safe_fixture_sidecar(path: &Path, expected: &str) -> &'static str {
        match std::fs::read_to_string(path) {
            Ok(text) if text == expected => "present_expected",
            Ok(_) => "present_unexpected",
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => "missing",
            Err(_) => "unavailable",
        }
    }

    #[cfg(unix)]
    fn safe_runner_fixture_observation(path: &Path) -> String {
        format!(
            "fixture_entered={} fixture_completed={} fixture_count={}",
            safe_fixture_sidecar(&path.with_extension("entered"), "1\n"),
            safe_fixture_sidecar(&path.with_extension("completed"), "1\n"),
            safe_fixture_sidecar(&path.with_extension("count"), "1:--list-models\n"),
        )
    }

    #[cfg(unix)]
    fn safe_runner_observation(
        elapsed: Duration,
        observation: &crate::lifecycle::launch::pi_mcp::PiCatalogTestObservation,
    ) -> String {
        format!(
            "elapsed_ms={} spawn_count={} argv={:?} parent_pid={:?} parent_exit_success={:?} parent_exit_code={:?} reader_timeout={}",
            elapsed.as_millis(),
            observation.spawn_count,
            observation.argv,
            observation.parent_pid,
            observation.parent_exit_success,
            observation.parent_exit_code,
            observation.reader_timeout,
        )
    }

    #[cfg(unix)]
    fn safe_models_result_class(result: &CmdResult) -> &'static str {
        let CmdOutput::Human(text) = &result.output else {
            return "non_human_output";
        };
        let Ok(value) = serde_json::from_str::<Value>(text) else {
            return "non_json_output";
        };
        match value.get("ok").and_then(Value::as_bool) {
            Some(true) => "success_json",
            Some(false) => match value.get("error").and_then(Value::as_str) {
                Some(error) if error.contains("unavailable") => "runner_unavailable",
                Some(error) if error.contains("timed out") => "runner_timeout",
                Some(error) if error.contains("command failed") => "runner_exit",
                Some(error) if error.contains("could not be read") => "reader_error",
                Some(error) if error.contains("exceeds") => "reader_oversize",
                Some(error) if error.contains("catalog") => "parser_catalog_error",
                Some(_) => "failure_json",
                None => "failure_json_missing_error",
            },
            None => "json_missing_ok",
        }
    }

    #[cfg(unix)]
    fn safe_models_observation(
        elapsed: Duration,
        result: &CmdResult,
        observation: &crate::lifecycle::launch::pi_mcp::PiCatalogTestObservation,
    ) -> String {
        format!(
            "class={} elapsed_ms={} parent_pid={:?} parent_exit_success={:?} parent_exit_code={:?} reader_timeout={}",
            safe_models_result_class(result),
            elapsed.as_millis(),
            observation.parent_pid,
            observation.parent_exit_success,
            observation.parent_exit_code,
            observation.reader_timeout,
        )
    }

    #[cfg(unix)]
    #[test]
    fn runner_invokes_exact_argv_once_and_drains() -> crate::TestResult {
        let path = fixture_with_sidecars(
            "test \"$1\" = --list-models && echo provider model && echo openai-codex gpt-5.6-sol",
        )?;
        let receipt = native_timeout_receipt()?;
        assert!(!receipt.exists());
        let started = Instant::now();
        // The success path runs under the production catalog budget (10 s, as
        // `provider::model_catalog::CATALOG_TIMEOUT`): a 1 s budget expired under
        // parallel load before the fixture finished (P3L-F7). The timeout path
        // keeps its own short budget below.
        let (result, observation) =
            crate::lifecycle::launch::pi_mcp::with_pi_catalog_test_observation(
                &receipt,
                None,
                || run_catalog(&path, Duration::from_secs(10), 1024),
            )?;
        let elapsed = started.elapsed();
        let fixture_observation = safe_runner_fixture_observation(&path);
        assert!(
            result
                .as_ref()
                .is_ok_and(|bytes| bytes.starts_with(b"provider model")),
            "runner observation: {}; {}",
            safe_runner_observation(elapsed, &observation),
            fixture_observation
        );
        let _ = result?;
        let _ = std::fs::remove_file(&receipt);
        let _ = std::fs::remove_file(format!("{}.sock", receipt.display()));
        assert_eq!(
            std::fs::read_to_string(path.with_extension("count"))?,
            "1:--list-models\n"
        );
        cleanup_fixture(&path);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial(env)]
    fn command_boundary_connects_runner_parser_search_and_contract() -> crate::TestResult {
        let path = fixture(
            "printf 'provider model\\nopenai-codex gpt-5.6-sol\\nopenai-codex gpt-5.6-luna\\n'",
        )?;
        let args = ModelsArgs {
            provider: "pi".into(),
            search: Some("sol".into()),
            json: true,
        };
        let receipt = native_timeout_receipt()?;
        assert!(!receipt.exists());
        let started = Instant::now();
        let (result, observation) =
            crate::lifecycle::launch::pi_mcp::with_pi_catalog_test_observation(
                &receipt,
                None,
                || cmd_models_with(&args, &path, Duration::from_secs(1), 1024),
            )?;
        let elapsed = started.elapsed();
        let result = match result {
            Ok(result) => result,
            Err(_) => return Err(format!(
                "command boundary returned a CLI error; class=cli_error elapsed_ms={} parent_pid={:?} parent_exit_success={:?} parent_exit_code={:?} reader_timeout={}",
                elapsed.as_millis(),
                observation.parent_pid,
                observation.parent_exit_success,
                observation.parent_exit_code,
                observation.reader_timeout,
            ).into()),
        };
        let CmdOutput::Human(text) = &result.output else {
            return Err(format!(
                "expected JSON projection; {}",
                safe_models_observation(elapsed, &result, &observation)
            ).into())
        };
        let value: Value = serde_json::from_str(text).map_err(|_| {
            format!(
                "expected valid JSON projection; {}",
                safe_models_observation(elapsed, &result, &observation)
            )
        })?;
        assert_eq!(
            value["schema_version"],
            "models.v1",
            "{}",
            safe_models_observation(elapsed, &result, &observation)
        );
        assert_eq!(
            value["models"][0]["role_model"],
            "openai-codex/gpt-5.6-sol",
            "{}",
            safe_models_observation(elapsed, &result, &observation)
        );
        assert_eq!(
            value["models"][0]["current"],
            false,
            "{}",
            safe_models_observation(elapsed, &result, &observation)
        );
        assert_eq!(
            value["auth"],
            "ok",
            "{}",
            safe_models_observation(elapsed, &result, &observation)
        );
        let model_count = value["models"].as_array().map(|models| models.len());
        assert_eq!(
            model_count,
            Some(1),
            "{}",
            safe_models_observation(elapsed, &result, &observation)
        );
        let _ = std::fs::remove_file(&receipt);
        let _ = std::fs::remove_file(format!("{}.sock", receipt.display()));
        let human = cmd_models_with(
            &ModelsArgs {
                provider: "pi".into(),
                search: Some("absent".into()),
                json: false,
            },
            &path,
            Duration::from_secs(1),
            1024,
        )?;
        let CmdOutput::Human(text) = human.output else {
            return Err("expected human projection".into())
        };
        assert!(
            text.contains("No models matched. Try another --search term.")
                && text.contains("auth: ok")
        );
        let refusal = crate::cli::emit::__test_dispatch(
            "models",
            &["--provider".into(), "cloud".into()],
            Path::new("/tmp"),
        );
        assert!(matches!(refusal, Ok(ExitCode::Error)));
        cleanup_fixture(&path);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn runner_fails_closed_for_nonzero_oversize_timeout_and_unavailable() -> crate::TestResult {
        let fail = native_timeout_fixture();
        let started = Instant::now();
        let (failed_result, fail_observation) =
            with_native_mode("exit7", || run_catalog(&fail, Duration::from_secs(30), 1024))?;
        let elapsed = started.elapsed();
        assert_eq!(
            failed_result.err().ok_or("expected an error")?,
            "Pi model catalog command failed",
            "runner observation: {}",
            safe_runner_observation(elapsed, &fail_observation)
        );
        assert_eq!(fail_observation.spawn_count, 1);
        assert_eq!(fail_observation.argv, vec!["--list-models"]);
        assert_eq!(fail_observation.parent_exit_success, Some(false));
        assert_eq!(fail_observation.parent_exit_code, Some(7));
        assert!(!fail_observation.reader_timeout);
        let (failed, failed_observation) = with_native_mode("exit7", || {
            cmd_models_with(
                &ModelsArgs {
                    provider: "pi".into(),
                    search: None,
                    json: false,
                },
                &fail,
                Duration::from_secs(30),
                1024,
            )
        })?;
        let failed = failed?;
        assert_eq!(failed_observation.spawn_count, 1);
        assert_eq!(failed_observation.argv, vec!["--list-models"]);
        assert_eq!(failed_observation.parent_exit_success, Some(false));
        assert_eq!(failed_observation.parent_exit_code, Some(7));
        assert!(!failed_observation.reader_timeout);
        let CmdOutput::Human(text) = failed.output else {
            return Err("expected failure projection".into())
        };
        assert_eq!(failed.exit, ExitCode::Error);
        assert!(!text.contains("sensitive-token"));
        let big = native_timeout_fixture();
        let (big_result, big_observation) =
            with_native_mode("oversize", || run_catalog(&big, Duration::from_secs(30), 8))?;
        assert!(big_result.err().ok_or("expected an error")?.contains("bounded output"));
        assert_eq!(big_observation.spawn_count, 1);
        assert_eq!(big_observation.argv, vec!["--list-models"]);
        assert_eq!(big_observation.parent_exit_success, Some(true));
        assert_eq!(big_observation.parent_exit_code, Some(0));
        assert!(!big_observation.reader_timeout);
        let slow = native_timeout_fixture();
        let (slow_result, slow_observation) = with_native_mode("sleep", || {
            run_catalog(&slow, Duration::from_millis(20), 1024)
        })?;
        assert!(slow_result.err().ok_or("expected an error")?.contains("timed out"));
        assert_eq!(slow_observation.spawn_count, 1);
        assert_eq!(slow_observation.argv, vec!["--list-models"]);
        assert_eq!(slow_observation.parent_exit_success, None);
        assert!(!slow_observation.reader_timeout);
        assert!(run_catalog(
            std::path::Path::new("/does/not/exist"),
            Duration::from_secs(1),
            1024
        )
        .err().ok_or("expected an error")?
        .contains("unavailable"));
        Ok(())
    }

    #[test]
    fn public_failure_and_help_contracts_are_versioned() -> crate::TestResult {
        let args = ModelsArgs {
            provider: "pi".into(),
            search: None,
            json: true,
        };
        let result = failure(&args, "safe failure");
        let CmdOutput::Human(text) = result.output else {
            return Err("json contract must render".into())
        };
        let value: Value = serde_json::from_str(&text)?;
        assert_eq!(value["schema_version"], "models.v1");
        assert_eq!(value["models"], Value::Array(vec![]));
        assert_eq!(result.exit, ExitCode::Error);
        assert!(crate::cli::emit::default_help().contains("models"));
        assert_eq!(
            crate::cli::run(&["models".into(), "--help".into()], Path::new("/tmp")),
            ExitCode::Ok
        );
        assert_eq!(
            crate::cli::run(
                &["models".into(), "--provider".into(), "cloud".into()],
                Path::new("/tmp")
            ),
            ExitCode::Error
        );
        let usage = "team-agent models [--provider pi|cursor|codex|claude|claude_code|grok|kiro|agy] [QUERY|--search TEXT] [--json] [--node NAME]";
        assert_eq!(crate::cli::spec::command_spec("models").ok_or("missing command spec")?.usage, usage);
        assert!(crate::cli::emit::command_help(Some("models")).contains(usage));
        Ok(())
    }

    #[test]
    fn parser_contract_fixtures() -> crate::TestResult {
        let parse =
            |input: &[u8]| crate::lifecycle::launch::pi_mcp::parse_pi_list_models_table(input);
        assert_eq!(
            parse(b"provider model\r\nopenai-codex gpt-5.6-sol\r\n")?,
            vec!["openai-codex/gpt-5.6-sol"]
        );
        assert!(parse(b"provider model\n").is_err());
        assert!(parse(b"provider model\na b\na b\n").is_err());
        assert!(parse(b"wrong model\na b\n").is_err());
        assert!(parse(b"provider model\na\n").is_err());
        assert!(parse(&[b'p', b'r', 0xff]).is_err());
        Ok(())
    }
}
