//! Local-only acceptance: mocked model SSE, real registry, Python hooks, and shell.
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use codex_core::TurnInputRequest;
use codex_protocol::config_types::CollaborationMode;
use codex_protocol::config_types::ModeKind;
use codex_protocol::config_types::Settings;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::user_input::UserInput;
use core_test_support::hooks::trust_discovered_hooks;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_function_call;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::mount_sse_sequence;
use core_test_support::responses::sse;
use core_test_support::responses::start_mock_server;
use core_test_support::test_codex::TestCodex;
use core_test_support::test_codex::test_codex;
use core_test_support::test_codex::turn_permission_fields;
use core_test_support::wait_for_event_with_timeout;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use tempfile::TempDir;
use wiremock::MockServer;

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn quoted_path(path: &Path) -> Result<String> {
    Ok(shell_quote(
        path.to_str().context("fixture path must be UTF-8")?,
    ))
}

fn write_hook(home: &Path, updated_input: Option<&Value>) -> Result<()> {
    let script_path = home.join("cwd_hook.py");
    let log_path_json = serde_json::to_string(&home.join("cwd_hook.jsonl"))?;
    let response = match updated_input {
        Some(updated_input) => json!({"hookSpecificOutput": {
            "hookEventName": "PreToolUse", "permissionDecision": "allow",
            "updatedInput": updated_input,
        }}),
        None => json!({"hookSpecificOutput": {
            "hookEventName": "PreToolUse", "additionalContext": "cwd acceptance",
        }}),
    };
    // Encode JSON as a Python string, not a Python literal (JSON null is not Python None).
    let response_json_string = serde_json::to_string(&response.to_string())?;
    fs::write(
        &script_path,
        format!(
            r#"import json
from pathlib import Path
import sys
payload = json.load(sys.stdin)
with Path({log_path_json}).open("a", encoding="utf-8") as log:
    log.write(json.dumps(payload) + "\n")
print({response_json_string})
"#
        ),
    )?;
    fs::write(
        home.join("hooks.json"),
        json!({"hooks": {"PreToolUse": [{
            "matcher": "^Bash$", "hooks": [{
                "type": "command", "command": format!("python3 {}", quoted_path(&script_path)?),
            }],
        }]}})
        .to_string(),
    )?;
    Ok(())
}

async fn fixture(
    home: Arc<TempDir>,
    updated_input: Option<Value>,
) -> Result<(MockServer, TestCodex)> {
    ensure!(
        !cfg!(windows),
        "NOT OBSERVED: acceptance requires a local POSIX shell"
    );
    ensure!(
        Command::new("python3")
            .arg("--version")
            .output()
            .context("NOT OBSERVED: python3 unavailable")?
            .status
            .success(),
        "NOT OBSERVED: python3 failed"
    );
    let server = start_mock_server().await;
    let mut builder = test_codex()
        .with_home(home)
        .with_pre_build_hook(move |home| {
            write_hook(home, updated_input.as_ref()).expect("write temp-home hook fixture");
        })
        .with_config(trust_discovered_hooks);
    // This API explicitly selects TestEnv::local(), never Docker/Wine/remote auto-selection.
    let test = builder.build(&server).await?;
    Ok((server, test))
}

async fn run_call(
    server: &MockServer,
    test: &TestCodex,
    call_id: &str,
    args: Value,
) -> Result<(String, Vec<EventMsg>)> {
    let responses = mount_sse_sequence(
        server,
        vec![
            sse(vec![
                ev_response_created("resp-1"),
                ev_function_call(call_id, "exec_command", &args.to_string()),
                ev_completed("resp-1"),
            ]),
            sse(vec![
                ev_response_created("resp-2"),
                ev_assistant_message("msg-1", "finished"),
                ev_completed("resp-2"),
            ]),
        ],
    )
    .await;
    let (sandbox_policy, permission_profile) =
        turn_permission_fields(PermissionProfile::Disabled, test.config.cwd.as_path());
    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "run the fixed acceptance command".into(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(ThreadSettingsOverrides {
                approval_policy: Some(AskForApproval::Never),
                sandbox_policy: Some(sandbox_policy),
                permission_profile,
                collaboration_mode: Some(CollaborationMode {
                    mode: ModeKind::Default,
                    settings: Settings {
                        model: test.session_configured.model.clone(),
                        reasoning_effort: None,
                        developer_instructions: None,
                    },
                }),
                ..Default::default()
            }),
        )
        .await?;
    let mut events = Vec::new();
    wait_for_event_with_timeout(
        &test.codex,
        |event| {
            events.push(event.clone());
            matches!(event, EventMsg::TurnComplete(_))
        },
        Duration::from_secs(60),
    )
    .await;
    let requests = responses.requests();
    assert_eq!(requests.len(), 2);
    let output_item = requests[1].function_call_output(call_id);
    let output = output_item["output"]
        .as_str()
        .context("function output string")?
        .to_owned();
    Ok((output, events))
}

fn assert_hook(test: &TestCodex, call_id: &str, command: &str, expected_cwd: &Path) -> Result<()> {
    let entries = fs::read_to_string(test.codex_home_path().join("cwd_hook.jsonl"))?
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<std::result::Result<Vec<_>, _>>()?;
    assert_eq!(entries.len(), 1, "Python hook must actually run once");
    let hook = &entries[0];
    assert_eq!(hook["hook_event_name"], "PreToolUse");
    assert_eq!(hook["tool_name"], "Bash");
    assert_eq!(hook["tool_use_id"], call_id);
    assert_eq!(
        hook["tool_input"],
        json!({"command": command, "cwd": expected_cwd})
    );
    let hook_cwd = Path::new(hook["tool_input"]["cwd"].as_str().context("hook cwd")?);
    assert_eq!(fs::canonicalize(hook_cwd)?, fs::canonicalize(expected_cwd)?);
    // Top-level cwd is the host/session fallback, not the tool's selected workdir.
    ensure!(
        hook["cwd"].is_string(),
        "host fallback cwd must remain available"
    );
    Ok(())
}

fn assert_execution(events: &[EventMsg], call_id: &str, expected_cwd: &Path) -> Result<()> {
    let begins = events
        .iter()
        .filter_map(|event| match event {
            EventMsg::ExecCommandBegin(begin) if begin.call_id == call_id => Some(begin),
            _ => None,
        })
        .collect::<Vec<_>>();
    let ends = events
        .iter()
        .filter_map(|event| match event {
            EventMsg::ExecCommandEnd(end) if end.call_id == call_id => Some(end),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(begins.len(), 1);
    assert_eq!(ends.len(), 1);
    assert_eq!(
        begins[0].cwd.inferred_native_path_string(),
        expected_cwd.to_str().unwrap()
    );
    assert_eq!(
        ends[0].cwd.inferred_native_path_string(),
        expected_cwd.to_str().unwrap()
    );
    assert_eq!(ends[0].exit_code, 0);
    let physical = fs::canonicalize(expected_cwd)?;
    assert_eq!(
        ends[0].aggregated_output,
        format!("CWD={}\n", physical.display())
    );
    Ok(())
}

fn assert_no_execution(events: &[EventMsg], call_id: &str) {
    assert!(
        !events.iter().any(|event| match event {
            EventMsg::ExecCommandBegin(begin) => begin.call_id == call_id,
            EventMsg::ExecCommandEnd(end) => end.call_id == call_id,
            _ => false,
        }),
        "rejected call must have neither ExecCommandBegin nor ExecCommandEnd"
    );
}

#[tokio::test]
async fn pre_tool_use_exec_command_runtime_cwd_matrix() -> Result<()> {
    for case in [
        "default",
        "empty",
        "relative",
        "parent-relative",
        "absolute",
    ] {
        let home = Arc::new(TempDir::new()?);
        let (server, test) = fixture(home, None).await?;
        let base = test.config.cwd.as_path();
        fs::create_dir(base.join("child"))?;
        fs::create_dir(base.join("sibling"))?;
        let absolute = TempDir::new()?;
        // Independent lexical expectations, never call the candidate cwd resolver.
        let (workdir, expected): (Option<String>, PathBuf) = match case {
            "default" => (None, base.to_path_buf()),
            "empty" => (Some(String::new()), base.to_path_buf()),
            "relative" => (Some("child".into()), base.join("child")),
            "parent-relative" => (Some("child/../sibling".into()), base.join("sibling")),
            "absolute" => (
                Some(absolute.path().to_str().unwrap().into()),
                absolute.path().to_path_buf(),
            ),
            _ => unreachable!(),
        };
        let command = "printf 'CWD='; pwd -P";
        let mut args = json!({"cmd": command, "login": false, "tty": false,
            "yield_time_ms": 10000, "max_output_tokens": 1000});
        if let Some(workdir) = workdir {
            args["workdir"] = json!(workdir);
        }
        let call_id = format!("runtime-cwd-{case}");
        let (output, events) = run_call(&server, &test, &call_id, args).await?;
        assert_hook(&test, &call_id, command, &expected)?;
        assert_execution(&events, &call_id, &expected)?;
        assert!(output.contains("Process exited with code 0"), "{output}");
        assert!(
            output.contains(&format!("CWD={}\n", fs::canonicalize(&expected)?.display())),
            "{output}"
        );
        eprintln!("CASE {case}: PASS (hook JSON, lexical/physical cwd, real shell, events)");
    }

    // Sixth, separately counted case proves command-only rewrite is not over-blocked.
    let home = Arc::new(TempDir::new()?);
    let original_marker = home.path().join("original");
    let rewritten_marker = home.path().join("rewritten");
    let command = format!("printf original > {}", quoted_path(&original_marker)?);
    let rewritten = format!(
        "pwd -P > {}; printf 'CWD='; pwd -P",
        quoted_path(&rewritten_marker)?
    );
    let (server, test) = fixture(home, Some(json!({"command": rewritten}))).await?;
    let child = test.config.cwd.as_path().join("child");
    fs::create_dir(&child)?;
    assert!(!original_marker.exists() && !rewritten_marker.exists());
    let call_id = "runtime-cwd-command-only-rewrite";
    let (output, events) = run_call(
        &server,
        &test,
        call_id,
        json!({
            "cmd": command, "workdir": "child", "login": false, "tty": false,
            "yield_time_ms": 10000, "max_output_tokens": 1000,
        }),
    )
    .await?;
    assert_hook(&test, call_id, &command, &child)?;
    assert_execution(&events, call_id, &child)?;
    assert!(output.contains("Process exited with code 0"), "{output}");
    assert!(!original_marker.exists());
    assert_eq!(
        fs::read_to_string(&rewritten_marker)?,
        format!("{}\n", fs::canonicalize(&child)?.display())
    );
    eprintln!("CASE command-only-rewrite: PASS (original absent, rewritten marker, child cwd)");
    Ok(())
}

#[tokio::test]
async fn pre_tool_use_exec_command_runtime_rejects_selection_rewrites() -> Result<()> {
    for (case, field, value) in [
        ("cwd-other", "cwd", json!("different")),
        ("cwd-null", "cwd", Value::Null),
        ("workdir-other", "workdir", json!("different")),
        ("workdir-null", "workdir", Value::Null),
        ("environment-null", "environment_id", Value::Null),
        ("environment-other", "environment_id", json!("other")),
    ] {
        let home = Arc::new(TempDir::new()?);
        let original_marker = home.path().join("original");
        let rewritten_marker = home.path().join("rewritten");
        let command = format!("printf original > {}", quoted_path(&original_marker)?);
        let rewritten = format!("printf rewritten > {}", quoted_path(&rewritten_marker)?);
        let mut updated = json!({"command": rewritten});
        updated[field] = if value == json!("different") {
            json!(home.path().join("different"))
        } else {
            value
        };
        let (server, test) = fixture(home, Some(updated)).await?;
        let child = test.config.cwd.as_path().join("child");
        fs::create_dir(&child)?;
        assert!(!original_marker.exists() && !rewritten_marker.exists());
        let call_id = format!("runtime-reject-{case}");
        let (output, events) = run_call(
            &server,
            &test,
            &call_id,
            json!({
                "cmd": command, "workdir": "child", "login": false, "tty": false,
            }),
        )
        .await?;
        assert_hook(&test, &call_id, &command, &child)?;
        assert!(
            output.contains(&format!("exec_command hooks cannot change {field}")),
            "{output}"
        );
        assert_no_execution(&events, &call_id);
        assert!(!original_marker.exists() && !rewritten_marker.exists());
        eprintln!("CASE {case}: PASS (specific rejection, real hook, no events or markers)");
    }
    Ok(())
}

#[tokio::test]
async fn pre_tool_use_exec_command_runtime_rejects_malformed_args() -> Result<()> {
    for case in ["shell-number", "permission-read-number"] {
        let home = Arc::new(TempDir::new()?);
        let marker = home.path().join("must-not-run");
        let command = format!("printf invalid > {}", quoted_path(&marker)?);
        let (server, test) = fixture(home, None).await?;
        let child = test.config.cwd.as_path().join("child");
        fs::create_dir(&child)?;
        let mut args = json!({"cmd": command, "workdir": "child", "login": false});
        match case {
            "shell-number" => args["shell"] = json!(7),
            "permission-read-number" => {
                args["additional_permissions"] = json!({"file_system": {"read": 7}})
            }
            _ => unreachable!(),
        }
        assert!(!marker.exists());
        let call_id = format!("runtime-malformed-{case}");
        let (output, events) = run_call(&server, &test, &call_id, args).await?;
        assert_hook(&test, &call_id, &command, &child)?;
        assert!(
            output.contains("failed to parse function arguments:"),
            "{output}"
        );
        if case == "shell-number" {
            assert!(output.contains("invalid type"), "{output}");
            assert!(output.contains("expected a string"), "{output}");
        } else {
            // The existing permission parser uses the untagged FileSystemPermissionsDe enum.
            assert!(output.contains("FileSystemPermissionsDe"), "{output}");
        }
        assert_no_execution(&events, &call_id);
        assert!(!marker.exists());
        eprintln!(
            "CASE {case}: PASS (opaque hook ran, parser rejected, no events or marker): {output}"
        );
    }
    Ok(())
}
