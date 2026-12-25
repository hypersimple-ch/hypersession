use hypersession_terminal::{
    ActiveWindow, ActiveWorkspace, CompositorError, check_dispatch_response,
    parse_active_window_json, parse_active_workspace_json,
};

#[test]
fn parse_active_window_handles_valid_and_empty_payloads() {
    let valid = r#"{
        "address": "0x55a1b2c3d4e0",
        "pid": 9001,
        "class": "firefox",
        "workspace": { "id": 3, "name": "3" }
    }"#;
    assert_eq!(
        parse_active_window_json(valid).unwrap(),
        Some(ActiveWindow {
            address: "0x55a1b2c3d4e0".to_string(),
            pid: 9001,
            class: "firefox".to_string(),
            workspace_id: Some(3),
        })
    );

    assert_eq!(parse_active_window_json("{}").unwrap(), None);
    assert_eq!(parse_active_window_json("   ").unwrap(), None);
    assert_eq!(parse_active_window_json(r#"{"address":"","pid":1}"#).unwrap(), None);
    assert!(parse_active_window_json("not json").is_err());
}

#[test]
fn parse_active_workspace_handles_valid_and_empty_payloads() {
    let valid = r#"{ "id": 7, "name": "7" }"#;
    assert_eq!(
        parse_active_workspace_json(valid).unwrap(),
        Some(ActiveWorkspace {
            id: 7,
            name: "7".to_string(),
        })
    );

    assert_eq!(parse_active_workspace_json("{}").unwrap(), None);
    assert_eq!(parse_active_workspace_json("").unwrap(), None);
    assert!(parse_active_workspace_json("{oops").is_err());
}

#[test]
fn check_dispatch_response_requires_ok_and_maps_window_not_found() {
    assert_eq!(check_dispatch_response("ok"), Ok(()));
    assert_eq!(check_dispatch_response("OK\n"), Ok(()));
    assert_eq!(check_dispatch_response("  Ok  \r\n"), Ok(()));

    assert_eq!(
        check_dispatch_response("Window not found"),
        Err(CompositorError::WindowNotFound(
            "Window not found".to_string()
        ))
    );
    assert_eq!(
        check_dispatch_response("No such window: address:0xdead"),
        Err(CompositorError::WindowNotFound(
            "No such window: address:0xdead".to_string()
        ))
    );

    assert!(matches!(
        check_dispatch_response(""),
        Err(CompositorError::CommandFailed(_))
    ));
    assert!(matches!(
        check_dispatch_response("   \n"),
        Err(CompositorError::CommandFailed(_))
    ));
    assert!(matches!(
        check_dispatch_response("err: bad selector"),
        Err(CompositorError::CommandFailed(msg)) if msg == "err: bad selector"
    ));
    assert!(matches!(
        check_dispatch_response("Invalid dispatcher"),
        Err(CompositorError::CommandFailed(msg)) if msg == "Invalid dispatcher"
    ));
}

#[test]
fn normalize_special_workspace_handles_prefixed_and_bare_names() {
    use hypersession_terminal::normalize_special_workspace;

    assert_eq!(
        normalize_special_workspace("special:special"),
        ("special:special".to_string(), "special".to_string())
    );
    assert_eq!(
        normalize_special_workspace("special"),
        ("special:special".to_string(), "special".to_string())
    );
    assert_eq!(
        normalize_special_workspace("  special:browser  "),
        ("special:browser".to_string(), "browser".to_string())
    );
    assert_eq!(
        normalize_special_workspace("browser"),
        ("special:browser".to_string(), "browser".to_string())
    );
}

#[test]
fn parse_monitors_special_workspace_visible_handles_omitted_id_and_focus_fallback() {
    use hypersession_terminal::parse_monitors_special_workspace_visible;

    // Newer Hyprland omits specialWorkspace.id when empty (name: "").
    let hidden_omitted_id = r#"[
        {
            "id": 0,
            "name": "DP-1",
            "focused": false,
            "specialWorkspace": { "name": "special:special" }
        },
        {
            "id": 1,
            "name": "DP-2",
            "focused": true,
            "specialWorkspace": { "name": "" }
        }
    ]"#;
    assert!(
        !parse_monitors_special_workspace_visible(hidden_omitted_id, "special:special").unwrap()
    );

    // Focused monitor has special:special visible even when id is omitted.
    let visible_focused = r#"[
        {
            "id": 0,
            "name": "DP-1",
            "focused": false,
            "specialWorkspace": { "id": 0, "name": "" }
        },
        {
            "id": 1,
            "name": "DP-2",
            "focused": true,
            "specialWorkspace": { "name": "special:special" }
        }
    ]"#;
    assert!(
        parse_monitors_special_workspace_visible(visible_focused, "special:special").unwrap()
    );
    assert!(parse_monitors_special_workspace_visible(visible_focused, "special").unwrap());
    assert!(
        !parse_monitors_special_workspace_visible(visible_focused, "special:other").unwrap()
    );

    // Falls back to first monitor when none is marked focused.
    let no_focused = r#"[
        {
            "id": 0,
            "name": "eDP-1",
            "specialWorkspace": { "id": -99, "name": "special:special" }
        }
    ]"#;
    assert!(parse_monitors_special_workspace_visible(no_focused, "special:special").unwrap());

    assert!(!parse_monitors_special_workspace_visible("[]", "special:special").unwrap());
    assert!(!parse_monitors_special_workspace_visible("", "special:special").unwrap());
    assert!(parse_monitors_special_workspace_visible("not json", "special:special").is_err());
}

#[test]
fn parse_clients_json_parses_windows_and_empty_payloads() {
    use hypersession_terminal::{CompositorClient, parse_clients_json};

    let raw = r#"[
        {
            "address": "0x111",
            "pid": 1234,
            "class": "google-chrome",
            "workspace": { "id": -99, "name": "special:special" }
        },
        {
            "address": "0x222",
            "pid": 5678,
            "class": "kitty",
            "workspace": { "id": 1, "name": "1" }
        }
    ]"#;
    assert_eq!(
        parse_clients_json(raw).unwrap(),
        vec![
            CompositorClient {
                address: "0x111".to_string(),
                pid: 1234,
                class: "google-chrome".to_string(),
                workspace_name: "special:special".to_string(),
                workspace_id: Some(-99),
            },
            CompositorClient {
                address: "0x222".to_string(),
                pid: 5678,
                class: "kitty".to_string(),
                workspace_name: "1".to_string(),
                workspace_id: Some(1),
            },
        ]
    );

    assert_eq!(parse_clients_json("[]").unwrap(), vec![]);
    assert_eq!(parse_clients_json("  ").unwrap(), vec![]);
    assert!(parse_clients_json("{bad").is_err());
}
