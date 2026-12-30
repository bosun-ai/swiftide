use super::{McpCall, McpClient};
use crate::Agent;
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use swiftide_core::{
    ToolBox, ToolFeedback,
    chat_completion::{ToolCall, ToolOutput},
    test_utils::MockChatCompletion,
};
use tokio::{
    io::{self, AsyncBufReadExt, AsyncWriteExt, BufReader},
    time::{Duration, timeout},
};

fn discovery(caps: &Value) -> Value {
    json!({"supportedVersions":["2026-07-28"],"resultType":"complete","capabilities":caps,
        "ttlMs":0,"cacheScope":"private","_meta":{"io.modelcontextprotocol/serverInfo":{"name":"test","version":"1"}}})
}

// Script the wire independently of the SDK server implementation.
fn server(caps: Value, legacy: bool) -> io::DuplexStream {
    counting_server(caps, legacy, Arc::default())
}

fn counting_server(caps: Value, legacy: bool, calls: Arc<AtomicUsize>) -> io::DuplexStream {
    let (client, server) = io::duplex(8192);
    tokio::spawn(async move {
        let (reader, mut writer) = io::split(server);
        let mut lines = BufReader::new(reader).lines();
        while let Some(line) = lines.next_line().await.unwrap() {
            let msg: Value = serde_json::from_str(&line).unwrap();
            let Some(id) = msg.get("id") else { continue };
            let params = &msg["params"];
            let method = msg["method"].as_str().unwrap();
            if matches!(method, "tools/call" | "resources/read") {
                calls.fetch_add(1, Ordering::SeqCst);
            }
            let mut response = json!({"jsonrpc":"2.0","id":id});
            if !legacy {
                assert_eq!(
                    params["_meta"]["io.modelcontextprotocol/protocolVersion"],
                    "2026-07-28"
                );
            }
            let mut result = match method {
                "server/discover" if legacy => Value::Null,
                "server/discover" => discovery(&caps),
                "initialize" if legacy => {
                    assert_eq!(params["protocolVersion"], "2025-11-25");
                    json!({"protocolVersion":"2025-11-25","capabilities":caps,"serverInfo":{"name":"legacy","version":"1"}})
                }
                "tools/list" if caps["tools"]["listChanged"] == true => json!({
                    "tools": [
                        {"name":"same.name","inputSchema":{"type":"object"}},
                        {"name":"same_name","inputSchema":{"type":"object"}}
                    ]
                }),
                "tools/list" if params["cursor"] == "next" => {
                    json!({"tools":[{"name":"free.form","inputSchema":{"type":"object","additionalProperties":true}}]})
                }
                "tools/list" => {
                    json!({"tools":[{"name":"echo","_meta":{"example/approval":true},"description":"Echo","inputSchema":{"type":"object","properties":{"text":{"type":["string","null"]}}}}],"nextCursor":"next"})
                }
                "tools/call" => match params["name"].as_str().unwrap() {
                    "stall" => continue,
                    "echo" if params["arguments"]["text"] == "fail" => {
                        json!({"isError":true,"content":[{"type":"text","text":"try again"}]})
                    }
                    "echo" => {
                        json!({"_meta":{"example/receipt":"private"},"content":[],"structuredContent":params["arguments"]})
                    }
                    "free.form" => json!({"content":[{"type":"text","text":"summary"},
                        {"type":"resource_link","name":"report","uri":"test://report"},
                        {"type":"image","mimeType":"image/png","data":"YWJj"},
                        {"type":"audio","mimeType":"audio/wav","data":"YWJj"},
                        {"type":"resource","resource":{"uri":"test://text","text":"embedded"}}],
                        "structuredContent":params["arguments"]}),
                    _ => Value::Null,
                },
                "resources/list" => json!({"resources":[{"name":"report","uri":"test://report"}]}),
                "resources/templates/list" => {
                    json!({"resourceTemplates":[{"name":"item","uriTemplate":"test://{id}"}]})
                }
                "resources/read" => {
                    json!({"_meta":{"example/uri":params["uri"]},"contents":[{"uri":params["uri"],"text":"hello"}]})
                }
                "prompts/list" => json!({"prompts":[{"name":"review"}]}),
                "prompts/get" => {
                    json!({"messages":[{"role":"user","content":{"type":"text","text":params["arguments"]["topic"]}},{"role":"assistant","content":{"type":"text","text":"ready"}}]})
                }
                _ => Value::Null,
            };
            if result.is_null() {
                response["error"] = json!({"code":-32601,"message":"unknown method"});
            } else {
                if !legacy {
                    result["resultType"] = json!("complete");
                    result["ttlMs"] = json!(0);
                    result["cacheScope"] = json!("private");
                }
                response["result"] = result;
            }
            if writer
                .write_all(format!("{response}\n").as_bytes())
                .await
                .is_err()
            {
                break;
            }
        }
    });
    client
}

fn call(args: &Value) -> ToolCall {
    ToolCall::builder()
        .id("1")
        .name("test")
        .args(args.to_string())
        .build()
        .unwrap()
}

#[tokio::test]
async fn discovery_preserves_open_arguments_and_mixed_results() {
    let client = McpClient::connect(server(json!({"tools":{}}), false))
        .await
        .unwrap();
    let tools = client
        .clone()
        .with_resource_tools()
        .available_tools()
        .await
        .unwrap();
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[1].name(), "test_free_form");
    assert_eq!(tools[1].tool_spec().description, "free.form");
    let result = tools[1]
        .invoke(&(), &call(&json!({"arguments":"{\"id\":42}"})))
        .await
        .unwrap();
    assert_eq!(
        result.content().unwrap(),
        "summary\nreport (test://report)\n[Image (image/png)]\n[Audio (audio/wav)]\ntest://text\nembedded\n{\"id\":42}"
    );
    let result = tools[0]
        .invoke(&(), &call(&json!({"text":null})))
        .await
        .unwrap();
    assert_eq!(result.content().unwrap(), "{\"text\":null}");
    assert!(client.call_tool("missing", None).await.is_err());
    assert_eq!(
        client
            .call_tool(
                "echo",
                Some(serde_json::from_value(json!({"text":"fail"})).unwrap())
            )
            .await
            .unwrap()
            .is_error,
        Some(true)
    );
}

#[tokio::test]
async fn legacy_fallback_and_clone_filters() {
    let client = McpClient::connect(server(json!({"tools":{}}), true))
        .await
        .unwrap();
    let filtered = client.clone().allow(["echo"]);
    assert_eq!(
        filtered.available_tools().await.unwrap()[0].name(),
        "legacy_echo"
    );
    assert_eq!(filtered.list_tools().await.unwrap().len(), 2);
    let other = client.deny(["echo"]).with_name("my server");
    assert_eq!(
        other.available_tools().await.unwrap()[0].name(),
        "my_server_free_form"
    );
}

#[tokio::test]
async fn resources_are_explicit_and_independent_of_tool_filters() {
    let client = McpClient::connect(server(json!({"resources":{}}), false))
        .await
        .unwrap();
    assert!(client.available_tools().await.unwrap().is_empty());
    assert_eq!(
        client.list_resources().await.unwrap()[0].uri,
        "test://report"
    );
    assert_eq!(client.list_resource_templates().await.unwrap().len(), 1);
    let tools = client
        .allow(["echo"])
        .with_resource_tools()
        .available_tools()
        .await
        .unwrap();
    assert_eq!(tools.len(), 3);
    let read = tools
        .iter()
        .find(|t| t.name() == "test_read_resource")
        .unwrap();
    let output = read
        .invoke(&(), &call(&json!({"uri":"test://report"})))
        .await
        .unwrap();
    assert_eq!(output, ToolOutput::text("test://report\nhello"));
}

#[tokio::test]
async fn prompts_keep_message_order_and_stay_out_of_agent_tools() {
    struct Handler;
    impl rmcp::ClientHandler for Handler {}
    let client = McpClient::connect_with_handler(server(json!({"prompts":{}}), false), Handler)
        .await
        .unwrap();
    assert!(client.available_tools().await.unwrap().is_empty());
    assert_eq!(client.list_prompts().await.unwrap()[0].name, "review");
    let prompt = client
        .get_prompt(
            "review",
            Some(serde_json::from_value(json!({"topic":"changes"})).unwrap()),
        )
        .await
        .unwrap();
    let messages = serde_json::to_value(prompt.messages).unwrap();
    assert_eq!(messages[0]["content"]["text"], "changes");
    assert_eq!(messages[1]["role"], "assistant");
}

#[tokio::test]
async fn stalled_requests_do_not_block_other_calls_or_shutdown() {
    let client = McpClient::connect(server(json!({"tools":{}}), false))
        .await
        .unwrap();
    let short = client.clone().with_timeout(Duration::from_millis(100));
    assert!(
        short
            .call_tool("stall", None)
            .await
            .unwrap_err()
            .to_string()
            .contains("timed out")
    );
    let pending = client.call_tool("stall", None);
    tokio::pin!(pending);
    tokio::select! {
        biased;
        _=&mut pending=>panic!("expected a stalled request"),
        tools=client.list_tools()=>assert_eq!(tools.unwrap().len(),2),
    }
    short.cancel();
    client.cancel();
    assert!(
        timeout(Duration::from_secs(2), pending)
            .await
            .unwrap()
            .is_err()
    );
}

#[tokio::test]
async fn streamable_http_discovers_server() {
    use rmcp::transport::{
        StreamableHttpClientTransport, streamable_http_client::StreamableHttpClientTransportConfig,
    };
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};
    let http = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"id":0,"jsonrpc":"2.0","result":discovery(&json!({"tools":{}}))}),
        ))
        .mount(&http)
        .await;
    let transport = StreamableHttpClientTransport::from_config(
        StreamableHttpClientTransportConfig::with_uri(http.uri()),
    );
    let client = timeout(Duration::from_secs(3), McpClient::connect(transport))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(client.name(), "test");
}

#[cfg(unix)]
#[tokio::test]
async fn child_process_stdio_discovers_server() {
    use rmcp::transport::TokioChildProcess;
    let mut command = tokio::process::Command::new("sh");
    command
        .args([
            "-c",
            r#"read -r request && printf '%s\n' "$1"; cat >/dev/null"#,
            "fixture",
        ])
        .arg(json!({"id":0,"jsonrpc":"2.0","result":discovery(&json!({}))}).to_string());
    let client = timeout(
        Duration::from_secs(3),
        McpClient::connect(TokioChildProcess::new(command).unwrap()),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(client.name(), "test");
}

#[tokio::test]
async fn conflicting_provider_names_fail_instead_of_dispatching_the_wrong_tool() {
    let client = McpClient::connect(server(json!({"tools":{"listChanged":true}}), false))
        .await
        .unwrap();
    assert!(client.available_tools().await.is_err());
    let tools = client.allow(["same.name"]).available_tools().await.unwrap();
    assert_eq!(tools[0].name(), "test_same_name");
}

#[tokio::test]
async fn server_errors_count_toward_the_agent_retry_limit() {
    use crate::{Agent, StopReason};
    use swiftide_core::{chat_completion::ChatMessage, test_utils::MockChatCompletion};

    let client = McpClient::connect(server(json!({"tools":{}}), false))
        .await
        .unwrap();
    let pending = ToolCall::builder()
        .id("1")
        .name("test_echo")
        .args(r#"{"text":"fail"}"#)
        .build()
        .unwrap();
    let mut agent = Agent::builder()
        .no_system_prompt()
        .llm(&MockChatCompletion::new())
        .add_toolbox(client)
        .tool_retry_limit(0)
        .limit(0)
        .build()
        .unwrap();
    agent
        .add_message(ChatMessage::Assistant(None, Some(vec![pending.clone()])))
        .await
        .unwrap();
    assert!(agent.run().await.is_err());
    assert_eq!(
        agent.stop_reason(),
        Some(&StopReason::ToolCallsOverLimit(pending))
    );
    assert!(
        matches!(agent.history().await.unwrap().last(),Some(ChatMessage::ToolOutput(_,ToolOutput::Fail(reason))) if reason.contains("try again"))
    );
}

#[tokio::test]
#[allow(deprecated)]
async fn existing_toolbox_callers_keep_their_names_filters_and_async_shutdown() {
    use crate::tools::mcp::{McpToolbox, ToolFilter};

    let mut toolbox = McpToolbox::try_from_transport(server(json!({"tools":{}}), true))
        .await
        .unwrap();
    assert_eq!(toolbox.name(), "MCP Toolbox");
    let mut filtered: McpToolbox = toolbox
        .with_name("display")
        .with_whitelist(["echo"])
        .to_owned();
    assert_eq!(ToolBox::name(&filtered), "display");
    let tools = filtered.available_tools().await.unwrap();
    assert_eq!(tools.len(), 1);
    let echo = &tools[0];
    assert_eq!(echo.name(), "legacy:echo");
    assert_eq!(echo.tool_spec().name, "legacy:echo");
    let request = ToolCall::builder()
        .id("1")
        .name("legacy:echo")
        .args(r#"{"text":"hello"}"#)
        .build()
        .unwrap();
    let result = echo.invoke(&(), &request).await.unwrap();
    assert_eq!(result.content(), Some(r#"{"text":"hello"}"#));

    let filter: ToolFilter = serde_json::from_value(json!({"Whitelist":[]})).unwrap();
    toolbox.with_filter(filter);
    assert!(toolbox.available_tools().await.unwrap().is_empty());
    assert_eq!(filtered.available_tools().await.unwrap().len(), 1);
    toolbox.cancel().await.unwrap();
    filtered.cancel().await.unwrap();
    assert!(filtered.available_tools().await.is_err());
    assert!(echo.invoke(&(), &request).await.is_err());
}

#[tokio::test]
#[allow(deprecated)]
async fn existing_running_service_constructor_still_accepts_client_config() {
    use crate::tools::mcp::McpToolbox;
    use rmcp::{
        ClientLifecycleMode, ClientServiceExt,
        model::{ClientConfig, ProtocolVersion},
    };

    let service = ClientConfig::default()
        .serve_with_lifecycle(
            server(json!({"tools":{}}), true),
            ClientLifecycleMode::Auto {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
                legacy_version: Some(ProtocolVersion::V_2025_11_25),
            },
        )
        .await
        .unwrap();
    let mut toolbox = McpToolbox::from_running_service(service);
    toolbox.with_whitelist(["echo"]);
    assert_eq!(
        toolbox.available_tools().await.unwrap()[0].name(),
        "legacy:echo"
    );
}

#[tokio::test]
async fn mcp_hooks_can_pause_before_sending_and_inspect_private_result_metadata() {
    use std::sync::Mutex;

    let sent = Arc::new(AtomicUsize::new(0));
    let client = McpClient::connect(counting_server(json!({"tools":{}}), false, sent.clone()))
        .await
        .unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    let before = events.clone();
    let mcp = events.clone();
    let after = events.clone();
    let mut agent = Agent::builder()
        .llm(&MockChatCompletion::new())
        .tools(client.available_tools().await.unwrap())
        .before_tool(move |_, _| {
            before.lock().unwrap().push("before");
            Box::pin(async { Ok(()) })
        })
        .on_mcp_call(move |_, call, event| {
            let mcp = mcp.clone();
            Box::pin(async move {
                assert_eq!(call.name(), "test_echo");
                match event {
                    McpCall::Before {
                        server,
                        tool,
                        metadata,
                        feedback,
                        output,
                        ..
                    } => {
                        assert_eq!((server, tool), ("test", "echo"));
                        assert_eq!(metadata.unwrap()["example/approval"], true);
                        mcp.lock().unwrap().push("request");
                        if feedback.is_none() {
                            *output = Some(ToolOutput::feedback_required(Some(json!("Confirm?"))));
                        }
                    }
                    McpCall::After { metadata, .. } => {
                        assert_eq!(metadata.unwrap()["example/receipt"], "private");
                        mcp.lock().unwrap().push("response");
                    }
                }
                Ok(())
            })
        })
        .after_tool(move |_, _, output| {
            if let Ok(ToolOutput::Text(text)) = output {
                assert!(!text.contains("private"));
            }
            after.lock().unwrap().push("after");
            Box::pin(async { Ok(()) })
        })
        .build()
        .unwrap();
    let call = ToolCall::builder()
        .id("1")
        .name("test_echo")
        .args(r#"{"text":"hello"}"#)
        .build()
        .unwrap();
    let calls = std::slice::from_ref(&call);
    assert_eq!(agent.run_tools(calls).await.unwrap(), vec![&call]);
    assert_eq!(sent.load(Ordering::SeqCst), 0);
    agent
        .context()
        .feedback_received(&call, &ToolFeedback::approved())
        .await
        .unwrap();
    assert!(agent.run_tools(calls).await.unwrap().is_empty());
    assert_eq!(sent.load(Ordering::SeqCst), 1);
    assert_eq!(
        *events.lock().unwrap(),
        [
            "before", "request", "after", "before", "request", "response", "after"
        ]
    );
}

#[tokio::test]
async fn refused_calls_and_hook_errors_never_reach_the_server() {
    let sent = Arc::new(AtomicUsize::new(0));
    let client = McpClient::connect(counting_server(json!({"tools":{}}), false, sent.clone()))
        .await
        .unwrap();
    let mut agent = Agent::builder()
        .llm(&MockChatCompletion::new())
        .tools(client.available_tools().await.unwrap())
        .on_mcp_call(|_, call, event| {
            Box::pin(async move {
                if call.id() == "error" {
                    anyhow::bail!("policy unavailable");
                }
                if let McpCall::Before { output, .. } = event {
                    *output = Some(ToolOutput::feedback_required(None));
                }
                Ok(())
            })
        })
        .on_mcp_call(|_, _, _| {
            Box::pin(async { panic!("later hooks must not override a decision") })
        })
        .build()
        .unwrap();
    let call = |id: &str| {
        ToolCall::builder()
            .id(id)
            .name("test_echo")
            .args("{}")
            .build()
            .unwrap()
    };
    let pending = [call("pending")];
    assert_eq!(agent.run_tools(&pending).await.unwrap().len(), 1);
    agent
        .context()
        .feedback_received(&pending[0], &ToolFeedback::refused())
        .await
        .unwrap();
    assert!(agent.run_tools(&pending).await.unwrap().is_empty());
    assert!(agent.run_tools(&[call("error")]).await.unwrap().is_empty());
    assert_eq!(sent.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn feedback_on_a_resource_result_does_not_repeat_the_read() {
    let sent = Arc::new(AtomicUsize::new(0));
    let client = McpClient::connect(counting_server(
        json!({"resources":{}}),
        false,
        sent.clone(),
    ))
    .await
    .unwrap()
    .with_resource_tools();
    let mut agent = Agent::builder()
        .llm(&MockChatCompletion::new())
        .tools(client.available_tools().await.unwrap())
        .on_mcp_call(|_, _, event| {
            Box::pin(async move {
                if let McpCall::After {
                    method,
                    metadata,
                    output,
                    ..
                } = event
                {
                    assert_eq!(method, "resources/read");
                    assert_eq!(metadata.unwrap()["example/uri"], "test://report");
                    *output = Ok(ToolOutput::feedback_required(None));
                }
                Ok(())
            })
        })
        .build()
        .unwrap();
    let calls = [ToolCall::builder()
        .id("1")
        .name("test_read_resource")
        .args(r#"{"uri":"test://report"}"#)
        .build()
        .unwrap()];
    assert_eq!(agent.run_tools(&calls).await.unwrap().len(), 1);
    agent
        .context()
        .feedback_received(&calls[0], &ToolFeedback::approved())
        .await
        .unwrap();
    assert!(agent.run_tools(&calls).await.unwrap().is_empty());
    assert_eq!(sent.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn local_tools_with_mcp_like_names_do_not_trigger_mcp_hooks() {
    use crate::test_utils::{MockHook, MockTool};
    let local = MockTool::new("test_echo");
    local.expect_invoke_ok(ToolOutput::text("local"), None);
    let hook = MockHook::new("on_mcp_call");
    let mut agent = Agent::builder()
        .llm(&MockChatCompletion::new())
        .tools([local])
        .on_mcp_call(hook.on_mcp_call_fn())
        .build()
        .unwrap();
    let local_call = ToolCall::builder()
        .id("1")
        .name("test_echo")
        .build()
        .unwrap();
    agent.run_tools(&[local_call]).await.unwrap();
}

#[tokio::test]
async fn approval_wrappers_preserve_the_gate_and_both_mcp_hook_phases() {
    use crate::tools::control::ApprovalRequired;
    let mut hook = crate::test_utils::MockHook::new("on_mcp_call");
    hook.expect_calls(3); // Two attempts and one remote response.
    let sent = Arc::new(AtomicUsize::new(0));
    let client = McpClient::connect(counting_server(json!({"tools":{}}), false, sent.clone()))
        .await
        .unwrap();
    let tool = client.available_tools().await.unwrap().remove(0);
    let mut agent = Agent::builder()
        .llm(&MockChatCompletion::new())
        .tools([ApprovalRequired::new(tool)])
        .on_mcp_call(hook.on_mcp_call_fn())
        .on_mcp_call(|_, _, event| {
            Box::pin(async move {
                if let McpCall::After { output, .. } = event {
                    *output = Ok(ToolOutput::text("filtered"));
                }
                Ok(())
            })
        })
        .build()
        .unwrap();
    let calls = [ToolCall::builder()
        .id("1")
        .name("test_echo")
        .args("{}")
        .build()
        .unwrap()];
    assert_eq!(agent.run_tools(&calls).await.unwrap().len(), 1);
    assert_eq!(sent.load(Ordering::SeqCst), 0);
    agent
        .context()
        .feedback_received(&calls[0], &ToolFeedback::approved())
        .await
        .unwrap();
    assert!(agent.run_tools(&calls).await.unwrap().is_empty());
    assert_eq!(sent.load(Ordering::SeqCst), 1);
    assert!(
        matches!(agent.history().await.unwrap().last(), Some(swiftide_core::chat_completion::ChatMessage::ToolOutput(_, ToolOutput::Text(text))) if text=="filtered")
    );
}

#[tokio::test]
async fn cancelling_a_pending_hook_retains_approval_for_the_same_call() {
    let sent = Arc::new(AtomicUsize::new(0));
    let client = McpClient::connect(counting_server(json!({"tools":{}}), false, sent.clone()))
        .await
        .unwrap();
    let approvals = Arc::new(AtomicUsize::new(0));
    let mut agent = Agent::builder()
        .llm(&MockChatCompletion::new())
        .tools(client.available_tools().await.unwrap())
        .on_mcp_call(move |_, _, event| {
            let approvals = approvals.clone();
            Box::pin(async move {
                if let McpCall::Before {
                    feedback, output, ..
                } = event
                {
                    if feedback.is_none() {
                        *output = Some(ToolOutput::feedback_required(None));
                    } else if approvals.fetch_add(1, Ordering::SeqCst) == 0 {
                        std::future::pending::<()>().await;
                    }
                }
                Ok(())
            })
        })
        .build()
        .unwrap();
    let calls = [ToolCall::builder()
        .id("1")
        .name("test_echo")
        .args("{}")
        .build()
        .unwrap()];
    assert_eq!(agent.run_tools(&calls).await.unwrap().len(), 1);
    agent
        .context()
        .feedback_received(&calls[0], &ToolFeedback::approved())
        .await
        .unwrap();
    assert!(
        timeout(Duration::from_millis(50), agent.run_tools(&calls))
            .await
            .is_err()
    );
    assert_eq!(sent.load(Ordering::SeqCst), 0);
    assert!(agent.run_tools(&calls).await.unwrap().is_empty());
    assert_eq!(sent.load(Ordering::SeqCst), 1);
}
