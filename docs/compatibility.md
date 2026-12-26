# Compatibility

GitHub Adapter provides a local compatibility endpoint for Freehand, Codex Desktop,
Codex CLI and supported Claude Code requests. Copilot model access and capabilities
come from the selected account's live catalog.

| API | Support |
|---|---|
| Responses | Native upstream Responses, or supported Chat-to-Responses translation |
| Responses streaming | Incremental native/translated text and tool deltas; stable opaque IDs |
| Responses continuation | Process-local bounded history, scoped to account/model/route |
| Compaction | Genuine encrypted upstream compaction for compatible Responses models |
| Chat Completions | Supported text, images and function-tool history |
| Anthropic Messages | Supported text, attachments, named tools, tool results with text and images, and system messages between turns |
| Anthropic streaming | Buffered until complete authoritative usage is available |
| Models | Account-filtered catalog; only advertised capabilities/efforts |
| Fast | Exact eligible upstream `MODEL-fast` variant for priority requests |
| WebSocket Responses | Unsupported; HTTP upgrade requests return 426 |

## Freehand

The [foreground Freehand profile](usage.md#connect-freehand) uses personal GitHub
only. The picker and inference share one filtered set of models and reasoning
levels, including after catalog refresh. A model must
advertise native Responses, tool calls and a shared reasoning level. There is no
Chat translation fallback. Requests for parallel calls are downgraded to serial
when parallel support is not advertised. Context and effort settings belong to
each model, so switching models does not reuse the first model's window. The
window is the model's prompt limit where that is smaller than its context, since
Freehand compacts just below the number it is given.

Freehand owns the transcript. Omitted `store` means `false`; `store: true` and
`previous_response_id` are rejected. Replay input items, including tool results,
with the same call IDs. This is a local history policy, not an upstream retention
setting.

Freehand 0.1.6 treats **any** `response.output_item.done` list as the whole
answer, even if an item is missing or duplicated. This profile validates those
snapshots without forwarding them. Text and argument deltas still stream. The
terminal response supplies the ordered output, including encrypted reasoning
from a matching snapshot if absent at completion. Just before it, once the whole
reply is valid, the same items are sent as one event each: `freehand check`
looks for them. Standard clients continue to receive the upstream's item events.

## History

Text and tool deltas stream before completion. For both Responses and Chat, the
adapter waits for the upstream HTTP body and any decompression trailer to finish
before releasing the terminal. A duplicate terminal, data after the terminal,
or a truncated body fails the request even across network chunk boundaries.
An explicit `response.incomplete` with a valid body and no error is a real
terminal, not a broken connection.

In standard personal mode, a streamed response becomes resumable when the adapter
produces its validated terminal frame, not when it receives `response.created`.
This does not guarantee that the client has read the frame. History lives in
memory for up to 30 minutes, 128 records and 32 MiB of serialized JSON. It is
lost on restart. A new entry that cannot fit by itself returns `store: false`
without evicting neighbors. Reusing an ID for different content is an error.

`store: false` disables local retention, not upstream retention. A continuation
via `previous_response_id` requires the same account, model and protocol route.
A rejected scope, route or model does not refresh the entry's recency.

## Failures

A request that the upstream refuses gets an HTTP error. Once the upstream answers
with a Responses event stream, any failure ends it with one `response.failed`,
even before the first event: Codex repeats an HTTP 502 far more often. A Chat
stream that has begun ends with one `error` event. Before that, and always on
Anthropic Messages, a failure is an HTTP error.

Each failure carries the upstream's own code and message where it sent them.
Codex and Freehand use the code to tell what another try cannot fix, such as a
full context, from a dropped connection. They know a full context only as
`context_length_exceeded`, so Copilot's `model_max_prompt_tokens_exceeded`
becomes that. Codex also sits out any wait that the text of a
`rate_limit_exceeded` names, so one of over a minute becomes `rate_limited`.

Claude Code goes by the status and repeats a 502 ten times. A full context, a
spent quota or a refused prompt is therefore an HTTP 400, even if the upstream
had accepted the request first.

## Backpressure

By default, eight requests can run at once, including streams until they close.
Up to eight more can wait in arrival order for 250 ms before the adapter reads
their bodies. A full queue or expired wait returns HTTP 429 with
`error.code: local_concurrency_limit` and `Retry-After: 1`. Health checks bypass
the queue.

An upstream HTTP 429 returns `error.code: rate_limit_exceeded` even if its error
body is missing or unreadable. Later requests for that model see the remaining
wait without another upstream call, whichever client sends them. Other models
keep working unless GitHub names a limit on the whole account or limits the
sign-in refresh. A limited model list leaves the known models in use. The adapter
suppresses calls for up to an hour, or one second without a usable hint. It does
not replay the request or change model, account or provider. MAI does not share
this cooldown.

A valid `Retry-After` delay or HTTP date is returned as seconds. Codex waits out
any delay without saying why, so on the OpenAI routes a wait of over a minute is
stated in the error message instead, and the turn ends. Codex then shows its own
text for HTTP 429, not that message. Claude Code and Freehand get every delay:
Claude Code ends the turn itself if it is over a minute, but tries ten more times
without one, and Freehand shows the wait and can stop it.

## Boundaries

- Personal mode does not emulate background Responses or a remote conversation store.
- For GitHub Responses, the adapter omits only Codex's unsupported
  `output.encrypted_content` include hint before dispatch or Chat translation.
  `reasoning.encrypted_content`, other hints and input items keep their usual handling.
- Chat translation requires complete tool call/result history. Unsupported encrypted
  state, hosted tools and message content fail rather than being silently discarded.
- Claude-specific thinking budgets/history, token-count endpoints, service-tier
  selection and tool results other than text and images are not emulated. An image
  in a tool result needs a model with native Responses.
- Unknown usage remains unknown. Malformed usage needed for a Claude response fails.
- A selected provider/account remains fixed for the process. Inference errors do
  not cause account/provider failover.

The public Copilot device client and compatibility endpoints are behavioral
integration points, not a stability guarantee from GitHub. Provider changes may
require adapter updates. See [the CCDX comparison](ccdx.md) for upstream tracking.
