use serde_json::{Value, json};
use swiftide_core::chat_completion::ToolCall;
use tokio::io::{self, AsyncBufReadExt, AsyncWriteExt, BufReader};

pub(super) fn discovery(caps: &Value) -> Value {
    json!({"supportedVersions":["2026-07-28"],"resultType":"complete","capabilities":caps,
        "ttlMs":0,"cacheScope":"private","_meta":{"io.modelcontextprotocol/serverInfo":{"name":"test","version":"1"}}})
}

// Script the wire independently of the SDK server implementation.
pub(super) fn server(caps: Value, legacy: bool) -> io::DuplexStream {
    let (client, server) = io::duplex(8192);
    tokio::spawn(async move {
        let (reader, mut writer) = io::split(server);
        let mut lines = BufReader::new(reader).lines();
        while let Some(line) = lines.next_line().await.unwrap() {
            let msg: Value = serde_json::from_str(&line).unwrap();
            let Some(id) = msg.get("id") else { continue };
            let params = &msg["params"];
            let method = msg["method"].as_str().unwrap();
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
                    json!({"tools":[{"name":"echo","description":"Echo","inputSchema":{"type":"object","properties":{"text":{"type":["string","null"]}}}}],"nextCursor":"next"})
                }
                "tools/call" => match params["name"].as_str().unwrap() {
                    "stall" => continue,
                    "echo" if params["arguments"]["text"] == "fail" => {
                        json!({"isError":true,"content":[{"type":"text","text":"try again"}]})
                    }
                    "echo" => json!({"content":[],"structuredContent":params["arguments"]}),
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
                "resources/read" => json!({"contents":[{"uri":params["uri"],"text":"hello"}]}),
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

pub(super) fn call(args: &Value) -> ToolCall {
    ToolCall::builder()
        .id("1")
        .name("test")
        .args(args.to_string())
        .build()
        .unwrap()
}
