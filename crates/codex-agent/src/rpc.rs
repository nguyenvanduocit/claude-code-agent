//! The app-server's JSON-RPC framing: no `jsonrpc` field, one message per line.

use serde_json::{Map, Value, json};

use crate::error::RpcError;
use crate::wire::RequestId;

pub(crate) enum Incoming {
    Response { id: RequestId, result: Result<Value, RpcError> },
    Request { id: RequestId, method: String, params: Value },
    Notification { method: String, params: Value },
}

/// What a line is, told by its fields. `None` when it is none of the three.
pub(crate) fn classify(value: Value) -> Option<Incoming> {
    let Value::Object(mut map) = value else { return None };
    let id = map.remove("id").map(serde_json::from_value::<RequestId>);
    let id = match id {
        Some(Err(_)) => return None,
        Some(Ok(id)) => Some(id),
        None => None,
    };
    if let Some(Value::String(method)) = map.remove("method") {
        let params = map.remove("params").unwrap_or(Value::Null);
        return Some(match id {
            Some(id) => Incoming::Request { id, method, params },
            None => Incoming::Notification { method, params },
        });
    }
    let id = id?;
    if let Some(error) = map.remove("error") {
        // An error of another shape still answers its request.
        let error = serde_json::from_value(error.clone()).unwrap_or_else(|_| RpcError {
            code: -32603,
            message: "the error reply did not decode".into(),
            data: Some(error),
        });
        return Some(Incoming::Response { id, result: Err(error) });
    }
    Some(Incoming::Response { id, result: Ok(map.remove("result")?) })
}

/// A request or, without an id, a notification. `Null` params are left out.
pub(crate) fn frame(id: Option<i64>, method: &str, params: Value) -> Value {
    let mut map = Map::new();
    if let Some(id) = id {
        map.insert("id".into(), json!(id));
    }
    map.insert("method".into(), json!(method));
    if !params.is_null() {
        map.insert("params".into(), params);
    }
    Value::Object(map)
}
