//! The MCP endpoint (Streamable HTTP, JSON responses only): the same closed set
//! of operations as the WebSocket API, offered as tools. Every call goes
//! through the same dispatch and audit log; the caller's role filters both the
//! tool list and what a call may do.

use serde_json::{Value, json};

use crate::access::{Caller, allowed};

const PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26"];

struct Tool {
    name: &'static str,
    description: &'static str,
    schema: fn() -> Value,
    read_only: bool,
    destructive: bool,
    /// Reaches outside voiceapi (the phone network, another person).
    open_world: bool,
}

fn no_args() -> Value {
    json!({ "type": "object", "properties": {}, "additionalProperties": false })
}

fn index_arg() -> Value {
    json!({
        "type": "object",
        "properties": { "index": { "type": "integer", "minimum": 0, "description": "The message's storage slot, from list_sms" } },
        "required": ["index"],
        "additionalProperties": false
    })
}

const TOOLS: &[Tool] = &[
    Tool {
        name: "health",
        description: "Is the GSM modem ready? Returns modem and SIM state, start time and uptime.",
        schema: no_args,
        read_only: true,
        destructive: false,
        open_world: false,
    },
    Tool {
        name: "list_sms",
        description: "List the SMS messages stored on the SIM: index, status (read/unread), sender, timestamp and text. Multipart messages are joined. Listing does not mark messages read.",
        schema: no_args,
        read_only: true,
        destructive: false,
        open_world: false,
    },
    Tool {
        name: "read_sms",
        description: "Read one SMS by its index (from list_sms). Marks it read.",
        schema: index_arg,
        read_only: false,
        destructive: false,
        open_world: false,
    },
    Tool {
        name: "delete_sms",
        description: "Delete one SMS from the SIM by its index. The SIM holds few messages; delete handled ones so new messages are not refused.",
        schema: index_arg,
        read_only: false,
        destructive: true,
        open_world: false,
    },
    Tool {
        name: "list_errors",
        description: "Recent errors, newest first: modem bring-up failures and failed requests. Use when health reports the modem not ready.",
        schema: || json!({
            "type": "object",
            "properties": { "limit": { "type": "integer", "minimum": 1, "maximum": 200, "description": "How many (default 20)" } },
            "additionalProperties": false
        }),
        read_only: true,
        destructive: false,
        open_world: false,
    },
    Tool {
        name: "modem_log",
        description: "What went over the modem's serial line, oldest first, with millisecond times: each command sent, each chunk the modem answered, and answers that came too late (dropped). Message PDUs, numbers and the PIN are masked. Use it to see why an SMS failed: pass the req_rowid that list_errors gives.",
        schema: || json!({
            "type": "object",
            "properties": {
                "limit": { "type": "integer", "minimum": 1, "maximum": 500, "description": "How many of the newest rows (default 100)" },
                "req_rowid": { "type": "integer", "description": "Only the rows of this request" }
            },
            "additionalProperties": false
        }),
        read_only: true,
        destructive: false,
        open_world: false,
    },
    Tool {
        name: "get_config",
        description: "The modem configuration: AT port, and whether a SIM PIN is set (the PIN itself is never returned).",
        schema: no_args,
        read_only: true,
        destructive: false,
        open_world: false,
    },
    Tool {
        name: "set_config",
        description: "Change the modem's AT port and/or SIM PIN. Only the given fields change; an empty string clears one. Run reconnect afterwards.",
        schema: || json!({
            "type": "object",
            "properties": {
                "at_port": { "type": "string", "description": "Serial device, e.g. /dev/serial/by-id/..." },
                "pin": { "type": "string", "description": "SIM PIN" }
            },
            "additionalProperties": false
        }),
        read_only: false,
        destructive: false,
        open_world: false,
    },
    Tool {
        name: "reconnect",
        description: "Re-run modem bring-up in the background (can take ~50 s). Poll health for the outcome.",
        schema: no_args,
        read_only: false,
        destructive: false,
        open_world: false,
    },
    Tool {
        name: "check",
        description: "Send a plain AT to a serial port and report the reply, without changing the configuration. Finds which port answers.",
        schema: || json!({
            "type": "object",
            "properties": { "at_port": { "type": "string", "description": "Device to probe; default the configured one" } },
            "additionalProperties": false
        }),
        read_only: true,
        destructive: false,
        open_world: false,
    },
    Tool {
        name: "send_sms",
        description: "Send an SMS from the SIM to a phone number. It goes out in the SIM owner's name and costs money, and cannot be recalled: before calling, show the user the exact number and text and get their explicit yes. Number: + and country code, e.g. +37120000001. Long text is split into parts (each billed; at most 6); characters outside the GSM alphabet (e.g. emoji, ŗ) make it UCS2 with 70 characters per part.",
        schema: || json!({
            "type": "object",
            "properties": {
                "to": { "type": "string", "description": "Recipient, + and country code, e.g. +37120000001" },
                "text": { "type": "string", "minLength": 1, "description": "The message text" }
            },
            "required": ["to", "text"],
            "additionalProperties": false
        }),
        read_only: false,
        destructive: false,
        open_world: true,
    },
];

fn rpc_result(id: &Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn rpc_error(id: &Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// Handle one JSON-RPC message. `dispatch` runs a WebSocket-style request
/// (`{"op": ..., ...}`) and returns its response envelope. `None` means the
/// message was a notification and gets no answer.
pub fn handle(msg: &Value, caller: &Caller, dispatch: impl FnOnce(&str) -> Value) -> Option<Value> {
    let method = msg["method"].as_str().unwrap_or("");
    let Some(id) = msg.get("id").filter(|id| !id.is_null()) else {
        return None; // notifications, e.g. notifications/initialized
    };
    Some(match method {
        "initialize" => {
            let asked = msg["params"]["protocolVersion"].as_str().unwrap_or("");
            let version = if PROTOCOL_VERSIONS.contains(&asked) { asked } else { PROTOCOL_VERSIONS[0] };
            rpc_result(
                id,
                json!({
                    "protocolVersion": version,
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "voiceapi", "version": env!("CARGO_PKG_VERSION") },
                    "instructions": "SMS messages on the SIM of a GSM modem. Start with list_sms; if it fails, health and list_errors explain why. send_sms sends in the SIM owner's name: confirm number and text with the user first.",
                }),
            )
        }
        "ping" => rpc_result(id, json!({})),
        "tools/list" => {
            let tools: Vec<Value> = TOOLS
                .iter()
                .filter(|t| allowed(t.name, caller))
                .map(|t| {
                    json!({
                        "name": t.name,
                        "description": t.description,
                        "inputSchema": (t.schema)(),
                        "annotations": {
                            "readOnlyHint": t.read_only,
                            "destructiveHint": t.destructive,
                            "openWorldHint": t.open_world,
                        },
                    })
                })
                .collect();
            rpc_result(id, json!({ "tools": tools }))
        }
        "tools/call" => {
            let name = msg["params"]["name"].as_str().unwrap_or("");
            if !TOOLS.iter().any(|t| t.name == name) {
                return Some(rpc_error(id, -32602, &format!("unknown tool {name}")));
            }
            let mut req = match &msg["params"]["arguments"] {
                Value::Object(m) => m.clone(),
                Value::Null => serde_json::Map::new(),
                _ => return Some(rpc_error(id, -32602, "arguments must be an object")),
            };
            req.remove("id");
            req.insert("op".into(), name.into());
            let mut resp = dispatch(&Value::Object(req).to_string());
            let ok = resp["ok"] == true;
            let text = if ok {
                if let Some(m) = resp.as_object_mut() {
                    m.remove("id");
                    m.remove("ok");
                }
                resp.to_string()
            } else {
                let e = &resp["error"];
                format!(
                    "{}: {}",
                    e["code"].as_str().unwrap_or("error"),
                    e["message"].as_str().unwrap_or("")
                )
            };
            let mut result = json!({ "content": [{ "type": "text", "text": text }], "isError": !ok });
            if ok {
                result["structuredContent"] = resp;
            }
            rpc_result(id, result)
        }
        _ => rpc_error(id, -32601, &format!("method not found: {method}")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access::Role;

    fn reader() -> Caller {
        Caller::User { email: "r@example.com".into(), role: Role::Reader }
    }

    #[test]
    fn initialize_negotiates_the_version() {
        let r = handle(
            &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}),
            &reader(),
            |_| unreachable!(),
        )
        .unwrap();
        assert_eq!(r["result"]["protocolVersion"], "2025-06-18");
        let r = handle(
            &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"1999-01-01"}}),
            &reader(),
            |_| unreachable!(),
        )
        .unwrap();
        assert_eq!(r["result"]["protocolVersion"], PROTOCOL_VERSIONS[0]);
    }

    #[test]
    fn notifications_get_no_answer() {
        assert!(handle(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}), &reader(), |_| unreachable!()).is_none());
    }

    #[test]
    fn tool_list_follows_the_role() {
        let names = |c: &Caller| -> Vec<String> {
            let r = handle(&json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}), c, |_| unreachable!()).unwrap();
            r["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect()
        };
        assert_eq!(names(&reader()), ["health", "list_sms", "read_sms"]);
        let admin = Caller::User { email: "a@example.com".into(), role: Role::Admin };
        assert_eq!(names(&admin).len(), TOOLS.len());
        assert!(names(&admin).contains(&"send_sms".to_string()));
    }

    #[test]
    fn send_sms_is_marked_open_world() {
        let admin = Caller::User { email: "a@example.com".into(), role: Role::Admin };
        let r = handle(&json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}), &admin, |_| unreachable!()).unwrap();
        let tool = r["result"]["tools"].as_array().unwrap().iter().find(|t| t["name"] == "send_sms").unwrap().clone();
        assert_eq!(tool["annotations"]["openWorldHint"], true);
        assert_eq!(tool["inputSchema"]["required"], json!(["to", "text"]));
    }

    #[test]
    fn tool_calls_go_through_dispatch() {
        let r = handle(
            &json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"read_sms","arguments":{"index":4,"id":99}}}),
            &reader(),
            |req| {
                let v: Value = serde_json::from_str(req).unwrap();
                assert_eq!(v, json!({"op":"read_sms","index":4}));
                json!({"ok": true, "message": {"text": "hi"}})
            },
        )
        .unwrap();
        assert_eq!(r["result"]["isError"], false);
        assert_eq!(r["result"]["structuredContent"]["message"]["text"], "hi");

        let r = handle(
            &json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"list_sms"}}),
            &reader(),
            |_| json!({"ok": false, "error": {"code": "modem_not_ready", "message": "modem is not ready"}}),
        )
        .unwrap();
        assert_eq!(r["result"]["isError"], true);
        assert_eq!(r["result"]["content"][0]["text"], "modem_not_ready: modem is not ready");
    }
}
