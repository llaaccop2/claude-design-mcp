//! Model and effort requests: parsing `opus-5.5`-style names, resolving them to the account's API
//! model ids, and mapping effort names to the API's levels (`extra` = `xhigh`).

use std::cmp::Ordering;
use std::sync::LazyLock;

use anyhow::{Result, bail};
use regex::Regex;

const KNOWN_FAMILIES: [&str; 4] = ["opus", "sonnet", "haiku", "fable"];
/// The model used when a request names none.
pub const DEFAULT_MODEL: &str = "opus-5.5";
/// The effort used when a request names none (`xhigh` in the API).
pub const DEFAULT_EFFORT: &str = "extra";

static REQUEST: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^([a-z]+)(?:[\s-]?(\d+(?:[.-]\d+)*))?$").unwrap());
static LEADING_WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z]+").unwrap());
static DATED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"-\d{8}$").unwrap());
static EFFORT_SEPARATORS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\s_-]+").unwrap());

/// Korean effort labels and their English names.
const EFFORT_LABEL_ALIASES: [(&str, &str); 5] = [("낮음", "low"), ("중간", "medium"), ("높음", "high"), ("엑스트라", "extra"), ("최대", "max")];
/// Alternative effort spellings.
const EFFORT_ALIASES: [(&str, &str); 4] = [("xhigh", "extra"), ("extrahigh", "extra"), ("maximum", "max"), ("med", "medium")];

/// A requested model: its family, optional normalised version, and the caller's own spelling.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelRequest {
    pub family: String,
    pub version: Option<String>,
    input: String,
}

impl ModelRequest {
    /// `family-version` (or just `family`), the form variants pass on to each create.
    pub fn slug(&self) -> String {
        match &self.version {
            Some(version) => format!("{}-{version}", self.family),
            None => self.family.clone(),
        }
    }
}

fn normalize_version(version: &str) -> String {
    let mut segments: Vec<u64> = version.split(['.', '-']).map(|segment| segment.parse().unwrap_or(u64::MAX)).collect();
    while segments.len() > 1 && segments.last() == Some(&0) {
        segments.pop();
    }
    segments.iter().map(u64::to_string).collect::<Vec<_>>().join(".")
}

/// Parse `opus`, `opus-5.5`, `claude-opus-5-5`, `anthropic/claude-sonnet-5`, `Opus 4.8`.
pub fn parse_model_request(input: &str) -> Result<ModelRequest> {
    let requested = input.trim();
    let lowered = requested.to_lowercase();
    let without_vendor = lowered.strip_prefix("anthropic/").unwrap_or(&lowered);
    let normalized = without_vendor.strip_prefix("claude-").unwrap_or(without_vendor);
    let captures = REQUEST.captures(normalized);
    let family = captures
        .as_ref()
        .map(|found| found[1].to_string())
        .or_else(|| LEADING_WORD.find(normalized).map(|found| found.as_str().to_string()))
        .unwrap_or_else(|| normalized.to_string());
    if !KNOWN_FAMILIES.contains(&family.as_str()) {
        bail!("Unknown model family \"{family}\". Known families: {}", KNOWN_FAMILIES.join(", "));
    }
    let Some(captures) = captures else { bail!("Invalid model \"{requested}\". Expected family or family+version") };
    Ok(ModelRequest { family, version: captures.get(2).map(|version| normalize_version(version.as_str())), input: requested.to_string() })
}

/// The requested model, or [`DEFAULT_MODEL`] when none (or an empty string) was given.
pub fn resolve_optional_model(model: Option<&str>) -> Result<ModelRequest> {
    parse_model_request(model.filter(|model| !model.is_empty()).unwrap_or(DEFAULT_MODEL))
}

/// The requested effort, or [`DEFAULT_EFFORT`].
pub fn resolve_effort(effort: Option<String>) -> String {
    effort.unwrap_or_else(|| DEFAULT_EFFORT.to_string())
}

/// Canonical effort name: Korean labels and aliases map to `low|medium|high|extra|max`.
pub fn normalize_effort(value: &str) -> String {
    let compact = EFFORT_SEPARATORS.replace_all(&value.trim().to_lowercase(), "").into_owned();
    EFFORT_LABEL_ALIASES.iter().chain(EFFORT_ALIASES.iter()).find(|(alias, _)| *alias == compact).map(|(_, effort)| effort.to_string()).unwrap_or(compact)
}

/// The effort levels the API accepts, by canonical name (`extra` is the API's `xhigh`).
const EFFORT_API: [(&str, &str); 5] = [("low", "low"), ("medium", "medium"), ("high", "high"), ("extra", "xhigh"), ("max", "max")];

/// A requested effort as `(canonical name, API value)`: `extra`/`xhigh`/`엑스트라` → `("extra", "xhigh")`.
pub fn effort_api(effort: &str) -> Result<(String, &'static str)> {
    let canonical = normalize_effort(effort);
    match EFFORT_API.iter().find(|(name, _)| *name == canonical) {
        Some((name, api)) => Ok((name.to_string(), api)),
        None => bail!("Unknown effort \"{effort}\". Known efforts: low, medium, high, extra (xhigh), max"),
    }
}

fn compare_versions(left: &str, right: &str) -> Ordering {
    let parse = |version: &str| version.split('.').map(|segment| segment.parse::<u64>().unwrap_or(0)).collect::<Vec<_>>();
    let (left, right) = (parse(left), parse(right));
    (0..left.len().max(right.len()))
        .map(|index| left.get(index).copied().unwrap_or(0).cmp(&right.get(index).copied().unwrap_or(0)))
        .find(|ordering| ordering.is_ne())
        .unwrap_or(Ordering::Equal)
}

/// The account's model id for `request` among `ids` (`claude_ai_available_models`): the exact
/// version, or the newest version of the family. A dated suffix (`-20251101`) is ignored when
/// matching and kept in the returned id.
pub fn select_model_id<S: AsRef<str>>(ids: &[S], request: &ModelRequest) -> Result<String> {
    let mut candidates: Vec<(String, &str)> = ids
        .iter()
        .map(AsRef::as_ref)
        .filter_map(|id| {
            parse_model_request(DATED.replace(id, "").as_ref())
                .ok()
                .filter(|parsed| parsed.family == request.family)
                .and_then(|parsed| parsed.version)
                .map(|version| (version, id))
        })
        .collect();
    let selected = match &request.version {
        Some(version) => candidates.into_iter().find(|(candidate, _)| candidate == version),
        None => {
            // A stable sort keeps the first listed id among equal versions.
            candidates.sort_by(|(left, _), (right, _)| compare_versions(right, left));
            candidates.into_iter().next()
        }
    };
    match selected {
        Some((_, id)) => Ok(id.to_string()),
        None => bail!("Model \"{}\" not available. Available models: {}", request.input, ids.iter().map(AsRef::as_ref).collect::<Vec<_>>().join(", ")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_model_spellings() {
        let request = parse_model_request("anthropic/claude-opus-5-5").unwrap();
        assert_eq!((request.family.as_str(), request.version.as_deref()), ("opus", Some("5.5")));
        assert_eq!(parse_model_request("Sonnet 5.0").unwrap().version.as_deref(), Some("5"));
        assert_eq!(parse_model_request("haiku").unwrap().version, None);
        assert_eq!(resolve_optional_model(None).unwrap().slug(), "opus-5.5");
        assert_eq!(resolve_optional_model(Some("")).unwrap().slug(), "opus-5.5");
        assert_eq!(parse_model_request("gpt-5").unwrap_err().to_string(), "Unknown model family \"gpt\". Known families: opus, sonnet, haiku, fable");
        assert_eq!(parse_model_request("opus 5.x").unwrap_err().to_string(), "Invalid model \"opus 5.x\". Expected family or family+version");
    }

    #[test]
    fn selects_exact_or_newest_model_ids() {
        let ids = ["claude-opus-4-8", "claude-opus-5-5", "claude-sonnet-5", "claude-haiku-4-5-20251001"];
        assert_eq!(select_model_id(&ids, &parse_model_request("opus-4.8").unwrap()).unwrap(), "claude-opus-4-8");
        assert_eq!(select_model_id(&ids, &parse_model_request("opus").unwrap()).unwrap(), "claude-opus-5-5");
        assert_eq!(select_model_id(&ids, &parse_model_request("Opus 5.5").unwrap()).unwrap(), "claude-opus-5-5");
        assert_eq!(select_model_id(&ids, &parse_model_request("haiku-4.5").unwrap()).unwrap(), "claude-haiku-4-5-20251001");
        let missing = select_model_id(&ids, &parse_model_request("Fable 5").unwrap()).unwrap_err().to_string();
        assert_eq!(missing, "Model \"Fable 5\" not available. Available models: claude-opus-4-8, claude-opus-5-5, claude-sonnet-5, claude-haiku-4-5-20251001");
    }

    #[test]
    fn maps_efforts_to_api_levels() {
        assert_eq!(effort_api("extra").unwrap(), ("extra".into(), "xhigh"));
        assert_eq!(effort_api("xhigh").unwrap(), ("extra".into(), "xhigh"));
        assert_eq!(effort_api("extra-high").unwrap().1, "xhigh");
        assert_eq!(effort_api("Medium").unwrap(), ("medium".into(), "medium"));
        assert_eq!(effort_api("med").unwrap().1, "medium");
        assert_eq!(effort_api("maximum").unwrap().1, "max");
        assert_eq!(effort_api("엑스트라").unwrap().1, "xhigh");
        assert_eq!(effort_api("중간").unwrap().0, "medium");
        assert_eq!(effort_api("turbo").unwrap_err().to_string(), "Unknown effort \"turbo\". Known efforts: low, medium, high, extra (xhigh), max");
        assert_eq!(resolve_effort(None), "extra");
    }
}
