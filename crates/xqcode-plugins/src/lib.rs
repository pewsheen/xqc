pub mod hook_sidecar;
pub mod manifest;
pub mod pipeline;
pub mod wasm_host;

pub use hook_sidecar::{
    apply_failure_policy, parse_hook_verdict, run_command_overlay, run_jsonrpc_overlay,
};
pub use manifest::{
    LoadedPlugin, discover_antigravity_hooks, discover_plugins, map_antigravity_hook_event,
};
pub use pipeline::{
    DEFAULT_COMMAND_TIMEOUT_SECS, OverlayHandler, OverlayPipeline, OverlayPipelineOutcome,
};
pub use wasm_host::{DEFAULT_WASM_FUEL, WasmOverlayRuntime, hook_point_code};
pub use xqcode_proto::{
    FailurePolicy, OverlayContext, OverlayHookPoint, OverlayVerdict, PluginManifest,
    PluginRuntimeKind, UiContribution,
};

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tempfile::TempDir;
    use xqcode_proto::new_id;

    struct FnHandler<F> {
        id: String,
        hooks: Vec<OverlayHookPoint>,
        priority: i32,
        failure_policy: FailurePolicy,
        func: F,
    }

    #[async_trait]
    impl<F> OverlayHandler for FnHandler<F>
    where
        F: Fn(&OverlayContext) -> anyhow::Result<OverlayVerdict> + Send + Sync,
    {
        fn id(&self) -> &str {
            &self.id
        }

        fn hooks(&self) -> &[OverlayHookPoint] {
            &self.hooks
        }

        fn priority(&self) -> i32 {
            self.priority
        }

        fn failure_policy(&self) -> FailurePolicy {
            self.failure_policy
        }

        async fn handle(&self, ctx: &OverlayContext) -> anyhow::Result<OverlayVerdict> {
            (self.func)(ctx)
        }
    }

    fn test_ctx(hook_point: OverlayHookPoint, payload: serde_json::Value) -> OverlayContext {
        OverlayContext {
            hook_point,
            session_id: Some(new_id()),
            workspace_path: Some("/tmp/xqc-workspace".to_string()),
            payload,
        }
    }

    #[test]
    fn discover_plugins_scans_manifests_and_sorts_by_priority() {
        let dir = TempDir::new().unwrap();
        let non_existent = dir.path().join("missing");
        assert!(discover_plugins(&non_existent).unwrap().is_empty());

        let plugin_b = dir.path().join("plugin-b");
        let plugin_a = dir.path().join("plugin-a");
        let empty_dir = dir.path().join("empty-dir");
        std::fs::create_dir_all(&plugin_b).unwrap();
        std::fs::create_dir_all(&plugin_a).unwrap();
        std::fs::create_dir_all(&empty_dir).unwrap();
        std::fs::write(dir.path().join("stray.json"), "{}").unwrap();

        let manifest_b = PluginManifest {
            id: "b".to_string(),
            name: "Plugin B".to_string(),
            version: "0.1.0".to_string(),
            description: "second".to_string(),
            runtime: PluginRuntimeKind::CommandHook,
            entrypoint: "./b.sh".to_string(),
            hooks: vec![OverlayHookPoint::ToolBeforeExecute],
            priority: 200,
            failure_policy: FailurePolicy::FailOpen,
            ui_contributions: vec![],
            enabled: true,
        };
        let manifest_a = PluginManifest {
            id: "a".to_string(),
            name: "Plugin A".to_string(),
            version: "0.2.0".to_string(),
            description: "first".to_string(),
            runtime: PluginRuntimeKind::Wasm,
            entrypoint: "a.wasm".to_string(),
            hooks: vec![OverlayHookPoint::PromptBeforeDispatch],
            priority: 10,
            failure_policy: FailurePolicy::FailClosed,
            ui_contributions: vec![UiContribution::StatusGauge {
                id: "gauge".to_string(),
                label: "Test".to_string(),
            }],
            enabled: true,
        };

        std::fs::write(
            plugin_b.join("xqcode-plugin.json"),
            serde_json::to_string_pretty(&manifest_b).unwrap(),
        )
        .unwrap();
        std::fs::write(
            plugin_a.join("xqcode-plugin.json"),
            serde_json::to_string_pretty(&manifest_a).unwrap(),
        )
        .unwrap();

        let loaded = discover_plugins(dir.path()).unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].manifest.id, "a");
        assert_eq!(loaded[0].root_dir, plugin_a);
        assert_eq!(loaded[0].entrypoint_path(), plugin_a.join("a.wasm"));
        assert_eq!(loaded[1].manifest.id, "b");
        assert_eq!(loaded[1].root_dir, plugin_b);
    }

    #[test]
    fn discover_antigravity_hooks_translates_events_and_real_repo_hooks() {
        let dir = TempDir::new().unwrap();
        let hooks_json = serde_json::json!({
            "alpha-hooks": {
                "enabled": true,
                "priority": 40,
                "Stop": [{"type": "command", "command": "echo stop"}],
                "PreToolUse": [{"type": "command", "command": "echo pre"}],
                "PostToolUse": [{"type": "command", "command": "echo post"}],
                "PreInvocation": [{"type": "command", "command": "echo prompt"}],
                "SessionStart": [{"type": "command", "command": "echo start"}]
            },
            "disabled-hook": {
                "enabled": false,
                "Stop": [{"type": "command", "command": "echo nope"}]
            }
        });
        std::fs::write(
            dir.path().join("hooks.json"),
            serde_json::to_string_pretty(&hooks_json).unwrap(),
        )
        .unwrap();

        let discovered = discover_antigravity_hooks(dir.path()).unwrap();
        assert_eq!(discovered.len(), 6);
        assert!(
            discovered
                .iter()
                .all(|p| p.manifest.runtime == PluginRuntimeKind::CommandHook)
        );
        let hooks_found: Vec<OverlayHookPoint> = discovered
            .iter()
            .filter(|p| p.manifest.enabled)
            .flat_map(|p| p.manifest.hooks.clone())
            .collect();
        assert!(hooks_found.contains(&OverlayHookPoint::SessionBeforeStop));
        assert!(hooks_found.contains(&OverlayHookPoint::ToolBeforeExecute));
        assert!(hooks_found.contains(&OverlayHookPoint::ToolAfterExecute));
        assert!(hooks_found.contains(&OverlayHookPoint::PromptBeforeDispatch));
        assert!(hooks_found.contains(&OverlayHookPoint::SessionAfterCreate));

        let disabled = discovered
            .iter()
            .find(|p| p.manifest.name == "disabled-hook")
            .unwrap();
        assert!(!disabled.manifest.enabled);

        let real_agents_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.agents");
        let real_hooks = discover_antigravity_hooks(&real_agents_dir).unwrap();
        let quota_hook = real_hooks
            .iter()
            .find(|p| p.manifest.id == "quota-auto-retry")
            .expect("expected quota-auto-retry in repo .agents/hooks.json");
        assert!(quota_hook.manifest.enabled);
        assert_eq!(quota_hook.manifest.runtime, PluginRuntimeKind::CommandHook);
        assert_eq!(
            quota_hook.manifest.hooks,
            vec![OverlayHookPoint::SessionBeforeStop]
        );
        assert_eq!(quota_hook.root_dir, real_agents_dir);
    }

    #[tokio::test]
    async fn pipeline_priority_chaining_modify_modify_continue_and_deny_short_stop() {
        let mut pipeline = OverlayPipeline::new();

        // Register out of order (30, 10, 20) to verify ascending priority sorting.
        pipeline.register_handler(Arc::new(FnHandler {
            id: "p30".to_string(),
            hooks: vec![OverlayHookPoint::PromptBeforeDispatch],
            priority: 30,
            failure_policy: FailurePolicy::FailClosed,
            func: |ctx: &OverlayContext| {
                let steps = ctx.payload["steps"].as_array().unwrap();
                assert_eq!(steps.len(), 2);
                Ok(OverlayVerdict::Continue)
            },
        }));
        pipeline.register_handler(Arc::new(FnHandler {
            id: "p10".to_string(),
            hooks: vec![OverlayHookPoint::PromptBeforeDispatch],
            priority: 10,
            failure_policy: FailurePolicy::FailClosed,
            func: |ctx: &OverlayContext| {
                let mut next = ctx.payload.clone();
                next["steps"] = serde_json::json!(["first"]);
                Ok(OverlayVerdict::Modify { payload: next })
            },
        }));
        pipeline.register_handler(Arc::new(FnHandler {
            id: "p20".to_string(),
            hooks: vec![OverlayHookPoint::PromptBeforeDispatch],
            priority: 20,
            failure_policy: FailurePolicy::FailClosed,
            func: |ctx: &OverlayContext| {
                let mut next = ctx.payload.clone();
                let mut steps = next["steps"].as_array().cloned().unwrap_or_default();
                steps.push(serde_json::json!("second"));
                next["steps"] = serde_json::Value::Array(steps);
                Ok(OverlayVerdict::Modify { payload: next })
            },
        }));
        // Different hook point should not execute.
        pipeline.register_handler(Arc::new(FnHandler {
            id: "other-hook".to_string(),
            hooks: vec![OverlayHookPoint::SwarmBeforeMerge],
            priority: 1,
            failure_policy: FailurePolicy::FailClosed,
            func: |_: &OverlayContext| {
                Ok(OverlayVerdict::Deny {
                    reason: "wrong hook".to_string(),
                })
            },
        }));

        let outcome = pipeline
            .execute(test_ctx(
                OverlayHookPoint::PromptBeforeDispatch,
                serde_json::json!({"prompt": "cook"}),
            ))
            .await;

        assert_eq!(outcome.verdict, OverlayVerdict::Continue);
        assert_eq!(outcome.executed_plugins, vec!["p10", "p20", "p30"]);
        assert_eq!(
            outcome.effective_payload["steps"],
            serde_json::json!(["first", "second"])
        );

        // Now verify Modify -> Deny short-stops later plugins.
        let p30_ran = Arc::new(AtomicBool::new(false));
        let p30_ran_flag = p30_ran.clone();

        let mut short_stop_pipeline = OverlayPipeline::new();
        short_stop_pipeline.register_handler(Arc::new(FnHandler {
            id: "p30-later".to_string(),
            hooks: vec![OverlayHookPoint::ToolBeforeExecute],
            priority: 30,
            failure_policy: FailurePolicy::FailClosed,
            func: move |_: &OverlayContext| {
                p30_ran_flag.store(true, Ordering::SeqCst);
                Ok(OverlayVerdict::Continue)
            },
        }));
        short_stop_pipeline.register_handler(Arc::new(FnHandler {
            id: "p20-deny".to_string(),
            hooks: vec![OverlayHookPoint::ToolBeforeExecute],
            priority: 20,
            failure_policy: FailurePolicy::FailClosed,
            func: |ctx: &OverlayContext| {
                assert_eq!(ctx.payload["sanitized"], serde_json::json!(true));
                Ok(OverlayVerdict::Deny {
                    reason: "blocked after modify".to_string(),
                })
            },
        }));
        short_stop_pipeline.register_handler(Arc::new(FnHandler {
            id: "p10-modify".to_string(),
            hooks: vec![OverlayHookPoint::ToolBeforeExecute],
            priority: 10,
            failure_policy: FailurePolicy::FailClosed,
            func: |ctx: &OverlayContext| {
                let mut next = ctx.payload.clone();
                next["sanitized"] = serde_json::json!(true);
                Ok(OverlayVerdict::Modify { payload: next })
            },
        }));

        let deny_outcome = short_stop_pipeline
            .execute(test_ctx(
                OverlayHookPoint::ToolBeforeExecute,
                serde_json::json!({"tool": "rm"}),
            ))
            .await;

        assert_eq!(
            deny_outcome.verdict,
            OverlayVerdict::Deny {
                reason: "blocked after modify".to_string()
            }
        );
        assert_eq!(
            deny_outcome.executed_plugins,
            vec!["p10-modify", "p20-deny"]
        );
        assert_eq!(
            deny_outcome.effective_payload["sanitized"],
            serde_json::json!(true)
        );
        assert!(!p30_ran.load(Ordering::SeqCst));

        // Verify ShortCircuit, AskUser, ForceContinue, and handler FailOpen vs FailClosed.
        let mut sc_pipeline = OverlayPipeline::new();
        sc_pipeline.register_handler(Arc::new(FnHandler {
            id: "fail-open-err".to_string(),
            hooks: vec![OverlayHookPoint::ModelBeforeRoute],
            priority: 5,
            failure_policy: FailurePolicy::FailOpen,
            func: |_: &OverlayContext| anyhow::bail!("transient handler bug"),
        }));
        sc_pipeline.register_handler(Arc::new(FnHandler {
            id: "short-circuit".to_string(),
            hooks: vec![OverlayHookPoint::ModelBeforeRoute],
            priority: 10,
            failure_policy: FailurePolicy::FailClosed,
            func: |_: &OverlayContext| {
                Ok(OverlayVerdict::ShortCircuit {
                    result: serde_json::json!({"model": "cached"}),
                })
            },
        }));
        let sc_outcome = sc_pipeline
            .execute(test_ctx(
                OverlayHookPoint::ModelBeforeRoute,
                serde_json::json!({}),
            ))
            .await;
        assert_eq!(
            sc_outcome.verdict,
            OverlayVerdict::ShortCircuit {
                result: serde_json::json!({"model": "cached"})
            }
        );
        assert_eq!(
            sc_outcome.executed_plugins,
            vec!["fail-open-err", "short-circuit"]
        );
    }

    #[tokio::test]
    async fn command_overlay_parses_native_antigravity_and_enforces_failure_policies() {
        let dir = TempDir::new().unwrap();
        let ctx = test_ctx(
            OverlayHookPoint::ToolBeforeExecute,
            serde_json::json!({"tool": "bash", "cmd": "ls"}),
        );

        // Native xQcode verdict reading stdin context.
        let native_cmd = r#"python3 -c 'import json,sys; d=json.load(sys.stdin); print(json.dumps({"verdict":"modify","payload":{"hook":d["hook_point"],"tool":d["payload"]["tool"]}}))'"#;
        let native_res =
            run_command_overlay(native_cmd, dir.path(), &ctx, 5, FailurePolicy::FailClosed)
                .await
                .unwrap();
        assert_eq!(
            native_res,
            OverlayVerdict::Modify {
                payload: serde_json::json!({"hook": "tool_before_execute", "tool": "bash"})
            }
        );

        // Antigravity protojson translations.
        let ag_allow = r#"python3 -c 'print("{\"decision\":\"allow\"}")'"#;
        assert_eq!(
            run_command_overlay(ag_allow, dir.path(), &ctx, 5, FailurePolicy::FailClosed)
                .await
                .unwrap(),
            OverlayVerdict::Continue
        );

        let ag_overwrite =
            r#"python3 -c 'print("{\"decision\":\"allow\",\"overwrite\":{\"cmd\":\"pwd\"}}")'"#;
        assert_eq!(
            run_command_overlay(ag_overwrite, dir.path(), &ctx, 5, FailurePolicy::FailClosed)
                .await
                .unwrap(),
            OverlayVerdict::Modify {
                payload: serde_json::json!({"cmd": "pwd"})
            }
        );

        let ag_deny = r#"python3 -c 'print("{\"decision\":\"deny\",\"reason\":\"verboten\"}")'"#;
        assert_eq!(
            run_command_overlay(ag_deny, dir.path(), &ctx, 5, FailurePolicy::FailOpen)
                .await
                .unwrap(),
            OverlayVerdict::Deny {
                reason: "verboten".to_string()
            }
        );

        let ag_ask = r#"python3 -c 'print("{\"decision\":\"ask\",\"reason\":\"approve?\"}")'"#;
        assert_eq!(
            run_command_overlay(ag_ask, dir.path(), &ctx, 5, FailurePolicy::FailClosed)
                .await
                .unwrap(),
            OverlayVerdict::AskUser {
                prompt: "approve?".to_string()
            }
        );

        let ag_force_ask =
            r#"python3 -c 'print("{\"decision\":\"force_ask\",\"reason\":\"confirm\"}")'"#;
        assert_eq!(
            run_command_overlay(ag_force_ask, dir.path(), &ctx, 5, FailurePolicy::FailClosed)
                .await
                .unwrap(),
            OverlayVerdict::AskUser {
                prompt: "confirm".to_string()
            }
        );

        let ag_continue =
            r#"python3 -c 'print("{\"decision\":\"continue\",\"reason\":\"retry\"}")'"#;
        assert_eq!(
            run_command_overlay(ag_continue, dir.path(), &ctx, 5, FailurePolicy::FailClosed)
                .await
                .unwrap(),
            OverlayVerdict::ForceContinue {
                reason: "retry".to_string(),
                inject: None
            }
        );

        let ag_stop = r#"python3 -c 'print("{\"decision\":\"stop\"}")'"#;
        assert_eq!(
            run_command_overlay(ag_stop, dir.path(), &ctx, 5, FailurePolicy::FailClosed)
                .await
                .unwrap(),
            OverlayVerdict::Continue
        );

        // FailurePolicy: crash (exit 1)
        assert_eq!(
            run_command_overlay("exit 1", dir.path(), &ctx, 5, FailurePolicy::FailOpen)
                .await
                .unwrap(),
            OverlayVerdict::Continue
        );
        assert!(matches!(
            run_command_overlay("exit 1", dir.path(), &ctx, 5, FailurePolicy::FailClosed)
                .await
                .unwrap(),
            OverlayVerdict::Deny { .. }
        ));

        // FailurePolicy: invalid JSON
        let bad_json = r#"python3 -c 'print("not valid json")'"#;
        assert_eq!(
            run_command_overlay(bad_json, dir.path(), &ctx, 5, FailurePolicy::FailOpen)
                .await
                .unwrap(),
            OverlayVerdict::Continue
        );
        assert!(matches!(
            run_command_overlay(bad_json, dir.path(), &ctx, 5, FailurePolicy::FailClosed)
                .await
                .unwrap(),
            OverlayVerdict::Deny { .. }
        ));

        // FailurePolicy: timeout
        let hang_cmd = r#"python3 -c 'import time; time.sleep(5)'"#;
        assert_eq!(
            run_command_overlay(hang_cmd, dir.path(), &ctx, 1, FailurePolicy::FailOpen)
                .await
                .unwrap(),
            OverlayVerdict::Continue
        );
        assert!(matches!(
            run_command_overlay(hang_cmd, dir.path(), &ctx, 1, FailurePolicy::FailClosed)
                .await
                .unwrap(),
            OverlayVerdict::Deny { .. }
        ));
    }

    #[tokio::test]
    async fn real_repo_quota_retry_hook_runs_in_overlay_pipeline() {
        let agents_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.agents");
        let hooks = discover_antigravity_hooks(&agents_dir).unwrap();

        let mut pipeline = OverlayPipeline::new().with_command_timeout_secs(15);
        pipeline.register_plugins(hooks);

        let state_dir = TempDir::new().unwrap();

        // 1. Clean turn completion (NO_TOOL_CALL) returns {"decision": "stop"} -> Continue.
        let clean_ctx = test_ctx(
            OverlayHookPoint::SessionBeforeStop,
            serde_json::json!({
                "terminationReason": "NO_TOOL_CALL",
                "error": "",
                "artifactDirectoryPath": state_dir.path().to_string_lossy(),
            }),
        );
        let clean_outcome = pipeline.execute(clean_ctx).await;
        assert_eq!(clean_outcome.verdict, OverlayVerdict::Continue);
        assert_eq!(clean_outcome.executed_plugins, vec!["quota-auto-retry"]);

        // 2. Permanent 401 auth error must NOT retry -> Continue (allow stop).
        let auth_ctx = test_ctx(
            OverlayHookPoint::SessionBeforeStop,
            serde_json::json!({
                "terminationReason": "ERROR",
                "error": "401 Unauthorized: invalid API key",
                "artifactDirectoryPath": state_dir.path().to_string_lossy(),
            }),
        );
        let auth_outcome = pipeline.execute(auth_ctx).await;
        assert_eq!(auth_outcome.verdict, OverlayVerdict::Continue);

        // 3. Transient 429 with short retry-after triggers real retry -> ForceContinue.
        let quota_ctx = test_ctx(
            OverlayHookPoint::SessionBeforeStop,
            serde_json::json!({
                "terminationReason": "ERROR",
                "error": "HTTP 429 Too Many Requests: retry-after: 1ms",
                "artifactDirectoryPath": state_dir.path().to_string_lossy(),
            }),
        );
        let quota_outcome = pipeline.execute(quota_ctx).await;
        assert_eq!(quota_outcome.executed_plugins, vec!["quota-auto-retry"]);
        match quota_outcome.verdict {
            OverlayVerdict::ForceContinue { reason, .. } => {
                assert!(
                    reason.contains("auto-retried"),
                    "unexpected retry reason: {reason}"
                );
            }
            other => panic!("expected ForceContinue from quota_retry.py, got {other:?}"),
        }
    }

    #[cfg(feature = "wasm")]
    #[tokio::test]
    async fn wasmtime_overlay_json_abi_fast_path_and_fuel_metering() {
        let rt = WasmOverlayRuntime::new().unwrap();

        // 1. Linear-memory JSON ABI plugin scanning input bytes for "DENY".
        let deny_json = r#"{"verdict":"deny","reason":"wasm"}"#;
        let deny_wat_escaped = deny_json.replace('"', r#"\""#);
        let deny_len = deny_json.len();
        let json_abi_wat = format!(
            r#"(module
  (memory (export "memory") 2)
  (global $bump (mut i32) (i32.const 256))
  (data (i32.const 16) "{deny_wat_escaped}")

  (func (export "alloc") (param $len i32) (result i32)
    (local $ptr i32)
    (local.set $ptr (global.get $bump))
    (global.set $bump (i32.add (global.get $bump) (local.get $len)))
    (local.get $ptr)
  )

  (func (export "on_overlay") (param $ptr i32) (param $len i32) (result i64)
    (local $i i32)
    (local $limit i32)
    (if (i32.lt_s (local.get $len) (i32.const 4))
      (then (return (i64.const 0)))
    )
    (local.set $limit (i32.sub (local.get $len) (i32.const 4)))
    (local.set $i (i32.const 0))
    (block $done
      (loop $scan
        (br_if $done (i32.gt_s (local.get $i) (local.get $limit)))
        (if
          (i32.and
            (i32.and
              (i32.eq (i32.load8_u (i32.add (local.get $ptr) (local.get $i))) (i32.const 68))
              (i32.eq (i32.load8_u (i32.add (local.get $ptr) (i32.add (local.get $i) (i32.const 1)))) (i32.const 69))
            )
            (i32.and
              (i32.eq (i32.load8_u (i32.add (local.get $ptr) (i32.add (local.get $i) (i32.const 2)))) (i32.const 78))
              (i32.eq (i32.load8_u (i32.add (local.get $ptr) (i32.add (local.get $i) (i32.const 3)))) (i32.const 89))
            )
          )
          (then
            (return (i64.or (i64.shl (i64.const 16) (i64.const 32)) (i64.const {deny_len})))
          )
        )
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $scan)
      )
    )
    (i64.const 0)
  )
)"#
        );

        let ok_ctx = test_ctx(
            OverlayHookPoint::PromptBeforeDispatch,
            serde_json::json!({"text": "hello world"}),
        );
        assert_eq!(
            rt.execute_bytes_raw(json_abi_wat.as_bytes(), &ok_ctx, None)
                .unwrap(),
            OverlayVerdict::Continue
        );

        let bad_ctx = test_ctx(
            OverlayHookPoint::PromptBeforeDispatch,
            serde_json::json!({"text": "please DENY this request"}),
        );
        assert_eq!(
            rt.execute_bytes_raw(json_abi_wat.as_bytes(), &bad_ctx, None)
                .unwrap(),
            OverlayVerdict::Deny {
                reason: "wasm".to_string()
            }
        );

        // 2. Linear-memory JSON ABI returning Modify verdict.
        let modify_json = r#"{"verdict":"modify","payload":{"wasm":true}}"#;
        let modify_wat_escaped = modify_json.replace('"', r#"\""#);
        let modify_len = modify_json.len();
        let modify_wat = format!(
            r#"(module
  (memory (export "memory") 1)
  (data (i32.const 16) "{modify_wat_escaped}")
  (func (export "alloc") (param i32) (result i32)
    (i32.const 256)
  )
  (func (export "on_overlay") (param i32 i32) (result i64)
    (i64.or (i64.shl (i64.const 16) (i64.const 32)) (i64.const {modify_len}))
  )
)"#
        );
        assert_eq!(
            rt.execute_bytes_raw(modify_wat.as_bytes(), &ok_ctx, None)
                .unwrap(),
            OverlayVerdict::Modify {
                payload: serde_json::json!({"wasm": true})
            }
        );

        // 3. Fast-path check_overlay(code: i32) -> i32.
        let fast_wat = r#"(module
  (func (export "check_overlay") (param $code i32) (result i32)
    (if (i32.eq (local.get $code) (i32.const 4))
      (then (return (i32.const 1)))
    )
    (if (i32.eq (local.get $code) (i32.const 3))
      (then (return (i32.const 2)))
    )
    (i32.const 0)
  )
)"#;
        assert_eq!(
            rt.execute_bytes_raw(
                fast_wat.as_bytes(),
                &test_ctx(
                    OverlayHookPoint::PromptBeforeDispatch,
                    serde_json::json!({})
                ),
                None,
            )
            .unwrap(),
            OverlayVerdict::Continue
        );
        assert_eq!(
            rt.execute_bytes_raw(
                fast_wat.as_bytes(),
                &test_ctx(OverlayHookPoint::ToolBeforeExecute, serde_json::json!({})),
                None,
            )
            .unwrap(),
            OverlayVerdict::Deny {
                reason: "denied by wasm check_overlay".to_string()
            }
        );
        assert_eq!(
            rt.execute_bytes_raw(
                fast_wat.as_bytes(),
                &test_ctx(OverlayHookPoint::ModelBeforeRoute, serde_json::json!({})),
                None,
            )
            .unwrap(),
            OverlayVerdict::ShortCircuit {
                result: serde_json::Value::Null
            }
        );

        // 4. Fuel metering prevents infinite loops.
        let inf_wat = r#"(module
  (func (export "check_overlay") (param i32) (result i32)
    (local $x i32)
    (loop $inf
      (local.set $x (i32.add (local.get $x) (i32.const 1)))
      (br $inf)
    )
    (local.get $x)
  )
)"#;
        let err = rt
            .execute_bytes_raw(inf_wat.as_bytes(), &ok_ctx, Some(10_000))
            .unwrap_err();
        assert!(
            err.to_string().contains("fuel"),
            "expected fuel exhaustion error, got: {err}"
        );
        assert_eq!(
            rt.execute_bytes(
                inf_wat.as_bytes(),
                &ok_ctx,
                Some(10_000),
                FailurePolicy::FailOpen,
            )
            .unwrap(),
            OverlayVerdict::Continue
        );
        match rt
            .execute_bytes(
                inf_wat.as_bytes(),
                &ok_ctx,
                Some(10_000),
                FailurePolicy::FailClosed,
            )
            .unwrap()
        {
            OverlayVerdict::Deny { reason } => assert!(reason.contains("fuel")),
            other => panic!("expected FailClosed Deny on fuel exhaustion, got {other:?}"),
        }

        // 5. Full end-to-end discovery + OverlayPipeline execution of .wat plugin on disk.
        let plugins_dir = TempDir::new().unwrap();
        let wasm_plugin_dir = plugins_dir.path().join("wasm-guard");
        std::fs::create_dir_all(&wasm_plugin_dir).unwrap();
        std::fs::write(wasm_plugin_dir.join("guard.wat"), json_abi_wat.as_bytes()).unwrap();
        let manifest = PluginManifest {
            id: "wasm-guard".to_string(),
            name: "Wasm Guard".to_string(),
            version: "0.1.0".to_string(),
            description: "Blocks payloads containing DENY".to_string(),
            runtime: PluginRuntimeKind::Wasm,
            entrypoint: "guard.wat".to_string(),
            hooks: vec![OverlayHookPoint::PromptBeforeDispatch],
            priority: 50,
            failure_policy: FailurePolicy::FailClosed,
            ui_contributions: vec![],
            enabled: true,
        };
        std::fs::write(
            wasm_plugin_dir.join("xqcode-plugin.json"),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let discovered = discover_plugins(plugins_dir.path()).unwrap();
        let mut pipeline = OverlayPipeline::new();
        pipeline.register_plugins(discovered);

        let allowed = pipeline.execute(ok_ctx).await;
        assert_eq!(allowed.verdict, OverlayVerdict::Continue);
        assert_eq!(allowed.executed_plugins, vec!["wasm-guard"]);

        let blocked = pipeline.execute(bad_ctx).await;
        assert_eq!(
            blocked.verdict,
            OverlayVerdict::Deny {
                reason: "wasm".to_string()
            }
        );
        assert_eq!(blocked.executed_plugins, vec!["wasm-guard"]);
    }
}
