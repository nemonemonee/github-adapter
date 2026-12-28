//! The same validated batches feed buffered inference and the streaming writer.

use super::recovery::Recovery;
use super::stream::{Mode, OutputBudget, redacted_stream};
use super::{Backend, FrameError, FrameStream, Operation, Prepared};
use crate::context::{CancelOnDrop, RequestContext};
use crate::transport;
use adapter_protocol::sse::{SseDecoder, SseEvent};
use adapter_protocol::{AdapterError, Result};
use futures_util::StreamExt;
use reqwest::Response;
use std::sync::Arc;

pub(super) struct Incoming {
    mode: Mode,
    body: transport::ByteStream,
    framing: Option<SseDecoder>,
    pending: Option<SseEvent>,
}

impl Incoming {
    pub(super) fn new(
        response: Response,
        mode: Mode,
        context: &RequestContext,
        label: &'static str,
    ) -> Result<Self> {
        Ok(Self {
            mode,
            body: transport::body(response, context.clone(), transport::INFERENCE_BYTES, label)?,
            framing: Some(SseDecoder::default()),
            pending: None,
        })
    }

    pub(super) async fn next_batch(
        &mut self,
        recovery: &Recovery,
        prepared: &mut Prepared,
        context: &RequestContext,
    ) -> Result<Option<Vec<SseEvent>>> {
        while let Some(framing) = &mut self.framing {
            context.check()?;
            let chunk = self.body.next().await.transpose()?;
            let events = match &chunk {
                Some(bytes) => framing.push(bytes)?,
                None => framing.finish()?,
            };
            // Observe raw output even if validation or the client view hides it.
            recovery.observe(
                prepared,
                &events,
                chunk.as_ref().map_or(0, bytes::Bytes::len),
            );
            let mut ready = self.mode.batch(events, &mut self.pending)?;
            if chunk.is_none() {
                self.framing = None;
                ready.extend(self.mode.finish(self.pending.take())?);
            }
            if !ready.is_empty() {
                return Ok(Some(ready));
            }
        }
        Ok(None)
    }
}

impl Backend {
    // Both the original attempt and a permitted retry start with fresh framing.
    pub(super) async fn native_stream(
        &self,
        prepared: &mut Prepared,
        context: &RequestContext,
    ) -> Result<Incoming> {
        let result = async {
            let response = self.open(Operation::Inference(prepared), context).await?;
            if transport::content_type(&response)? != "text/event-stream" {
                return Err(AdapterError::upstream(
                    "The selected upstream did not return a Responses event stream.",
                ));
            }
            Incoming::new(
                response,
                Mode::native(self.profile, true),
                context,
                "Responses stream",
            )
        }
        .await;
        result.map_err(|error| prepared.binding.redaction().error(error))
    }

    pub(super) fn pipeline(
        self: Arc<Self>,
        mut prepared: Prepared,
        mut incoming: Incoming,
        context: RequestContext,
        guard: CancelOnDrop,
    ) -> FrameStream {
        let redaction = prepared.binding.redaction();
        let stream: FrameStream = Box::pin(async_stream::try_stream! {
            let _guard = guard;
            let mut budget = OutputBudget::default();
            context.check()?;
            for event in incoming.mode.start()? {
                context.check()?;
                yield budget.event(event)?;
            }
            let mut prelude = Vec::new();
            'receive: loop {
                let batch = incoming.next_batch(&self.recovery, &mut prepared, &context).await;
                let mut events = match batch {
                    Ok(Some(events)) => events.into_iter(),
                    Ok(None) => break,
                    Err(error) if self.recovery.retry(&mut prepared, &error)? => {
                        drop(incoming);
                        prelude.clear();
                        budget = OutputBudget::default();
                        incoming = self
                            .native_stream(&mut prepared, &context)
                            .await
                            .map_err(FrameError::PreAccept)?;
                        continue;
                    }
                    Err(error) => {
                        prepared.trace.finish(false);
                        for frame in prelude.drain(..) { context.check()?; yield frame; }
                        Err(error)?
                    }
                };
                // Only provisional lifecycle frames can reach this loop. Raw
                // output closes the window before a batch is handed to us.
                while prepared.holding_prelude(budget.bytes) {
                    let Some(event) = events.next() else { continue 'receive };
                    context.check()?;
                    prelude.push(prepared.provisional(event, &mut budget)?);
                }
                // A caller can drop us at any yield. Do not even construct a
                // history-bearing terminal until all earlier frames are out.
                for held in std::mem::take(&mut prelude) { context.check()?; yield held; }
                for event in events {
                    context.check()?;
                    let frame = if incoming.mode.direct() {
                        budget.event(event)?
                    } else {
                        self.retain_event(&mut prepared, event, &mut budget, &context)?
                    };
                    if super::is_terminal(&frame.event) {
                        prepared.trace.finish(true);
                    }
                    yield frame;
                }
            }
        });
        redacted_stream(stream, redaction)
    }
}
