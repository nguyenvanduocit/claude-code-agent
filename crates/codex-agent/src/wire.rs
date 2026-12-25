//! The wire shapes the generator does not produce, and what its output is built on.

use serde::de::{DeserializeOwned, Deserializer};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value;

use crate::protocol::types::DynamicToolCallOutputContentItem;

/// An optional field that also accepts `null`, where the two mean different things.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Nullable<T> {
    /// The field is left out.
    #[default]
    Absent,
    /// The field is `null`.
    Null,
    /// The field has a value.
    Value(T),
}

impl<T> Nullable<T> {
    /// Whether the field is left out.
    pub fn is_absent(&self) -> bool {
        matches!(self, Self::Absent)
    }

    /// The value, when there is one.
    pub fn value(&self) -> Option<&T> {
        match self {
            Self::Value(v) => Some(v),
            _ => None,
        }
    }
}

impl<T> From<T> for Nullable<T> {
    fn from(value: T) -> Self {
        Self::Value(value)
    }
}

impl<T: Serialize> Serialize for Nullable<T> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Value(v) => v.serialize(s),
            _ => s.serialize_none(),
        }
    }
}

/// Only called for a field that is present: an absent one takes the default.
impl<'de, T: Deserialize<'de>> Deserialize<'de> for Nullable<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(Option::<T>::deserialize(d)?.map_or(Self::Null, Self::Value))
    }
}

/// A union a newer server may extend.
pub trait OpenUnion {
    /// The raw value, when it is not a shape this crate knows.
    fn unknown(&self) -> Option<&Value>;
}

/// The id of a JSON-RPC request.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RequestId {
    /// A number.
    Int(i64),
    /// A string.
    Str(String),
}

/// The reply to `item/tool/call`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DynamicToolCallResponse {
    /// Content items.
    ContentItems {
        /// What the tool produced.
        #[serde(rename = "contentItems")]
        content_items: Vec<DynamicToolCallOutputContentItem>,
        /// Whether the call succeeded.
        success: bool,
    },
    /// Structured JSON.
    StructuredContent {
        /// What the tool produced.
        #[serde(rename = "structuredContent")]
        structured_content: Value,
        /// Whether the call succeeded.
        success: bool,
    },
    /// An error message.
    ErrorMessage {
        /// What went wrong.
        #[serde(rename = "errorMessage")]
        error_message: String,
        /// Always false.
        success: bool,
    },
}

/// `body` as a `T`, or `None` with a warning. The error text can quote values, so
/// only the name of a missing field is logged.
pub(crate) fn decoded<T: DeserializeOwned>(name: &'static str, body: Value) -> Option<T> {
    match serde_json::from_value(body) {
        Ok(value) => Some(value),
        Err(error) => {
            let text = error.to_string();
            let reason = if text.starts_with("missing field") { text.as_str() } else { "does not match" };
            tracing::warn!(name, reason, "a known shape did not decode");
            None
        }
    }
}

/// A variant of a tagged union as it goes on the wire.
pub(crate) fn tagged<T: Serialize>(body: &T, tag: &str, value: &str) -> Result<Value, serde_json::Error> {
    let mut body = serde_json::to_value(body)?;
    if let Some(map) = body.as_object_mut() {
        map.insert(tag.to_owned(), Value::String(value.to_owned()));
    }
    Ok(body)
}

/// Whether `body` has every key of one of the sets.
pub(crate) fn has_any(body: &Value, sets: &[&[&str]]) -> bool {
    sets.iter().any(|keys| keys.iter().all(|key| body.get(key).is_some()))
}

/// Whether `body` is an object with no key outside `keys`.
pub(crate) fn only_keys(body: &Value, keys: &[&str]) -> bool {
    body.as_object().is_some_and(|map| map.keys().all(|key| keys.contains(&key.as_str())))
}

/// Note a value of an unknown shape, without logging it.
pub(crate) fn unrecognized(name: &'static str) {
    tracing::warn!(name, "unknown shape");
}
