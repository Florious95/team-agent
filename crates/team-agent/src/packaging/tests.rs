#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![allow(non_snake_case)]
use super::*;
use std::path::{Path, PathBuf};

// ───────────────────────────────────────────────────────────────────────
// §19 散字符串 → enum:SkillTarget→Provider 关联 (skeleton:112 codex→Codex,
// claude→ClaudeCode;all→None)。Python _skill_dest_dir 据 target 选 dir。
// ───────────────────────────────────────────────────────────────────────

// ───────────────────────────────────────────────────────────────────────
// _skill_dest_dir (commands.py:467-472):claude→~/.claude/skills/team-agent,
// 其余(含 codex)→~/.codex/skills/team-agent;All→None(非单 dir,fan-out)。
// ───────────────────────────────────────────────────────────────────────

#[test]
fn dest_dir_codex_resolves_to_dot_codex() {
    // commands.py:471 — codex (else branch) → ~/.codex/skills/team-agent.
    let home = Path::new("/home/testuser");
    let got = SkillTarget::Codex.dest_dir(home);
    assert_eq!(
        got,
        Some(SkillDestDir(PathBuf::from(
            "/home/testuser/.codex/skills/team-agent"
        )))
    );
}

#[test]
fn dest_dir_claude_resolves_to_dot_claude() {
    // commands.py:469 — claude → ~/.claude/skills/team-agent.
    let home = Path::new("/home/testuser");
    let got = SkillTarget::Claude.dest_dir(home);
    assert_eq!(
        got,
        Some(SkillDestDir(PathBuf::from(
            "/home/testuser/.claude/skills/team-agent"
        )))
    );
}

#[test]
fn dest_dir_copilot_resolves_to_dot_copilot() {
    // E9 实证 (.team/artifacts/copilot-probe/):copilot skill 源 = ~/.copilot/skills,
    // configDir 默认 ~/.copilot → ~/.copilot/skills/team-agent.
    let home = Path::new("/home/testuser");
    let got = SkillTarget::Copilot.dest_dir(home);
    assert_eq!(
        got,
        Some(SkillDestDir(PathBuf::from(
            "/home/testuser/.copilot/skills/team-agent"
        )))
    );
}

#[test]
fn dest_dir_three_providers_distinct_locations() {
    // E9: 三 provider 各自独立位置 (.codex / .claude / .copilot),互不踩.
    let home = Path::new("/home/testuser");
    let dirs: Vec<PathBuf> = SkillTarget::SINGLE_TARGETS
        .iter()
        .map(|t| t.dest_dir(home).expect("single target has dest").0)
        .collect();
    assert_eq!(
        dirs,
        vec![
            PathBuf::from("/home/testuser/.codex/skills/team-agent"),
            PathBuf::from("/home/testuser/.claude/skills/team-agent"),
            PathBuf::from("/home/testuser/.copilot/skills/team-agent"),
        ]
    );
}

#[test]
fn dest_dir_all_is_none_not_single_dir() {
    // `All` 应 fan-out 到两者 → 非单 dir → None (skeleton:116).
    let home = Path::new("/home/testuser");
    assert_eq!(SkillTarget::All.dest_dir(home), None);
}

// ───────────────────────────────────────────────────────────────────────
// Version 单一真相源:env!("CARGO_PKG_VERSION") — 修双源漂移
// (pyproject 0.1.4 vs package.json 0.2.11)。current() == Cargo.toml 版本,
// 禁手抄第二处。as_str() 即透传。
// ───────────────────────────────────────────────────────────────────────

#[test]
fn version_current_equals_cargo_pkg_version() {
    // 单一真相源 — 禁手抄。current() 必须 == 编译期 CARGO_PKG_VERSION.
    assert_eq!(Version::current().as_str(), env!("CARGO_PKG_VERSION"));
}

#[test]
fn version_current_is_not_a_hand_copied_python_drift_literal() {
    // STRENGTHENED (gate w59ds828k): the old test only asserted !is_empty() && != "dev",
    // which a buggy impl returning a hardcoded "0.2.11" copied from package.json would PASS —
    // exactly the double-source-drift bug the subsystem forbids. Now CONCRETE & falsifiable.
    //
    // CONCRETE golden: workspace Cargo.toml version == "0.0.0" (Phase 0; team-agent-rs
    // Cargo.toml:12). CARGO_PKG_VERSION therefore resolves to "0.0.0" — which differs from
    // BOTH Python drift sources (pyproject.toml 0.1.4 / package.json 0.2.11). So a porter who
    // hand-copies either Python literal instead of using env!("CARGO_PKG_VERSION") FAILS here.
    let v = Version::current();
    assert_eq!(
        v.as_str(),
        env!("CARGO_PKG_VERSION"),
        "single source of truth = CARGO_PKG_VERSION"
    );
    assert_ne!(
        v.as_str(),
        "0.1.4",
        "must not hand-copy pyproject.toml drift source"
    );
    assert_ne!(
        v.as_str(),
        "0.2.11",
        "must not hand-copy package.json drift source"
    );
    assert_ne!(
        v.as_str(),
        "dev",
        "must not be install.mjs:54 'dev' fallback"
    );
}

#[test]
fn no_literal_version_string_hardcoded_in_packaging_code() {
    // STRENGTHENED (gate w59ds828k): grep-assert the production CODE (comments stripped)
    // contains no hand-copied semver literal — only env!("CARGO_PKG_VERSION") may supply the
    // version. Reads the file at test time via CARGO_MANIFEST_DIR. The Python drift literals
    // 0.1.4 / 0.2.11 legitimately appear in doc/line comments documenting the bug, so we strip
    // comment text first and scan only executable code. This is the one place where
    // "double-source-drift forbidden" is statically checked against the source itself.
    let src = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/src/packaging/types.rs"
    ))
    .expect("read own source");
    // Production region only (the #[cfg(test)] mod uses these literals as golden anti-examples):
    let prod = match src.find("#[cfg(test)]") {
        Some(i) => &src[..i],
        None => &src[..],
    };
    // Strip everything from the first `//` on each line (covers `//!` doc + `//` line comments).
    let code: String = prod
        .lines()
        .map(|line| match line.find("//") {
            Some(i) => &line[..i],
            None => line,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !code.contains("0.1.4"),
        "packaging.rs code must not hand-copy pyproject 0.1.4 (use env!(CARGO_PKG_VERSION))"
    );
    assert!(
        !code.contains("0.2.11"),
        "packaging.rs code must not hand-copy package.json 0.2.11 (use env!(CARGO_PKG_VERSION))"
    );
    // The ONLY version source allowed is env!("CARGO_PKG_VERSION") — assert it is the source.
    assert!(
        code.contains("CARGO_PKG_VERSION"),
        "Version::current() must derive from env!(\"CARGO_PKG_VERSION\")"
    );
}

#[test]
fn version_serde_transparent_roundtrip() {
    // #[serde(transparent)] — 序列化为裸字符串,非 {"0":"..."}.
    let v = Version("1.2.3".to_string());
    let json = serde_json::to_string(&v).unwrap();
    assert_eq!(json, "\"1.2.3\"");
    let back: Version = serde_json::from_str(&json).unwrap();
    assert_eq!(back, v);
}

// ───────────────────────────────────────────────────────────────────────
// platform_support (§8 如实声明):macOS/Linux 原生;Windows 原生一等
// (WezTerm/ConPTY,见 transport-backend-design)。不假装兼容。
// ───────────────────────────────────────────────────────────────────────

// ───────────────────────────────────────────────────────────────────────
// doctor — typed DoctorStatus (commands.py:218-260)。
// error 路径 + 精确消息:
//   - --fix 无 --gate → TeamAgentError("--fix requires --gate")  (commands.py:221)
//   - unknown doctor gate → "unknown doctor gate: <g>"           (commands.py:235)
//   - schema layout drift → HasBlockers{SchemaLayoutDrift}       (commands.py:242-250)
// ───────────────────────────────────────────────────────────────────────

/// TEST-SUPPORT seed helper (real impl — pure test scaffolding, uses rusqlite directly):
/// build a workspace whose `.team/runtime/team.db` has the LEGACY drifted layout
/// (owner_team_id appended as the last column on the 4 managed tables, user_version=1).
/// This is the exact fixture migration.rs::build_legacy uses; schema_diagnosis on it yields
/// non-empty layout_diffs → doctor() must surface SchemaLayoutDrift. Returns the workspace.
fn seed_workspace_with_drifted_db(tag: &str) -> PathBuf {
    use rusqlite::Connection;
    let ws = std::env::temp_dir().join(format!("ta-doctor-drift-{}-{}", std::process::id(), tag));
    let db = ws.join(".team").join("runtime").join("team.db");
    std::fs::create_dir_all(db.parent().unwrap()).expect("seed runtime dir");
    let conn = Connection::open(&db).expect("open drifted db");
    // Legacy layout: owner_team_id is the LAST column → physical column-order drift vs canonical.
    conn.execute_batch(
        "create table messages (message_id text primary key, task_id text, sender text, recipient text, reply_to text, requires_ack integer, status text, content text, artifact_refs text, created_at text, updated_at text, delivered_at text, acknowledged_at text, error text, delivery_attempts integer not null default 0, owner_team_id text);
         create table results (result_id text primary key, task_id text not null, agent_id text not null, envelope text not null, status text not null, created_at text not null, owner_team_id text);
         create table scheduled_events (id integer primary key, due_at text not null, target text not null, kind text not null, payload_json text not null, status text not null, created_at text not null, fired_at text, result_json text, owner_team_id text);
         create table agent_health (agent_id text not null, status text not null, last_output_at text, context_usage_pct integer, current_task_id text, updated_at text not null, owner_team_id text);
         pragma user_version = 1;",
    )
    .expect("seed legacy schema");
    drop(conn);
    ws
}

// ───────────────────────────────────────────────────────────────────────
// repair_schema — 转调 step 3 fix_schema_layout(workspace, SCHEMA_VERSION=3)。
// (commands.py:239-240 doctor --fix-schema)。
// 决策:
//   - db 不存在 → Missing → 无 drift → UpToDate (转调外壳)。
//   - 撞活跃锁 → Blocked{reason:"active_lock"} 且不写备份。
// 破坏性 rebuild 真路径 #[ignore](需真 db fixture / 真机)。
// ───────────────────────────────────────────────────────────────────────

// ───────────────────────────────────────────────────────────────────────
// diagnose_path — bincheck.mjs printMissingBinDiagnostic 等价 (typed PathDiagnostic)。
// bin 在 PATH → OnPath;不在 → NotOnPath{diagnostic}。Rust 无 npm → npmrc_prefix=None。
// 纯逻辑可单测 (真探 PATH 部分 #[ignore])。
// ───────────────────────────────────────────────────────────────────────

// ───────────────────────────────────────────────────────────────────────
// install_skill — cmd_install_skill (commands.py:451-481)。
// error 路径 + 精确消息:
//   - --dest + --target all → InvalidOptions("--dest cannot be combined with --target all")
//                                                                  (commands.py:453-454)
// dry-run 决策 (无副作用,可单测):
//   - dry_run=true → SkillInstallOutcome{dry_run:true, removed_stale:[]} 不落地.
// 真拷 / removed_stale #[ignore] (文件系统副作用)。
// ───────────────────────────────────────────────────────────────────────

fn skill_opts(target: SkillTarget, dest: Option<PathBuf>, dry_run: bool) -> SkillInstallOptions {
    SkillInstallOptions {
        target,
        dest,
        dry_run,
        source: PathBuf::from("/repo/skills/team-agent"),
    }
}

#[test]
fn install_skill_dest_with_target_all_is_invalid() {
    // commands.py:453-454 — `--dest cannot be combined with --target all`.
    let opts = skill_opts(SkillTarget::All, Some(PathBuf::from("/custom/dest")), false);
    let err = install_skill(&opts).expect_err("dest + all must error");
    match err {
        PackagingError::InvalidOptions(msg) => assert!(
            msg.contains("--dest cannot be combined with --target all"),
            "got: {msg}"
        ),
        other => panic!("expected InvalidOptions, got {other:?}"),
    }
}

#[test]
#[serial_test::serial(env)]
fn install_skill_dry_run_single_target_reports_plan_no_side_effects() {
    // commands.py:477-478 dry_run → {ok, source, dest, dry_run:true} 不落地.
    //
    // P3L-F10: the destination resolves from HOME, so this case seals HOME in
    // the same env critical section as the other HOME-reading install tests.
    // An unsealed host HOME that already holds an installed skill makes the
    // preview list the files the real run would remove (the documented
    // preview), which is not what this case pins.
    let _g = ENV_LOCK_PKG.lock().unwrap_or_else(|p| p.into_inner());
    let home = std::env::temp_dir().join(format!(
        "ta-p3tq-pkg-dry-{}-{}",
        std::process::id(),
        line!()
    ));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).expect("create dry-run HOME");
    let _h = HomeGuard::set(&home);
    let opts = skill_opts(SkillTarget::Codex, None, true);
    let outcomes = install_skill(&opts).expect("dry-run install-skill");
    assert_eq!(outcomes.len(), 1, "single target → 1 outcome");
    let o = &outcomes[0];
    assert_eq!(o.target, SkillTarget::Codex);
    assert!(o.dry_run, "dry_run flag preserved");
    // `removed_stale` is the preview of what the real run would remove; an
    // empty HOME has no existing destination, so the plan removes nothing.
    assert!(o.removed_stale.is_empty(), "dry-run touches nothing");
    // dest == codex skill dir (HOME 依赖,用 dirs 解析;只断后缀稳定部分).
    assert!(
        o.dest
            .0
            .ends_with(PathBuf::from(".codex/skills/team-agent")),
        "got: {:?}",
        o.dest
    );
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn install_skill_dry_run_target_all_fans_out_to_all_providers() {
    // E9: target all → 表驱动 fan-out 全 provider (codex + claude + copilot),顺序固定.
    let opts = skill_opts(SkillTarget::All, None, true);
    let outcomes = install_skill(&opts).expect("dry-run install-skill all");
    assert_eq!(outcomes.len(), 3, "all → fan-out codex+claude+copilot");
    // KEY ORDER:SINGLE_TARGETS 顺序 codex, claude, copilot.
    assert_eq!(outcomes[0].target, SkillTarget::Codex);
    assert_eq!(outcomes[1].target, SkillTarget::Claude);
    assert_eq!(outcomes[2].target, SkillTarget::Copilot);
    assert!(outcomes.iter().all(|o| o.dry_run));
}

#[test]
fn install_skill_dry_run_explicit_dest_single_target() {
    // commands.py:455-457 — --dest 显式目录,覆盖 target 路径解析,单 outcome.
    let dest = PathBuf::from("/custom/skills/team-agent");
    let opts = skill_opts(SkillTarget::Codex, Some(dest.clone()), true);
    let outcomes = install_skill(&opts).expect("dry-run explicit dest");
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].dest, SkillDestDir(dest));
    assert!(outcomes[0].dry_run);
}

#[test]
fn install_skill_real_copy_removes_stale_files() {
    // 修 commands.py:480 dirs_exist_ok 残留:Rust 拷前清旧 SKILL,记录 removed_stale.
    // Hermetic fixture: a private source tree and an explicit dest that holds a file
    // left by an older skill release (no shared /tmp path, no repo-relative source).
    let base = std::env::temp_dir().join(format!("ta-skill-real-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let source = base.join("src-skill");
    std::fs::create_dir_all(&source).unwrap();
    let body = b"---\nname: team-agent\n---\nfresh release\n";
    std::fs::write(source.join("SKILL.md"), body).unwrap();
    let dest = base.join("dest").join("team-agent");
    std::fs::create_dir_all(dest.join("references")).unwrap();
    let stale = dest.join("references").join("retired-guide.md");
    std::fs::write(&stale, b"left by an older release").unwrap();
    // The marker that proves the explicit dest is an older copy of this skill.
    let old_skill = dest.join("SKILL.md");
    std::fs::write(&old_skill, b"---\nname: team-agent\n---\nolder release\n").unwrap();

    let opts = SkillInstallOptions {
        target: SkillTarget::Codex,
        dest: Some(dest.clone()),
        dry_run: false,
        source,
    };
    let mut outcomes = install_skill(&opts).expect("real install-skill");
    assert!(!outcomes[0].dry_run);
    assert!(
        !stale.exists(),
        "a real install must not leave files of an older release behind"
    );
    outcomes[0].removed_stale.sort();
    assert_eq!(
        outcomes[0].removed_stale,
        vec![old_skill, stale],
        "removed_stale records every file of the replaced directory"
    );
    assert_eq!(
        std::fs::read(dest.join("SKILL.md")).unwrap(),
        body,
        "the source is copied"
    );
    let _ = std::fs::remove_dir_all(&base);
}

// ───────────────────────────────────────────────────────────────────────
// install — install.mjs:48-95。
//   - install 首装:InstallReport.replace == None (无二进制替换).
//   - installer 默认 skill_target = All (install.mjs:74 `--target all`).
// 全副作用 #[ignore] (写 bin / 拷 skill / 探 PATH / 跑 doctor) — clean-install E2E.
// ───────────────────────────────────────────────────────────────────────

// ───────────────────────────────────────────────────────────────────────
// §84 — packaging 绝不触发 provider client / prompt / token.
// install_skill 只拷文件 (provider 调用计数 = 0)。此处以「无 provider 依赖」
// 的结构性断言代替运行时计数:dry-run install-skill 不应需要任何 provider opts。
// (真 mock-provider-call-count==0 断言归集成层,这里钉 dry-run 不读 provider.)
// ───────────────────────────────────────────────────────────────────────

#[test]
#[serial_test::serial(env)]
fn install_skill_dry_run_is_pure_no_provider_state() {
    // §84:install-skill 只拷文件;dry-run 连文件都不动 → 纯函数式可重复.
    //
    // 0.5.43 debt-sweep (§6.2): even dry-run reads ambient HOME to
    // build the target skill path. Parallel real-copy sibling tests
    // hold the same `ENV_LOCK_PKG` + `HomeGuard::set` guards; without
    // matching guards here, two dry-run runs can observe HOME after
    // a real-copy test swapped it, producing spurious diffs. Same
    // env critical section as the other HOME-mutating install tests.
    let _g = ENV_LOCK_PKG.lock().unwrap_or_else(|p| p.into_inner());
    let home = std::env::temp_dir().join(format!(
        "ta-0543-pkg-dry-{}-{}",
        std::process::id(),
        line!()
    ));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).expect("create dry-run HOME");
    let _h = HomeGuard::set(&home);
    let opts = skill_opts(SkillTarget::Claude, None, true);
    let first = install_skill(&opts).expect("dry-run 1");
    let second = install_skill(&opts).expect("dry-run 2");
    assert_eq!(
        first, second,
        "dry-run install-skill must be deterministic & side-effect free"
    );
    let _ = std::fs::remove_dir_all(&home);
}

// ───────────────────────────────────────────────────────────────────────
// CRLF / platform — wrapper 内容在 Python 是 sh wrapper (LF)。Rust 单二进制
// 后无 sh wrapper;但 PATH 诊断的 path_entries 分隔在 Windows 用 ';'。
// 此处钉 diagnose_path 在空 PATH 时 path_entries==0 (bincheck.mjs:43 三元)。
// ───────────────────────────────────────────────────────────────────────

// ═══════════════ P2 FIX-LOOP RED (复绿即对抗 cross-model findings) ═══════════════

static ENV_LOCK_PKG: std::sync::Mutex<()> = std::sync::Mutex::new(());
struct HomeGuard {
    prev: Option<String>,
}
impl HomeGuard {
    fn set(home: &Path) -> Self {
        let prev = std::env::var("HOME").ok();
        std::env::set_var("HOME", home);
        Self { prev }
    }
}
impl Drop for HomeGuard {
    fn drop(&mut self) {
        match &self.prev {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
    }
}

// E9 — install-skill --target all (real copy) must land team-agent SKILL.md in ALL THREE
// provider locations (~/.codex|.claude|.copilot/skills/team-agent) and the copied bytes must
// equal the source. This is the "三 provider 位置断言(install 后文件存在且=源)" gate.
#[test]
#[serial_test::serial(env)]
fn install_skill_all_real_copies_to_three_provider_locations() {
    let _g = ENV_LOCK_PKG.lock().unwrap_or_else(|p| p.into_inner());
    let base = std::env::temp_dir().join(format!("ta-e9-skill-all-{}", std::process::id()));
    let home = base.join("home");
    std::fs::create_dir_all(&home).unwrap();
    // Build a real skill source tree with a recognizable SKILL.md.
    let source = base.join("src-skill");
    std::fs::create_dir_all(&source).unwrap();
    let body = b"---\nname: team-agent\n---\nE9 source marker\n";
    std::fs::write(source.join("SKILL.md"), body).unwrap();
    let _h = HomeGuard::set(&home);

    let opts = SkillInstallOptions {
        target: SkillTarget::All,
        dest: None,
        dry_run: false,
        source: source.clone(),
    };
    let outcomes = install_skill(&opts).expect("real install-skill all");
    assert_eq!(outcomes.len(), 3, "all → codex+claude+copilot");

    for sub in [".codex", ".claude", ".copilot"] {
        let dest = home
            .join(sub)
            .join("skills")
            .join("team-agent")
            .join("SKILL.md");
        assert!(dest.exists(), "{sub}: SKILL.md must exist after install");
        assert_eq!(
            std::fs::read(&dest).unwrap(),
            body,
            "{sub}: installed SKILL.md bytes must equal source"
        );
    }
}
