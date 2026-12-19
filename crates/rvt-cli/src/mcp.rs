use anyhow::Result;
use rvt_broker::config::BrokerConfig;
use rvt_broker::make_caller_context;
use rvt_broker::pipe::send_broker_request;
use rvt_cfb::inspect_rvt_file;
use rvt_protocol::{BrokerCommand, BrokerRequest, LeaseMode};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use uuid::Uuid;

pub async fn run_mcp_stdio(cfg: &BrokerConfig) -> Result<()> {
    let stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let mut reader = BufReader::new(stdin);
    let mut line = String::new();

    while reader.read_line(&mut line).await? > 0 {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            line.clear();
            continue;
        }

        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let err = json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32700, "message": format!("Parse error: {e}") }
                });
                write_json_line(&mut stdout, &err).await?;
                line.clear();
                continue;
            }
        };

        let id = req.get("id").cloned();
        let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");
        let params = req.get("params").cloned().unwrap_or(json!({}));

        if id.is_none() {
            line.clear();
            continue;
        }
        let id = id.unwrap();

        let response = match method {
            "initialize" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "rvt-harness", "version": env!("CARGO_PKG_VERSION") }
                }
            }),
            "tools/list" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "tools": mcp_tool_definitions() }
            }),
            "tools/call" => {
                let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or(json!({}));
                let call_result = dispatch_mcp_tool(cfg, name, &args).await;
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "content": [{ "type": "text", "text": serde_json::to_string_pretty(&call_result)? }],
                        "isError": !call_result.get("ok").and_then(|b| b.as_bool()).unwrap_or(false)
                    }
                })
            }
            _ => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": format!("Method not found: {method}") }
            }),
        };

        write_json_line(&mut stdout, &response).await?;
        line.clear();
    }

    Ok(())
}

async fn write_json_line(stdout: &mut tokio::io::Stdout, val: &Value) -> Result<()> {
    let mut s = serde_json::to_string(val)?;
    s.push('\n');
    stdout.write_all(s.as_bytes()).await?;
    stdout.flush().await?;
    Ok(())
}

fn mcp_tool_definitions() -> Value {
    json!([
        {
            "name": "rvt_status",
            "description": "Show machine memory pressure, active Revit instances, sessions, leases, and open dialogs.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "rvt_file_info",
            "description": "Read Revit model version, worksharing mode, and central path without launching Revit.",
            "inputSchema": {
                "type": "object",
                "properties": { "path": { "type": "string" } },
                "required": ["path"]
            }
        },
        {
            "name": "rvt_open",
            "description": "Open a Revit model (defaults to background document; routes if already open).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "model": { "type": "string" },
                    "ui": { "type": "boolean" },
                    "detach": { "type": "boolean" },
                    "readonly": { "type": "boolean" },
                    "allow_upgrade": { "type": "boolean" }
                },
                "required": ["model"]
            }
        },
        {
            "name": "rvt_exec",
            "description": "Compile and execute arbitrary C# code inside Revit with unloadable memory isolation and ledger provenance.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "doc": { "type": "string" },
                    "code": { "type": "string" },
                    "snippet_mode": { "type": "boolean" },
                    "title": { "type": "string" },
                    "dry_run": { "type": "boolean" },
                    "read_only": { "type": "boolean" },
                    "no_tx_group": { "type": "boolean", "description": "Skip wrapping in an outer TransactionGroup (required for Save/SaveAs/Close/EditFamily/LoadFamily)" }
                },
                "required": ["doc", "code"]
            }
        },
        {
            "name": "rvt_query",
            "description": "Query Revit elements by category and parameter names.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "doc": { "type": "string" },
                    "category": { "type": "string" },
                    "params": { "type": "array", "items": { "type": "string" } },
                    "limit": { "type": "integer" }
                },
                "required": ["doc", "category"]
            }
        },
        {
            "name": "rvt_screenshot",
            "description": "Export a PNG screenshot of a specific Revit view (supports optional temporary element isolation and 3D section box without modifying the model).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "doc": { "type": "string" },
                    "view": { "type": "string", "description": "View name, ElementId, or UniqueId (optional)" },
                    "out_path": { "type": "string", "description": "Output PNG file path (optional)" },
                    "width": { "type": "integer", "description": "Pixel width/size (default 1600)" },
                    "isolate_ids": { "type": "array", "items": { "type": "string" } },
                    "section_box": { "type": "boolean" }
                },
                "required": ["doc"]
            }
        },
        {
            "name": "rvt_save",
            "description": "Save a Revit document (optionally setting SaveOptions.PreviewViewId for .rfa/.rvt thumbnails).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "doc": { "type": "string" },
                    "preview_view": { "type": "string", "description": "Optional view name, ElementId, or UniqueId for SaveOptions.PreviewViewId" }
                },
                "required": ["doc"]
            }
        },
        {
            "name": "rvt_sync",
            "description": "Synchronize a workshared Revit document with central and report attributed runs/human edits.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "doc": { "type": "string" },
                    "comment": { "type": "string" },
                    "compact": { "type": "boolean" }
                },
                "required": ["doc"]
            }
        },
        {
            "name": "rvt_lease_acquire",
            "description": "Acquire an explicit read or write lease on a Revit document.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "doc": { "type": "string" },
                    "mode": { "type": "string", "enum": ["read", "write"] },
                    "wait_secs": { "type": "integer" },
                    "ttl_secs": { "type": "integer" }
                },
                "required": ["doc", "mode"]
            }
        },
        {
            "name": "rvt_lease_release",
            "description": "Release an explicit lease.",
            "inputSchema": {
                "type": "object",
                "properties": { "lease_id": { "type": "string" } },
                "required": ["lease_id"]
            }
        },
        {
            "name": "rvt_blame",
            "description": "List every agent run and human transaction that modified an element (by UniqueId or ElementId).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "element": { "type": "string" },
                    "doc": { "type": "string" }
                },
                "required": ["element"]
            }
        },
        {
            "name": "rvt_ledger_verify",
            "description": "Verify the cryptographic SHA-256 hash chain of the provenance ledger.",
            "inputSchema": { "type": "object", "properties": {} }
        }
    ])
}

async fn dispatch_mcp_tool(cfg: &BrokerConfig, name: &str, args: &Value) -> Value {
    if name == "rvt_file_info" {
        let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
        return match inspect_rvt_file(path) {
            Ok(info) => json!({ "ok": true, "result": info }),
            Err(e) => json!({ "ok": false, "error": e.to_string() }),
        };
    }

    let cmd = match name {
        "rvt_status" => BrokerCommand::Status,
        "rvt_open" => BrokerCommand::Open {
            model_path: args.get("model").and_then(|v| v.as_str()).unwrap_or("").into(),
            ui: args.get("ui").and_then(|v| v.as_bool()).unwrap_or(false),
            detach: args.get("detach").and_then(|v| v.as_bool()).unwrap_or(false),
            readonly: args.get("readonly").and_then(|v| v.as_bool()).unwrap_or(false),
            allow_upgrade: args.get("allow_upgrade").and_then(|v| v.as_bool()).unwrap_or(false),
            year: None,
            wait_secs: 120,
        },
        "rvt_exec" => BrokerCommand::Run {
            doc: args.get("doc").and_then(|v| v.as_str()).unwrap_or("").into(),
            source: args.get("code").and_then(|v| v.as_str()).unwrap_or("").into(),
            snippet_mode: args.get("snippet_mode").and_then(|v| v.as_bool()).unwrap_or(true),
            title: args.get("title").and_then(|v| v.as_str()).map(String::from),
            args: None,
            timeout_secs: 120,
            dry_run: args.get("dry_run").and_then(|v| v.as_bool()).unwrap_or(false),
            read_only: args.get("read_only").and_then(|v| v.as_bool()).unwrap_or(false),
            no_tx_group: args.get("no_tx_group").and_then(|v| v.as_bool()).unwrap_or(false),
            wait_secs: 120,
        },
        "rvt_query" => BrokerCommand::Query {
            doc: args.get("doc").and_then(|v| v.as_str()).unwrap_or("").into(),
            category: args.get("category").and_then(|v| v.as_str()).unwrap_or("").into(),
            params: args
                .get("params")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                .unwrap_or_default(),
            limit: args.get("limit").and_then(|v| v.as_u64()).map(|n| n as usize),
            wait_secs: 60,
        },
        "rvt_screenshot" => BrokerCommand::Screenshot {
            doc: args.get("doc").and_then(|v| v.as_str()).unwrap_or("").into(),
            view: args.get("view").and_then(|v| v.as_str()).map(String::from),
            out_path: args.get("out_path").and_then(|v| v.as_str()).map(String::from),
            width: args.get("width").and_then(|v| v.as_u64()).unwrap_or(1600) as u32,
            isolate_ids: args
                .get("isolate_ids")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                .unwrap_or_default(),
            section_box: args.get("section_box").and_then(|v| v.as_bool()).unwrap_or(false),
            wait_secs: 60,
        },
        "rvt_save" => BrokerCommand::Save {
            doc: args.get("doc").and_then(|v| v.as_str()).unwrap_or("").into(),
            preview_view: args.get("preview_view").and_then(|v| v.as_str()).map(String::from),
            wait_secs: 120,
        },
        "rvt_sync" => BrokerCommand::Sync {
            doc: args.get("doc").and_then(|v| v.as_str()).unwrap_or("").into(),
            comment: args.get("comment").and_then(|v| v.as_str()).map(String::from),
            compact: args.get("compact").and_then(|v| v.as_bool()).unwrap_or(false),
            wait_secs: 180,
        },
        "rvt_lease_acquire" => BrokerCommand::LeaseAcquire {
            doc: args.get("doc").and_then(|v| v.as_str()).unwrap_or("").into(),
            mode: if args.get("mode").and_then(|v| v.as_str()) == Some("read") {
                LeaseMode::Read
            } else {
                LeaseMode::Write
            },
            wait_secs: args.get("wait_secs").and_then(|v| v.as_u64()).unwrap_or(120),
            ttl_secs: args.get("ttl_secs").and_then(|v| v.as_u64()).unwrap_or(900),
        },
        "rvt_lease_release" => BrokerCommand::LeaseRelease {
            lease_id: args.get("lease_id").and_then(|v| v.as_str()).unwrap_or("").into(),
        },
        "rvt_blame" => BrokerCommand::Blame {
            element_ref: args.get("element").and_then(|v| v.as_str()).unwrap_or("").into(),
            doc: args.get("doc").and_then(|v| v.as_str()).map(String::from),
        },
        "rvt_ledger_verify" => BrokerCommand::LedgerVerify,
        other => return json!({ "ok": false, "error": format!("Unknown tool: {other}") }),
    };

    let req = BrokerRequest {
        request_id: Uuid::new_v4().simple().to_string(),
        caller: make_caller_context(None, Some("mcp".into())),
        command: cmd,
    };

    match send_broker_request(&cfg.broker_pipe, &req, Duration::from_secs(180)).await {
        Ok(resp) => serde_json::to_value(resp).unwrap_or_else(|e| json!({ "ok": false, "error": e.to_string() })),
        Err(e) => json!({ "ok": false, "error": e.to_string() }),
    }
}
