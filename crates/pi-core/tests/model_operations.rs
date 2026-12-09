use pi_core::*;
use serde_json::{Value, json};

fn classifier_context() -> Value {
    json!({
        "state": {"text": "Clear skies"},
        "images": [{"type": "image", "data": "cG5n", "mimeType": "image/png"}],
        "questions": {
            "weather": {"type": "choice", "instructions": "Choose weather", "criteria": {"sunny": "Clear skies"}},
            "quality": {"type": "score", "instructions": "Rate the image", "criteria": ["poor", "good"]},
            "outside": {"type": "bool", "instructions": "Is it outdoors?", "criteria": {"true": "Outside", "false": "Inside"}}
        }
    })
}

#[test]
fn classifier_maps_keep_question_label_answer_and_probability_order() {
    let context: ClassifierContext = serde_json::from_str(r#"{"state":{},"questions":{"z":{"type":"choice","instructions":"","criteria":{"z":"last","a":"first"}},"a":{"type":"score","instructions":"","criteria":["low","high"]}}}"#).unwrap();
    assert_eq!(
        context
            .questions
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["z", "a"]
    );
    let ClassifierQuestion::Choice { criteria, .. } = &context.questions["z"] else {
        panic!("choice")
    };
    assert_eq!(
        criteria.keys().map(String::as_str).collect::<Vec<_>>(),
        ["z", "a"]
    );
    let answers: ClassifierAnswers = serde_json::from_str(r#"{"z":{"type":"choice","choice":"z","confidence":0.9,"probabilities":{"z":0.9,"a":0.1}},"a":{"type":"bool","probability":0.8}}"#).unwrap();
    assert_eq!(
        answers.keys().map(String::as_str).collect::<Vec<_>>(),
        ["z", "a"]
    );
    let ClassifierAnswer::Choice { probabilities, .. } = &answers["z"] else {
        panic!("choice")
    };
    assert_eq!(
        probabilities.keys().map(String::as_str).collect::<Vec<_>>(),
        ["z", "a"]
    );
    let serialized = serde_json::to_value(answers).unwrap();
    assert_eq!(
        serialized
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["z", "a"]
    );
}

#[test]
fn classifier_context_round_trips_pi_question_and_image_blocks() {
    let value = classifier_context();
    let context: ClassifierContext = serde_json::from_value(value.clone()).unwrap();
    context.validate().unwrap();
    assert_eq!(context.images[0].mime_type, "image/png");
    assert_eq!(serde_json::to_value(context).unwrap(), value);
}

#[test]
fn classifier_context_rejects_malformed_questions_and_images() {
    for (field, replacement) in [
        ("state", json!([])),
        (
            "questions",
            json!({"q": {"type": "unknown", "instructions": "", "criteria": {}}}),
        ),
        ("images", json!([{"type": "text", "text": "not an image"}])),
    ] {
        let mut value = classifier_context();
        value[field] = replacement;
        assert!(serde_json::from_value::<ClassifierContext>(value).is_err());
    }
    for questions in [
        json!({}),
        json!({"q": {"type": "choice", "instructions": "", "criteria": {}}}),
        json!({"q": {"type": "score", "instructions": "", "criteria": []}}),
    ] {
        let context: ClassifierContext =
            serde_json::from_value(json!({"state": {}, "questions": questions})).unwrap();
        assert!(context.validate().is_err());
    }
}

#[test]
fn image_context_accepts_only_nonempty_text_and_image_input() {
    let context: ImagesContext = serde_json::from_value(json!({"input": [
        {"type": "text", "text": "Draw a tree"},
        {"type": "image", "data": "cG5n", "mimeType": "image/png"}
    ]}))
    .unwrap();
    context.validate().unwrap();
    assert!(ImagesContext { input: vec![] }.validate().is_err());
    let context: ImagesContext = serde_json::from_value(json!({"input": [
        {"type": "thinking", "thinking": "internal"}
    ]}))
    .unwrap();
    assert!(context.validate().is_err());
}

#[test]
fn specialized_model_metadata_round_trips_without_erasing_typed_base_fields() {
    let classifier_value = json!({
        "provider":"custom", "id":"judge", "name":"Judge", "api":"typesafe-system-one",
        "baseUrl":"https://classifier.test/v1", "input":["text","image"],
        "inputLimits":{"maxRequestBytes":4096,"images":{"maxPerRequest":2}},
        "cost":{"input":1.0,"output":0.0,"cacheRead":0.0,"cacheWrite":0.0},
        "contextWindow":64000, "headers":{"X-Model":"judge"},
        "compat":{"imageInput":"images"}
    });
    let classifier: ClassifierModelSpec = serde_json::from_value(classifier_value.clone()).unwrap();
    assert_eq!(classifier.context_window, 64_000);
    assert_eq!(classifier.headers["X-Model"], "judge");
    assert_eq!(
        classifier
            .input_limits
            .unwrap()
            .images
            .unwrap()
            .max_per_request,
        Some(2)
    );
    assert_eq!(serde_json::to_value(classifier).unwrap(), classifier_value);

    let image_value = json!({
        "provider":"custom", "id":"artist", "name":"Artist", "api":"openrouter-images",
        "baseUrl":"https://images.test/v1", "input":["text","image"],
        "inputLimits":{"images":{"resize":{"maxWidth":2048,"maxHeight":2048,"maxBytes":4000000,"jpegQuality":90}}},
        "output":["image","text"],
        "cost":{"input":1.0,"output":2.0,"cacheRead":0.0,"cacheWrite":0.0},
        "headers":{"X-Model":"artist"}
    });
    let image: ImageModelSpec = serde_json::from_value(image_value.clone()).unwrap();
    assert_eq!(image.headers["X-Model"], "artist");
    assert_eq!(
        image
            .input_limits
            .unwrap()
            .images
            .unwrap()
            .resize
            .unwrap()
            .max_width,
        Some(2048)
    );
    assert_eq!(serde_json::to_value(image).unwrap(), image_value);
}

#[test]
fn typed_catalog_keeps_chat_wire_and_discriminates_specialized_models() {
    let chat = ModelSpec::new("provider", "same", "Chat", "chat");
    assert!(serde_json::to_value(&chat).unwrap().get("type").is_none());
    for model in [
        AnyModelSpec::Chat(chat),
        AnyModelSpec::Classifier(ClassifierModelSpec::new(
            "provider",
            "same",
            "Judge",
            "classifier",
        )),
        AnyModelSpec::Image(ImageModelSpec::new("provider", "same", "Artist", "images")),
    ] {
        let value = serde_json::to_value(&model).unwrap();
        assert_eq!(
            value["type"],
            serde_json::to_value(model.model_type()).unwrap()
        );
        assert_eq!(
            serde_json::from_value::<AnyModelSpec>(value).unwrap(),
            model
        );
    }
}

#[test]
fn specialized_failures_use_pi_result_fields() {
    let result = ClassifierResult::failure(
        &ClassifierModelSpec::new("provider", "judge", "Judge", "classifier"),
        "cancelled".into(),
        ModelCallStopReason::Aborted,
        123,
    );
    assert_eq!(
        serde_json::to_value(result).unwrap(),
        json!({
            "api": "classifier", "provider": "provider", "model": "judge", "answers": {},
            "stopReason": "aborted", "errorMessage": "cancelled", "timestamp": 123
        })
    );
    let mut ok_result = ClassifierResult::failure(
        &ClassifierModelSpec::new("provider", "judge", "Judge", "classifier"),
        "unused".into(),
        ModelCallStopReason::Stop,
        123,
    );
    ok_result.error_message = None;
    ok_result.response_id = Some("resp-1".into());
    assert_eq!(
        serde_json::to_value(&ok_result).unwrap()["responseId"],
        json!("resp-1")
    );
    assert_eq!(
        serde_json::from_value::<ClassifierResult>(serde_json::to_value(&ok_result).unwrap())
            .unwrap(),
        ok_result
    );
    let result = ImagesResult::failure(
        &ImageModelSpec::new("provider", "artist", "Artist", "images"),
        "unavailable".into(),
        ModelCallStopReason::Error,
        456,
    );
    assert_eq!(
        serde_json::to_value(result).unwrap(),
        json!({
            "api": "images", "provider": "provider", "model": "artist", "output": [],
            "stopReason": "error", "errorMessage": "unavailable", "timestamp": 456
        })
    );
}
