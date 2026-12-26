# A FreeHand turn in Rattle

**An offline experiment, not a server.** This worker transforms a trusted
FreeHand Responses request into a GitHub request, then checks the reply by the
same rules as the adapter's Rust and translates it back into a stream of FreeHand
events. The [demo](demo.py) plays both peers with synthetic data. The worker has
no HTTP client, account, token, tool executor, retry loop or persistent history.
Cargo does not build or launch it.

Start with [the main loop](src/main.rt), then read how [a stream](src/stream.rt)
updates [its output items](src/items.rt) for each [kind of event](src/events.rt).
The interesting case is a tool call that appears only in the final response,
after two copies of an earlier message. FreeHand 0.1.6 replaces the final list
with any item-complete list it has seen. Simply forwarding everything would lose
the call and repeat the message.

## Try it

On Linux with a **locally built** `worker`:

```sh
cd crates/adapter-runtime/replay/freehand
python3 -B demo.py /path/to/worker
python3 -B checks.py /path/to/worker
```

The demo prints a capped request, live text and argument deltas, one terminal
and the `call-demo` result. A **second process** receives the entire transcript,
including the saved reasoning value. The expected final line is `Answer: Sunny`.
Python uses only the standard library. On ARM add `qemu-x86_64-static` to `PATH`.

### Build in a disposable Linux workspace

Use the [pinned Anthropic checkout](https://github.com/anthropics/rattle/tree/3237c1496bb7566637d2bacf51c67d8c984d4e56).
Rattle is an unmaintained research preview. Use trusted sources, no credentials,
paths without whitespace, and the upstream toolchain. Do not deploy the result.
Set `RATTLE` to the absolute checkout root containing `antt/` and `rattle/`.
From this directory:

```sh
(cd "$RATTLE/antt" && cargo build --locked --release -p antt)
out=$(mktemp -d)/build
bash reference.sh "$RATTLE" "$out"
python3 -B demo.py "$out/worker"
python3 -B checks.py "$out/worker"
```

[reference.sh](reference.sh) runs the stock **unproved** reference compiler.
It builds upstream core and the [same replay policy as Rust](../src/gate.rt).
To avoid resolving all of `std`, it extracts the upstream read/write functions
and their dependencies into a temporary standard library and checks its digest.
It rejects stubbed functions and skipped application, replay or I/O definitions.
The script requires a new output directory and GNU tools. It leaves the
compiler work files there for inspection.

### What is tested, and what is not proved

Nothing about this worker is proved. Rattle wants a proof that every index stays
in bounds, and the source doesn't state the bounds and loop invariants which that
needs. A larger machine would not change it, so [BUILD.bazel](BUILD.bazel) asks
for an unproved build. Only the shared [replay policy](../src/lib.rt) has
[contracts](../../../../docs/development.md#replay-policy-rust-and-rattle).

What supports it is testing: [checks.py](checks.py), and a comparison with the
adapter's Rust on 2026-12-25. Both gave the same result on 229 fixed cases and on
1,455 of 1,464 randomly damaged replies. The worker accepted nothing that Rust
refuses. The other nine are all malformed: it refused three that Rust accepts, and
passed on six envelopes with a damaged `type` without setting `store` to `false`.
Another 136 damaged replies were left out because an item or response ID had
changed, and IDs are for the host to resolve. The reference build ran the fixed
cases; the damaged replies ran through a native build of the same source.

## Contract of the experiment

The host must authenticate and select the personal account, validate JSON,
resolve event identities and frame the HTTP/SSE stream. It must send only trusted,
prevalidated fixture objects. Use [the demo encoder](demo.py) for every record:
compact UTF-8 JSON, unique sorted keys, one consistent string escaping, LF at the
end of each record. [The cursor](src/wire.rt) borrows whole values. It is **not**
a parser for untrusted JSON or arbitrary SSE bytes.

| Host writes to stdin | Worker writes to stdout |
| --- | --- |
| GitHub catalog object, then the FreeHand request | One normalized upstream request, or nothing on rejection |
| One upstream event per line | Visible nonterminal events immediately; item snapshots remain internal |
| Literal `.` plus LF after successful transport validation, then EOF | The authoritative terminal, once |
| Truncation, a second terminal or a conflicting fragment | No success terminal; earlier live events may already be visible |

The host must read while writing, enforce a deadline and treat nonzero exit as
failure. Exit `1` means dispatch did not complete, `2` an unconfirmed end or a
record that is too long, `3` an event or capacity failure, and `4` a failed live
write. The worker does not retry. A successful write is not a client delivery
acknowledgement.

[Selection](src/models.rt) requires an exact eligible ID. [Request mapping](src/request.rt)
removes local control fields, filters unsupported hints and image tools, clamps
output tokens and preserves input, schemas and cache keys. [Each item](src/items.rt)
checks its snapshots, [text, refusal, reasoning and argument fragments](src/deltas.rt)
and the two [identity domains](src/identities.rt) against the final list. A
completed, error-free `response.incomplete` is a real terminal; a severed HTTP
connection is not. The adapter also repeats the final items as events just before
the terminal, for `freehand check`; the worker leaves that to its host.

| Deliberate limit | Value |
| --- | ---: |
| Input per record (excluding LF) | 65,536 bytes |
| Output per record (excluding LF) | 131,072 bytes |
| Text and arguments seen before the terminal | 65,536 bytes |
| Names, IDs and encrypted reasoning | 131,072 bytes |
| Output items / content parts / summary parts | 64 / 64 / 64 |

A long transcript, unsupported catalog dialect or an unusual extension can
exceed this envelope. In particular this is not a drop-in replacement for Rust's
full input, identity or account validation. The goal is to study the translation
boundary, not to replace authentication, networking, Chat, Codex continuation,
Claude Code or the Windows launcher.
