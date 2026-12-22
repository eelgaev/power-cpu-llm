use super::*;
use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use tower::ServiceExt;

fn body() -> Value {
    json!({"messages":[{"role":"user","content":"Hello"}]})
}
fn state(queue: usize) -> (AppState, mpsc::Receiver<Job>) {
    keyed_state(queue, None)
}
fn keyed_state(queue: usize, api_key: Option<&str>) -> (AppState, mpsc::Receiver<Job>) {
    let (jobs, receiver) = mpsc::channel(queue + 1);
    (
        AppState {
            model: Arc::new("test".into()),
            sampling: false,
            jobs,
            slots: Arc::new(Semaphore::new(queue + 1)),
            counter: Arc::new(AtomicU64::new(1)),
            api_key: api_key.map(Arc::from),
            card: Arc::new(models::ModelCard {
                id: "test".into(),
                context: 4096,
                ..Default::default()
            }),
        },
        receiver,
    )
}
fn request(value: Value) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("content-type", "application/json")
        .body(Body::from(value.to_string()))
        .unwrap()
}

#[tokio::test]
async fn models_and_every_unsupported_field_are_checked() {
    let (state, _receiver) = state(1);
    let router = make_router(state);
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/models")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let value: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(value["object"], "list");
    assert_eq!(value["data"][0]["id"], "test");
    assert_eq!(value["data"][0]["context_length"], 4096);
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/props")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let value: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(value["model_alias"], "test");
    assert_eq!(value["chat_template_caps"]["supports_tools"], false);
    // What the engine cannot do is a 400 (this test model is a diffusion
    // model, so sampling fields are too).
    for (field, value) in [
        (
            "tools",
            json!([{"type":"function","function":{"name":"f"}}]),
        ),
        ("tool_choice", json!("required")),
        ("logprobs", json!(true)),
        ("top_logprobs", json!(2)),
        ("logit_bias", json!({"42": 5})),
        ("response_format", json!({"type":"json_object"})),
        ("n", json!(2)),
        ("temperature", json!(0.5)),
        ("frequency_penalty", json!(0.5)),
        ("stop", json!(7)),
        ("stream_options", json!(true)),
    ] {
        let mut request_body = body();
        request_body[field] = value;
        let response = router.clone().oneshot(request(request_body)).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{field}");
        let error: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(error["error"]["param"], field);
    }
    for value in [
        json!({"messages":[{"role":"tool","content":"x"}]}),
        json!({"messages":[{"role":"user","content":[{"type":"image_url","image_url":"x"}]}]}),
        json!({"messages":[{"role":"assistant","content":null,"tool_calls":[{"id":"1"}]}]}),
        json!({"messages":[],"n":2}),
        json!({"messages":[{"role":"user","content":"x"}],"model":"other"}),
    ] {
        assert_eq!(
            router
                .clone()
                .oneshot(request(value))
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
    }
}

/// The body a stock OpenAI client (SDK or chat UI) sends: every field is
/// accepted, and unknown ones are ignored.
fn openai_client_body() -> Value {
    json!({
        "model": "test",
        "messages": [
            {"role": "developer", "content": "Be brief."},
            {"role": "user", "name": "eli", "content": [{"type": "text", "text": "Hi", "cache_control": {"type": "ephemeral"}}]},
            {"role": "assistant", "content": "Hello", "refusal": null, "tool_calls": [], "reasoning_content": "x"},
            {"role": "user", "content": "Capital of France?"}
        ],
        "stream": true,
        "stream_options": {"include_usage": true, "include_obfuscation": false},
        "user": "user-1",
        "n": 1,
        "seed": 3,
        "stop": ["\n\n", "END"],
        "frequency_penalty": 0,
        "presence_penalty": 0,
        "logit_bias": {},
        "logprobs": false,
        "top_logprobs": null,
        "response_format": {"type": "text"},
        "parallel_tool_calls": true,
        "tools": [],
        "tool_choice": "auto",
        "max_tokens": 999,
        "max_completion_tokens": 64,
        "metadata": {"conversation": "a"},
        "store": false,
        "service_tier": "auto",
        "prediction": null,
        "some_future_field": {"x": 1}
    })
}

#[tokio::test]
async fn typical_openai_client_fields_are_accepted() {
    let (state, mut receiver) = state(1);
    let router = make_router(state);
    let pending = tokio::spawn(router.oneshot(request(openai_client_body())));
    let mut job = receiver.recv().await.unwrap();
    let (replacement, _) = oneshot::channel();
    std::mem::replace(&mut job.ready, replacement)
        .send(Ok(()))
        .unwrap();
    job.output.send(json!("[DONE]")).await.unwrap();
    assert_eq!(pending.await.unwrap().unwrap().status(), StatusCode::OK);
    let input = &job.input;
    assert!(input.stream && input.include_usage);
    assert_eq!(input.stop, ["\n\n", "END"]);
    assert_eq!(input.config.seed, 3);
    // max_completion_tokens wins over max_tokens, as in Legion.
    assert_eq!(input.config.max_new_tokens, 64);
    let messages: Vec<_> = input
        .chat
        .messages
        .iter()
        .map(|m| (m["role"].as_str().unwrap(), m.as_object().unwrap().len()))
        .collect();
    assert_eq!(
        messages,
        [("system", 2), ("user", 2), ("assistant", 2), ("user", 2)]
    );
    assert_eq!(
        input.chat.messages[1]["content"],
        json!([{"type":"text","text":"Hi"}])
    );
    assert!(input.chat.tools.is_empty());
    // Penalties are honoured on autoregressive models.
    let mut value = openai_client_body();
    value["frequency_penalty"] = json!(0.5);
    value["presence_penalty"] = json!(-0.25);
    let input = ChatInput::parse(value, "test", true).unwrap();
    assert_eq!(input.config.sampling.frequency_penalty, 0.5);
    assert_eq!(input.config.sampling.presence_penalty, -0.25);
    let mut value = openai_client_body();
    value["presence_penalty"] = json!(3);
    assert!(ChatInput::parse(value, "test", true).is_err());
}

#[tokio::test]
async fn stream_options_include_usage_adds_a_usage_chunk() {
    let completion = json!({"choices":[{"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":2,"total_tokens":7}});
    for include_usage in [true, false] {
        let (state, mut receiver) = state(1);
        let router = make_router(state);
        let mut value = body();
        value["stream"] = json!(true);
        value["stream_options"] = json!({"include_usage": include_usage});
        let pending = tokio::spawn(router.oneshot(request(value)));
        let mut job = receiver.recv().await.unwrap();
        assert_eq!(job.input.include_usage, include_usage);
        let (replacement, _) = oneshot::channel();
        std::mem::replace(&mut job.ready, replacement)
            .send(Ok(()))
            .unwrap();
        job.output
            .send(chunk(&job, "test", json!({"content":"Paris"}), Value::Null))
            .await
            .unwrap();
        for chunk in finish_chunks(&job, "test", &completion) {
            job.output.send(chunk).await.unwrap();
        }
        job.output.send(json!("[DONE]")).await.unwrap();
        drop(job);
        let response = pending.await.unwrap().unwrap();
        let bytes = to_bytes(response.into_body(), 1 << 16).await.unwrap();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        let events: Vec<&str> = text
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .collect();
        assert_eq!(events.last(), Some(&"[DONE]"));
        let chunks: Vec<Value> = events[..events.len() - 1]
            .iter()
            .map(|event| serde_json::from_str(event).unwrap())
            .collect();
        if include_usage {
            assert_eq!(chunks.len(), 3);
            for chunk in &chunks[..2] {
                assert_eq!(chunk.get("usage"), Some(&Value::Null));
            }
            assert_eq!(chunks[1]["choices"][0]["finish_reason"], "stop");
            assert_eq!(chunks[2]["choices"], json!([]));
            assert_eq!(chunks[2]["usage"], completion["usage"]);
            assert_eq!(chunks[2]["object"], "chat.completion.chunk");
        } else {
            assert_eq!(chunks.len(), 2);
            assert!(chunks.iter().all(|chunk| chunk.get("usage").is_none()));
            assert_eq!(chunks[1]["choices"][0]["finish_reason"], "stop");
        }
    }
}

#[test]
fn stop_sequences_hold_back_partial_matches() {
    let mut stop = StopMatcher::new(vec!["END".into(), "\n\n".into()]);
    assert_eq!(stop.push("Paris E"), "Paris ");
    assert_eq!(stop.push("N"), "");
    assert_eq!(stop.push("x"), "ENx");
    assert_eq!(stop.push("a\n"), "a");
    assert_eq!(stop.push("\nlater"), "");
    assert_eq!(stop.hit, Some("Paris ENxa".len()));
    assert_eq!(stop.push("more"), "");
    assert_eq!(stop.flush(), "");
    // Reasoning is not matched; content is.
    let mut stop = StopMatcher::new(vec!["END".into()]);
    let out = stop.filter(vec![
        Update::Reasoning("END".into()),
        Update::Content("okE".into()),
    ]);
    assert_eq!(out.len(), 2);
    assert_eq!(stop.flush(), "E");
    // No stops: everything passes at once.
    let mut none = StopMatcher::new(Vec::new());
    assert_eq!(none.push("a\n\n"), "a\n\n");
    assert_eq!(none.flush(), "");
}

#[tokio::test]
async fn bounded_queue_and_context_error_do_not_execute() {
    let (state, mut receiver) = state(0);
    let router = make_router(state);
    let pending = tokio::spawn(router.clone().oneshot(request(body())));
    let job = receiver.recv().await.unwrap();
    assert_eq!(
        router
            .clone()
            .oneshot(request(body()))
            .await
            .unwrap()
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    let error = generation_error(generation::Error::ContextLength {
        prompt_tokens: 3841,
        reserved_output_tokens: 256,
        limit: 4096,
    });
    job.ready.send(Err(error)).unwrap();
    let response = pending.await.unwrap().unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let value: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(value["error"]["code"], "context_length_exceeded");
}

#[tokio::test]
async fn success_and_sse_framing_and_disconnect() {
    let (state, mut receiver) = state(1);
    let router = make_router(state);
    let pending = tokio::spawn(router.clone().oneshot(request(body())));
    let mut job = receiver.recv().await.unwrap();
    let (replacement, _) = oneshot::channel();
    std::mem::replace(&mut job.ready, replacement)
        .send(Ok(()))
        .unwrap();
    let expected = json!({"object":"chat.completion","choices":[{"message":{"role":"assistant","content":"Paris"},"finish_reason":"stop"}]});
    job.output.send(expected.clone()).await.unwrap();
    let response = pending.await.unwrap().unwrap();
    let value: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(value, expected);
    drop(job);
    let mut value = body();
    value["stream"] = json!(true);
    let pending = tokio::spawn(router.clone().oneshot(request(value.clone())));
    let mut job = receiver.recv().await.unwrap();
    let (replacement, _) = oneshot::channel();
    std::mem::replace(&mut job.ready, replacement)
        .send(Ok(()))
        .unwrap();
    job.output
        .send(chunk(&job, "test", json!({"content":"Paris"}), Value::Null))
        .await
        .unwrap();
    job.output.send(json!("[DONE]")).await.unwrap();
    let response = pending.await.unwrap().unwrap();
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    let cancelled = job.cancelled.clone();
    drop(job);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(text.contains("chat.completion.chunk"));
    assert!(text.contains("data: [DONE]"));
    assert!(cancelled.load(Ordering::Acquire));
    let pending = tokio::spawn(router.oneshot(request(value)));
    let mut job = receiver.recv().await.unwrap();
    let (replacement, _) = oneshot::channel();
    std::mem::replace(&mut job.ready, replacement)
        .send(Ok(()))
        .unwrap();
    let response = pending.await.unwrap().unwrap();
    drop(response);
    assert!(job.cancelled());
}

#[tokio::test]
async fn tcp_disconnect_marks_connection_cancelled() {
    use axum::serve::Listener;
    use tokio::io::AsyncWriteExt;
    let mut listener = connection::CancelListener::bind("127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let address = listener.0.local_addr().unwrap();
    let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
    let (mut stream, info) = listener.accept().await;
    client.write_all(b"x").await.unwrap();
    let mut byte = [0];
    tokio::io::AsyncReadExt::read_exact(&mut stream, &mut byte)
        .await
        .unwrap();
    drop(client);
    tokio::time::timeout(Duration::from_secs(2), async {
        while !info.cancelled.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
}

#[test]
fn defaults_and_channel_delta_privacy() {
    let input = ChatInput::parse(body(), "test", false).unwrap();
    assert_eq!(input.config.seed, 7);
    assert_eq!(input.config.max_context_tokens, usize::MAX);
    assert!(!input.include_reasoning);
    assert_eq!(
        delta(
            vec![
                Update::Reasoning("private".into()),
                Update::Content("Paris".into())
            ],
            false,
            true
        ),
        json!({"role":"assistant","content":"Paris"})
    );
}

#[test]
fn sampling_fields_only_for_autoregressive_models() {
    let mut value = body();
    value["temperature"] = json!(0.0);
    value["top_p"] = json!(0.9);
    value["top_k"] = json!(10);
    assert!(ChatInput::parse(value.clone(), "test", false).is_err());
    let input = ChatInput::parse(value, "test", true).unwrap();
    assert_eq!(input.config.sampling.temperature, 0.0);
    assert_eq!(input.config.sampling.top_k, 10);
    let mut bad = body();
    bad["temperature"] = json!(5.0);
    assert!(ChatInput::parse(bad, "test", true).is_err());
}

#[tokio::test]
async fn api_key_is_required_when_set() {
    let (state, _receiver) = keyed_state(1, Some("sekret"));
    let router = make_router(state);
    let models = |auth: Option<&str>| {
        let mut builder = Request::builder().uri("/v1/models");
        if let Some(auth) = auth {
            builder = builder.header("authorization", auth);
        }
        builder.body(Body::empty()).unwrap()
    };
    for auth in [
        None,
        Some("Bearer wrong"),
        Some("sekret"),
        Some("Bearer sekre"),
    ] {
        let response = router.clone().oneshot(models(auth)).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{auth:?}");
        let value: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(value["error"]["code"], "invalid_api_key");
    }
    let response = router
        .clone()
        .oneshot(models(Some("Bearer sekret")))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    // Chat and unknown endpoints are covered too.
    let response = router.clone().oneshot(request(body())).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let unknown = Request::builder()
        .uri("/v1/other")
        .body(Body::empty())
        .unwrap();
    let response = router.oneshot(unknown).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[test]
fn reasoning_effort_switches_thinking_unless_the_kwarg_is_set() {
    let thinking = |extra: Value| {
        let mut value = body();
        for (key, field) in extra.as_object().unwrap() {
            value[key] = field.clone();
        }
        ChatInput::parse(value, "test", true).map(|input| input.chat.enable_thinking)
    };
    let thinking_ok = |extra: Value| thinking(extra).ok();
    assert_eq!(thinking_ok(json!({})), Some(false));
    for effort in ["low", "medium", "high", "xhigh", "max"] {
        assert_eq!(
            thinking_ok(json!({"reasoning_effort": effort})),
            Some(true),
            "{effort}"
        );
    }
    for effort in ["none", "minimal", "off"] {
        assert_eq!(
            thinking_ok(json!({"reasoning_effort": effort})),
            Some(false),
            "{effort}"
        );
    }
    assert_eq!(thinking_ok(json!({"reasoning_effort": null})), Some(false));
    assert_eq!(
        thinking_ok(
            json!({"reasoning_effort": "high", "chat_template_kwargs": {"enable_thinking": false}})
        ),
        Some(false)
    );
    assert_eq!(
        thinking_ok(
            json!({"reasoning_effort": "none", "chat_template_kwargs": {"enable_thinking": true}})
        ),
        Some(true)
    );
    let error = thinking(json!({"reasoning_effort": 3})).unwrap_err();
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert_eq!(error.param.as_deref(), Some("reasoning_effort"));
}
