//! Page structured facts first, then the UTF-8 declaration.

use serde_json::Value;

use crate::{
    Error, Result,
    cursor::{Cursor, TOKEN_LEN},
};

/// One independent fact, such as a column or an entire composite key.
pub struct Item {
    /// Array on the output page.
    pub field: &'static str,
    /// Complete record.
    pub value: Value,
}

/// JSON bytes a character adds inside a string.
fn encoded_len(ch: char) -> usize {
    match ch {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
        '\0'..='\u{1f}' => 6,
        _ => ch.len_utf8(),
    }
}

/// The position counts whole items followed by unescaped SQL bytes.
/// Reserve space for the cursor unless the entire remaining page fits.
pub fn render(
    mut page: Value,
    items: &[Item],
    sql: &str,
    position: usize,
    cursor: &Cursor,
    limit: usize,
) -> Result<Value> {
    let start = position.saturating_sub(items.len());
    let rest = sql.get(start..).ok_or(Error::StaleSelection)?;
    let remaining = items.get(position..).unwrap_or_default();
    let mut size = page.to_string().len();
    let reserve = r#","next_cursor":"""#.len() + TOKEN_LEN;
    if size > limit {
        return Err(Error::PageTooSmall { max_bytes: limit });
    }
    // Each field occupies one contiguous group. Remember the last position
    // with room for a token, then check if the tail fits without a token.
    let mut count = 0;
    let mut previous = None;
    for (index, item) in remaining.iter().enumerate() {
        let overhead = if previous == Some(item.field) {
            1
        } else if page[item.field].is_array() {
            0
        } else {
            item.field.len() + 6 // comma, quotes, colon and brackets
        };
        previous = Some(item.field);
        size += overhead + item.value.to_string().len();
        if size > limit {
            break;
        }
        if size + reserve <= limit {
            count = index + 1;
        }
    }
    let mut bytes = 0;
    if size <= limit {
        for (offset, ch) in rest.char_indices() {
            size += encoded_len(ch);
            if size > limit {
                break;
            }
            if size + reserve <= limit {
                bytes = offset + ch.len_utf8();
            }
        }
    }
    if size <= limit {
        count = remaining.len();
        bytes = rest.len();
    } else {
        if bytes == 0 && count == 0 {
            return Err(Error::PageTooSmall { max_bytes: limit });
        }
        if let Some(boundary) = rest[..bytes].rfind(";\n") {
            bytes = boundary + 2;
        }
        page["next_cursor"] = cursor.issue(position + count + bytes).into();
    }
    for item in &remaining[..count] {
        if page[item.field].is_null() {
            page[item.field] = Value::Array(Vec::new());
        }
        page[item.field]
            .as_array_mut()
            .expect("schema item fields are arrays")
            .push(item.value.clone());
    }
    if bytes > 0 {
        page["sql"] = rest[..bytes].into();
    }
    Ok(page)
}
