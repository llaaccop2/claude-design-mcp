//! The design-system grounding contract of `design_create`/`design_variants` and matching a requested
//! system against the account's Design System titles. Port of the artifacts parts of `design-system.mjs`.

use anyhow::{Result, bail};
use serde_json::{Map, Value, json};

use crate::util::nfc;

/// One fixed sentence for every violation of the choice contract, so callers can match it exactly.
pub const DESIGN_SYSTEM_CHOICE_REQUIRED: &str = "designSystem is required: pass designSystem: \"<name>\" to ground this design in one of the account design systems, or withoutDesignSystem: true to opt out deliberately (optionally with withoutDesignSystemReason). Exactly one of the two, never both, never neither. Discover the available names with list_claude_synced_systems (dashboard Design System MCP) or design_system_list (this MCP).";
/// A reason without the opt-out it explains.
pub const DESIGN_SYSTEM_REASON_WITHOUT_OPT_OUT: &str =
    "withoutDesignSystemReason is only allowed together with withoutDesignSystem: true. Drop the reason, or opt out explicitly with withoutDesignSystem: true.";

/// The caller's validated grounding decision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Choice {
    /// Ground the design in this system (trimmed name as requested).
    System(String),
    /// Deliberately ungrounded, optionally with the caller's reason.
    Without(Option<String>),
}

impl Choice {
    /// The requested system name, `None` for an opt-out.
    pub fn design_system(&self) -> Option<&str> {
        match self {
            Choice::System(name) => Some(name),
            Choice::Without(_) => None,
        }
    }

    /// The opt-out echoed back in results; a grounded choice echoes the resolved row name instead.
    pub fn echo(&self) -> Map<String, Value> {
        let mut echo = Map::new();
        if let Choice::Without(reason) = self {
            echo.insert("withoutDesignSystem".into(), json!(true));
            if let Some(reason) = reason {
                echo.insert("withoutDesignSystemReason".into(), json!(reason));
            }
        }
        echo
    }
}

fn provided(args: &Value, key: &str) -> bool {
    args.get(key).is_some_and(|value| !value.is_null())
}

fn trimmed(args: &Value, key: &str) -> String {
    args.get(key).and_then(Value::as_str).map(str::trim).unwrap_or_default().to_string()
}

/// `designSystem` XOR `withoutDesignSystem: true`, checked before any browser work so a refusal
/// leaves the account untouched.
pub fn assert_design_system_choice(args: &Value) -> Result<Choice> {
    let wants_system = provided(args, "designSystem");
    if wants_system == provided(args, "withoutDesignSystem") {
        bail!(DESIGN_SYSTEM_CHOICE_REQUIRED);
    }
    if wants_system {
        let name = trimmed(args, "designSystem");
        if name.is_empty() {
            bail!(DESIGN_SYSTEM_CHOICE_REQUIRED);
        }
        if provided(args, "withoutDesignSystemReason") {
            bail!(DESIGN_SYSTEM_REASON_WITHOUT_OPT_OUT);
        }
        return Ok(Choice::System(name));
    }
    if args.get("withoutDesignSystem") != Some(&Value::Bool(true)) {
        bail!(DESIGN_SYSTEM_CHOICE_REQUIRED);
    }
    let reason = trimmed(args, "withoutDesignSystemReason");
    Ok(Choice::Without((!reason.is_empty()).then_some(reason)))
}

/// The row of `names` that `requested` selects: exact (case-insensitive, NFC), then a unique
/// prefix (row text can glue a subtitle onto the name), then a unique substring. Returns the row
/// index and the name to echo (the row's own name for an exact match, the request otherwise).
pub fn match_design_system<S: AsRef<str>>(names: &[S], requested: &str) -> Result<(usize, String)> {
    let canonical = nfc(requested).trim().to_string();
    let target = canonical.to_lowercase();
    let keys: Vec<String> = names.iter().map(|name| nfc(name.as_ref()).to_lowercase()).collect();
    if let Some(index) = keys.iter().position(|key| *key == target) {
        return Ok((index, names[index].as_ref().to_string()));
    }
    let listed = |indices: &[usize]| indices.iter().map(|index| names[*index].as_ref()).collect::<Vec<_>>().join(", ");
    let prefix: fn(&str, &str) -> bool = |key, target| key.starts_with(target);
    let substring: fn(&str, &str) -> bool = |key, target| key.contains(target);
    for matcher in [prefix, substring] {
        let matches: Vec<usize> = keys.iter().enumerate().filter(|(_, key)| matcher(key, &target)).map(|(index, _)| index).collect();
        match matches.as_slice() {
            [index] => return Ok((*index, canonical)),
            [] => {}
            _ => bail!("Design system \"{requested}\" is ambiguous. Matches: {}", listed(&matches)),
        }
    }
    bail!("Design system \"{requested}\" not found. Available: {}", names.iter().map(AsRef::as_ref).collect::<Vec<_>>().join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_exactly_one_grounding_choice() {
        for args in [json!({}), json!({ "designSystem": "A", "withoutDesignSystem": true }), json!({ "designSystem": "  " }), json!({ "designSystem": 3 })] {
            assert_eq!(assert_design_system_choice(&args).unwrap_err().to_string(), DESIGN_SYSTEM_CHOICE_REQUIRED, "{args}");
        }
        for value in [json!("true"), json!(1), json!(false)] {
            assert_eq!(assert_design_system_choice(&json!({ "withoutDesignSystem": value })).unwrap_err().to_string(), DESIGN_SYSTEM_CHOICE_REQUIRED);
        }
        let reason = json!({ "designSystem": "A", "withoutDesignSystemReason": "x" });
        assert_eq!(assert_design_system_choice(&reason).unwrap_err().to_string(), DESIGN_SYSTEM_REASON_WITHOUT_OPT_OUT);
        // A null counts as absent on either side.
        assert_eq!(assert_design_system_choice(&json!({ "designSystem": " Brand ", "withoutDesignSystem": null })).unwrap(), Choice::System("Brand".into()));
    }

    #[test]
    fn echoes_only_the_opt_out() {
        let choice = assert_design_system_choice(&json!({ "withoutDesignSystem": true, "withoutDesignSystemReason": "  sketch  " })).unwrap();
        assert_eq!(Value::Object(choice.echo()), json!({ "withoutDesignSystem": true, "withoutDesignSystemReason": "sketch" }));
        let bare = assert_design_system_choice(&json!({ "withoutDesignSystem": true, "withoutDesignSystemReason": " " })).unwrap();
        assert_eq!(Value::Object(bare.echo()), json!({ "withoutDesignSystem": true }));
        assert!(Choice::System("A".into()).echo().is_empty());
    }

    #[test]
    fn matches_rows_exactly_then_by_prefix_then_by_substring() {
        let rows = ["Brand", "theddari Design SystemPretendard · 1 template", "Brand Dark", "Ocean"];
        assert_eq!(match_design_system(&rows, "brand").unwrap(), (0, "Brand".into()));
        assert_eq!(match_design_system(&rows, "theddari Design System").unwrap(), (1, "theddari Design System".into()));
        assert_eq!(match_design_system(&rows, "cean").unwrap(), (3, "cean".into()));
        assert_eq!(match_design_system(&rows, "Bra").unwrap_err().to_string(), "Design system \"Bra\" is ambiguous. Matches: Brand, Brand Dark");
        assert!(match_design_system(&rows, "Forest").unwrap_err().to_string().starts_with("Design system \"Forest\" not found. Available: Brand, "));
        // Hangul in NFD still matches its NFC row.
        assert_eq!(match_design_system(&["디자인"], "\u{1103}\u{1175}\u{110C}\u{1161}\u{110B}\u{1175}\u{11AB}").unwrap().0, 0);
    }
}
