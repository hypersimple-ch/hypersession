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
