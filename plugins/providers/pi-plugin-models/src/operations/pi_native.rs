//! Canonical `pi-decision` (`POST {base}/decision`) and `pi-image` (`POST {base}/image`)
//! protocols, matching `legacy/pi/packages/ai/src/api/{pi-decision,pi-image,json-request}.ts`.

use pi_core::{
    ClassifierAnswer, ClassifierAnswers, ClassifierContext, ClassifierModelSpec, ClassifierOptions,
    ClassifierQuestion, ContentBlock, ImageContent, ImageModelSpec, ImagesContext, ImagesOptions,
    ModelCost, ModelInput, TextContent, Usage, UsageCost,
};
use pi_plugin::ProviderError;
use serde_json::{Value, json};

use super::invalid;

pub(super) fn decision_payload(
    model: &ClassifierModelSpec,
    input: &ClassifierContext,
    options: &ClassifierOptions,
) -> Result<Value, ProviderError> {
    if !input.images.is_empty() && !model.input.contains(&ModelInput::Image) {
        return Err(invalid(format!(
            "Pi Decision model {} does not support image input",
            model.id
        )));
    }
    let mut context = json!({
        "state": input.state,
        "questions": input.questions,
    });
    if !input.images.is_empty() {
        let images = input
            .images
            .iter()
            .map(|img| ContentBlock::Image(img.clone()))
            .collect::<Vec<_>>();
        context["images"] = serde_json::to_value(images).map_err(|e| invalid(e.to_string()))?;
    }
    let mut body = json!({
        "model": model.id,
        "context": context,
    });
    if let Some(session_id) = &options.session_id {
        body["options"] = json!({ "sessionId": session_id });
    }
    Ok(body)
}

pub(super) fn parse_decision_response(
    body: &Value,
    context: &ClassifierContext,
) -> Result<ClassifierAnswers, ProviderError> {
    let record = body
        .as_object()
        .ok_or_else(|| invalid("Pi Decision returned an unexpected response"))?;
    let raw_answers = record
        .get("answers")
        .and_then(Value::as_object)
        .ok_or_else(|| invalid("Pi Decision returned an unexpected response"))?;
    let mut answers = ClassifierAnswers::with_capacity(context.questions.len());
    for (id, question) in &context.questions {
        let Some(answer) = raw_answers.get(id) else {
            return Err(invalid(format!(
                "Pi Decision did not return an answer for {id}"
            )));
        };
        answers.insert(id.clone(), parse_decision_answer(id, question, answer)?);
    }
    Ok(answers)
}

fn parse_decision_answer(
    id: &str,
    question: &ClassifierQuestion,
    answer: &Value,
) -> Result<ClassifierAnswer, ProviderError> {
    let record = answer
        .as_object()
        .ok_or_else(|| invalid(format!("Pi Decision returned an invalid answer for {id}")))?;
    match question {
        ClassifierQuestion::Choice { criteria, .. } => {
            if record.get("type").and_then(Value::as_str) != Some("choice") {
                return Err(invalid(format!(
                    "Pi Decision did not return a choice answer for {id}"
                )));
            }
            let Some(choice) = record.get("choice").and_then(Value::as_str) else {
                return Err(invalid(format!(
                    "Pi Decision did not return a choice answer for {id}"
                )));
            };
            if !criteria.contains_key(choice) {
                return Err(invalid(format!(
                    "Pi Decision returned unknown choice \"{choice}\" for {id}"
                )));
            }
            let raw_probs = record
                .get("probabilities")
                .and_then(Value::as_object)
                .ok_or_else(|| {
                    invalid(format!(
                        "Pi Decision returned invalid probabilities for {id}"
                    ))
                })?;
            let probabilities = raw_probs
                .iter()
                .map(|(label, prob)| {
                    if !criteria.contains_key(label) {
                        return Err(invalid(format!(
                            "Pi Decision returned unknown choice \"{label}\" in probabilities for {id}"
                        )));
                    }
                    let p =
                        required_unit_interval(Some(prob), &format!("probability for {id}.{label}"))?;
                    Ok((label.clone(), p))
                })
                .collect::<Result<_, ProviderError>>()?;
            let confidence =
                required_unit_interval(record.get("confidence"), &format!("confidence for {id}"))?;
            Ok(ClassifierAnswer::Choice {
                choice: choice.to_owned(),
                probabilities,
                confidence,
            })
        }
        ClassifierQuestion::Score { criteria, .. } => {
            if record.get("type").and_then(Value::as_str) != Some("score") {
                return Err(invalid(format!(
                    "Pi Decision did not return a score answer for {id}"
                )));
            }
            let score = required_number(record.get("score"), &format!("score for {id}"))?;
            let max_score = criteria.len().saturating_sub(1) as f64;
            if score < 0.0 || score > max_score {
                return Err(invalid(format!(
                    "Pi Decision returned out-of-range score for {id}: {score}"
                )));
            }
            let confidence =
                required_unit_interval(record.get("confidence"), &format!("confidence for {id}"))?;
            Ok(ClassifierAnswer::Score { score, confidence })
        }
        ClassifierQuestion::Bool { .. } => {
            if record.get("type").and_then(Value::as_str) != Some("bool") {
                return Err(invalid(format!(
                    "Pi Decision did not return a bool answer for {id}"
                )));
            }
            let probability = required_unit_interval(
                record.get("probability"),
                &format!("probability for {id}"),
            )?;
            Ok(ClassifierAnswer::Bool { probability })
        }
    }
}

pub(super) fn image_payload(
    model: &ImageModelSpec,
    input: &ImagesContext,
    options: &ImagesOptions,
) -> Result<Value, ProviderError> {
    let has_input_images = input
        .input
        .iter()
        .any(|block| matches!(block, ContentBlock::Image(_)));
    if has_input_images && !model.input.contains(&ModelInput::Image) {
        return Err(invalid(format!(
            "Pi Image model {} does not support image input",
            model.id
        )));
    }
    let mut body = json!({
        "model": model.id,
        "context": { "input": input.input },
    });
    if !options.is_empty() {
        body["options"] = serde_json::to_value(options).map_err(|e| invalid(e.to_string()))?;
    }
    Ok(body)
}

pub(super) fn parse_image_response(body: &Value) -> Result<Vec<ContentBlock>, ProviderError> {
    let record = body
        .as_object()
        .ok_or_else(|| invalid("Pi Image returned an unexpected response"))?;
    let items = record
        .get("output")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("Pi Image returned an unexpected response"))?;
    let mut output = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let Some(item_obj) = item.as_object() else {
            return Err(invalid(format!(
                "Pi Image returned an invalid output block at index {index}"
            )));
        };
        match item_obj.get("type").and_then(Value::as_str) {
            Some("text") => {
                let Some(text) = item_obj.get("text").and_then(Value::as_str) else {
                    return Err(invalid(format!(
                        "Pi Image returned an invalid text block at index {index}"
                    )));
                };
                output.push(ContentBlock::Text(TextContent {
                    text: text.to_owned(),
                    text_signature: None,
                }));
            }
            Some("image") => {
                let data = item_obj
                    .get("data")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty());
                let mime = item_obj
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty());
                let (Some(data), Some(mime_type)) = (data, mime) else {
                    return Err(invalid(format!(
                        "Pi Image returned an invalid image block at index {index}"
                    )));
                };
                output.push(ContentBlock::Image(ImageContent {
                    data: data.to_owned(),
                    mime_type: mime_type.to_owned(),
                }));
            }
            _ => {
                return Err(invalid(format!(
                    "Pi Image returned an unknown output block type at index {index}"
                )));
            }
        }
    }
    Ok(output)
}

pub(super) fn parse_pi_usage(value: Option<&Value>, cost: &ModelCost) -> Option<Usage> {
    let record = value?.as_object()?;
    let has_tokens = record.get("input").is_some_and(Value::is_number)
        || record.get("output").is_some_and(Value::is_number);
    let raw_cost = record.get("cost").and_then(Value::as_object);
    let has_provider_cost = raw_cost
        .and_then(|c| c.get("total"))
        .and_then(Value::as_f64)
        .is_some_and(f64::is_finite);
    if !has_tokens && !has_provider_cost {
        return None;
    }
    let input = finite_u64(record.get("input")).unwrap_or(0);
    let output = finite_u64(record.get("output")).unwrap_or(0);
    let cache_read = finite_u64(record.get("cacheRead")).unwrap_or(0);
    let cache_write = finite_u64(record.get("cacheWrite")).unwrap_or(0);
    let total_tokens = finite_u64(record.get("totalTokens")).unwrap_or_else(|| {
        input
            .saturating_add(output)
            .saturating_add(cache_read)
            .saturating_add(cache_write)
    });
    let mut usage = Usage {
        input,
        output,
        cache_read,
        cache_write,
        cache_write_1h: None,
        reasoning: finite_u64(record.get("reasoning")),
        image_output: finite_u64(record.get("imageOutput")),
        total_tokens,
        cost: UsageCost::default(),
    };
    if has_provider_cost && let Some(raw_cost) = raw_cost {
        usage.cost = UsageCost {
            total_from_provider: raw_cost.get("totalFromProvider").and_then(Value::as_bool),
            input: finite_non_negative_f64(raw_cost.get("input")).unwrap_or(0.0),
            output: finite_non_negative_f64(raw_cost.get("output")).unwrap_or(0.0),
            cache_read: finite_non_negative_f64(raw_cost.get("cacheRead")).unwrap_or(0.0),
            cache_write: finite_non_negative_f64(raw_cost.get("cacheWrite")).unwrap_or(0.0),
            total: finite_non_negative_f64(raw_cost.get("total")).unwrap_or(0.0),
        };
    } else {
        usage.cost = cost.calculate(&usage);
    }
    Some(usage)
}

fn required_number(value: Option<&Value>, field: &str) -> Result<f64, ProviderError> {
    value
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite())
        .ok_or_else(|| invalid(format!("Pi Decision returned an invalid {field}")))
}

fn required_unit_interval(value: Option<&Value>, field: &str) -> Result<f64, ProviderError> {
    let num = required_number(value, field)?;
    if !(0.0..=1.0).contains(&num) {
        return Err(invalid(format!(
            "Pi Decision returned out-of-range {field}: {num}"
        )));
    }
    Ok(num)
}

fn finite_non_negative_f64(value: Option<&Value>) -> Option<f64> {
    value
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite() && *n >= 0.0)
}

fn finite_u64(value: Option<&Value>) -> Option<u64> {
    if let Some(n) = value.and_then(Value::as_u64) {
        return Some(n);
    }
    finite_non_negative_f64(value).map(|n| n as u64)
}
