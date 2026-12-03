//! Prepare a targeted edit in memory. The settings window checks for conflicts
//! and commits the file only after the user has selected the destination.
use jsonc_parser::cst::{CstInputValue, CstRootNode};
use serde_json::{Value, json};
use std::str::FromStr;
use toml_edit::{Array, DocumentMut, Item, Table, value};
use yaml_edit::{Document, Mapping, Sequence};

#[derive(uniffi::Enum, Clone, Copy)]
pub enum AgentFormat {
    McpServers,
    VsCode,
    OpenCode,
    Codex,
    Hermes,
    DeepSeek,
}

#[derive(uniffi::Record, Debug)]
pub struct AgentEdit {
    pub contents: String,
    pub previous_command: Option<String>,
    pub already_imported: bool,
}

#[derive(uniffi::Error, thiserror::Error, Debug)]
pub enum AgentConfigError {
    #[error("{detail}")]
    Invalid { detail: String },
}

type Result<T> = std::result::Result<T, AgentConfigError>;

fn invalid(message: impl ToString) -> AgentConfigError {
    AgentConfigError::Invalid {
        detail: message.to_string(),
    }
}

#[uniffi::export]
pub fn prepare_agent_edit(
    format: AgentFormat,
    source: String,
    helper: String,
) -> Result<AgentEdit> {
    match format {
        AgentFormat::Codex => codex(&source, &helper),
        AgentFormat::Hermes | AgentFormat::DeepSeek => yaml(format, &source, &helper),
        _ => json_config(format, &source, &helper),
    }
}

fn json_config(format: AgentFormat, source: &str, helper: &str) -> Result<AgentEdit> {
    let options = jsonc_parser::ParseOptions {
        allow_missing_commas: false,
        allow_loose_object_property_names: false,
        allow_single_quoted_strings: false,
        allow_hexadecimal_numbers: false,
        allow_unary_plus_numbers: false,
        allow_bare_decimal_point_numbers: false,
        allow_non_finite_numbers: false,
        allow_extended_string_escapes: false,
        ..Default::default()
    };
    let root = CstRootNode::parse(source, &options).map_err(invalid)?;
    let object = root
        .object_value_or_create()
        .ok_or_else(|| invalid("Expected a JSON object"))?;
    let key = match format {
        AgentFormat::VsCode => "servers",
        AgentFormat::OpenCode => "mcp",
        _ => "mcpServers",
    };
    let mut servers = object
        .object_value_or_create(key)
        .ok_or_else(|| invalid(format!("Expected an object at {key}")))?;
    let open_code = matches!(format, AgentFormat::OpenCode);
    if open_code && servers.get("servers").is_some() {
        servers = servers
            .object_value("servers")
            .ok_or_else(|| invalid("Expected an object at mcp.servers"))?;
    }
    let prop = servers.get("bunode");
    let existing: Option<Value> = prop
        .as_ref()
        .map(|p| {
            jsonc_parser::parse_to_serde_value(
                &p.value()
                    .ok_or_else(|| invalid("Missing server definition"))?
                    .to_string(),
                &Default::default(),
            )
            .map_err(invalid)
        })
        .transpose()?;
    let previous_command = existing.as_ref().map(|v| {
        v["command"]
            .as_str()
            .or_else(|| v["command"][0].as_str())
            .or_else(|| v["url"].as_str())
            .or_else(|| v["serverUrl"].as_str())
            .unwrap_or("bunode")
            .to_string()
    });
    let already_imported = existing.as_ref().is_some_and(|v| {
        if open_code {
            v["type"] == "local" && v["command"] == json!([helper, "mcp"])
        } else {
            v["command"] == helper && v["args"] == json!(["mcp"])
        }
    });
    let fields = if open_code {
        vec![
            ("type".into(), "local".into()),
            ("command".into(), vec![helper, "mcp"].into()),
        ]
    } else {
        let mut fields = vec![
            ("command".into(), helper.into()),
            ("args".into(), vec!["mcp"].into()),
        ];
        if matches!(format, AgentFormat::VsCode) {
            fields.push(("type".into(), "stdio".into()));
        }
        fields
    };
    let entry = CstInputValue::Object(fields);
    if let Some(prop) = prop {
        prop.set_value(entry);
    } else {
        servers.append("bunode", entry);
    }
    Ok(AgentEdit {
        contents: root.to_string(),
        previous_command,
        already_imported,
    })
}

fn codex(source: &str, helper: &str) -> Result<AgentEdit> {
    let mut doc = source.parse::<DocumentMut>().map_err(invalid)?;
    let servers = doc
        .entry("mcp_servers")
        .or_insert_with(|| Item::Table(Table::new()))
        .as_table_like_mut()
        .ok_or_else(|| invalid("Expected a table at mcp_servers"))?;
    let old = servers.get("bunode");
    let previous_command = old.map(|v| {
        v.get("command")
            .or_else(|| v.get("url"))
            .and_then(Item::as_str)
            .unwrap_or("bunode")
            .to_owned()
    });
    let already_imported = previous_command.as_deref() == Some(helper)
        && old
            .and_then(|v| v.get("args"))
            .and_then(Item::as_array)
            .is_some_and(|a| a.len() == 1 && a.get(0).and_then(|v| v.as_str()) == Some("mcp"));
    let mut entry = Table::new();
    entry.insert("command", value(helper));
    entry.insert("args", value(Array::from_iter(["mcp"])));
    servers.insert("bunode", Item::Table(entry));
    Ok(AgentEdit {
        contents: doc.to_string(),
        previous_command,
        already_imported,
    })
}

fn scalar(map: &Mapping, key: &str) -> Option<String> {
    map.get(key)?.as_scalar().map(|v| v.as_string())
}

fn yaml(format: AgentFormat, source: &str, helper: &str) -> Result<AgentEdit> {
    let deepseek = matches!(format, AgentFormat::DeepSeek);
    let empty = if deepseek { "[]" } else { "{}" };
    let doc = Document::from_str(if source.trim().is_empty() {
        empty
    } else {
        source
    })
    .map_err(invalid)?;
    let args = Sequence::new();
    args.push("mcp");
    let server = Mapping::new();
    server.set("command", helper);
    server.set("args", args);
    let previous = if deepseek {
        server.set("serverName", "bunode");
        server.set("transport", "stdio");
        let patches = doc
            .as_sequence()
            .ok_or_else(|| invalid("Expected a Cordis patch list"))?;
        deepseek_server(&patches, server)?
    } else {
        let root = doc
            .as_mapping()
            .ok_or_else(|| invalid("Expected a YAML mapping"))?;
        if root.get("mcp_servers").is_none() {
            root.set("mcp_servers", Mapping::new());
        }
        let servers = root
            .get_mapping("mcp_servers")
            .ok_or_else(|| invalid("Expected a mapping at mcp_servers"))?;
        let old = servers.get("bunode");
        servers.set("bunode", server);
        old
    };
    let old = previous.as_ref().and_then(|v| v.as_mapping());
    let previous_command = previous.as_ref().map(|_| {
        old.and_then(|m| scalar(m, "command").or_else(|| scalar(m, "url")))
            .unwrap_or_else(|| "bunode".into())
    });
    let already_imported = previous_command.as_deref() == Some(helper)
        && old.and_then(|m| m.get_sequence("args")).is_some_and(|a| {
            a.len() == 1
                && a.get(0)
                    .and_then(|v| v.as_scalar().map(|s| s.as_string()))
                    .as_deref()
                    == Some("mcp")
        });
    Ok(AgentEdit {
        contents: doc.to_string(),
        previous_command,
        already_imported,
    })
}

fn deepseek_server(patches: &Sequence, server: Mapping) -> Result<Option<yaml_edit::YamlNode>> {
    let entries = patches.values().flat_map(|patch| {
        let nested = patch
            .as_mapping()
            .and_then(|m| m.get_sequence("insert"))
            .map(|insert| insert.values().collect::<Vec<_>>())
            .unwrap_or_default();
        std::iter::once(patch).chain(nested)
    });
    for node in entries {
        let Some(entry) = node.as_mapping() else {
            continue;
        };
        let id = scalar(entry, "id");
        let plugin = scalar(entry, "name");
        let config = entry.get_mapping("config");
        let manager = matches!(id.as_deref(), Some("mcp" | "mcp-manager"))
            || plugin.as_deref() == Some("@deepseek-ai/dsh-mcp-manager");
        if manager
            && let Some(servers) = config.as_ref().and_then(|m| m.get_mapping("servers"))
            && let Some(old) = servers.get("bunode")
        {
            // The manager uses the dictionary key as the server name.
            server.remove("serverName");
            servers.set("bunode", server);
            return Ok(Some(old));
        }
        if matches!(
            plugin.as_deref(),
            Some("@deepseek-ai/dsh-mcp-client" | "@deepseek-ai/dsh-mcp-manager/server")
        ) && config
            .as_ref()
            .and_then(|m| scalar(m, "serverName"))
            .as_deref()
            == Some("bunode")
        {
            let old = entry.get("config");
            entry.set("config", server);
            return Ok(old);
        }
        if id.as_deref() == Some("bunode-mcp") && plugin.is_some() {
            return Err(invalid(
                "The Cordis id bunode-mcp belongs to another plugin.",
            ));
        }
    }
    let entry = Mapping::new();
    entry.set("id", "bunode-mcp");
    entry.set("name", "@deepseek-ai/dsh-mcp-client");
    entry.set("config", server);
    let entries = Sequence::new();
    entries.push(entry);
    let patch = Mapping::new();
    patch.set("insert", entries);
    patches.push(patch);
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_neighbors_and_recognizes_the_written_entry() {
        for (format, source) in [
            (
                AgentFormat::Codex,
                "# keep\n[mcp_servers.other]\ncommand='other'\n",
            ),
            (AgentFormat::McpServers, "{\"mcpServers\":{\"other\":{}}}"),
            (
                AgentFormat::VsCode,
                "{// keep\n\"servers\":{\"other\":{},},}",
            ),
            (
                AgentFormat::OpenCode,
                "{\"mcp\":{\"servers\":{\"other\":{}}}}",
            ),
            (
                AgentFormat::Hermes,
                "# keep\nmcp_servers:\n  other:\n    command: example\n",
            ),
            (AgentFormat::DeepSeek, "- id: other\n  disabled: true\n"),
        ] {
            for initial in ["", source] {
                let helper = "/Applications/Dev [Apps], 测试/Bunode.app/Contents/Helpers/bunode";
                let edit = prepare_agent_edit(format, initial.into(), helper.into()).unwrap();
                assert!(edit.previous_command.is_none());
                if !initial.is_empty() {
                    assert!(edit.contents.contains("other"));
                }
                let again =
                    prepare_agent_edit(format, edit.contents.clone(), helper.into()).unwrap();
                assert!(again.already_imported, "{}", edit.contents);
                let moved = prepare_agent_edit(format, edit.contents, "/new".into()).unwrap();
                assert_eq!(moved.previous_command.as_deref(), Some(helper));
                assert!(!moved.already_imported);
                assert!(
                    prepare_agent_edit(format, moved.contents, "/new".into())
                        .unwrap()
                        .already_imported
                );
            }
        }
    }
}
