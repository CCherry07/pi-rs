use pi_core::{
    ContentBlock, ImageContent, ImageModelSpec, ImagesContext, ImagesOptions, ModelCost,
    ModelInput, TextContent, Usage,
};
use pi_plugin::ProviderError;
use serde_json::{Value, json};

use super::invalid;

pub(super) struct ParsedImageOutcome {
    pub output: Vec<ContentBlock>,
    pub response_id: Option<String>,
    pub usage: Option<Usage>,
    pub error_message: Option<String>,
}

/// Payload for `openrouter-chat-images` (`POST {base}/chat/completions`).
pub(super) fn chat_payload(
    model: &ImageModelSpec,
    input: &ImagesContext,
    options: &ImagesOptions,
) -> Value {
    let content = input
        .input
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(json!({
                "type": "text",
                "text": text.text,
            })),
            ContentBlock::Image(image) => Some(json!({
                "type": "image_url",
                "image_url": {
                    "url": format!("data:{};base64,{}", image.mime_type, image.data),
                },
            })),
            _ => None,
        })
        .collect::<Vec<_>>();
    let modalities = if model.output.contains(&ModelInput::Text) {
        vec!["image", "text"]
    } else {
        vec!["image"]
    };
    let mut body = json!({
        "model": model.id,
        "messages": [{ "role": "user", "content": content }],
        "stream": false,
        "modalities": modalities,
    });
    let mut image_config = serde_json::Map::new();
    if let Some(aspect_ratio) = &options.aspect_ratio {
        image_config.insert("aspect_ratio".into(), json!(aspect_ratio));
    }
    if let Some(size) = &options.size {
        image_config.insert("image_size".into(), json!(size));
    }
    if !image_config.is_empty() {
        body["image_config"] = Value::Object(image_config);
    }
    body
}

/// Response parser for `openrouter-chat-images` (`POST {base}/chat/completions`).
pub(super) fn parse_chat_response(response: &Value, cost: &ModelCost) -> ParsedImageOutcome {
    let Some(body) = response.as_object() else {
        return ParsedImageOutcome {
            output: vec![],
            response_id: None,
            usage: None,
            error_message: Some("Provider returned an unexpected response".into()),
        };
    };
    let response_id = body
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned);
    let usage = parse_openrouter_image_usage(body.get("usage"), cost, false);

    let choice = body
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .and_then(Value::as_object);
    let Some(choice) = choice else {
        let message = parse_openrouter_error(body.get("error"))
            .unwrap_or_else(|| "Provider returned no choices".into());
        return ParsedImageOutcome {
            output: vec![],
            response_id,
            usage,
            error_message: Some(message),
        };
    };

    if let Some(err) = parse_openrouter_error(choice.get("error"))
        .or_else(|| parse_openrouter_error(body.get("error")))
    {
        return ParsedImageOutcome {
            output: vec![],
            response_id,
            usage,
            error_message: Some(err),
        };
    }

    if let Some(finish_reason) = choice
        .get("finish_reason")
        .and_then(Value::as_str)
        .filter(|reason| !reason.is_empty() && *reason != "stop" && *reason != "end")
    {
        let native_reason = choice
            .get("native_finish_reason")
            .and_then(Value::as_str)
            .filter(|native| !native.is_empty());
        let error_message = match native_reason {
            Some(native) if native != finish_reason => {
                format!("Provider finish_reason: {finish_reason} (native_finish_reason: {native})")
            }
            _ => format!("Provider finish_reason: {finish_reason}"),
        };
        return ParsedImageOutcome {
            output: vec![],
            response_id,
            usage,
            error_message: Some(error_message),
        };
    }

    let mut output = vec![];
    if let Some(message) = choice.get("message").and_then(Value::as_object) {
        if let Some(text) = message
            .get("content")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            output.push(ContentBlock::Text(TextContent {
                text: text.into(),
                text_signature: None,
            }));
        }
        for image in message
            .get("images")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some(url) = image.get("image_url").and_then(|val| {
                val.as_str()
                    .or_else(|| val.get("url").and_then(Value::as_str))
            }) else {
                continue;
            };
            if let Some(parsed) = parse_data_url(url) {
                output.push(ContentBlock::Image(parsed));
            }
        }
    }

    ParsedImageOutcome {
        output,
        response_id,
        usage,
        error_message: None,
    }
}

/// Payload for `openrouter-images` (`POST {base}/images`).
pub(super) fn endpoint_payload(
    model: &ImageModelSpec,
    input: &ImagesContext,
    options: &ImagesOptions,
) -> Result<Value, ProviderError> {
    let mut prompt_parts = Vec::new();
    let mut input_references = Vec::new();
    for block in &input.input {
        match block {
            ContentBlock::Text(text) => prompt_parts.push(text.text.as_str()),
            ContentBlock::Image(image) => {
                input_references.push(json!({
                    "type": "image_url",
                    "image_url": {
                        "url": format!("data:{};base64,{}", image.mime_type, image.data),
                    },
                }));
            }
            _ => {}
        }
    }
    let prompt = prompt_parts.join("\n\n");
    let prompt = prompt.trim();
    if prompt.is_empty() {
        return Err(invalid("Image generation request requires a text prompt"));
    }
    let mut body = json!({
        "model": model.id,
        "prompt": prompt,
        "response_format": "b64_json",
    });
    if let Some(aspect_ratio) = &options.aspect_ratio {
        body["aspect_ratio"] = json!(aspect_ratio);
    }
    if let Some(size) = &options.size {
        body["resolution"] = json!(size);
    }
    if !input_references.is_empty() {
        body["input_references"] = Value::Array(input_references);
    }
    Ok(body)
}

/// Response parser for `openrouter-images` (`POST {base}/images`).
pub(super) fn parse_endpoint_response(response: &Value, cost: &ModelCost) -> ParsedImageOutcome {
    let Some(body) = response.as_object() else {
        return ParsedImageOutcome {
            output: vec![],
            response_id: None,
            usage: None,
            error_message: Some("Provider returned an unexpected response".into()),
        };
    };
    let usage = parse_openrouter_image_usage(body.get("usage"), cost, true);
    if let Some(error) = parse_openrouter_error(body.get("error")) {
        return ParsedImageOutcome {
            output: vec![],
            response_id: None,
            usage,
            error_message: Some(error),
        };
    }
    let Some(data) = body
        .get("data")
        .and_then(Value::as_array)
        .filter(|items| !items.is_empty())
    else {
        return ParsedImageOutcome {
            output: vec![],
            response_id: None,
            usage,
            error_message: Some("Provider returned no images".into()),
        };
    };

    let mut output = Vec::new();
    for item in data {
        let Some(item_obj) = item.as_object() else {
            continue;
        };
        let Some(b64_json) = item_obj
            .get("b64_json")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if let Some(parsed) = parse_data_url(b64_json) {
            output.push(ContentBlock::Image(parsed));
            continue;
        }
        let mime_type = item_obj
            .get("media_type")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some(mime_type) = mime_type else {
            return ParsedImageOutcome {
                output: vec![],
                response_id: None,
                usage,
                error_message: Some("Provider returned an image without a media type".into()),
            };
        };
        output.push(ContentBlock::Image(ImageContent {
            data: b64_json.to_owned(),
            mime_type: mime_type.to_owned(),
        }));
    }

    if output.is_empty() {
        return ParsedImageOutcome {
            output: vec![],
            response_id: None,
            usage,
            error_message: Some("Provider returned no inline image data".into()),
        };
    }

    ParsedImageOutcome {
        output,
        response_id: None,
        usage,
        error_message: None,
    }
}

pub(super) fn parse_data_url(url: &str) -> Option<ImageContent> {
    let (mime, data) = url
        .strip_prefix("data:")
        .and_then(|rest| rest.split_once(";base64,"))
        .filter(|(mime, data)| !mime.is_empty() && !data.is_empty() && !mime.contains(';'))?;
    Some(ImageContent {
        data: data.into(),
        mime_type: mime.into(),
    })
}

pub(super) fn parse_openrouter_error(value: Option<&Value>) -> Option<String> {
    let record = value?.as_object()?;
    if let Some(message) = record
        .get("message")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(message.to_owned());
    }
    let code = match record.get("code") {
        Some(Value::String(s)) => Some(s.trim().to_owned()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    };
    code.filter(|c| !c.is_empty())
        .map(|code| format!("Provider error ({code})"))
}

pub(super) fn apply_openrouter_reported_cost(
    usage: &mut Usage,
    raw_usage: Option<&Value>,
    allow_direct_without_byok: bool,
) {
    let Some(record) = raw_usage.and_then(Value::as_object) else {
        return;
    };
    let Some(reported_cost) = valid_cost(record.get("cost")) else {
        return;
    };
    if let Some(is_byok) = record.get("is_byok").and_then(Value::as_bool) {
        if !is_byok {
            usage.cost.total = reported_cost;
            usage.cost.total_from_provider = Some(true);
            return;
        }
        let Some(details) = record.get("cost_details").and_then(Value::as_object) else {
            return;
        };
        let upstream_cost = match details.get("upstream_inference_cost") {
            Some(Value::Null) => {
                let prompt = valid_cost(details.get("upstream_inference_prompt_cost"));
                let completions = valid_cost(details.get("upstream_inference_completions_cost"));
                prompt.zip(completions).map(|(p, c)| p + c)
            }
            other => valid_cost(other),
        };
        if let Some(upstream_cost) = upstream_cost {
            usage.cost.total = reported_cost + upstream_cost;
            usage.cost.total_from_provider = Some(true);
        }
    } else if allow_direct_without_byok {
        usage.cost.total = reported_cost;
        usage.cost.total_from_provider = Some(true);
    }
}

pub(super) fn parse_openrouter_image_usage(
    value: Option<&Value>,
    cost: &ModelCost,
    allow_direct_without_byok: bool,
) -> Option<Usage> {
    let record = value?.as_object()?;
    let prompt = super::count(record.get("prompt_tokens"));
    let output = super::count(record.get("completion_tokens"));
    let prompt_details = record.get("prompt_tokens_details");
    let cache_write = super::count(prompt_details.and_then(|d| d.get("cache_write_tokens")));
    let reported_cached = super::count(prompt_details.and_then(|d| d.get("cached_tokens")));
    let cache_read = if cache_write > 0 {
        reported_cached.saturating_sub(cache_write)
    } else {
        reported_cached
    };
    let input = prompt
        .saturating_sub(cache_read)
        .saturating_sub(cache_write);
    let completion_details = record.get("completion_tokens_details");
    let reasoning = Some(super::count(
        completion_details.and_then(|d| d.get("reasoning_tokens")),
    ));
    let image_output = optional_u64(completion_details.and_then(|d| d.get("image_tokens")));
    let computed_total = input
        .saturating_add(output)
        .saturating_add(cache_read)
        .saturating_add(cache_write);
    let total_tokens = computed_total.max(super::count(record.get("total_tokens")));
    let mut usage = Usage {
        input,
        output,
        cache_read,
        cache_write,
        reasoning,
        image_output,
        total_tokens,
        ..Usage::default()
    };
    usage.cost = cost.calculate(&usage);
    apply_openrouter_reported_cost(&mut usage, value, allow_direct_without_byok);
    Some(usage)
}

fn valid_cost(value: Option<&Value>) -> Option<f64> {
    value
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite() && *n >= 0.0)
}

fn optional_u64(value: Option<&Value>) -> Option<u64> {
    if let Some(n) = value.and_then(Value::as_u64) {
        return Some(n);
    }
    valid_cost(value).map(|n| n as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_images_extract_inline_content_options_errors_and_split_image_usage() {
        let model =
            ImageModelSpec::new("openrouter", "painter", "Painter", "openrouter-chat-images");
        let input = ImagesContext {
            input: vec![ContentBlock::Text(TextContent::new("a red fox"))],
        };
        let options = ImagesOptions {
            aspect_ratio: Some("16:9".into()),
            size: Some("2K".into()),
            ..ImagesOptions::default()
        };
        let req = chat_payload(&model, &input, &options);
        assert_eq!(
            req["image_config"],
            json!({ "aspect_ratio": "16:9", "image_size": "2K" })
        );

        let cost = ModelCost {
            input: 1.0,
            output: 2.0,
            cache_read: 0.1,
            cache_write: 0.2,
            image_output: Some(20.0),
            tiers: vec![],
        };
        let response = json!({
            "id": "chat-img-1",
            "choices": [{
                "finish_reason": "stop",
                "message": {
                    "content": "done",
                    "images": [
                        { "image_url": { "url": "data:image/png;base64,cG5n" } },
                        { "image_url": "https://example.test/remote.png" },
                        { "image_url": "data:image/jpeg;base64,anBlZw==" }
                    ]
                }
            }],
            "usage": {
                "prompt_tokens": 100,
                "completion_tokens": 50,
                "prompt_tokens_details": { "cached_tokens": 40, "cache_write_tokens": 10 },
                "completion_tokens_details": { "reasoning_tokens": 15, "image_tokens": 30 }
            }
        });
        let parsed = parse_chat_response(&response, &cost);
        assert!(parsed.error_message.is_none());
        assert_eq!(parsed.response_id.as_deref(), Some("chat-img-1"));
        assert_eq!(parsed.output.len(), 3);
        let usage = parsed.usage.unwrap();
        assert_eq!(usage.reasoning, Some(15));
        assert_eq!(usage.image_output, Some(30));
        // 30 image tokens @ 20/M + 20 text/reasoning tokens @ 2/M = 640e-6; input 60 @ 1/M + cache 30 @ 0.1/M + write 10 @ 0.2/M = 65e-6 => 705e-6
        assert!((usage.cost.total - 0.000705).abs() < 1e-12);

        let err_finish = parse_chat_response(
            &json!({
                "choices": [{ "finish_reason": "error", "native_finish_reason": "IMAGE_SAFETY", "message": {} }],
                "usage": { "prompt_tokens": 10, "completion_tokens": 0, "cost": 0.04, "is_byok": false }
            }),
            &cost,
        );
        assert_eq!(
            err_finish.error_message.as_deref(),
            Some("Provider finish_reason: error (native_finish_reason: IMAGE_SAFETY)")
        );
        assert_eq!(err_finish.usage.unwrap().cost.total, 0.04);
    }

    #[test]
    fn endpoint_images_build_post_images_payload_and_require_media_type() {
        let mut model = ImageModelSpec::new("openrouter", "flux", "Flux", "openrouter-images");
        model.input = vec![ModelInput::Text, ModelInput::Image];
        let input = ImagesContext {
            input: vec![
                ContentBlock::Text(TextContent::new("first line")),
                ContentBlock::Image(ImageContent {
                    data: "cG5n".into(),
                    mime_type: "image/png".into(),
                }),
                ContentBlock::Text(TextContent::new("second line")),
            ],
        };
        let options = ImagesOptions {
            aspect_ratio: Some("4:3".into()),
            size: Some("4K".into()),
            ..ImagesOptions::default()
        };
        let payload = endpoint_payload(&model, &input, &options).unwrap();
        assert_eq!(payload["prompt"], "first line\n\nsecond line");
        assert_eq!(payload["response_format"], "b64_json");
        assert_eq!(payload["aspect_ratio"], "4:3");
        assert_eq!(payload["resolution"], "4K");
        assert_eq!(
            payload["input_references"],
            json!([{ "type": "image_url", "image_url": { "url": "data:image/png;base64,cG5n" } }])
        );

        let ok = parse_endpoint_response(
            &json!({
                "data": [{ "b64_json": "cG5n", "media_type": "image/png" }],
                "usage": { "prompt_tokens": 12, "completion_tokens": 100, "cost": 0.08 }
            }),
            &ModelCost::default(),
        );
        assert!(ok.error_message.is_none());
        assert_eq!(ok.output.len(), 1);
        let usage = ok.usage.unwrap();
        assert_eq!(usage.cost.total, 0.08);
        assert_eq!(usage.cost.total_from_provider, Some(true));

        let missing_mime = parse_endpoint_response(
            &json!({ "data": [{ "b64_json": "cG5n" }] }),
            &ModelCost::default(),
        );
        assert_eq!(
            missing_mime.error_message.as_deref(),
            Some("Provider returned an image without a media type")
        );
    }
}
