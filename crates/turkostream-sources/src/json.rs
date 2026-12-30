//! Lenient reads from addon JSON. Addons send `null`, numbers as strings and
//! the odd malformed row; one bad field must not lose the whole answer.

use serde_json::Value;

/// A non-empty string; a number is accepted as its text.
pub fn text(v: &Value, key: &str) -> Option<String> {
    let s = match v.get(key)? {
        Value::String(s) => s.trim().to_owned(),
        Value::Number(n) => n.to_string(),
        _ => return None,
    };
    (!s.is_empty()).then_some(s)
}

/// A whole, non-negative number; a string of digits is accepted.
pub fn whole(v: &Value, key: &str) -> Option<u64> {
    match v.get(key)? {
        Value::Number(n) => n.as_u64().or_else(|| n.as_f64().filter(|f| *f >= 0.0 && f.fract() == 0.0 && *f < 9e15).map(|f| f as u64)),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

pub fn small(v: &Value, key: &str) -> Option<u32> {
    whole(v, key).and_then(|n| u32::try_from(n).ok())
}

pub fn flag(v: &Value, key: &str) -> bool {
    v.get(key).and_then(Value::as_bool).unwrap_or(false)
}

pub fn list<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    v.get(key).and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

/// The keys and types of an answer for the log, and none of its values.
///
/// A key is repeated only when it looks like a field name: some answers use
/// hashes as keys.
pub fn shape(v: &Value) -> String {
    let mut out = String::new();
    describe(v, 0, &mut out);
    if out.len() > SHAPE {
        // Everything in it is ASCII.
        out.truncate(SHAPE);
        out.push('…');
    }
    out
}

const SHAPE: usize = 1500;
const DEPTH: u8 = 6;

fn describe(v: &Value, depth: u8, out: &mut String) {
    if out.len() > SHAPE {
        return;
    }
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(_) => out.push_str("bool"),
        Value::Number(n) if n.is_f64() => out.push_str("float"),
        Value::Number(n) => out.push_str(if n.is_i64() && n.as_i64() < Some(0) { "negative" } else { "int" }),
        Value::String(s) => out.push_str(if s.trim().is_empty() { "empty string" } else { "string" }),
        Value::Array(a) => {
            out.push_str(&format!("[{}", a.len()));
            if let Some(first) = a.first().filter(|_| depth < DEPTH) {
                out.push_str(" x ");
                describe(first, depth + 1, out);
            }
            out.push(']');
        }
        Value::Object(o) => {
            out.push('{');
            for (i, (k, v)) in o.iter().filter(|_| depth < DEPTH).enumerate() {
                let name = k.len() <= 24 && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
                out.push_str(if i > 0 { ", " } else { "" });
                out.push_str(if name { k } else { "?" });
                out.push_str(": ");
                describe(v, depth + 1, out);
            }
            out.push('}');
        }
    }
}

/// The strings of an array, or `None` when the field is not an array.
pub fn strings(v: &Value, key: &str) -> Option<Vec<String>> {
    v.get(key)?.as_array().map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
}

#[cfg(test)]
mod tests {
    use super::shape;
    use serde_json::json;

    #[test]
    fn a_shape_shows_types_and_no_value() {
        let hash = "08ada5a7a6183aae1e09d831df6748d566095a10";
        let v = json!({ "data": { hash: { "name": "Film", "size": 5, "eta": -1, "ratio": 0.5, "files": [{ "id": 0 }, { "id": 1 }], "tags": [], "note": " ", "https://h.io/x": null } }, "success": true });
        assert_eq!(shape(&v), "{data: {?: {eta: negative, files: [2 x {id: int}], ?: null, name: string, note: empty string, ratio: float, size: int, tags: [0]}}, success: bool}");
        let long = json!((0..900).map(|i| (format!("k{i}"), json!(i))).collect::<serde_json::Map<_, _>>());
        assert!(shape(&long).len() < 1600);
    }
}
