# A FreeHand turn in Rattle

**An offline experiment, not a server.** This worker transforms a trusted
FreeHand Responses request into a GitHub request, then translates the reply
back into a stream of FreeHand events. The [demo](demo.py) plays both peers
with synthetic data. The worker has no HTTP client, account, token, tool
executor, retry loop or persistent history. Cargo does not build or launch it.

Start with [the main loop](src/main.rt), then read [the decisions](src/policy.rt)
next to [their AnTT model](specs/Lib.antt). The interesting case is a tool call
that appears only in the final response, after two copies of an earlier message.
FreeHand 0.1.6 replaces the final list with any item-complete list it has seen.
Simply forwarding everything would lose the call and repeat the message.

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
(cd "$RATTLE/antt" && cargo build --locked --release -p antt -p antt-core)
bash model.sh "$RATTLE"
out=$(mktemp -d)/build
bash reference.sh "$RATTLE" "$out"
python3 -B demo.py "$out/worker"
python3 -B checks.py "$out/worker"
```

- [model.sh](model.sh) checks seven **model theorems** with both AnTT kernels,
  using native natural-number arithmetic. Even for arbitrary finite lists of
  observed output indexes, repeats and reordering cannot lower the required
  length. A saved receipt cannot overwrite one from the terminal. EOF without
  host confirmation cannot publish a terminal.
- [reference.sh](reference.sh) runs the stock **unproved** reference compiler.
  It builds upstream core and the [same replay policy as Rust](../src/gate.rt).
  To avoid resolving all of `std`, it extracts the upstream read/write functions
  and their dependencies into a temporary standard library and checks its digest.
  It rejects stubbed functions and skipped application, replay or I/O definitions.
  The script requires a new output directory and GNU tools. It leaves the
  compiler work files there for inspection.
- Running the ELF tests behavior, not whether the implementation satisfies
  those theorems. [BUILD.bazel](BUILD.bazel) declares the full-library target
  `//freehand:worker` from the enclosing `replay` Bazel module. Obtaining an
  implementation verdict is separate work on a self-hosted x86-64 Linux machine
  with AVX2 and 32 GiB. See [tooling notes](../../../../docs/development.md#replay-policy-rust-and-rattle).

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
failure. Exit `1` means dispatch did not complete, `2` an unconfirmed end,
`3` an event or capacity failure, and `4` a failed live write. The worker does
not retry. A successful write is not a client delivery acknowledgement.

[Selection](src/models.rt) requires an exact eligible ID. [Request mapping](src/request.rt)
removes local control fields, filters unsupported hints and image tools, clamps
output tokens and preserves input, schemas and cache keys. [Stream assembly](src/stream.rt)
checks snapshots, [text and argument fragments](src/deltas.rt) and the two
[identity domains](src/identities.rt). A completed, error-free
`response.incomplete` is a real terminal; a severed HTTP connection is not.

| Deliberate limit | Value |
| --- | ---: |
| Input per record (excluding LF) | 65,536 bytes |
| Output per record (excluding LF) | 131,072 bytes |
| Snapshot and delta storage | 65,536 bytes each |
| Output slots / text parts per message | 64 / 64 |
| Contiguous delta runs across channels | 256 |

A long transcript, unsupported catalog dialect, excessive interleaving or an
unusual extension can exceed this envelope. In particular this is not a drop-in
replacement for Rust's full input, identity or account validation. The goal is
to study the translation boundary, not to replace authentication, networking,
Chat, Codex continuation, Claude Code or the Windows launcher.
