//! The Freehand reader takes any item.done list in preference to the terminal output.
use super::*;

const ASTRA: &str = "gpt-6.3-astra";

fn worker(id: &str, native: bool, levels: Value) -> Value {
    let mut m = model(id, native);
    m["capabilities"]["supports"]["reasoning_effort"] = levels;
    m
}

fn astra() -> Value {
    worker(ASTRA, true, json!(["high", "max"]))
}

fn prompt(session: &str) -> Value {
    json!({
        "model":ASTRA,"store":false,"prompt_cache_key":session,
        "instructions":"Use the local fixture.","reasoning":{"effort":"max","summary":"auto"},
        "tools":[{"type":"function","name":"lookup","parameters":{"type":"object"}}],
        "parallel_tool_calls":true,"include":["reasoning.encrypted_content"],
        "input":[{"role":"user","content":[{"type":"input_text","text":session}]}]
    })
}

#[tokio::test]
async fn offers_only_usable_personal_models_and_never_silently_substitutes() {
    let mut without_tools = worker("text", true, json!(["high"]));
    without_tools["capabilities"]["supports"]["tool_calls"] = json!(false);
    let mut hidden = worker("alias", true, json!(["high"]));
    hidden["name"] = json!("MAI Example");
    let mut unknown = model("unknown", true);
    unknown["capabilities"]["supports"]["reasoning_effort"] = Value::Null;
    let mut smaller = worker("smaller", true, json!(["ultra", "high"]));
    smaller["capabilities"]["limits"]["max_prompt_tokens"] = json!(24_000);
    let (fixture, backend) = github_for(
        Profile::Freehand,
        vec![
            worker("chat", false, json!(["high"])),
            hidden,
            worker("MaI-example", true, json!(["max"])),
            worker("codex-auto-review", true, json!(["max"])),
            unknown,
            without_tools,
            astra(),
            smaller,
        ],
        |_, _| panic!("a rejected request reached inference"),
    )
    .await;
    let catalog = backend.model_catalog(&context()).await.unwrap();
    assert_eq!(backend.health()["profile"], "freehand");
    assert_eq!(catalog["data"].as_array().unwrap().len(), 2);
    assert_eq!(catalog["models"].as_array().unwrap().len(), 2);
    assert_eq!(
        catalog["models"][1]["supported_reasoning_levels"],
        json!([{"effort":"high"}])
    );
    assert_eq!(catalog["models"][0]["slug"], ASTRA);
    assert_eq!(catalog["models"][0]["default_reasoning_level"], "max");
    assert_eq!(catalog["models"][1]["default_reasoning_level"], "high");
    assert_eq!(catalog["models"][0]["context_window"], 32_000);
    // Freehand compacts just below this number, so it has to fit in one prompt.
    assert_eq!(catalog["models"][1]["context_window"], 24_000);
    for body in [
        json!({"model":ASTRA,"input":"x","store":true}),
        json!({"model":ASTRA,"input":"x","previous_response_id":"other-session"}),
        json!({"model":"chat","input":"x"}),
        json!({"model":"codex-auto-review","input":"x"}),
        json!({"model":"alias","input":"x"}),
        json!({"model":"MaI-example","input":"x"}),
        json!({"model":"unknown","input":"x"}),
        json!({"model":"text","input":"x"}),
    ] {
        assert!(backend.complete_responses(body, context()).await.is_err());
    }
    assert!(inference_requests(&fixture).is_empty());
    assert_eq!(
        fixture
            .requests()
            .iter()
            .filter(|r| r.path == "/models")
            .count(),
        1
    );
}

#[tokio::test]
async fn serial_model_keeps_tools_but_does_not_request_parallel_calls() {
    let mut model = astra();
    model["capabilities"]["supports"]["parallel_tool_calls"] = json!(false);
    let (fixture, backend) = github_for(Profile::Freehand, vec![model], lookup).await;
    backend
        .complete_responses(prompt("serial"), context())
        .await
        .unwrap();
    let body = inference_requests(&fixture)[0].json();
    assert_eq!(body["parallel_tool_calls"], false);
    assert_eq!(body["tools"][0]["name"], "lookup");
}

fn lookup_events(session: &str) -> Vec<Value> {
    let reason = json!({"type":"reasoning","id":"rs", "summary":[]});
    let call = json!({"type":"function_call","id":"fc", "name":"lookup","call_id":format!("call-{session}"),"arguments":"{}"});
    let mut snapshot = reason.clone();
    snapshot["encrypted_content"] = json!(format!("opaque-{session}"));
    let mut resource = response(&format!("resp-{session}"), "Looking up.");
    let message = resource["output"][0].take();
    resource["output"] = json!([reason, message, call]);
    vec![
        json!({"type":"response.created","response":{"id":resource["id"],"status":"in_progress","store":true,"output":[]}}),
        json!({"type":"response.output_item.done","output_index":0,"item":snapshot}),
        json!({"type":"response.output_text.delta","item_id":"msg", "output_index":1,"content_index":0,"delta":"Looking up."}),
        json!({"type":"response.output_item.done","output_index":1,"item":message}),
        json!({"type":"response.output_item.done","output_index":1,"item":message}),
        json!({"type":"response.function_call_arguments.delta","item_id":"fc", "output_index":2,"delta":"{}"}),
        json!({"type":"response.completed","response":resource}),
    ]
}

fn lookup(request: &Recorded, _: &Url) -> Reply {
    assert_eq!(request.path, "/responses");
    let body = request.json();
    let session = body["prompt_cache_key"].as_str().unwrap();
    let events = if let Some(last) = body["input"].as_array().unwrap().last()
        && last["type"] == "function_call_output"
    {
        assert_eq!(
            body["input"][1]["encrypted_content"],
            format!("opaque-{session}")
        );
        assert_eq!(body["input"][3]["call_id"], format!("call-{session}"));
        assert_eq!(last["call_id"], body["input"][3]["call_id"]);
        vec![
            json!({"type":"response.completed", "response":response("followup",last["output"].as_str().unwrap())}),
        ]
    } else {
        lookup_events(session)
    };
    Reply::raw(200, "text/event-stream", frames(&events))
}

#[tokio::test]
async fn interleaved_sessions_replay_one_complete_tool_call_and_their_own_reasoning() {
    let (fixture, backend) = github_for(Profile::Freehand, vec![astra()], lookup).await;
    let turn = |session: &'static str| {
        let backend = backend.clone();
        async move {
            let mut request = prompt(session);
            // Omitted store must be stateless too, not just an explicit false.
            request.as_object_mut().unwrap().remove("store");
            let events = backend
                .clone()
                .stream_responses(request.clone(), context())
                .await
                .unwrap()
                .try_collect::<Vec<_>>()
                .await
                .unwrap();
            assert_eq!(
                events.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(),
                [
                    "response.created",
                    "response.output_text.delta",
                    "response.function_call_arguments.delta",
                    "response.output_item.done",
                    "response.output_item.done",
                    "response.output_item.done",
                    "response.completed"
                ]
            );
            let items = events[3..6]
                .iter()
                .map(|e| e.data.as_ref().unwrap().clone())
                .collect::<Vec<_>>();
            assert_eq!(events[0].data.as_ref().unwrap()["response"]["store"], false);
            let result = terminal_value(events.into_iter().next_back().unwrap()).unwrap();
            assert_eq!(result["store"], false);
            let output = result["output"].as_array().unwrap();
            assert_eq!(output.len(), 3);
            for (index, item) in output.iter().enumerate() {
                assert_eq!(
                    items[index],
                    json!({"type":"response.output_item.done","output_index":index,"item":item})
                );
            }
            let input = request["input"].as_array_mut().unwrap();
            input.extend_from_slice(output);
            input.push(json!({"type":"function_call_output", "call_id":output[2]["call_id"], "output":session}));
            let followup = backend
                .complete_responses(request, context())
                .await
                .unwrap();
            assert_eq!(followup["output"][0]["content"][0]["text"], session);
        }
    };
    tokio::join!(turn("orange"), turn("blue"));
    assert_eq!(backend.history.statistics().unwrap()["entries"], 0);
    let sent = inference_requests(&fixture);
    assert_eq!(sent.len(), 4);
    for raw in sent {
        let body = raw.json();
        assert_eq!(
            body["input"][0]["content"][0]["text"],
            body["prompt_cache_key"]
        );
        assert!(body.get("store").is_none());
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
        assert_eq!(body["reasoning"]["effort"], "max");
        assert_eq!(body["parallel_tool_calls"], true);
    }
}

#[tokio::test]
async fn terminal_is_authoritative_but_a_hidden_conflict_is_still_fatal() {
    for (conflict, expected) in [(false, "new"), (true, "")] {
        let (_fixture, backend) = github_for(Profile::Freehand, vec![astra()], move |_, _| {
            let mut events = lookup_events("example");
            if conflict {
                events[4]["item"]["content"][0]["text"] = json!("different");
            }
            let terminal = events.last_mut().unwrap();
            terminal["response"]["output"][0]["encrypted_content"] = json!("new");
            terminal["type"] = json!("response.incomplete");
            terminal["response"]["status"] = json!("incomplete");
            let bytes = zstd::encode_all(frames(&events).as_slice(), 1).unwrap();
            Reply::raw(200, "text/event-stream", bytes).header("Content-Encoding", "zstd")
        })
        .await;
        let result = backend
            .complete_responses(prompt("example"), context())
            .await;
        if conflict {
            assert_eq!(result.unwrap_err().status, 502);
        } else {
            assert_eq!(result.unwrap()["output"][0]["encrypted_content"], expected);
        }
    }
}

#[tokio::test]
async fn standard_stream_keeps_snapshots_and_stateless_native_retains_no_transcript() {
    let (_fixture, backend) = github(vec![astra()], lookup).await;
    let prepared = backend
        .prepare(
            prompt("a"),
            RequestKind::Responses { stream: true },
            &context(),
        )
        .await
        .unwrap();
    assert!(prepared.request.is_none());
    let events = backend
        .stream_responses(prompt("a"), context())
        .await
        .unwrap()
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == "response.output_item.done")
            .count(),
        3
    );
}

#[tokio::test]
async fn catalog_refresh_removes_an_ineligible_model_from_the_picker_and_dispatch() {
    let refresh = AtomicUsize::new(0);
    let fixture = Fixture::start(move |request, origin| match request.path.as_str() {
        "/user" => Reply::json(json!({"login":"user"})),
        "/copilot_internal/v2/token" => Reply::json(authorization(origin, "fixture-service")),
        "/models" => {
            let mut current = astra();
            if refresh.fetch_add(1, Ordering::SeqCst) != 0 {
                current["capabilities"]["supports"]["tool_calls"] = json!(false);
            }
            Reply::json(json!({"data":[current,worker("other", true, json!(["high"]))]}))
        }
        _ => panic!("no substitution or stale dispatch"),
    })
    .await;
    let backend = Backend::github(
        Profile::Freehand,
        Credential::new("user".into(), "fixture-oauth".into()).unwrap(),
        AuthClient::fixture(fixture.origin.clone()).unwrap(),
        &context(),
    )
    .await
    .unwrap();
    assert_eq!(
        backend.model_catalog(&context()).await.unwrap()["models"][0]["slug"],
        ASTRA
    );
    backend.models(&context(), true).await.unwrap();
    let catalog = backend.model_catalog(&context()).await.unwrap();
    for (list, key) in [("models", "slug"), ("data", "id")] {
        assert_eq!(catalog[list].as_array().unwrap().len(), 1);
        assert_eq!(catalog[list][0][key], "other");
    }
    let error = backend
        .complete_responses(prompt("unavailable"), context())
        .await
        .unwrap_err();
    assert_eq!(error.status, 400);
    assert!(inference_requests(&fixture).is_empty());
    assert_eq!(
        fixture
            .requests()
            .iter()
            .filter(|r| r.path == "/models")
            .count(),
        2
    );
}

#[tokio::test]
async fn a_hidden_tool_snapshot_still_blocks_encrypted_state_retry() {
    for streaming in [false, true] {
        let (fixture, backend) = github_for(Profile::Freehand, vec![astra()], |_, _| {
            Reply::sse(&[
                json!({"type":"response.output_item.done","output_index":0,"item":{
                    "id":"fc", "type":"function_call", "name":"lookup", "arguments":"{}", "call_id":"already-issued"
                }}),
                encrypted_failure(),
            ])
        })
        .await;
        backend.set_encrypted_state_recovery(true);
        let mut request = encrypted_input();
        request["model"] = json!(ASTRA);
        let error = if streaming {
            let mut stream = backend
                .clone()
                .stream_responses(request, context())
                .await
                .unwrap();
            // No hidden frame or fabricated terminal is returned to Freehand.
            stream.next().await.unwrap().unwrap_err()
        } else {
            backend
                .complete_responses(request, context())
                .await
                .unwrap_err()
        };
        assert_eq!(error.status, 502);
        assert_eq!(inference_requests(&fixture).len(), 1);
        assert_eq!(
            backend.health()["response_failures"][0]["recovery"],
            "not_attempted"
        );
        assert_eq!(backend.history.statistics().unwrap()["entries"], 0);
    }
}

#[tokio::test]
async fn each_client_gets_a_long_wait_in_a_form_that_cannot_look_like_a_hang() {
    use Profile::{Freehand, Standard};
    let claude = json!({"model":ASTRA,"max_tokens":32,"messages":[{"role":"user","content":"a"}]});
    for (profile, path, wait, kept, reason) in [
        (Standard, "responses", "60", true, "Slow down"),
        (
            Standard,
            "responses",
            "61",
            false,
            "Slow down. The advised wait is 2 minutes.",
        ),
        (
            Standard,
            "messages",
            "604800",
            true,
            "Slow down. The advised wait is 168 hours.",
        ),
        (Freehand, "responses", "1800", true, "Slow down"),
    ] {
        let request = if path == "messages" {
            claude.clone()
        } else {
            prompt("a")
        };
        let (_fixture, backend) = github_for(profile, vec![astra()], move |_, _| {
            Reply::json(json!({"error":{"code":"user_model_rate_limited","message":"Slow down"}}))
                .status(429)
                .header("Retry-After", wait)
        })
        .await;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let endpoint = format!("http://{}/v1/{path}", listener.local_addr().unwrap());
        let shutdown = tokio_util::sync::CancellationToken::new();
        let options = crate::server::ServerOptions::default();
        let server = crate::server::serve(listener, backend, options, shutdown.clone());
        let server = tokio::spawn(server);
        let client = transport::client(true).unwrap();
        let reply = client.post(endpoint).json(&request).send().await;
        let reply = reply.unwrap();
        assert_eq!(reply.status(), 429);
        let header = reply.headers().get("Retry-After");
        assert_eq!(
            header.map(|value| value.to_str().unwrap()),
            kept.then_some(wait)
        );
        let error = reply.json::<Value>().await.unwrap();
        assert_eq!(error["error"]["message"], reason);
        shutdown.cancel();
        server.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn dispatch_uses_the_same_reasoning_levels_as_the_picker() {
    let m = worker(ASTRA, true, json!(["ultra", "high"]));
    let (fixture, backend) = github_for(Profile::Freehand, vec![m], lookup).await;
    let catalog = backend.model_catalog(&context()).await.unwrap();
    assert_eq!(
        catalog["models"][0]["supported_reasoning_levels"],
        json!([{"effort":"high"}])
    );
    let mut body = prompt("effort");
    body["reasoning"]["effort"] = json!("high");
    backend
        .complete_responses(body.clone(), context())
        .await
        .unwrap();
    body["reasoning"]["effort"] = json!("ultra");
    assert_eq!(
        backend
            .complete_responses(body, context())
            .await
            .unwrap_err()
            .status,
        400
    );
    assert_eq!(inference_requests(&fixture).len(), 1);
}

#[tokio::test]
async fn service_tier_rejects_priority_and_invalid_values_even_with_fast_variant() {
    let mut fast = worker(&format!("{ASTRA}-fast"), true, json!(["high", "max"]));
    fast["supported_endpoints"] = json!(["/responses"]);
    let (fixture, backend) = github_for(Profile::Freehand, vec![astra(), fast], |request, _| {
        assert_eq!(request.json()["model"], ASTRA);
        assert!(request.json().get("service_tier").is_none());
        Reply::sse(&[json!({
            "type": "response.completed",
            "response": response("tier", "ok"),
        })])
    })
    .await;
    for rejected in [json!("priority"), json!("bogus"), json!(123)] {
        let mut body = prompt("tier");
        body["service_tier"] = rejected;
        let error = backend
            .complete_responses(body, context())
            .await
            .unwrap_err();
        assert_eq!(error.status, 400);
    }
    assert!(inference_requests(&fixture).is_empty());
    for accepted in [Value::Null, json!("auto"), json!("default")] {
        let mut body = prompt("tier");
        body["service_tier"] = accepted;
        backend.complete_responses(body, context()).await.unwrap();
    }
    assert_eq!(inference_requests(&fixture).len(), 3);
}

#[tokio::test]
async fn empty_encrypted_content_does_not_overwrite_or_fabricate_reasoning_ciphertext() {
    for (first, second, terminal_content, expected) in [
        (Some("opaque"), Some(""), None, Some("opaque")),
        (Some(""), None, None, None),
        (Some("opaque"), None, Some(""), Some("opaque")),
    ] {
        let (_fixture, backend) = github_for(Profile::Freehand, vec![astra()], move |_, _| {
            let mut events = vec![json!({
                "type": "response.created",
                "response": {"id": "resp", "status": "in_progress", "output": []},
            })];
            for content in [first, second].into_iter().flatten() {
                events.push(json!({
                    "type": "response.output_item.done",
                    "output_index": 0,
                    "item": {
                        "id": "rs",
                        "type": "reasoning",
                        "summary": [],
                        "encrypted_content": content,
                    },
                }));
            }
            let mut reasoning = json!({"id": "rs", "type": "reasoning", "summary": []});
            if let Some(content) = terminal_content {
                reasoning["encrypted_content"] = json!(content);
            }
            let mut completed = response("resp", "done");
            let message = completed["output"][0].take();
            completed["output"] = json!([reasoning, message]);
            events.push(json!({"type": "response.completed", "response": completed}));
            Reply::sse(&events)
        })
        .await;
        let result = backend
            .complete_responses(prompt("cipher"), context())
            .await
            .unwrap();
        assert_eq!(
            result["output"][0]
                .get("encrypted_content")
                .and_then(Value::as_str),
            expected
        );
    }
}

#[tokio::test]
async fn in_stream_long_wait_rate_limit_keeps_rate_limit_exceeded_for_freehand() {
    let message = "Rate limit reached. Try again in 1800 seconds.";
    for (profile, expected_code) in [
        (Profile::Freehand, "rate_limit_exceeded"),
        (Profile::Standard, "rate_limited"),
    ] {
        for streaming in [false, true] {
            let (_fixture, backend) = github_for(profile, vec![astra()], move |_, _| {
                Reply::sse(&[json!({
                    "type": "response.failed",
                    "response": {
                        "id": "limited",
                        "status": "failed",
                        "output": [],
                        "error": {
                            "code": "rate_limit_exceeded",
                            "message": message,
                        },
                    },
                })])
            })
            .await;
            let error = if streaming {
                let mut stream = backend
                    .clone()
                    .stream_responses(prompt("limited"), context())
                    .await
                    .unwrap();
                stream.next().await.unwrap().unwrap_err()
            } else {
                backend
                    .complete_responses(prompt("limited"), context())
                    .await
                    .unwrap_err()
            };
            assert_eq!(error.status, 502);
            assert_eq!(error.code, expected_code);
            assert_eq!(error.message, message);
        }
    }
}
