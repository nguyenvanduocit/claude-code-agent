//! The method to response-type table, which the schema does not carry: it is read
//! from the request macros of Codex's `common.rs`.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use crate::schema::{Definitions, methods};

const ALIASES: [(&str, &str); 3] = [
    ("ThreadTurnsListPage", "ThreadTurnsListResponse"),
    ("ThreadItemsListPage", "ThreadItemsListResponse"),
    ("DynamicToolCallResult", "DynamicToolCallResponse"),
];

pub fn build(common: &str, schema: &Value) -> Result<Value, String> {
    let definitions = Definitions::new(schema)?;
    let mut out = Map::new();
    for (side, mac, union) in [
        ("client", "client_request_definitions! {", "ClientRequest"),
        ("server", "server_request_definitions! {", "ServerRequest"),
    ] {
        let source = entries(common, mac)?;
        let mut table = BTreeMap::new();
        for method in methods(definitions.get(union)?)? {
            let name = source.get(&method.name).ok_or_else(|| format!("{}: no response in common.rs", method.name))?;
            let name = ALIASES.iter().find(|(from, _)| from == name).map_or(name.as_str(), |(_, to)| to);
            definitions.get(name)?;
            table.insert(method.name, json!(name));
        }
        out.insert(side.into(), json!(table));
    }
    Ok(Value::Object(out))
}

/// method → last path segment of its response type, for every entry of one macro call.
fn entries(common: &str, mac: &str) -> Result<BTreeMap<String, String>, String> {
    let body = common
        .split_once(&format!("\n{mac}"))
        .and_then(|(_, rest)| rest.split_once("\n}"))
        .ok_or_else(|| format!("common.rs has no `{mac}` block"))?
        .0;
    let mut out = BTreeMap::new();
    let mut method: Option<String> = None;
    for line in body.lines() {
        let line = line.trim();
        if line.starts_with("//") || line.starts_with('#') {
            continue;
        }
        // An entry starts on a line of four spaces: `Name {` or `Name => "method" {`.
        if let Some(head) = line.strip_suffix('{').map(str::trim) {
            let (name, literal) = head.split_once("=>").map_or((head, None), |(n, l)| (n.trim(), Some(l.trim())));
            if name.starts_with(|c: char| c.is_ascii_uppercase()) && name.chars().all(|c| c.is_ascii_alphanumeric()) {
                method = Some(literal.map_or_else(|| lower_first(name), |l| l.trim_matches('"').to_owned()));
            }
        } else if let Some(ty) = line.strip_prefix("response:")
            && let Some(method) = method.take()
        {
            let ty = ty.trim().trim_end_matches(',');
            let ty = ty.split(['<', ' ']).next().unwrap_or(ty);
            out.insert(method, ty.rsplit("::").next().unwrap_or(ty).to_owned());
        }
    }
    Ok(out)
}

fn lower_first(name: &str) -> String {
    let mut chars = name.chars();
    chars.next().map(|c| c.to_ascii_lowercase().to_string() + chars.as_str()).unwrap_or_default()
}
