use super::resolve_exec_cwd;
use super::validate_hook_cwd;
use codex_utils_path_uri::PathUri;
use pretty_assertions::assert_eq;
use serde_json::json;

#[test]
fn resolves_hook_and_execution_cwd_with_selected_environment_semantics() {
    let base = PathUri::parse("file:///selected/root").unwrap();
    for (workdir, expected) in [
        (None, "file:///selected/root"),
        (Some(""), "file:///selected/root"),
        (Some("child"), "file:///selected/root/child"),
        (Some("../other"), "file:///selected/other"),
        (Some("/absolute/project"), "file:///absolute/project"),
    ] {
        assert_eq!(
            resolve_exec_cwd(&base, workdir).unwrap(),
            PathUri::parse(expected).unwrap(),
        );
    }
    let windows = PathUri::parse("file:///D:/selected/root").unwrap();
    assert_eq!(
        resolve_exec_cwd(&windows, Some("child")).unwrap(),
        PathUri::parse("file:///D:/selected/root/child").unwrap(),
    );
}

#[test]
fn hook_rewrite_cannot_change_cwd_or_environment() {
    let original = json!({"command": "printf original", "cwd": "/selected/root"});
    for updated in [
        json!({"command": "printf updated"}),
        json!({"command": "printf updated", "cwd": "/selected/root"}),
        json!({"command": "printf updated", "workdir": "/selected/root"}),
    ] {
        assert!(validate_hook_cwd(&updated, &original).is_ok());
    }
    for updated in [
        json!({"command": "printf updated", "cwd": "/other"}),
        json!({"command": "printf updated", "cwd": null}),
        json!({"command": "printf updated", "workdir": "child"}),
        json!({"command": "printf updated", "workdir": null}),
        json!({"command": "printf updated", "environment_id": null}),
        json!({"command": "printf updated", "environment_id": "other"}),
    ] {
        assert!(validate_hook_cwd(&updated, &original).is_err());
    }
}
