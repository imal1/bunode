//! MCP 2025-11-25, newline-delimited JSON-RPC over stdio.
use bunode_control::{Action, Request};
use clap::{Command, Subcommand};
use serde_json::{Value, json};
use std::io::{self, BufRead, Write};

const VERSION: &str = "2025-11-25";

/// Derive tool names, arguments and descriptions from the CLI so the two
/// entry points expose the same operations. MCP never inherits a project.
fn tools() -> Vec<Value> {
    let root = Action::augment_subcommands(Command::new("bunode"));
    root.get_subcommands().map(|cmd| {
        let mut properties = json!({});
        let mut required = Vec::new();
        for arg in cmd.get_arguments() {
            let key = arg.get_id().as_str();
            properties[key] = match key {
                "lines" => json!({"type":"integer","minimum":0,"default":50,"description":"Number of recent lines to return."}),
                "project" => json!({"type":"string","description":"Registered project name or absolute directory from projects."}),
                _ => json!({"type":"string","description":arg.get_help().map(ToString::to_string)}),
            };
            if arg.is_required_set() || key == "project" { required.push(key); }
        }
        json!({"name":cmd.get_name(),"description":cmd.get_about().map(ToString::to_string),
            "inputSchema":{"type":"object","properties":properties,"required":required,"additionalProperties":false}})
    }).collect()
}

fn error(code: i32, message: impl ToString) -> Value {
    json!({"code":code,"message":message.to_string()})
}

fn tool_call(params: &Value, tools: &[Value]) -> Result<Value, Value> {
    let name = &params["name"];
    let tool = tools
        .iter()
        .find(|t| t["name"] == *name)
        .ok_or_else(|| error(-32602, "Unknown tool"))?;
    let schema = &tool["inputSchema"];
    let mut args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let object = args
        .as_object_mut()
        .ok_or_else(|| error(-32602, "Expected an arguments object"))?;
    if object.keys().any(|k| schema["properties"].get(k).is_none())
        || schema["required"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .any(|k| !object.get(k).is_some_and(Value::is_string))
    {
        return Err(error(-32602, "Arguments do not match the tool schema"));
    }
    object.insert("action".into(), name.clone());
    let action = serde_json::from_value(args).map_err(|e| error(-32602, e))?;
    let result = super::call(Request { action, cwd: None });
    Ok(
        json!({"isError":result.get("error").is_some(),"content":[{"type":"text","text":result.to_string()}],
        "structuredContent":result}),
    )
}

pub(super) fn serve() -> io::Result<()> {
    let stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();
    let tools = tools();
    let mut initialized = false;
    for line in stdin.lines() {
        let message: Result<Value, _> = serde_json::from_str(&line?);
        let (id, reply) = match message {
            Err(e) => (Value::Null, Err(error(-32700, e))),
            Ok(msg) if msg["jsonrpc"] != "2.0" || !msg["method"].is_string() => {
                (Value::Null, Err(error(-32600, "Invalid JSON-RPC request")))
            }
            Ok(msg) => {
                let Some(id) = msg.get("id") else { continue };
                if !id.is_string() && !id.is_i64() && !id.is_u64() {
                    writeln!(
                        stdout,
                        "{}",
                        json!({"jsonrpc":"2.0","id":null,"error":error(-32600,"Invalid request id")})
                    )?;
                    stdout.flush()?;
                    continue;
                }
                let params = &msg["params"];
                let reply = match msg["method"].as_str() {
                    Some("initialize") if params["protocolVersion"].is_string() => {
                        initialized = true;
                        let version = match params["protocolVersion"].as_str() {
                            Some(v @ ("2025-06-18" | "2025-03-26" | "2024-11-05")) => v,
                            _ => VERSION,
                        };
                        Ok(
                            json!({"protocolVersion":version,"capabilities":{"tools":{}},
                            "serverInfo":{"name":"bunode","version":env!("CARGO_PKG_VERSION")}}),
                        )
                    }
                    Some("initialize") => Err(error(-32602, "Missing protocolVersion")),
                    Some("ping") => Ok(json!({})),
                    Some("tools/list" | "tools/call") if !initialized => {
                        Err(error(-32600, "Initialize first"))
                    }
                    Some("tools/list") => Ok(json!({"tools":tools})),
                    Some("tools/call") => tool_call(params, &tools),
                    _ => Err(error(-32601, "Method not found")),
                };
                (id.clone(), reply)
            }
        };
        let mut frame = json!({"jsonrpc":"2.0","id":id});
        match reply {
            Ok(v) => frame["result"] = v,
            Err(e) => frame["error"] = e,
        }
        writeln!(stdout, "{frame}")?;
        stdout.flush()?;
    }
    Ok(())
}
