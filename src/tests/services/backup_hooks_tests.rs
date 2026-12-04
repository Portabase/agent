use crate::services::backup::hooks::{HookEnv, JobHooks, run_phase};
use crate::services::backup::logger::JobLogger;
use crate::services::backup::result::JobStatus;
use crate::services::config::{HookCommand, Hooks, InputDatabasesConfig, Phase, build_config};
use std::time::Instant;

const GEN_ID: &str = "16678159-ff7e-4c97-8c83-0adeff214681";

fn env() -> HookEnv {
    HookEnv {
        db_name: "Nextcloud DB".into(),
        generated_id: GEN_ID.into(),
        backup_id: "backup-1".into(),
    }
}

fn sh(script: &str) -> HookCommand {
    HookCommand {
        command: vec!["sh".into(), "-c".into(), script.into()],
        container: None,
        user: None,
    }
}

fn parse_toml(hooks_toml: &str) -> Result<crate::services::config::DatabaseConfig, String> {
    let toml = format!(
        r#"
[[databases]]
name = "Nextcloud DB"
type = "sqlite"
path = "/data/app.db"
generated_id = "{GEN_ID}"
{hooks_toml}
"#
    );
    let input: InputDatabasesConfig = toml::from_str(&toml).map_err(|e| e.to_string())?;
    build_config(input.databases.into_iter().next().unwrap())
}

#[test]
fn parses_hooks_from_toml() {
    let cfg = parse_toml(
        r#"
[databases.hooks]
timeout_secs = 120

[databases.hooks.pre]
container = "nextcloud"
user = "www-data"
command = ["php", "occ", "maintenance:mode", "--on"]

[databases.hooks.post]
container = "nextcloud"
user = "www-data"
command = ["php", "occ", "maintenance:mode", "--off"]

[databases.hooks.on_failure]
command = ["curl", "-fsS", "https://hc-ping.com/x/fail"]
"#,
    )
    .unwrap();

    let hooks = cfg.hooks.expect("hooks parsed");
    let pre = hooks.pre.as_ref().expect("pre parsed");
    assert_eq!(hooks.timeout_secs(), 120);
    assert_eq!(pre.container.as_deref(), Some("nextcloud"));
    assert_eq!(pre.user.as_deref(), Some("www-data"));
    assert_eq!(
        hooks.post.as_ref().unwrap().command,
        ["php", "occ", "maintenance:mode", "--off"]
    );
    assert!(hooks.on_success.is_none());
    assert!(hooks.on_failure.is_some());
}

#[test]
fn config_without_hooks_has_none() {
    assert!(parse_toml("").unwrap().hooks.is_none());
}

#[test]
fn rejects_invalid_hooks() {
    let cases = [
        ("[databases.hooks.pre]\ncommand = []", "Empty command"),
        ("[databases.hooks.post]\ncommand = [\"\"]", "Empty command"),
        (
            "[databases.hooks.pre]\nuser = \"root\"\ncommand = [\"id\"]",
            "without container",
        ),
        (
            "[databases.hooks.pre]\ncontainer = \" \"\ncommand = [\"id\"]",
            "Empty container",
        ),
        ("[databases.hooks]\nbefore = []", "unknown field"),
    ];
    for (hooks_toml, expected) in cases {
        let err = parse_toml(hooks_toml).expect_err(hooks_toml);
        assert!(err.contains(expected), "{hooks_toml}: got {err}");
    }
}

#[tokio::test]
async fn runs_command_with_env() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("log");
    let hooks = Hooks {
        post: Some(sh(&format!(
            "echo \"$PORTABASE_PHASE:$PORTABASE_STATUS:$PORTABASE_DB_NAME:$PORTABASE_GENERATED_ID:$PORTABASE_BACKUP_ID\" > {}",
            log.display()
        ))),
        ..Default::default()
    };

    run_phase(
        &hooks,
        Phase::Post,
        &env(),
        Some(JobStatus::Success),
        &JobLogger::new(),
    )
    .await
    .unwrap();

    let line = std::fs::read_to_string(&log).unwrap();
    assert_eq!(
        line,
        format!("post:success:Nextcloud DB:{GEN_ID}:backup-1\n")
    );
}

#[tokio::test]
async fn local_hook_does_not_inherit_agent_secrets() {
    // SAFETY: test-only; no other test reads this variable.
    unsafe { std::env::set_var("PORTABASE_TEST_SECRET_EDGE_KEY", "s3cret") };
    let hooks = Hooks {
        pre: Some(sh(
            "test -z \"${PORTABASE_TEST_SECRET_EDGE_KEY+x}\" && test -n \"$PATH\"",
        )),
        ..Default::default()
    };
    run_phase(&hooks, Phase::Pre, &env(), None, &JobLogger::new())
        .await
        .unwrap();
}

#[tokio::test]
async fn pre_has_no_status_variable() {
    let hooks = Hooks {
        pre: Some(sh("test -z \"${PORTABASE_STATUS+x}\"")),
        ..Default::default()
    };
    run_phase(&hooks, Phase::Pre, &env(), None, &JobLogger::new())
        .await
        .unwrap();
}

#[tokio::test]
async fn failing_command_reports_exit_code_and_output() {
    let hooks = Hooks {
        pre: Some(sh("echo boom; exit 3")),
        ..Default::default()
    };
    let logger = JobLogger::new();

    let err = run_phase(&hooks, Phase::Pre, &env(), None, &logger)
        .await
        .unwrap_err();

    assert!(err.to_string().contains("exited with code 3"), "{err}");
    let entries = logger.into_entries();
    let failed = entries
        .iter()
        .find(|e| e.exit_code == Some(3))
        .expect("command logged");
    assert_eq!(failed.output.as_deref(), Some("boom\n"));
}

#[tokio::test]
async fn keeps_stdout_and_stderr_in_order() {
    let hooks = Hooks {
        pre: Some(sh(
            "echo one; sleep 0.1; echo two >&2; sleep 0.1; echo three",
        )),
        ..Default::default()
    };
    let logger = JobLogger::new();

    run_phase(&hooks, Phase::Pre, &env(), None, &logger)
        .await
        .unwrap();

    let entries = logger.into_entries();
    let command = entries
        .iter()
        .find(|e| e.exit_code == Some(0))
        .expect("command logged");
    assert_eq!(command.output.as_deref(), Some("one\ntwo\nthree\n"));
}

#[tokio::test]
async fn missing_program_fails() {
    let hooks = Hooks {
        pre: Some(HookCommand {
            command: vec!["/nonexistent/hook".into()],
            container: None,
            user: None,
        }),
        ..Default::default()
    };
    let err = run_phase(&hooks, Phase::Pre, &env(), None, &JobLogger::new())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("failed to start"), "{err}");
}

#[tokio::test]
async fn kills_hook_on_timeout() {
    let hooks = Hooks {
        timeout_secs: Some(1),
        pre: Some(sh("sleep 10")),
        ..Default::default()
    };
    let start = Instant::now();

    let err = run_phase(&hooks, Phase::Pre, &env(), None, &JobLogger::new())
        .await
        .unwrap_err();

    assert!(err.to_string().contains("timed out after 1s"), "{err}");
    assert!(start.elapsed().as_secs() < 5);
}

#[tokio::test]
async fn finish_picks_hook_by_status() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("log");
    let hooks = Hooks {
        on_success: Some(sh(&format!("echo ok >> {}", log.display()))),
        on_failure: Some(sh(&format!("echo fail >> {}", log.display()))),
        ..Default::default()
    };
    let job = JobHooks::new(Some(hooks), env());
    let logger = JobLogger::new();

    job.finish(JobStatus::Failed, &logger).await;
    job.finish(JobStatus::Success, &logger).await;

    assert_eq!(std::fs::read_to_string(&log).unwrap(), "fail\nok\n");
}

#[tokio::test]
async fn post_failure_is_logged_not_raised() {
    let job = JobHooks::new(
        Some(Hooks {
            post: Some(sh("exit 1")),
            ..Default::default()
        }),
        env(),
    );
    let logger = JobLogger::new();

    job.post(JobStatus::Success, &logger).await;

    let entries = logger.into_entries();
    assert!(
        entries
            .iter()
            .any(|e| e.level == "error" && e.message.contains("Post-backup hook failed"))
    );
}

#[tokio::test]
async fn no_hooks_is_noop() {
    let job = JobHooks::new(None, env());
    let logger = JobLogger::new();
    job.pre(&logger).await.unwrap();
    job.post(JobStatus::Success, &logger).await;
    job.finish(JobStatus::Success, &logger).await;
    assert!(logger.into_entries().is_empty());
}

#[tokio::test]
async fn timeout_kills_the_whole_hook_process_group() {
    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("pid");
    let hooks = Hooks {
        timeout_secs: Some(1),
        pre: Some(sh(&format!(
            "sleep 30 & echo $! > {}; wait",
            pidfile.display()
        ))),
        ..Default::default()
    };

    run_phase(&hooks, Phase::Pre, &env(), None, &JobLogger::new())
        .await
        .unwrap_err();

    let pid = std::fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .to_string();
    std::thread::sleep(std::time::Duration::from_millis(200));
    let alive = std::process::Command::new("kill")
        .args(["-0", &pid])
        .status()
        .unwrap()
        .success();
    assert!(!alive, "grandchild {pid} survived the hook timeout");
}

#[tokio::test]
async fn caps_hook_output_but_still_finishes() {
    let hooks = Hooks {
        pre: Some(sh(
            "head -c 200000 /dev/zero | tr '\\0' x; echo; echo done >&2",
        )),
        ..Default::default()
    };
    let logger = JobLogger::new();

    run_phase(&hooks, Phase::Pre, &env(), None, &logger)
        .await
        .unwrap();

    let entries = logger.into_entries();
    let output = entries
        .iter()
        .find(|e| e.exit_code == Some(0))
        .and_then(|e| e.output.clone())
        .expect("command logged");
    assert!(
        output.len() < 70 * 1024,
        "output not capped: {} bytes",
        output.len()
    );
    assert!(output.ends_with("[hook output truncated]\n"));
}

#[tokio::test]
async fn command_label_omits_arguments() {
    let hooks = Hooks {
        pre: Some(sh("exit 1 # token=s3cret")),
        ..Default::default()
    };
    let logger = JobLogger::new();

    let err = run_phase(&hooks, Phase::Pre, &env(), None, &logger)
        .await
        .unwrap_err();

    assert!(!err.to_string().contains("s3cret"), "{err}");
    for entry in logger.into_entries() {
        assert!(!entry.command.unwrap_or_default().contains("s3cret"));
        assert!(!entry.message.contains("s3cret"));
    }
}
