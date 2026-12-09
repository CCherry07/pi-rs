use super::*;
use async_trait::async_trait;
use pi_core::{AbortHandle, AnyModelSpec, ModelType};
use pi_plugin::{ProviderAvailability, RegistriesBuilder};
use pi_provider::{
    CredentialKind, CredentialSource, HttpResponse, ProviderCredential, TransportError,
};
use serde_json::json;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

struct RotatingSource {
    value: Mutex<ProviderCredential>,
    calls: AtomicUsize,
}
#[async_trait]
impl CredentialSource for RotatingSource {
    async fn resolve(&self, _: &AbortSignal) -> Result<Option<ProviderCredential>, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(Some(self.value.lock().unwrap().clone()))
    }
}
type CapturedRequest = (String, BTreeMap<String, String>, Value);

#[derive(Default)]
struct Transport {
    calls: Mutex<Vec<CapturedRequest>>,
}
#[async_trait]
impl HttpTransport for Transport {
    async fn post_json(
        &self,
        url: &str,
        headers: &BTreeMap<String, String>,
        body: &std::sync::Arc<serde_json::value::RawValue>,
        _: AbortSignal,
    ) -> Result<HttpResponse, TransportError> {
        self.calls.lock().unwrap().push((
            url.into(),
            headers.clone(),
            serde_json::from_slice(body.get().as_bytes()).unwrap(),
        ));
        let body = json!({"answers":{},"usage":{"input_tokens":100,"output_tokens":20}})
            .to_string()
            .into_bytes();
        Ok(HttpResponse {
            status: 200,
            content_type: Some("application/json".into()),
            headers: vec![],
            body: Box::pin(futures::stream::once(async move { Ok(body) })),
        })
    }
}
fn credential(secret: &str, kind: CredentialKind) -> ProviderCredential {
    ProviderCredential {
        secret: secret.into(),
        kind,
        metadata: BTreeMap::new(),
    }
}

#[tokio::test]
async fn specialized_auth_header_resolves_source_per_request_and_preserves_billed_failures() {
    let directory = tempfile::tempdir().unwrap();
    let source = Arc::new(RotatingSource {
        value: Mutex::new(credential("first", CredentialKind::ApiKey)),
        calls: AtomicUsize::new(0),
    });
    let transport = Arc::new(Transport::default());
    std::fs::write(directory.path().join("models.json"), json!({"providers":{"typesafe":{"authHeader":true,"headers":{"Authorization":"provider-header-must-not-win"}}}}).to_string()).unwrap();
    let options=crate::ModelsPluginOptions::new(directory.path().join("models.json"))
        .base_provider_config("typesafe",json!({"baseUrl":"http://fixture","api":"typesafe-system-one","models":[{"type":"classifier","id":"judge","cost":{"input":1,"output":2,"cacheRead":0,"cacheWrite":0}}]}))
        .credential_source("typesafe",source.clone(),true);
    let plugin = crate::ModelsPlugin::load_with_transport(options, transport.clone()).unwrap();
    let (_, _, registries) = RegistriesBuilder::new()
        .register_plugin_sets(vec![], vec![Arc::new(plugin)])
        .unwrap();
    let runtime = registries.model_runtime();
    assert!(runtime.models().is_empty());
    let models = runtime.available_models_of_type(ModelType::Classifier, None);
    assert_eq!(models.len(), 1);
    assert_eq!(source.calls.load(Ordering::SeqCst), 0);
    let AnyModelSpec::Classifier(model) = models[0].clone() else {
        panic!()
    };
    let request: ClassifierContext=serde_json::from_value(json!({"state":{},"questions":{"q":{"type":"bool","instructions":"approve?","criteria":{"true":"yes","false":"no"}}}})).unwrap();
    let provider = registries.provider(&model.provider).unwrap();
    for secret in ["first", "second"] {
        source.value.lock().unwrap().secret = secret.into();
        let result = provider
            .classify(
                model.clone(),
                request.clone(),
                pi_core::ClassifierOptions::default(),
                ProviderCallContext::without_plugins(model.provider.clone(), model.id.clone()),
                AbortHandle::new().1,
            )
            .await
            .unwrap();
        assert_eq!(result.stop_reason, ModelCallStopReason::Error);
        assert!(
            result
                .error_message
                .unwrap()
                .contains("did not return an answer")
        );
        assert_eq!(result.usage.unwrap().total_tokens, 120);
        assert_eq!(
            transport
                .calls
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .1
                .get("Authorization"),
            Some(&format!("Bearer {secret}"))
        );
    }
    assert_eq!(source.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn openai_decisions_does_not_send_oauth_tokens() {
    let directory = tempfile::tempdir().unwrap();
    let source = Arc::new(RotatingSource {
        value: Mutex::new(credential("oauth-token", CredentialKind::OAuth)),
        calls: AtomicUsize::new(0),
    });
    let transport = Arc::new(Transport::default());
    let options=crate::ModelsPluginOptions::new(directory.path().join("models.json"))
        .base_provider_config("openai",json!({"baseUrl":"http://fixture","api":"openai-decisions","models":[{"type":"classifier","id":"judge"}]}))
        .credential_source("openai",source,false);
    let plugin = crate::ModelsPlugin::load_with_transport(options, transport.clone()).unwrap();
    let (_, _, registries) = RegistriesBuilder::new()
        .register_plugin_sets(vec![], vec![Arc::new(plugin)])
        .unwrap();
    let model = registries
        .model_runtime()
        .model_of_type(ModelType::Classifier, &"openai".into(), &"judge".into())
        .unwrap();
    let provider = registries.provider(&"openai".into()).unwrap();
    assert_eq!(
        provider.model_availability(&model),
        ProviderAvailability::MissingCredentials
    );
    let AnyModelSpec::Classifier(model) = model else {
        panic!()
    };
    let request: ClassifierContext=serde_json::from_value(json!({"state":{},"questions":{"q":{"type":"bool","instructions":"approve?","criteria":{"true":"yes","false":"no"}}}})).unwrap();
    let result = provider
        .classify(
            model,
            request,
            pi_core::ClassifierOptions::default(),
            ProviderCallContext::without_plugins("openai".into(), "judge".into()),
            AbortHandle::new().1,
        )
        .await;
    assert!(result.unwrap_err().to_string().contains("OAuth"));
    assert!(transport.calls.lock().unwrap().is_empty());
}

#[derive(Default)]
struct LlamaTransport {
    headers: Mutex<Vec<BTreeMap<String, String>>>,
}

#[async_trait]
impl HttpTransport for LlamaTransport {
    async fn post_json(
        &self,
        url: &str,
        headers: &BTreeMap<String, String>,
        body: &std::sync::Arc<serde_json::value::RawValue>,
        _: AbortSignal,
    ) -> Result<HttpResponse, TransportError> {
        self.headers.lock().unwrap().push(headers.clone());
        let body: Value = serde_json::from_slice(body.get().as_bytes()).unwrap();
        let response = if url.ends_with("/tokenize") {
            json!({"tokens":body["content"].as_str().unwrap().chars().map(|c| c as u32).collect::<Vec<_>>()})
        } else if url.ends_with("/apply-template") {
            json!({"prompt":"Judge the state"})
        } else {
            assert!(url.ends_with("/completion"));
            json!({"completion_probabilities":[{"top_logprobs":[{"id":65,"logprob":-0.1},{"id":66,"logprob":-2.0}]}]})
        };
        Ok(HttpResponse {
            status: 200,
            content_type: Some("application/json".into()),
            headers: vec![],
            body: Box::pin(futures::stream::once(async move {
                Ok(response.to_string().into_bytes())
            })),
        })
    }
}

#[tokio::test]
async fn llama_catalog_and_requests_allow_optional_authentication() {
    for key in [None, Some("local-key")] {
        let directory = tempfile::tempdir().unwrap();
        let mut options=crate::ModelsPluginOptions::new(directory.path().join("models.json"))
            .base_provider_config("local",json!({"baseUrl":"http://127.0.0.1:8080/v1","api":"llama-cpp-classify","models":[{"type":"classifier","id":"unauthenticated-local"}]}));
        if let Some(key) = key {
            options = options.runtime_api_key("local", key);
        }
        let transport = Arc::new(LlamaTransport::default());
        let plugin = crate::ModelsPlugin::load_with_transport(options, transport.clone()).unwrap();
        let (_, _, registries) = RegistriesBuilder::new()
            .register_plugin_sets(vec![], vec![Arc::new(plugin)])
            .unwrap();
        let available = registries
            .model_runtime()
            .available_models_of_type(ModelType::Classifier, Some(&"local".into()));
        assert_eq!(available.len(), 1);
        let AnyModelSpec::Classifier(model) = available[0].clone() else {
            panic!()
        };
        let request=serde_json::from_value(json!({"state":{},"questions":{"q":{"type":"choice","instructions":"Choose","criteria":{"accept":"yes","reject":"no"}}}})).unwrap();
        let result = registries
            .provider(&model.provider)
            .unwrap()
            .classify(
                model,
                request,
                pi_core::ClassifierOptions::default(),
                ProviderCallContext::without_plugins(
                    "local".into(),
                    "unauthenticated-local".into(),
                ),
                AbortHandle::new().1,
            )
            .await
            .unwrap();
        assert_eq!(
            result.stop_reason,
            ModelCallStopReason::Stop,
            "{:?}",
            result.error_message
        );
        assert!(
            matches!(&result.answers["q"],pi_core::ClassifierAnswer::Choice {choice,..} if choice=="accept")
        );
        let captured = transport.headers.lock().unwrap();
        assert!(!captured.is_empty());
        for headers in captured.iter() {
            assert_eq!(
                headers.get("Authorization"),
                key.map(|key| format!("Bearer {key}")).as_ref()
            );
        }
    }
}

struct CapturedProtocolRequest {
    url: String,
    body: Value,
    max_retries: Option<u32>,
    no_retry_statuses: Vec<u16>,
}

#[derive(Default)]
struct ProtocolCaptureTransport {
    requests: Mutex<Vec<CapturedProtocolRequest>>,
}

#[async_trait]
impl HttpTransport for ProtocolCaptureTransport {
    async fn post_json(
        &self,
        url: &str,
        headers: &BTreeMap<String, String>,
        body: &std::sync::Arc<serde_json::value::RawValue>,
        signal: AbortSignal,
    ) -> Result<HttpResponse, TransportError> {
        self.post_json_with_retry_override(
            url,
            headers,
            body,
            pi_provider::TransportRetryOverride::default(),
            signal,
        )
        .await
    }

    async fn post_json_with_retry_override(
        &self,
        url: &str,
        _headers: &BTreeMap<String, String>,
        body: &std::sync::Arc<serde_json::value::RawValue>,
        retry_override: pi_provider::TransportRetryOverride<'_>,
        _signal: AbortSignal,
    ) -> Result<HttpResponse, TransportError> {
        let parsed: Value = serde_json::from_slice(body.get().as_bytes()).unwrap();
        self.requests.lock().unwrap().push(CapturedProtocolRequest {
            url: url.to_owned(),
            body: parsed,
            max_retries: retry_override.max_retries,
            no_retry_statuses: retry_override.no_retry_statuses.to_vec(),
        });
        let (status, response) = if url.ends_with("/decision") {
            (
                200,
                json!({
                    "responseId": "rad-dec-1",
                    "answers": { "q": { "type": "bool", "probability": 0.75 } },
                    "usage": { "input": 50, "output": 10, "reasoning": 4, "cost": { "total": 0.012, "totalFromProvider": true } }
                }),
            )
        } else if url.ends_with("/image") {
            (
                200,
                json!({
                    "responseId": "rad-img-1",
                    "output": [
                        { "type": "text", "text": "rendered" },
                        { "type": "image", "data": "cG5n", "mimeType": "image/png" }
                    ],
                    "usage": { "input": 20, "output": 100, "imageOutput": 80, "reasoning": 20 }
                }),
            )
        } else if url.ends_with("/systemone") {
            (
                200,
                json!({
                    "id": "or-gen-99",
                    "answers": { "q": { "type": "noul", "noul": 0.9 } },
                    "usage": {
                        "input_tokens": 100,
                        "output_tokens": 10,
                        "input_tokens_details": { "cached_tokens": 40, "cache_write_tokens": 10 },
                        "cost": 0.0025,
                        "is_byok": true,
                        "cost_details": { "upstream_inference_cost": 0.0075 }
                    }
                }),
            )
        } else if url.ends_with("/decisions") {
            (504, json!({ "error": { "message": "gateway timeout" } }))
        } else {
            assert!(url.ends_with("/images"), "{url}");
            (
                200,
                json!({
                    "data": [{ "b64_json": "cG5n", "media_type": "image/png" }],
                    "usage": { "prompt_tokens": 10, "completion_tokens": 20, "cost": 0.05 }
                }),
            )
        };
        Ok(HttpResponse {
            status,
            content_type: Some("application/json".into()),
            headers: vec![],
            body: Box::pin(futures::stream::once(async move {
                Ok(response.to_string().into_bytes())
            })),
        })
    }
}

#[tokio::test]
async fn pi_native_openrouter_and_retry_overrides_match_upstream_contracts() {
    let directory = tempfile::tempdir().unwrap();
    let transport = Arc::new(ProtocolCaptureTransport::default());
    let options = crate::ModelsPluginOptions::new(directory.path().join("models.json"))
        .base_provider_config(
            "radius",
            json!({
                "baseUrl": "https://radius.example/v1",
                "models": [
                    { "type": "classifier", "id": "fast-judge", "api": "pi-decision" },
                    { "type": "image", "id": "fast-painter", "api": "pi-image", "input": ["text", "image"], "cost": { "input": 1.0, "output": 2.0, "cacheRead": 0.0, "cacheWrite": 0.0, "imageOutput": 20.0 } }
                ]
            }),
        )
        .base_provider_config(
            "openrouter",
            json!({
                "baseUrl": "https://openrouter.ai/api/v1",
                "models": [
                    { "type": "classifier", "id": "typesafe/jev", "api": "typesafe-system-one" },
                    { "type": "image", "id": "flux-endpoint", "api": "openrouter-images" }
                ]
            }),
        )
        .base_provider_config(
            "openai",
            json!({
                "baseUrl": "https://api.openai.com/v1",
                "models": [{ "type": "classifier", "id": "luna", "api": "openai-decisions" }]
            }),
        )
        .runtime_api_key("radius", "rad-key")
        .runtime_api_key("openrouter", "or-key")
        .runtime_api_key("openai", "oa-key");
    let plugin = crate::ModelsPlugin::load_with_transport(options, transport.clone()).unwrap();
    let (_, _, registries) = RegistriesBuilder::new()
        .register_plugin_sets(vec![], vec![Arc::new(plugin)])
        .unwrap();
    let runtime = registries.model_runtime();
    let clf_req: ClassifierContext = serde_json::from_value(json!({
        "state": { "item": 1 },
        "questions": { "q": { "type": "bool", "instructions": "ok?", "criteria": { "true": "y", "false": "n" } } }
    }))
    .unwrap();

    // 1. pi-decision forwards sessionId and parses responseId + canonical usage
    let AnyModelSpec::Classifier(rad_clf) = runtime
        .model_of_type(
            ModelType::Classifier,
            &"radius".into(),
            &"fast-judge".into(),
        )
        .unwrap()
    else {
        panic!()
    };
    let res = registries
        .provider(&rad_clf.provider)
        .unwrap()
        .classify(
            rad_clf.clone(),
            clf_req.clone(),
            pi_core::ClassifierOptions {
                session_id: Some("sess-1".into()),
            },
            ProviderCallContext::without_plugins(rad_clf.provider, rad_clf.id),
            AbortHandle::new().1,
        )
        .await
        .unwrap();
    assert_eq!(res.stop_reason, ModelCallStopReason::Stop);
    assert_eq!(res.response_id.as_deref(), Some("rad-dec-1"));
    let u = res.usage.unwrap();
    assert_eq!(u.reasoning, Some(4));
    assert_eq!(u.cost.total, 0.012);

    // 2. pi-image forwards aspectRatio, size, sessionId and prices imageOutput tokens
    let AnyModelSpec::Image(rad_img) = runtime
        .model_of_type(ModelType::Image, &"radius".into(), &"fast-painter".into())
        .unwrap()
    else {
        panic!()
    };
    let img_res = registries
        .provider(&rad_img.provider)
        .unwrap()
        .generate_images(
            rad_img.clone(),
            pi_core::ImagesContext {
                input: vec![pi_core::ContentBlock::Text(pi_core::TextContent::new(
                    "mountain",
                ))],
            },
            pi_core::ImagesOptions {
                aspect_ratio: Some("16:9".into()),
                size: Some("2K".into()),
                session_id: Some("sess-1".into()),
                metadata: Default::default(),
            },
            ProviderCallContext::without_plugins(rad_img.provider, rad_img.id),
            AbortHandle::new().1,
        )
        .await
        .unwrap();
    assert_eq!(img_res.stop_reason, ModelCallStopReason::Stop);
    assert_eq!(img_res.response_id.as_deref(), Some("rad-img-1"));
    assert_eq!(img_res.output.len(), 2);
    let iu = img_res.usage.unwrap();
    assert_eq!(iu.image_output, Some(80));
    assert_eq!(iu.reasoning, Some(20));

    // 3. OpenRouter typesafe-system-one extracts id -> responseId, splits cache tokens, and sums BYOK cost
    let AnyModelSpec::Classifier(or_clf) = runtime
        .model_of_type(
            ModelType::Classifier,
            &"openrouter".into(),
            &"typesafe/jev".into(),
        )
        .unwrap()
    else {
        panic!()
    };
    let or_res = registries
        .provider(&or_clf.provider)
        .unwrap()
        .classify(
            or_clf.clone(),
            clf_req.clone(),
            pi_core::ClassifierOptions::default(),
            ProviderCallContext::without_plugins(or_clf.provider, or_clf.id),
            AbortHandle::new().1,
        )
        .await
        .unwrap();
    assert_eq!(or_res.response_id.as_deref(), Some("or-gen-99"));
    let ou = or_res.usage.unwrap();
    assert_eq!((ou.input, ou.cache_read, ou.cache_write), (50, 40, 10));
    assert!((ou.cost.total - 0.01).abs() < 1e-12);
    assert_eq!(ou.cost.total_from_provider, Some(true));

    // 4. OpenRouter POST /images disables automatic retries (max_retries == Some(0))
    let AnyModelSpec::Image(or_img) = runtime
        .model_of_type(
            ModelType::Image,
            &"openrouter".into(),
            &"flux-endpoint".into(),
        )
        .unwrap()
    else {
        panic!()
    };
    let or_img_res = registries
        .provider(&or_img.provider)
        .unwrap()
        .generate_images(
            or_img.clone(),
            pi_core::ImagesContext {
                input: vec![pi_core::ContentBlock::Text(pi_core::TextContent::new(
                    "lake",
                ))],
            },
            pi_core::ImagesOptions {
                aspect_ratio: Some("1:1".into()),
                size: Some("1K".into()),
                ..Default::default()
            },
            ProviderCallContext::without_plugins(or_img.provider, or_img.id),
            AbortHandle::new().1,
        )
        .await
        .unwrap();
    assert_eq!(or_img_res.stop_reason, ModelCallStopReason::Stop);

    // 5. OpenAI Decisions marks 504 no-retry and maps the gateway timeout guidance
    let AnyModelSpec::Classifier(oa_clf) = runtime
        .model_of_type(ModelType::Classifier, &"openai".into(), &"luna".into())
        .unwrap()
    else {
        panic!()
    };
    let oa_res = registries
        .provider(&oa_clf.provider)
        .unwrap()
        .classify(
            oa_clf.clone(),
            clf_req,
            pi_core::ClassifierOptions::default(),
            ProviderCallContext::without_plugins(oa_clf.provider, oa_clf.id),
            AbortHandle::new().1,
        )
        .await
        .unwrap();
    assert_eq!(oa_res.stop_reason, ModelCallStopReason::Error);
    assert!(
        oa_res
            .error_message
            .unwrap()
            .contains("OpenAI Decisions API error (504)")
    );

    let calls = transport.requests.lock().unwrap();
    assert_eq!(calls[0].url, "https://radius.example/v1/decision");
    assert_eq!(calls[0].body["options"]["sessionId"], "sess-1");
    assert_eq!(calls[1].url, "https://radius.example/v1/image");
    assert_eq!(
        calls[1].body["options"],
        json!({"aspectRatio":"16:9","size":"2K","sessionId":"sess-1"})
    );
    assert_eq!(calls[3].url, "https://openrouter.ai/api/v1/images");
    assert_eq!(calls[3].max_retries, Some(0));
    assert_eq!(calls[4].no_retry_statuses, vec![504]);
}
