//! A terminal is not publishable until the entire response body has checked out.
use super::*;

fn terminal(id: &str) -> Value {
    json!({"type":"response.completed", "response":response(id, "answer")})
}

#[tokio::test]
async fn terminal_must_not_escape_before_a_split_tail_is_validated() {
    for valid in [true, false] {
        let gate = Arc::new(Notify::new());
        let waiter = gate.clone();
        let (fixture, backend) = github(vec![model("m", true)], move |_, _| {
            let first = frames(&[
                json!({"type":"response.created","response":{"id":"first","output":[]}}),
                terminal("first"),
            ]);
            let last = if valid {
                b": hello\n\ndata: [DONE]\n\n".to_vec()
            } else {
                frames(&[terminal("first")])
            };
            Reply::gated(first, last, waiter.clone())
        })
        .await;
        let mut stream = backend
            .clone()
            .stream_responses(json!({"model":"m","input":"hello"}), context())
            .await
            .unwrap();
        assert_eq!(
            stream.next().await.unwrap().unwrap().kind,
            "response.created"
        );
        let next = stream.next();
        tokio::pin!(next);
        assert!(
            futures_util::poll!(&mut next).is_pending(),
            "terminal escaped before the tail"
        );
        assert_eq!(backend.history.statistics().unwrap()["entries"], 0);
        gate.notify_one();
        let result = next.await.unwrap();
        if valid {
            let published = terminal_value(result.unwrap()).unwrap();
            assert_eq!(published, backend.history.read("first").unwrap().response);
        } else {
            assert_eq!(result.unwrap_err().status, 502);
            assert_eq!(backend.history.statistics().unwrap()["entries"], 0);
        }
        assert!(stream.next().await.is_none());
        assert_eq!(inference_requests(&fixture).len(), 1);
    }
}

#[tokio::test]
async fn interrupted_recovery_prelude_does_not_publish_a_future_terminal() {
    for finish in [false, true] {
        let (fixture, backend) = github(vec![model("m", true)], |_, _| {
            Reply::sse(&[
                json!({"type":"response.created", "response":{"id":"held","output":[]}}),
                terminal("held"),
            ])
        })
        .await;
        backend.set_encrypted_state_recovery(true);
        let ctx = context();
        let mut stream = backend
            .clone()
            .stream_responses(encrypted_input(), ctx.clone())
            .await
            .unwrap();
        assert_eq!(
            stream.next().await.unwrap().unwrap().kind,
            "response.created"
        );
        assert_eq!(
            backend.history.statistics().unwrap()["entries"],
            0,
            "prelude delivery is not terminal delivery"
        );
        if finish {
            let end = stream.next().await.unwrap().unwrap();
            assert_eq!(
                terminal_value(end).unwrap(),
                backend.history.read("held").unwrap().response
            );
        }
        drop(stream);
        assert!(ctx.cancellation.is_cancelled());
        assert_eq!(backend.history.read("held").is_ok(), finish);
        assert_eq!(inference_requests(&fixture).len(), 1);
    }
}

#[tokio::test]
async fn interrupted_plain_body_after_terminal_is_not_success() {
    let (fixture, backend) = github(vec![model("m", true)], |_, _| {
        let bytes = frames(&[terminal("cut")]);
        let declared = bytes.len() + 42;
        Reply::raw(200, "text/event-stream", bytes).header("Content-Length", &declared.to_string())
    })
    .await;
    let payload = json!({"model":"m", "input":"x"});
    let buffered = backend.complete_responses(payload.clone(), context()).await;
    let streamed = backend
        .clone()
        .stream_responses(payload, context())
        .await
        .unwrap()
        .try_collect::<Vec<_>>()
        .await;
    assert_eq!(buffered.unwrap_err().status, 502);
    assert_eq!(streamed.unwrap_err().status, 502);
    assert_eq!(inference_requests(&fixture).len(), 2);
    assert_eq!(backend.history.statistics().unwrap()["entries"], 0);
}

#[tokio::test]
async fn chat_done_is_provisional_for_direct_and_translated_streams() {
    for direct in [true, false] {
        for valid in [true, false] {
            let gate = Arc::new(Notify::new());
            let resume = gate.clone();
            let (fixture, backend) = github(vec![model("chat", false)], move |_, _| {
                let mut first = frames(&[json!({"id":"chat_1","choices":[{
                    "index":0,"delta":{"content":"answer"},"finish_reason":"stop"
                }]})]);
                first.extend_from_slice(b"data: [DONE]\n\n");
                let tail = if valid {
                    b": trailer\n\n".to_vec()
                } else {
                    b"data: [DONE]\n\n".to_vec()
                };
                Reply::gated(first, tail, resume.clone())
            })
            .await;
            let mut stream = if direct {
                backend
                    .clone()
                    .stream_chat(
                        json!({"model":"chat","messages":[{"role":"user","content":"hello"}]}),
                        context(),
                    )
                    .await
            } else {
                backend
                    .clone()
                    .stream_responses(json!({"model":"chat","input":"hello"}), context())
                    .await
            }
            .unwrap();
            loop {
                let event = stream.next().await.unwrap().unwrap();
                assert!(!event.done && !is_terminal(&event));
                if direct || event.kind == "response.output_text.delta" {
                    break;
                }
            }
            let rest = stream.try_collect::<Vec<_>>();
            tokio::pin!(rest);
            assert!(
                futures_util::poll!(&mut rest).is_pending(),
                "Chat accepted an unchecked trailer"
            );
            assert_eq!(backend.history.statistics().unwrap()["entries"], 0);
            gate.notify_one();
            if valid {
                let events = rest.await.unwrap();
                let last = events.last().unwrap();
                assert_eq!(last.done, direct);
                assert_eq!(is_terminal(last), !direct);
            } else {
                assert_eq!(rest.await.unwrap_err().status, 502);
            }
            assert_eq!(
                backend.history.statistics().unwrap()["entries"],
                usize::from(!direct && valid)
            );
            assert_eq!(inference_requests(&fixture).len(), 1);
        }
    }
}

#[tokio::test]
async fn cancelled_tail_cannot_publish_or_reopen_the_request() {
    let (fixture, backend) = github(vec![model("m", true)], |_, _| {
        let first = frames(&[
            json!({"type":"response.created", "response":{"id":"tail","output":[]}}),
            terminal("tail"),
        ]);
        Reply::gated(first, b"data: [DONE]\n\n".to_vec(), Arc::new(Notify::new()))
    })
    .await;
    backend.set_encrypted_state_recovery(true);
    let ctx = context();
    let mut stream = backend
        .clone()
        .stream_responses(encrypted_input(), ctx.clone())
        .await
        .unwrap();
    assert_eq!(
        stream.next().await.unwrap().unwrap().kind,
        "response.created"
    );
    let end = stream.next();
    tokio::pin!(end);
    assert!(futures_util::poll!(&mut end).is_pending());
    ctx.cancellation.cancel();
    assert_eq!(end.await.unwrap().unwrap_err().status, 499);
    assert!(stream.next().await.is_none());
    assert_eq!(backend.history.statistics().unwrap()["entries"], 0);
    assert_eq!(inference_requests(&fixture).len(), 1);
}

#[tokio::test]
async fn recovery_replaces_a_separate_prelude_instead_of_mixing_attempts() {
    let gate = Arc::new(Notify::new());
    let resume = gate.clone();
    let (fixture, backend) = github(vec![model("m", true)], move |request, _| {
        if request.json()["input"][0]["type"] == "reasoning" {
            let first = frames(&[
                json!({"type":"response.created", "response":{"id":"resp_failed","output":[]}}),
            ]);
            return Reply::gated(first, frames(&[encrypted_failure()]), resume.clone());
        }
        Reply::sse(&[
            json!({"type":"response.created", "response":{"id":"second","output":[]}}),
            terminal("second"),
        ])
    })
    .await;
    backend.set_encrypted_state_recovery(true);
    let mut stream = backend
        .clone()
        .stream_responses(encrypted_input(), context())
        .await
        .unwrap();
    let first = stream.next();
    tokio::pin!(first);
    assert!(futures_util::poll!(&mut first).is_pending());
    gate.notify_one();
    let created = first.await.unwrap().unwrap();
    assert_eq!(created.kind, "response.created");
    assert_eq!(terminal_value(created).unwrap()["id"], "second");
    assert_eq!(backend.history.statistics().unwrap()["entries"], 0);
    let response = terminal_value(stream.next().await.unwrap().unwrap()).unwrap();
    let stored = backend.history.read("second").unwrap();
    assert_eq!(response, stored.response);
    assert_eq!(
        stored.request["input"],
        json!([{"role":"user","content":"visible input"}])
    );
    assert!(stream.next().await.is_none());
    assert_eq!(inference_requests(&fixture).len(), 2);
}

#[tokio::test]
async fn dropping_a_retry_finishes_diagnostics_even_before_the_first_poll() {
    for read_first in [false, true] {
        let (fixture, backend) = github(vec![model("m", true)], |request, _| {
            if request.json()["input"][0]["type"] == "reasoning" {
                return Reply::json(encrypted_failure()["response"].clone()).status(422);
            }
            Reply::sse(&[
                json!({"type":"response.created", "response":{"id":"second","output":[]}}),
                terminal("second"),
            ])
        })
        .await;
        backend.set_encrypted_state_recovery(true);
        let ctx = context();
        let mut stream = backend
            .clone()
            .stream_responses(encrypted_input(), ctx.clone())
            .await
            .unwrap();
        if read_first {
            assert_eq!(
                stream.next().await.unwrap().unwrap().kind,
                "response.created"
            );
        }
        assert_eq!(
            backend.health()["response_failures"][0]["recovery"],
            "retrying"
        );
        drop(stream);
        assert!(ctx.cancellation.is_cancelled());
        assert_eq!(
            backend.health()["response_failures"][0]["recovery"],
            "failed"
        );
        assert_eq!(inference_requests(&fixture).len(), 2);
        assert_eq!(backend.history.statistics().unwrap()["entries"], 0);
    }
}
