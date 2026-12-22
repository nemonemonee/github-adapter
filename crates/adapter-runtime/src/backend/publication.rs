//! The single history commit point for both buffered and streamed Responses.

use super::{Backend, Frame, OutputBudget, Prepared, is_terminal, parity};
use crate::context::RequestContext;
use crate::history::terminal_id;
use crate::selection::Provider;
use adapter_protocol::sse::SseEvent;
use adapter_protocol::{AdapterError, Result, Value};

fn missing_request() -> AdapterError {
    AdapterError::new(
        500,
        "missing_request",
        "The selected route requires an owned request.",
    )
}

impl Prepared {
    pub(super) fn request(&self) -> Result<&Value> {
        self.request.as_ref().ok_or_else(missing_request)
    }

    /// This path has no access to history. A lifecycle frame can be buffered,
    /// discarded on retry, or delivered immediately without publishing anything.
    pub(super) fn provisional(
        &self,
        mut event: SseEvent,
        budget: &mut OutputBudget,
    ) -> Result<Frame> {
        debug_assert!(!is_terminal(&event));
        if !self.reply.store
            && let Some(response) = event
                .data
                .as_mut()
                .and_then(|data| data.get_mut("response"))
                .filter(|value| value.is_object())
        {
            response["store"] = Value::Bool(false);
        }
        budget.event(event)
    }
}

fn terminal(event: &mut SseEvent) -> Result<&mut Value> {
    event
        .data
        .as_mut()
        .and_then(|data| data.get_mut("response"))
        .ok_or_else(|| AdapterError::upstream("Missing terminal event data."))
}

impl Backend {
    fn annotate(&self, prepared: &Prepared, response: &mut Value) -> Result<()> {
        if prepared.route.scope != self.scope
            || prepared
                .request
                .as_ref()
                .is_some_and(|r| r["model"] != prepared.route.model)
        {
            return Err(AdapterError::upstream(
                "The response does not belong to the selected account and model.",
            ));
        }
        terminal_id(response)?;
        if self.scope.provider == Provider::Mai {
            parity::published_id(response)?;
        }
        response["store"] = Value::Bool(prepared.reply.store);
        response["previous_response_id"] = prepared.reply.previous.clone();
        Ok(())
    }

    /// Transfer the normalized request exactly once. Declining an oversized history
    /// entry is a valid answer, but it must never be advertised as resumable.
    fn commit(
        &self,
        prepared: &mut Prepared,
        response: &Value,
        context: &RequestContext,
    ) -> Result<bool> {
        context.check()?;
        if !prepared.reply.store {
            return Ok(false);
        }
        let request = prepared.request.take().ok_or_else(missing_request)?;
        self.history
            .remember(request, response.clone(), &prepared.history_route)
    }

    pub(super) fn retain(
        &self,
        prepared: &mut Prepared,
        mut response: Value,
        context: &RequestContext,
    ) -> Result<Value> {
        self.annotate(prepared, &mut response)?;
        response["store"] = Value::Bool(self.commit(prepared, &response, context)?);
        Ok(response)
    }

    pub(super) fn retain_event(
        &self,
        prepared: &mut Prepared,
        mut event: SseEvent,
        budget: &mut OutputBudget,
        context: &RequestContext,
    ) -> Result<Frame> {
        if !is_terminal(&event) {
            return prepared.provisional(event, budget);
        }
        self.annotate(prepared, terminal(&mut event)?)?;
        // Validate the exact terminal frame *before* exposing a history entry.
        let previous = budget.bytes;
        let mut frame = budget.event(event)?;
        let response = terminal(&mut frame.event)?;
        if !self.commit(prepared, response, context)? && prepared.reply.store {
            response["store"] = Value::Bool(false);
            budget.bytes = previous;
            return budget.event(frame.event);
        }
        Ok(frame)
    }
}
