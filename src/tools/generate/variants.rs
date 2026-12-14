//! `design_variants`: fan one prompt out into up to four fresh artifacts, three submitted at a time,
//! each told which axis to vary. Port of `variants.mjs` (`generateVariants`, `variantPrompt`).

use anyhow::Result;
use serde_json::{Map, Value, json};

use super::js;
use super::model::resolve_optional_model;
use crate::util::{bounded_all, sanitize_name};

const VARIANTS_MAX_COUNT: f64 = 4.0;
/// At most this many variants are created at once.
pub const VARIANTS_MAX_CONCURRENCY: usize = 3;

fn axis_hint(axis: &str) -> Option<&'static str> {
    Some(match axis {
        "layout" => "Vary the LAYOUT: use a distinctly different page structure, grid, and content arrangement from the other variants.",
        "color" => "Vary the COLOR: use a distinctly different color palette and contrast strategy from the other variants.",
        "typography" => "Vary the TYPOGRAPHY: use distinctly different typefaces, type scale, and text rhythm from the other variants.",
        "mood" => "Vary the MOOD: use a distinctly different overall feel and visual tone from the other variants.",
        _ => return None,
    })
}

/// The prompt of variant `index` (0-based) of `count`, with its axis instruction.
pub fn variant_prompt(prompt: &str, axis: Option<&str>, index: usize, count: f64) -> String {
    let hint = match axis.filter(|axis| !axis.is_empty()) {
        Some(axis) => axis_hint(axis).map(str::to_string).unwrap_or_else(|| format!("Vary along this axis: {axis}.")),
        None => "Use a clearly different mood, layout, and palette from the other variants.".to_string(),
    };
    format!("{prompt}\n\nThis is variant {} of {}. {hint}", index + 1, js::number_display(count))
}

/// Create every variant through `create` (with `fresh: true` and a `-vN` name) and collect the
/// results in order; a failed variant becomes `{ index, error }` instead of failing the batch.
pub async fn generate_variants<Created>(args: &Value, create: impl Fn(Value) -> Created, concurrency: usize) -> Result<Value>
where
    Created: Future<Output = Result<Value>>,
{
    let prompt = js::required_text(args.get("prompt"), "prompt")?;
    let model = resolve_optional_model(js::truthy(args.get("model")).then(|| js::string(&args["model"])).as_deref())?.slug();
    let requested = js::number(args.get("count"));
    let count = if requested.is_nan() || requested == 0.0 { 3.0 } else { requested }.clamp(1.0, VARIANTS_MAX_COUNT);
    let axis = js::truthy(args.get("axis")).then(|| js::string(&args["axis"]));
    let base_name = sanitize_name(&match args.get("name").filter(|name| js::truthy(Some(name))) {
        Some(name) => js::string(name),
        None => js::utf16_prefix(&prompt.split_whitespace().collect::<Vec<_>>().join(" "), 64).to_string(),
    });
    let jobs = (0..count.floor() as usize).map(|index| {
        // fresh is forced: every variant carries an explicit `-vN` name, and find-or-create would
        // otherwise reuse a same-named project from an earlier fan-out, which has no picker left.
        let mut input = Map::new();
        input.insert("prompt".into(), json!(variant_prompt(&prompt, axis.as_deref(), index, count)));
        input.insert("name".into(), json!(format!("{base_name}-v{}", index + 1)));
        input.insert("fresh".into(), json!(true));
        for key in ["timeoutMs", "designSystem", "withoutDesignSystem", "withoutDesignSystemReason"] {
            if let Some(value) = args.get(key) {
                input.insert(key.into(), value.clone());
            }
        }
        input.insert("model".into(), json!(model));
        let created = create(Value::Object(input));
        async move {
            match created.await {
                Ok(created) => {
                    let mut variant = Map::from_iter([("index".to_string(), json!(index))]);
                    if let Value::Object(created) = created {
                        variant.extend(created);
                    }
                    variant.insert("image".into(), Value::Null);
                    Value::Object(variant)
                }
                Err(error) => json!({ "index": index, "error": format!("{error:#}") }),
            }
        }
    });
    let variants = bounded_all(jobs.collect(), concurrency.max(1)).await;
    let mut result = Map::new();
    result.insert("prompt".into(), json!(prompt));
    result.insert("axis".into(), json!(axis));
    result.insert("count".into(), js::number_value(count));
    if args.get("withoutDesignSystem") == Some(&Value::Bool(true)) {
        result.insert("withoutDesignSystem".into(), json!(true));
        if let Some(reason) = args.get("withoutDesignSystemReason").filter(|reason| js::truthy(Some(reason))) {
            result.insert("withoutDesignSystemReason".into(), reason.clone());
        }
    }
    result.insert("variants".into(), Value::Array(variants));
    Ok(Value::Object(result))
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use anyhow::bail;

    use super::*;

    #[test]
    fn builds_axis_prompts() {
        assert_eq!(
            variant_prompt("A card", Some("color"), 0, 3.0),
            "A card\n\nThis is variant 1 of 3. Vary the COLOR: use a distinctly different color palette and contrast strategy from the other variants."
        );
        assert_eq!(variant_prompt("A card", Some("density"), 1, 2.0), "A card\n\nThis is variant 2 of 2. Vary along this axis: density.");
        assert!(
            variant_prompt("A card", None, 2, 3.0)
                .ends_with("This is variant 3 of 3. Use a clearly different mood, layout, and palette from the other variants.")
        );
    }

    #[tokio::test]
    async fn creates_fresh_named_variants_and_keeps_failures_in_place() {
        let inputs = Mutex::new(Vec::new());
        let recorded = &inputs;
        let args = json!({ "prompt": "  A   pricing\ncard ", "count": 3, "axis": "layout", "withoutDesignSystem": true, "withoutDesignSystemReason": "sketch", "designSystem": null });
        let result = generate_variants(
            &args,
            |input: Value| async move {
                recorded.lock().unwrap().push(input.clone());
                if input["name"] == "A pricing card-v2" {
                    bail!("composer failed");
                }
                Ok(json!({ "projectId": input["name"], "pending": true }))
            },
            VARIANTS_MAX_CONCURRENCY,
        )
        .await
        .unwrap();
        assert_eq!(result["prompt"], "A   pricing\ncard");
        assert_eq!((result["axis"].as_str(), result["count"].as_u64()), (Some("layout"), Some(3)));
        assert_eq!((result["withoutDesignSystem"].as_bool(), result["withoutDesignSystemReason"].as_str()), (Some(true), Some("sketch")));
        assert_eq!(result["variants"][0], json!({ "index": 0, "projectId": "A pricing card-v1", "pending": true, "image": null }));
        assert_eq!(result["variants"][1], json!({ "index": 1, "error": "composer failed" }));
        assert_eq!(result["variants"][2]["index"], 2);
        let inputs = inputs.lock().unwrap();
        let first = inputs.iter().find(|input| input["name"] == "A pricing card-v1").unwrap();
        assert_eq!(first["fresh"], true);
        assert_eq!(first["model"], "opus-5.5");
        assert_eq!(first["designSystem"], Value::Null);
        assert!(first["prompt"].as_str().unwrap().contains("This is variant 1 of 3. Vary the LAYOUT"));
    }

    #[tokio::test]
    async fn clamps_the_count_and_bounds_concurrency() {
        for (count, expected) in [(json!(10), 4), (json!(0), 3), (json!("2"), 2), (json!(-5), 1), (json!("x"), 3)] {
            let (active, peak) = (AtomicUsize::new(0), AtomicUsize::new(0));
            let (active_ref, peak_ref) = (&active, &peak);
            let result = generate_variants(
                &json!({ "prompt": "p", "count": count, "model": "sonnet-5" }),
                |input: Value| async move {
                    let now = active_ref.fetch_add(1, Ordering::SeqCst) + 1;
                    peak_ref.fetch_max(now, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    active_ref.fetch_sub(1, Ordering::SeqCst);
                    Ok(json!({ "model": input["model"] }))
                },
                VARIANTS_MAX_CONCURRENCY,
            )
            .await
            .unwrap();
            assert_eq!(result["variants"].as_array().unwrap().len(), expected, "{count}");
            assert!(peak.load(Ordering::SeqCst) <= VARIANTS_MAX_CONCURRENCY);
            assert_eq!(result["variants"][0]["model"], "sonnet-5");
            assert!(result.get("withoutDesignSystem").is_none());
        }
    }

    #[tokio::test]
    async fn validates_prompt_and_model_before_creating() {
        let refuse = |_input: Value| -> std::future::Ready<Result<Value>> { panic!("created") };
        assert_eq!(generate_variants(&json!({ "prompt": " " }), refuse, 3).await.unwrap_err().to_string(), "prompt is required");
        let error = generate_variants(&json!({ "prompt": "p", "model": "gpt-5" }), refuse, 3).await.unwrap_err().to_string();
        assert!(error.starts_with("Unknown model family \"gpt\""));
    }
}
