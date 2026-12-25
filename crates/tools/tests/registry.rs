use std::sync::Arc;

use async_trait::async_trait;
use hypersession_core::{ToolSpec, ToolSummary};
use hypersession_tools::{Tool, ToolContext, ToolProgressEvent, ToolRegistry};
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};

struct EchoTool {
    name: &'static str,
    group: &'static str,
}

#[async_trait]
impl Tool for EchoTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.to_string(),
            group: self.group.to_string(),
            description: format!("Echo tool {}", self.name),
            parameters: json!({
                "type": "object",
                "properties": {
                    "msg": { "type": "string" }
                },
                "required": []
            }),
        }
    }

    async fn execute(&self, args: Value, ctx: ToolContext) -> Result<Value, String> {
        ctx.report_progress("starting");
        if ctx.is_cancelled() {
            return Err("cancelled".to_string());
        }
        ctx.report_progress("done");
        Ok(json!({ "echo": args.get("msg").cloned().unwrap_or(Value::Null) }))
    }
}

#[tokio::test]
async fn registry_handles_registration_toggles_revisions_and_rejections() {
    let registry = ToolRegistry::new();
    let mut rev = registry.subscribe();
    let initial_rev = *rev.borrow();

    registry.register(Arc::new(EchoTool {
        name: "alpha",
        group: "g1",
    }));
    assert!(*rev.borrow_and_update() > initial_rev);

    registry.register_group(
        "g2",
        vec![
            Arc::new(EchoTool {
                name: "beta",
                group: "g2",
            }),
            Arc::new(EchoTool {
                name: "gamma",
                group: "g2",
            }),
        ],
    );

    assert_eq!(registry.active_specs().len(), 3);
    assert_eq!(
        registry.summaries(),
        vec![
            ToolSummary {
                name: "alpha".into(),
                group: "g1".into(),
                enabled: true,
            },
            ToolSummary {
                name: "beta".into(),
                group: "g2".into(),
                enabled: true,
            },
            ToolSummary {
                name: "gamma".into(),
                group: "g2".into(),
                enabled: true,
            },
        ]
    );

    // Executing enabled tool returns ok: true.
    let res = registry
        .execute("alpha", json!({ "msg": "hi" }), ToolContext::default())
        .await;
    assert_eq!(res["ok"], true);
    assert_eq!(res["echo"], "hi");

    // Disable single tool and verify revision bumps and rejection JSON is structured.
    let r_before = *rev.borrow();
    registry.set_tool_enabled("alpha", false).unwrap();
    assert!(*rev.borrow_and_update() > r_before);
    assert_eq!(registry.active_specs().len(), 2);

    let disabled = registry
        .execute("alpha", json!({}), ToolContext::default())
        .await;
    assert_eq!(disabled["ok"], false);
    assert_eq!(disabled["code"], "tool_disabled");
    assert_eq!(disabled["tool"], "alpha");

    // Disable group g2 and verify both tools are disabled.
    let r_before = *rev.borrow();
    registry.set_group_enabled("g2", false).unwrap();
    assert!(*rev.borrow_and_update() > r_before);
    assert!(registry.active_specs().is_empty());

    let beta_disabled = registry
        .execute("beta", json!({}), ToolContext::default())
        .await;
    assert_eq!(beta_disabled["ok"], false);
    assert_eq!(beta_disabled["code"], "tool_disabled");

    // Re-enabling group keeps individually disabled tools disabled.
    registry.set_tool_enabled("beta", false).unwrap();
    registry.set_group_enabled("g2", true).unwrap();
    let names: Vec<String> = registry
        .active_specs()
        .into_iter()
        .map(|s| s.name)
        .collect();
    assert_eq!(names, vec!["gamma"]);

    // Unknown tool returns structured unknown_tool error JSON.
    let unknown = registry
        .execute("missing", json!({}), ToolContext::default())
        .await;
    assert_eq!(unknown["ok"], false);
    assert_eq!(unknown["code"], "unknown_tool");
    assert_eq!(unknown["tool"], "missing");

    // Toggling unknown tool or group returns Err.
    assert!(registry.set_tool_enabled("missing", true).is_err());
    assert!(registry.set_group_enabled("missing_group", true).is_err());
}

#[tokio::test]
async fn registry_unregister_and_unregister_group_emit_revisions_only_when_active_changes() {
    let registry = ToolRegistry::new();
    let mut rev = registry.subscribe();

    registry.register(Arc::new(EchoTool {
        name: "solo",
        group: "g_solo",
    }));
    registry.register_group(
        "g_batch",
        vec![
            Arc::new(EchoTool {
                name: "b1",
                group: "g_batch",
            }),
            Arc::new(EchoTool {
                name: "b2",
                group: "g_batch",
            }),
        ],
    );
    registry.register(Arc::new(EchoTool {
        name: "disabled_tool",
        group: "g_disabled",
    }));
    registry.set_tool_enabled("disabled_tool", false).unwrap();
    let _ = rev.borrow_and_update();

    // Unregistering an unknown tool does nothing and emits no revision.
    let r = *rev.borrow();
    assert!(!registry.unregister("does_not_exist"));
    assert_eq!(*rev.borrow_and_update(), r);

    // Unregistering an inactive (disabled) tool removes it without bumping revision.
    assert!(registry.unregister("disabled_tool"));
    assert_eq!(*rev.borrow_and_update(), r);
    let removed_disabled = registry
        .execute("disabled_tool", json!({}), ToolContext::default())
        .await;
    assert_eq!(removed_disabled["ok"], false);
    assert_eq!(removed_disabled["code"], "unknown_tool");

    // Unregistering an active tool bumps revision and rejects subsequent execution with unknown_tool.
    assert!(registry.unregister("solo"));
    assert!(*rev.borrow_and_update() > r);
    assert!(registry.get("solo").is_none());
    let removed_solo = registry
        .execute("solo", json!({}), ToolContext::default())
        .await;
    assert_eq!(removed_solo["ok"], false);
    assert_eq!(removed_solo["code"], "unknown_tool");

    // Unregistering an unknown group removes 0 tools and emits no revision.
    let r = *rev.borrow();
    assert_eq!(registry.unregister_group("no_such_group"), 0);
    assert_eq!(*rev.borrow_and_update(), r);

    // Unregistering a disabled group removes its tools without bumping revision.
    registry.register_group(
        "g_off",
        vec![Arc::new(EchoTool {
            name: "off1",
            group: "g_off",
        })],
    );
    registry.set_group_enabled("g_off", false).unwrap();
    let r = *rev.borrow_and_update();
    assert_eq!(registry.unregister_group("g_off"), 1);
    assert_eq!(*rev.borrow_and_update(), r);
    let removed_off = registry
        .execute("off1", json!({}), ToolContext::default())
        .await;
    assert_eq!(removed_off["ok"], false);
    assert_eq!(removed_off["code"], "unknown_tool");

    // Unregistering an active group removes all tools, bumps revision, and rejects executions.
    let r = *rev.borrow();
    assert_eq!(registry.unregister_group("g_batch"), 2);
    assert!(*rev.borrow_and_update() > r);
    assert!(registry.active_specs().is_empty());
    assert!(registry.summaries().is_empty());
    for name in ["b1", "b2"] {
        let res = registry
            .execute(name, json!({}), ToolContext::default())
            .await;
        assert_eq!(res["ok"], false);
        assert_eq!(res["code"], "unknown_tool");
    }
}

#[tokio::test]
async fn tool_context_supports_cancellation_and_non_blocking_progress() {
    let tool = EchoTool {
        name: "alpha",
        group: "g1",
    };

    // Bounded channel of size 1 verifies report_progress does not block when full.
    let (progress_tx, mut progress_rx) = mpsc::channel::<ToolProgressEvent>(1);
    let (cancel_tx, cancel_rx) = watch::channel(false);

    let ctx = ToolContext::new("alpha", Some(cancel_rx.clone()), Some(progress_tx));
    let out = tool.execute(json!({ "msg": "ok" }), ctx).await.unwrap();
    assert_eq!(out["echo"], "ok");

    let first = progress_rx.try_recv().unwrap();
    assert_eq!(first.tool_name, "alpha");
    assert_eq!(first.message, "starting");
    // Second progress message was dropped rather than blocking because cap == 1.
    assert!(progress_rx.try_recv().is_err());

    // Cooperative cancellation.
    cancel_tx.send(true).unwrap();
    let cancelled_ctx = ToolContext::new("alpha", Some(cancel_rx), None);
    assert!(cancelled_ctx.is_cancelled());
    let err = tool.execute(json!({}), cancelled_ctx).await.unwrap_err();
    assert_eq!(err, "cancelled");
}
