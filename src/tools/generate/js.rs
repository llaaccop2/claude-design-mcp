//! JavaScript coercions the Node server applied to tool arguments (`String(x)`, `Number(x)`,
//! truthiness), so loosely typed MCP arguments behave the same.

use anyhow::{Result, bail};
use serde_json::Value;

/// JavaScript truthiness of a JSON value (`undefined` is `None`).
pub fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|number| number != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(_) => true,
    }
}

/// JavaScript `String(value)`.
pub fn string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(items) => items.iter().map(|item| if item.is_null() { String::new() } else { string(item) }).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".into(),
        other => number_text(other).unwrap_or_else(|| other.to_string()),
    }
}

/// Integral floats print without a fraction, like JavaScript numbers.
fn number_text(value: &Value) -> Option<String> {
    let number = value.as_f64().filter(|_| value.is_f64())?;
    (number.fract() == 0.0 && number.abs() < 1e21).then(|| format!("{number:.0}"))
}

/// JavaScript `Number(value)`; `None` (undefined) is NaN.
pub fn number(value: Option<&Value>) -> f64 {
    match value {
        None => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Bool(flag)) => f64::from(u8::from(*flag)),
        Some(Value::Number(number)) => number.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(text)) => {
            let text = text.trim();
            if text.is_empty() { 0.0 } else { text.parse().unwrap_or(f64::NAN) }
        }
        Some(_) => f64::NAN,
    }
}

/// `Number(args[key] ?? fallback)`.
pub fn number_or(value: Option<&Value>, fallback: f64) -> f64 {
    match value {
        None | Some(Value::Null) => fallback,
        some => number(some),
    }
}

/// `String(value ?? '').trim()`, refused when empty with "`name` is required".
pub fn required_text(value: Option<&Value>, name: &str) -> Result<String> {
    let text = match value {
        None | Some(Value::Null) => String::new(),
        Some(value) => string(value).trim().to_string(),
    };
    if text.is_empty() {
        bail!("{name} is required");
    }
    Ok(text)
}

/// `String(value)` for a present, non-null argument.
pub fn optional_text(value: Option<&Value>) -> Option<String> {
    value.filter(|value| !value.is_null()).map(string)
}

/// The first `units` UTF-16 code units of `text` (`String.prototype.slice(0, units)`), never
/// splitting a character.
pub fn utf16_prefix(text: &str, units: usize) -> &str {
    let mut used = 0;
    for (index, c) in text.char_indices() {
        used += c.len_utf16();
        if used > units {
            return &text[..index];
        }
    }
    text
}

/// A whole number prints as an integer in JSON results, any other number as itself.
pub fn number_value(number: f64) -> Value {
    if number.fract() == 0.0 && number.abs() < 9.0e15 {
        Value::from(number as i64)
    } else {
        serde_json::Number::from_f64(number).map_or(Value::Null, Value::Number)
    }
}

/// A number as JavaScript prints it in text (`3`, `2.5`, `NaN`).
pub fn number_display(number: f64) -> String {
    if number.is_nan() {
        "NaN".into()
    } else if number.fract() == 0.0 && number.abs() < 1e21 {
        format!("{number:.0}")
    } else {
        number.to_string()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn coerces_like_javascript() {
        assert!(truthy(Some(&json!("x"))) && truthy(Some(&json!(2))) && truthy(Some(&json!({}))));
        assert!(!truthy(None) && !truthy(Some(&json!(""))) && !truthy(Some(&json!(0))) && !truthy(Some(&json!(null))));
        assert_eq!(string(&json!(3.0)), "3");
        assert_eq!(string(&json!(2.5)), "2.5");
        assert_eq!(string(&json!(true)), "true");
        assert_eq!(number(Some(&json!(" 2 "))), 2.0);
        assert_eq!(number(Some(&json!(""))), 0.0);
        assert!(number(Some(&json!("abc"))).is_nan() && number(None).is_nan());
        assert_eq!(number_or(Some(&json!(null)), 5.0), 5.0);
        assert_eq!(required_text(Some(&json!("  hi ")), "prompt").unwrap(), "hi");
        assert_eq!(required_text(Some(&json!(" ")), "prompt").unwrap_err().to_string(), "prompt is required");
        assert_eq!(required_text(Some(&json!(7)), "x").unwrap(), "7");
        assert_eq!(number_value(3.0), json!(3));
        assert_eq!(number_value(2.5), json!(2.5));
        assert_eq!(number_display(2.5), "2.5");
        assert_eq!(number_display(4.0), "4");
    }

    #[test]
    fn slices_by_utf16_units() {
        assert_eq!(utf16_prefix("abcdef", 3), "abc");
        assert_eq!(utf16_prefix("a😀b", 2), "a");
        assert_eq!(utf16_prefix("a😀b", 3), "a😀");
        assert_eq!(utf16_prefix("디자인", 64), "디자인");
    }
}
