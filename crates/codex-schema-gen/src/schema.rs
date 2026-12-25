//! JSON Schema → a small type model. A shape without a rule is an error.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

const TAGS: [&str; 5] = ["type", "mode", "kind", "role", "handlerType"];
const METHOD_UNIONS: [&str; 4] = ["ClientRequest", "ServerRequest", "ServerNotification", "ClientNotification"];
/// Hand-written in `wire.rs`.
const HANDWRITTEN: [&str; 2] = ["DynamicToolCallResponse", "RequestId"];

/// Both definition maps of the export: v1 at the top, v2 under `v2`.
pub struct Definitions(BTreeMap<String, Value>);

impl Definitions {
    pub fn new(schema: &Value) -> Result<Self, String> {
        let top = schema["definitions"].as_object().ok_or("schema has no definitions")?;
        let v2 = top.get("v2").and_then(Value::as_object).ok_or("schema has no definitions.v2")?;
        let mut all = BTreeMap::new();
        for (name, value) in top.iter().chain(v2).filter(|(name, _)| *name != "v2") {
            if let Some(old) = all.insert(name.clone(), value.clone())
                && !HANDWRITTEN.contains(&name.as_str())
                && without_schema_key(&old) != without_schema_key(value)
            {
                return Err(format!("{name}: defined twice, differently"));
            }
        }
        Ok(Self(all))
    }

    pub fn get(&self, name: &str) -> Result<&Value, String> {
        self.0.get(name).ok_or_else(|| format!("{name}: not in the schema"))
    }
}

fn without_schema_key(value: &Value) -> Value {
    let mut value = value.clone();
    if let Some(map) = value.as_object_mut() {
        map.remove("$schema");
    }
    value
}

pub struct Method {
    pub name: String,
    /// Absent, `null`, a reference, or a reference or `null`.
    pub params: Option<Value>,
}

pub fn methods(union: &Value) -> Result<Vec<Method>, String> {
    let alternatives = union["oneOf"].as_array().ok_or("a method union has no oneOf")?;
    alternatives
        .iter()
        .map(|a| {
            let name = a["properties"]["method"]["enum"][0].as_str().ok_or("a method without a name")?.to_owned();
            Ok(Method { name, params: a["properties"].get("params").cloned() })
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq)]
pub enum Ty {
    Value,
    Unit,
    Prim(&'static str),
    Named(String),
    Vec(Box<Ty>),
    Map(Box<Ty>),
    Option(Box<Ty>),
}

pub struct Field {
    pub wire: String,
    pub ident: String,
    pub ty: Ty,
    pub required: bool,
    pub nullable: bool,
    pub doc: Option<String>,
}

pub enum Kind {
    Struct {
        fields: Vec<Field>,
        extra: bool,
        /// The schema allows no other key.
        closed: bool,
        /// Alternatives merged into this struct: one of these sets of keys has to be there.
        any_of: Vec<Vec<String>>,
    },
    /// Strings and one-key objects: serde's externally tagged shape.
    External { units: Vec<(String, String)>, data: Vec<(String, String, Ty)> },
    /// Objects told apart by the value of `tag`: (value, variant, struct).
    Tagged { tag: String, variants: Vec<(String, String, String)> },
    /// Tried in order: (variant, type).
    Untagged { variants: Vec<(String, Ty)> },
    Alias(Ty),
}

pub struct Item {
    pub doc: Option<String>,
    pub kind: Kind,
}

pub struct Model {
    pub items: BTreeMap<String, Item>,
}

pub fn model(definitions: &Definitions) -> Result<Model, String> {
    let mut model = Model { items: BTreeMap::new() };
    for (name, schema) in &definitions.0 {
        let skipped = METHOD_UNIONS.contains(&name.as_str())
            || HANDWRITTEN.contains(&name.as_str())
            || name.starts_with("JSONRPC");
        if !skipped {
            model.define(name, schema)?;
        }
    }
    Ok(model)
}

fn doc(schema: &Value) -> Option<String> {
    schema["description"].as_str().map(str::to_owned)
}

fn type_of(schema: &Value) -> (Option<&str>, bool) {
    match &schema["type"] {
        Value::String(t) => (Some(t), false),
        Value::Array(types) => {
            let nullable = types.iter().any(|t| t == "null");
            let rest: Vec<_> = types.iter().filter_map(Value::as_str).filter(|t| *t != "null").collect();
            (rest.first().copied().filter(|_| rest.len() == 1), nullable)
        }
        _ => (None, false),
    }
}

fn is_string_enum(schema: &Value) -> bool {
    schema["type"] == "string" && schema["enum"].is_array()
}

fn is_one_key_object(schema: &Value) -> bool {
    schema["type"] == "object"
        && schema["properties"].as_object().is_some_and(|p| {
            p.len() == 1 && p.values().all(|v| v["enum"].is_null())
        })
}

fn tag_value<'a>(schema: &'a Value, tag: &str) -> Option<&'a str> {
    let values = schema["properties"][tag]["enum"].as_array()?;
    values.first().filter(|_| values.len() == 1)?.as_str()
}

fn reference(schema: &Value) -> Option<&str> {
    schema["$ref"].as_str().and_then(|r| r.rsplit('/').next())
}

pub fn pascal(text: &str) -> String {
    let mut out = String::new();
    for part in text.split(|c: char| !c.is_ascii_alphanumeric()) {
        let mut chars = part.chars();
        if let Some(first) = chars.next() {
            out.push(first.to_ascii_uppercase());
            out.push_str(chars.as_str());
        }
    }
    if out.starts_with(|c: char| c.is_ascii_digit()) {
        out.insert(0, 'V');
    }
    match out.as_str() {
        "Unknown" => "UnknownValue".into(),
        "Self" => "SelfValue".into(),
        _ => out,
    }
}

pub fn snake(wire: &str) -> String {
    let chars: Vec<char> = wire.chars().collect();
    let mut out = String::new();
    for (i, &c) in chars.iter().enumerate() {
        if !c.is_ascii_alphanumeric() {
            if !out.is_empty() && !out.ends_with('_') {
                out.push('_');
            }
            continue;
        }
        if c.is_ascii_uppercase() && !out.is_empty() && !out.ends_with('_') {
            let before = chars.get(i.wrapping_sub(1)).is_some_and(|p| p.is_ascii_lowercase() || p.is_ascii_digit());
            let after = chars.get(i + 1).is_some_and(char::is_ascii_lowercase);
            if before || after {
                out.push('_');
            }
        }
        out.push(c.to_ascii_lowercase());
    }
    match out.as_str() {
        "self" | "super" | "crate" => out + "_",
        "type" | "match" | "ref" | "move" | "loop" | "mod" | "use" | "where" | "in" | "as" | "async" | "final"
        | "override" | "static" | "const" | "enum" | "struct" | "trait" | "impl" | "gen" | "box" | "fn" => {
            format!("r#{out}")
        }
        _ => out,
    }
}

impl Model {
    fn add(&mut self, name: &str, doc: Option<String>, kind: Kind) -> Result<(), String> {
        match self.items.insert(name.to_owned(), Item { doc, kind }) {
            None => Ok(()),
            Some(_) => Err(format!("{name}: two types with this name")),
        }
    }

    fn define(&mut self, name: &str, schema: &Value) -> Result<(), String> {
        let described = doc(schema);
        if let Some(alternatives) = schema["oneOf"].as_array() {
            return self.one_of(name, schema, alternatives);
        }
        if let Some(alternatives) = schema["anyOf"].as_array() {
            return self.any_of(name, described, alternatives);
        }
        if is_string_enum(schema) {
            let units = units(std::slice::from_ref(schema))?;
            return self.add(name, described, Kind::External { units, data: Vec::new() });
        }
        let typed_map = !schema["properties"].is_object() && schema["additionalProperties"].is_object();
        if type_of(schema).0 == Some("object") && !typed_map {
            if schema["additionalProperties"] == Value::Bool(true) && !schema["properties"].is_object() {
                return self.add(name, described, Kind::Alias(Ty::Map(Box::new(Ty::Value))));
            }
            let kind = self.structure(name, schema)?;
            return self.add(name, described, kind);
        }
        let (ty, nullable) = self.ty(name, schema)?;
        let ty = if nullable { Ty::Option(Box::new(ty)) } else { ty };
        self.add(name, described, Kind::Alias(ty))
    }

    fn structure(&mut self, name: &str, schema: &Value) -> Result<Kind, String> {
        let empty = Map::new();
        let properties = schema["properties"].as_object().unwrap_or(&empty);
        let required: Vec<&str> = schema["required"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        let mut fields: Vec<Field> = Vec::new();
        for (wire, property) in properties {
            let ident = snake(wire);
            if fields.iter().any(|f| f.ident == ident) {
                return Err(format!("{name}: two fields named {ident}"));
            }
            let (ty, nullable) = self.ty(&format!("{name}{}", pascal(wire)), property)?;
            fields.push(Field {
                wire: wire.clone(),
                ident,
                ty,
                required: required.contains(&wire.as_str()),
                nullable,
                doc: doc(property),
            });
        }
        let extra = schema["additionalProperties"] == Value::Bool(true) && schema["properties"].is_object();
        let closed = schema["additionalProperties"] == Value::Bool(false);
        let any_of = serde_json::from_value(schema["anyOfRequired"].clone()).unwrap_or_default();
        Ok(Kind::Struct { fields, extra, closed, any_of })
    }

    /// The type of a value, and whether it may be `null`. `name` is what an inline
    /// type is called.
    fn ty(&mut self, name: &str, schema: &Value) -> Result<(Ty, bool), String> {
        if *schema == Value::Bool(true) {
            return Ok((Ty::Value, true));
        }
        let object = schema.as_object().ok_or_else(|| format!("{name}: a schema that is not an object"))?;
        if let Some(target) = reference(schema) {
            return Ok((Ty::Named(target.to_owned()), false));
        }
        if let Some(all) = schema["allOf"].as_array() {
            return match all.as_slice() {
                [one] => self.ty(name, one),
                _ => Err(format!("{name}: allOf with more than one schema")),
            };
        }
        if let Some(any) = schema["anyOf"].as_array() {
            let rest: Vec<Value> = any.iter().filter(|a| a["type"] != "null").cloned().collect();
            let nullable = rest.len() < any.len();
            if let [one] = rest.as_slice() {
                return self.ty(name, one).map(|(ty, inner)| (ty, nullable || inner));
            }
            self.any_of(name, None, &rest)?;
            return Ok((Ty::Named(name.to_owned()), nullable));
        }
        if let Some(one) = schema["oneOf"].as_array() {
            self.one_of(name, schema, one)?;
            return Ok((Ty::Named(name.to_owned()), false));
        }
        if object.get("const").is_some_and(Value::is_boolean) {
            return Ok((Ty::Prim("bool"), false));
        }
        let (kind, nullable) = type_of(schema);
        let ty = match kind {
            Some("string") if schema["enum"].is_array() => {
                self.define(name, schema)?;
                Ty::Named(name.to_owned())
            }
            Some("string") => Ty::Prim("String"),
            Some("boolean") => Ty::Prim("bool"),
            Some("number") => Ty::Prim("f64"),
            Some("integer") => Ty::Prim(match schema["format"].as_str() {
                Some("int32") => "i32",
                Some("uint8") => "u8",
                Some("uint16") => "u16",
                Some("uint32") => "u32",
                Some("uint") | Some("uint64") => "u64",
                Some("int64") | None => "i64",
                Some(other) => return Err(format!("{name}: integer format {other}")),
            }),
            Some("array") => {
                let item = match schema.get("items") {
                    Some(items @ Value::Object(_)) => {
                        let (ty, nullable) = self.ty(name, items)?;
                        if nullable { Ty::Option(Box::new(ty)) } else { ty }
                    }
                    _ => Ty::Value,
                };
                Ty::Vec(Box::new(item))
            }
            Some("object") if schema["properties"].is_object() => {
                self.define(name, schema)?;
                Ty::Named(name.to_owned())
            }
            Some("object") => match &schema["additionalProperties"] {
                values @ Value::Object(_) => {
                    let (ty, nullable) = self.ty(name, values)?;
                    let ty = if nullable && ty != Ty::Value { Ty::Option(Box::new(ty)) } else { ty };
                    Ty::Map(Box::new(ty))
                }
                _ => Ty::Map(Box::new(Ty::Value)),
            },
            // Nothing but annotations: any value.
            None if object.keys().all(|k| matches!(k.as_str(), "description" | "default" | "title")) => {
                return Ok((Ty::Value, true));
            }
            _ => return Err(format!("{name}: no rule for {schema}")),
        };
        Ok((ty, nullable))
    }

    fn one_of(&mut self, name: &str, schema: &Value, alternatives: &[Value]) -> Result<(), String> {
        if alternatives.iter().all(is_string_enum) {
            let units = units(alternatives)?;
            return self.add(name, doc(schema), Kind::External { units, data: Vec::new() });
        }
        if alternatives.iter().all(|a| is_string_enum(a) || is_one_key_object(a)) {
            return self.external(name, doc(schema), alternatives);
        }
        let tag = TAGS
            .into_iter()
            .find(|tag| alternatives.iter().all(|a| tag_value(a, tag).is_some()))
            .ok_or_else(|| format!("{name}: a oneOf with no common tag"))?;
        let mut variants: Vec<(String, String, String)> = Vec::new();
        for alternative in alternatives {
            let value = tag_value(alternative, tag).ok_or("untagged alternative")?.to_owned();
            // Two wire values can differ only in punctuation (`openai/form`, `openaiForm`).
            let mut variant = pascal(&value);
            if variants.iter().any(|(_, v, _)| *v == variant) {
                variant.push_str("Alt");
            }
            let inner = format!("{name}{variant}");
            let body = variant_body(&inner, schema, alternative, tag)?;
            let kind = self.structure(&inner, &body)?;
            self.add(&inner, doc(alternative), kind)?;
            variants.push((value, variant, inner));
        }
        self.add(name, doc(schema), Kind::Tagged { tag: tag.to_owned(), variants })
    }

    fn any_of(&mut self, name: &str, described: Option<String>, alternatives: &[Value]) -> Result<(), String> {
        // `["string", "object"]` is the catch-all of an open union: our `Unknown`.
        let known: Vec<Value> =
            alternatives.iter().filter(|a| a["type"] != serde_json::json!(["string", "object"])).cloned().collect();
        if known.iter().all(|a| is_string_enum(a) || is_one_key_object(a)) {
            return self.external(name, described, &known);
        }
        if let [one, null] = known.as_slice()
            && null["type"] == "null"
        {
            let (ty, _) = self.ty(name, one)?;
            return self.add(name, described, Kind::Alias(Ty::Option(Box::new(ty))));
        }
        let mut variants: Vec<(String, Ty)> = Vec::new();
        for (i, alternative) in known.iter().enumerate() {
            let inline = if i + 1 == known.len() { format!("{name}Other") } else { format!("{name}Other{i}") };
            let (ty, _) = self.ty(&inline, alternative)?;
            let variant = match &ty {
                Ty::Named(n) if *n == inline => inline[name.len()..].to_owned(),
                Ty::Named(n) => n.clone(),
                Ty::Prim(p) => pascal(p),
                _ => format!("Other{i}"),
            };
            if variants.iter().any(|(v, _)| *v == variant) {
                return Err(format!("{name}: two variants named {variant}"));
            }
            variants.push((variant, ty));
        }
        self.add(name, described, Kind::Untagged { variants })
    }

    fn external(&mut self, name: &str, described: Option<String>, alternatives: &[Value]) -> Result<(), String> {
        let strings: Vec<Value> = alternatives.iter().filter(|a| is_string_enum(a)).cloned().collect();
        let units = units(&strings)?;
        let mut data = Vec::new();
        for alternative in alternatives.iter().filter(|a| !is_string_enum(a)) {
            for (key, value) in alternative["properties"].as_object().into_iter().flatten() {
                let variant = pascal(key);
                let (ty, nullable) = self.ty(&format!("{name}{variant}"), value)?;
                let ty = if nullable { Ty::Option(Box::new(ty)) } else { ty };
                data.push((key.clone(), variant, ty));
            }
        }
        self.add(name, described, Kind::External { units, data })
    }
}

fn units(alternatives: &[Value]) -> Result<Vec<(String, String)>, String> {
    let mut units: Vec<(String, String)> = Vec::new();
    for value in alternatives.iter().flat_map(|a| a["enum"].as_array().into_iter().flatten()) {
        let value = value.as_str().ok_or("an enum of something else than strings")?;
        let variant = pascal(value);
        if units.iter().any(|(_, v)| *v == variant) {
            return Err(format!("two variants named {variant}"));
        }
        units.push((value.to_owned(), variant));
    }
    Ok(units)
}

/// One alternative of a tagged union as an object schema: without the tag, with the
/// properties beside the `oneOf`, and with the alternatives of an inner `anyOf`
/// merged in as optional.
fn variant_body(name: &str, union: &Value, alternative: &Value, tag: &str) -> Result<Value, String> {
    let mut properties = Map::new();
    let mut required = Vec::new();
    for part in [union, alternative] {
        if let Some(map) = part["properties"].as_object() {
            properties.extend(map.clone());
        }
        required.extend(part["required"].as_array().into_iter().flatten().cloned());
    }
    let mut any_of = Vec::new();
    for choice in alternative["anyOf"].as_array().into_iter().flatten() {
        any_of.push(choice.get("required").cloned().unwrap_or_default());
        let map = choice["properties"].as_object().ok_or_else(|| format!("{name}: an anyOf without properties"))?;
        properties.extend(map.clone());
    }
    properties.remove(tag);
    required.retain(|r| r != tag);
    let mut body = serde_json::json!({ "type": "object", "properties": properties, "required": required });
    if !any_of.is_empty() {
        body["anyOfRequired"] = Value::Array(any_of);
    }
    if let Some(extra) = alternative.get("additionalProperties") {
        body["additionalProperties"] = extra.clone();
    }
    Ok(body)
}
