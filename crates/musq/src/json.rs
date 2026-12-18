//! Tagged JSON encoding of SQLite values.
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value as JsonValue, json};

use crate::{BorrowedValue, QueryPart, Text, Value, json_query_cost};

/// Bound compact array rows of [`encode`] values for
/// [`crate::SandboxQueryOptions::cost`]. The envelope reserves 512 bytes for
/// metadata. Each column, row and cell includes one separator. Object rows must
/// also charge their keys.
#[must_use]
pub fn query_cost(part: QueryPart<'_>) -> Option<usize> {
    let value = match part {
        QueryPart::Envelope => return Some(512),
        QueryPart::Column(_) | QueryPart::Row => return json_query_cost(part),
        QueryPart::Cell { value, .. } => value,
    };
    // The untagged costs include a separator. Integer strings need quotes.
    match value {
        BorrowedValue::Null => Some(r#"{"type":"null"},"#.len()),
        BorrowedValue::Integer(_) => {
            json_query_cost(part)?.checked_add(r#"{"type":"integer","value":""}"#.len())
        }
        BorrowedValue::Double(_) => {
            json_query_cost(part)?.checked_add(r#"{"type":"real","value":}"#.len())
        }
        BorrowedValue::Text(_) => {
            json_query_cost(part)?.checked_add(r#"{"type":"text","value":}"#.len())
        }
        BorrowedValue::Blob(blob) => base64::encoded_len(blob.len(), true)?
            .checked_add(r#"{"type":"blob","value":""},"#.len()),
    }
}

/// An invalid value or tagged JSON representation.
#[derive(Debug, thiserror::Error)]
pub enum CodecError {
    /// The object does not have the required shape or tag.
    #[error("invalid tagged value")]
    Shape,
    /// The payload does not match its tag.
    #[error("invalid tagged value payload")]
    Payload,
    /// The SQLite value cannot be represented.
    #[error("unsupported SQLite value")]
    Unsupported,
}

/// Encode a SQLite value. NaN has no representation.
pub fn encode(value: &Value) -> Result<JsonValue, CodecError> {
    Ok(match value {
        Value::Null { .. } => json!({"type": "null"}),
        Value::Integer { value, .. } => json!({"type": "integer", "value": value.to_string()}),
        Value::Double { value, .. } if value.is_nan() => return Err(CodecError::Unsupported),
        Value::Double { value, .. } if value.is_infinite() => {
            json!({"type": "real", "value": if value.is_sign_positive() { "+inf" } else { "-inf" }})
        }
        Value::Double { value, .. } => json!({"type": "real", "value": value}),
        Value::Text { value, .. } => json!({"type": "text", "value": value.as_str()}),
        Value::Blob { value, .. } => json!({"type": "blob", "value": STANDARD.encode(value)}),
    })
}

/// Decode a tagged JSON value. Declared column type information is absent.
pub fn decode(value: &JsonValue) -> Result<Value, CodecError> {
    let object = value.as_object().ok_or(CodecError::Shape)?;
    let tag = object
        .get("type")
        .and_then(JsonValue::as_str)
        .ok_or(CodecError::Shape)?;
    if tag == "null" && object.len() == 1 {
        return Ok(Value::Null { type_info: None });
    }
    if object.len() != 2 {
        return Err(CodecError::Shape);
    }
    let payload = object.get("value").ok_or(CodecError::Shape)?;
    match tag {
        "integer" => {
            let text = payload.as_str().ok_or(CodecError::Payload)?;
            let number: i64 = text.parse().map_err(|_| CodecError::Payload)?;
            if number.to_string() != text {
                return Err(CodecError::Payload);
            }
            Ok(Value::Integer {
                value: number,
                type_info: None,
            })
        }
        "real" => {
            let number = match payload.as_str() {
                Some("+inf") => f64::INFINITY,
                Some("-inf") => f64::NEG_INFINITY,
                Some(_) => return Err(CodecError::Payload),
                None => payload
                    .as_f64()
                    .filter(|n| n.is_finite())
                    .ok_or(CodecError::Payload)?,
            };
            Ok(Value::Double {
                value: number,
                type_info: None,
            })
        }
        "text" => Ok(Value::Text {
            value: Text::from(payload.as_str().ok_or(CodecError::Payload)?),
            type_info: None,
        }),
        "blob" => Ok(Value::Blob {
            value: STANDARD
                .decode(payload.as_str().ok_or(CodecError::Payload)?)
                .map_err(|_| CodecError::Payload)?
                .into(),
            type_info: None,
        }),
        _ => Err(CodecError::Shape),
    }
}
