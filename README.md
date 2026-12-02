# tracing-init

[![Crates.io](https://img.shields.io/crates/v/tracing-init.svg)](https://crates.io/crates/tracing-init)
[![Documentation](https://docs.rs/tracing-init/badge.svg)](https://docs.rs/tracing-init)
[![CI](https://github.com/yuvalrakavy/tracing-init/actions/workflows/ci.yml/badge.svg)](https://github.com/yuvalrakavy/tracing-init/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)

**One call to stand up a real-world `tracing` subscriber: console, rotating files, GELF over UDP, and OpenTelemetry — wired up from a TOML file, environment, or a fluent builder.**

```rust
let _guard = tracing_init::TracingInit::builder("myapp").init()?;
```

That's it. By default, `tracing-init` auto-discovers `logging.toml`, applies environment overrides, and configures every destination the file asked for. No more 50-line subscriber chains scattered across your binaries.

## Why this exists

Every non-trivial Rust service ends up writing the same code:

- A console layer with the right format for a TTY vs. a log collector.
- A rotating file appender for the operator who SSHs into the box at 3 a.m.
- A GELF or OTLP shipper so the events show up in Graylog / Loki / Tempo / Jaeger.
- An `EnvFilter` plus an environment-variable escape hatch.
- A guard you have to keep alive until `main` returns.

Each of those is easy on its own. Composing them — with independent log levels, output formats, and a sensible config file — adds up to a few hundred lines of `tracing-subscriber` builder calls per project. `tracing-init` is the result of doing that over and over, then extracting the boring bits into a crate.

It is intentionally small in scope: it does **not** invent a new logging facade, it does not require an async runtime unless you opt into OpenTelemetry, and it leaves your application code using the standard [`tracing`] macros.

## Highlights

- **Four production destinations, one builder** — console, rotating files, GELF/UDP, OTLP (HTTP or gRPC).
- **Plus an optional dev destination** — `tokio-console` for runtime task inspection.
- **Per-destination configuration** — independent levels, filters, formats, and span-event policies.
- **TOML-first** — declare the whole logging setup in `logging.toml`; the binary just calls `init()`.
- **Per-app overrides and destination modifiers** — share one config across a workspace of binaries.
- **GELF ↔ OpenTelemetry correlation** — span and trace IDs are injected into every GELF record automatically.
- **Resilient OTLP exporter** — built-in circuit breaker + multicast beacon so a missing collector never blocks startup, hangs shutdown, or floods stderr.
- **Feature-gated dependencies** — you only pull in `tokio`, `tonic`, OTel, `console-subscriber`, etc. if you actually use them.
- **No new logging APIs** — your application keeps using `tracing::{info,warn,error,instrument}`.

## Quick Start

```toml
# Cargo.toml
[dependencies]
tracing       = "0.1"
tracing-init  = "0.2"                                       # console + file + gelf
# tracing-init = { version = "0.2", features = ["otel"] }   # add OpenTelemetry
# tracing-init = { version = "0.2", features = ["tokio-console"] }  # add tokio-console
```

```rust
use tracing::info;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Holds OTel/file resources; drop at end of main to flush cleanly.
    let _guard = tracing_init::TracingInit::builder("myapp").init()?;

    info!(version = env!("CARGO_PKG_VERSION"), "service starting");
    run()?;
    info!("service shut down cleanly");
    Ok(())
}
# fn run() -> Result<(), Box<dyn std::error::Error>> { Ok(()) }
```

Drop a `logging.toml` next to your binary (or anywhere you point `LOG_CONFIG` at):

```toml
[logging]
destination = "cf"          # console + file
level       = "info"

[logging.console]
format = "pretty"

[logging.file]
path     = "logs"
rotation = "d:3"            # daily, keep 3 backups
```

Run it once and you have an ANSI-coloured console plus a `logs/myapp.YYYY-MM-DD.log` rotated daily. When you later need ship logs to Graylog, flip a flag in TOML — no Rust changes:

```toml
[logging]
destination = "cfg"
[logging.gelf]
address = "graylog.internal:12201"
```

## Feature flags

| Feature     | Default | Pulls in                                                | What you get                                  |
|-------------|---------|---------------------------------------------------------|-----------------------------------------------|
| `config`    | yes     | `toml`, `serde`                                          | TOML configuration files                       |
| `file`      | yes     | — (`tracing-appender` is always in: its non-blocking writer carries the console too) | Rotating file appender |
| `gelf`      | yes     | `serde_json`, `hostname`                                 | GELF 1.1 over UDP                              |
| `otel`      | no      | `opentelemetry`, `opentelemetry_sdk`, `tokio`, …         | OTLP/HTTP traces + logs, circuit breaker, beacon |
| `otel-grpc` | no      | adds `tonic` to `opentelemetry-otlp`                     | gRPC transport for OTLP                        |
| `tokio-console` | no  | `console-subscriber`                                     | `tokio-console` instrumentation layer (requires `RUSTFLAGS="--cfg tokio_unstable"` in the consuming crate) |

`default = ["config", "file", "gelf"]`. Disable defaults if you want a minimal console-only build:

```toml
tracing-init = { version = "0.2", default-features = false }
```

## Configuration model

`tracing-init` reconciles four sources, in order of precedence:

1. **Explicit builder calls** — anything you set via `.destination(…)`, `.level(…)`, etc.
2. **Environment variables** — `LOG_DESTINATION`, `LOG_LEVEL`, `RUST_LOG`, `LOG_CONFIG`.
3. **TOML configuration** — app-specific sections override base sections.
4. **Built-in defaults** — sane choices that work without any config.

### TOML reference

```toml
[logging]
destination  = "cfo"                 # c=console, f=file, g=gelf, o=otel
level        = "info"                # default for all destinations
filter       = "my_crate=debug,tower=warn"
service_name = "my-service"          # OTel resource + GELF _service field

[logging.console]
level        = "debug"
format       = "pretty"              # full | compact | pretty | json
ansi         = true
timestamps   = true
target       = true
thread_names = false
file_line    = false
span_events  = "new,close"           # new | close | active | none | all

[logging.file]
level    = "info"
path     = "logs"
prefix   = "myapp"
rotation = "d:3"                     # d=daily, h=hourly, m=minutely, n=never
format   = "json"

[logging.gelf]
level   = "warn"
address = "localhost:12201"

[logging.otel]
level     = "error"
endpoint  = "http://localhost:4318"
transport = "http"                   # http | grpc (requires otel-grpc feature)

[logging.otel.resource]
"service.version"        = "1.2.3"
"deployment.environment" = "staging"

# Optional — only consulted when the `tokio-console` feature is enabled.
[logging.tokio_console]
bind = "127.0.0.1:6669"              # default; override or omit

# Per-app overrides — useful in a workspace where several binaries share one TOML.
[logging.myapp]
destination = "-f+o"                 # modifier: drop file, add otel
level       = "debug"

[logging.myapp.console]
format = "json"                      # per-app, per-destination override
```

### Destination strings

A destination is a string of single-character flags: `c` (console), `f` (file), `g` (gelf), `o` (otel), `t` (tokio-console).

- **Absolute** — `"cfo"` replaces the inherited value.
- **Modifier** — `"-f"`, `"+o"`, `"-f+o"` apply on top of the inherited value.

This means a single workspace config can say "everyone gets console + file" and a single app can opt into "also OTel" without restating the rest. Adding `t` is the same shape: add to the destination, enable the `tokio-console` feature, and build the consumer with `RUSTFLAGS="--cfg tokio_unstable"`.

### Inheritance chain

Most specific wins:

1. `[logging.<app>.<destination>]`
2. `[logging.<app>]`
3. `[logging.<destination>]`
4. `[logging]`

### Environment variables

| Variable          | Purpose                                                                                |
|-------------------|----------------------------------------------------------------------------------------|
| `LOG_DESTINATION` | Per-run destination string of `c`/`f`/`g`/`o`/`t` (e.g. add `c` for an interactive run) |
| `LOG_LEVEL`       | Bump verbosity for a single invocation                                                 |
| `RUST_LOG`        | Standard `EnvFilter` directives (base filter only)                                     |
| `LOG_CONFIG`      | Path to a TOML file to use instead of `logging.toml`                                   |

## Builder API

For tests, examples, or apps that don't want TOML at all:

```rust
use tracing::Level;
use tracing_init::{TracingInit, types::{Format, SpanEvents}};

let _guard = TracingInit::builder("myapp")
    .service_name("my-service")
    .destination("cfo")
    .level("*", Level::INFO)
    .level("console", Level::DEBUG)
    .filter("file", "tower=off")
    .format("console", Format::Pretty)
    .format("file", Format::Json)
    .span_events("console", SpanEvents::ALL)
    .file_path("logs")
    .file_rotation("d:3")
    .no_auto_config_file()
    .ignore_environment_variables()
    .init()?;
```

The legacy boolean methods are still around for backwards compatibility:

```rust
let _guard = TracingInit::builder("myapp")
    .log_to_console(true)
    .log_to_file(true)
    .log_to_gelf_server(true)
    .init()?;
```

## The guard

`init()` returns a `TracingGuard` you have to hold for the lifetime of your program:

```rust
let guard = TracingInit::builder("myapp").destination("co").init()?;
println!("{}", guard.summary());
// guard dropped at end of main → flush OTel batch processors and file buffers
```

`Display` and `Debug` are implemented; printing the guard prints a one-line summary of every active destination, which is handy as the first log line of a service.

On drop the guard, every step of it bounded:

1. Stops the log-loss monitor and reports, once more, every destination that lost lines (below), within 0.5 s.
2. Aborts the OTel beacon listener (if any).
3. Calls `provider.shutdown_with_timeout(1s)` on the tracer and logger providers. We cap shutdown at one second so an unreachable collector cannot hang `main` — the circuit breaker has already filtered the queue.
4. Flushes the console, the log file and `tracing-init`'s own stderr notes, each on a thread of its own, waiting at most 1.5 s for all. A destination that is stuck keeps what it still holds; nothing waits on it past the bound. At most about 4 s in all.

`std::process::exit` runs no destructors, so the guard is never dropped there. An exit hook that `init()` registers does steps 1 and 4 instead, so a line logged just before `process::exit` still reaches the console and the file. Whichever comes first — the guard's drop or the exit — does them; nothing runs twice. The OTel providers are shut down only by the guard's drop.

## A destination that stops taking writes

A log file on a stalled file system, a FIFO nobody reads at the log path, a stdout pipe whose
reader stopped (a supervisor, journald, `tee`), an interface queue that never drains: none of
them stalls a thread that logs.

- **The console and the log file** are written by a thread of their own, through a bounded,
  lossy buffer (tracing-appender's non-blocking writer, 128,000 lines). A thread that logs
  hands its line over and returns; a line that does not fit is dropped and counted. A write the
  stream refuses (a full disk, a closed pipe) is counted too. Rotation runs on that thread.
- **GELF** sends on a non-blocking socket: a datagram that cannot be sent now is lost, as UDP
  loses datagrams anyway, and counted.
- **Starting a destination** — opening the log file, resolving the GELF host — gets 5 seconds.
  Past that it has failed to initialize, and `on_destination_error` decides.
- **tracing-init's own stderr notes** go through a small lossy buffer of their own.

Loss is never silent. A monitor thread reads the counts every second and logs, through every
destination (so the ones still working carry it):

| Record | Level | Fields |
|---|---|---|
| `log destination is dropping lines` | WARN `kind = "log_lines_dropped"` | `destination`, `dropped` |
| `log destination stopped dropping lines` — it has delivered again and lost nothing for 10 s | INFO, same kind | `destination`, `dropped` (the episode's), `lasted_ms` |
| `log destination dropped lines during this run` — at the guard's drop | WARN while still dropping, else INFO; same kind | `destination`, `dropped_total`, `still_dropping` |
| `log destination skipped: it could not start` — under `on_destination_error = "skip"` | WARN `kind = "log_destination_skipped"` | `destination`, `error` |

One WARN per episode: a file that stays stuck stays in its episode, and a burst-by-burst
overload with less than 10 s between bursts is one episode. The trade: console and file lines
are written a moment after the call that logged them, so a process that ends without running
either the guard's drop or the exit hook (an abort, a signal that kills it) can lose the last
few.

## GELF enrichment

When the GELF layer is active, every record carries the surrounding span context:

| Field        | Source                                                                |
|--------------|-----------------------------------------------------------------------|
| `_trace_id`  | OTel trace ID (when the `otel` feature is enabled)                    |
| `_span_id`   | OTel span ID (when the `otel` feature is enabled)                     |
| `_span_name` | Name of the current span                                              |
| `_span_*`    | Span fields, flattened with a `_span_` prefix                         |
| `_service`   | `service_name`                                                         |
| `_app`       | `app_name`                                                             |
| `_target`    | Module path                                                            |
| `_file`, `_line` | Source location                                                   |

The result: when you ship GELF to a collector you also get the OTel trace/span IDs as searchable fields — so a log line found in Graylog can be pivoted to the corresponding trace in Tempo/Jaeger, and vice versa. You get cross-tool correlation without standing up an OTel log pipeline.

If both GELF and the OTel log bridge would be active, `tracing-init` skips the OTel log layer to avoid duplicate delivery — GELF already has the trace context.

## OpenTelemetry: collector-friendly by design

The `otel` feature wraps each OTLP exporter in a small circuit breaker:

- After `N` consecutive failed exports (default 3), the breaker opens and exports are silently dropped instead of retried — no more "tcp connect: Connection refused" floods in stderr while you fix the collector.
- A single status line is printed when the breaker opens (`OTel collector not online…`) and when it closes again (`OTel collector online, sending traces`).
- While open, one request is allowed through every `reprobe_interval_secs` (default 30 s) to detect recovery.

For instant detection without waiting for the reprobe window, the runtime also joins a UDP multicast group (default `239.255.77.1:4399`) and listens for plain-text `OTEL:ONLINE\n` / `OTEL:OFFLINE\n` packets. A collector that publishes those beacons can flip every app on the network from "circuit open" to "exporting" in well under a second.

Configure both from TOML:

```toml
[logging.otel]
endpoint           = "http://otel-collector:4318"
reprobe_interval   = 30      # seconds
failure_threshold  = 3
beacon_group       = "239.255.77.1"
beacon_port        = 4399
```

The beacon wire format is documented in [`docs/beacon.md`](docs/beacon.md) so external producers (collector lifecycle hooks, sidecars, ops scripts) can emit `OTEL:ONLINE` / `OTEL:OFFLINE` packets and flip every app on the network in well under a second.

This makes `tracing-init` a pragmatic choice for environments where the collector and the apps come up in any order (development laptops, k8s rollouts, edge devices).

## Did anything get lost?

Availability and loss are different questions. The circuit breaker above handles a collector
that is *unreachable* — by design, nothing is wrong. A full queue is different: the SDK
discards spans or log records, and that telemetry no longer exists. A measurement taken over
a run that silently lost records is not a measurement, so the process keeps the answer:

```rust
let loss = tracing_init::telemetry_loss();
if loss.any_dropped() {
    eprintln!("telemetry incomplete: spans since {:?}, logs since {:?}",
              loss.spans_dropped_since, loss.logs_dropped_since);
}
```

`telemetry_loss()` is safe to call whether or not OpenTelemetry was initialized, and reports
both axes:

| Field | Meaning |
|---|---|
| `spans_dropped_since` / `logs_dropped_since` | when the SDK first dropped; `None` if it never did |
| `export_failures_total` / `batches_discarded_total` | monotonic availability counters, never reset |
| `first_failure_at` | when the first export failure was recorded |
| `circuit_open` | current breaker state; `None` when OTel is not initialized |

Three properties are deliberate:

- **It latches and is never cleared.** The SDK reports only the *first* drop until shutdown,
  so a latch is exactly as much as can be known while the process runs. Deriving how *many*
  were lost is unsound under sampling, pending work and shutdown timeouts; the SDK's own
  shutdown events still carry exact totals for forensics.
- **The layer carries its own filter** (`opentelemetry_sdk` at WARN) and is attached
  independently of every destination. Behind a destination's filter, a filter that excludes
  those records would leave it permanently clear — reporting "nothing lost" forever, which is
  worse than reporting nothing. Attached plain, it would report no max-level hint and drag
  the whole subscriber to TRACE, undoing static level skipping in every process.
- **Availability is never folded into loss.** An unreachable collector does not set the loss
  latch. The counters exist because `failure_count` is the *consecutive* count the breaker
  acts on and is reset whenever the circuit closes, so an outage that recovered before the
  run ended used to leave no trace at all.

This depends on the `opentelemetry` crate's `internal-logs` feature, which is on by default.
If your dependency graph takes `opentelemetry` with `default-features = false`, re-add
`internal-logs` or the latch will never fire.

## `tokio-console` (developer-time runtime inspection)

When the `tokio-console` feature is enabled and `t` is in the destination string, `tracing-init` adds a [`console-subscriber`](https://docs.rs/console-subscriber) layer that exposes per-task scheduling, polling, and resource-contention data to the standalone [`tokio-console`](https://github.com/tokio-rs/console) CLI.

```toml
[dependencies]
tracing-init = { version = "0.2", features = ["tokio-console"] }
```

```toml
# logging.toml
[logging]
destination = "ct"          # console + tokio-console

[logging.tokio_console]
bind = "127.0.0.1:6669"     # default; override or omit
```

```bash
# tokio's instrumentation API is gated behind a cfg, so the consuming
# crate must build with this flag for events to actually be emitted:
RUSTFLAGS="--cfg tokio_unstable" cargo run --features tokio-console

# in another terminal:
tokio-console     # cargo install tokio-console
```

Without the `tokio_unstable` flag the layer compiles fine but stays silent. With it set, the CLI connects on the configured port (default `127.0.0.1:6669`) and surfaces async runtime state — stuck tasks, suspicious await points, lock contention — that no log line will ever show you. The feature is off by default and pulls in `console-subscriber` only when enabled.

## Use with logmon

`tracing-init`'s GELF layer pairs naturally with [**logmon**](https://github.com/yuvalrakavy/logmon-mcp), a log-monitoring MCP server that ingests GELF (and OTLP) and exposes the buffered events to AI coding assistants via the [Model Context Protocol](https://modelcontextprotocol.io/).

```
your-binary  ──GELF/UDP──▶  logmon-broker  ──MCP/JSON-RPC──▶  Claude Code / Cursor / Windsurf / …
        (tracing-init)         (daemon)
```

A typical local setup:

1. Install `logmon-broker` and let it listen on `localhost:12201`.
2. Point your app at it with one line of TOML:

   ```toml
   [logging.gelf]
   address = "localhost:12201"
   ```

3. Tell your editor's AI assistant things like *"check the logs around the cache error"* or *"set up a trigger for panics"*. Because `tracing-init` injects span and trace IDs, the assistant can pivot from a single error log to the full surrounding trace.

You don't need logmon to use `tracing-init` — GELF works with Graylog, Vector, Fluent Bit, and anything else that speaks GELF — but if you want AI-native log access during development, this is the fastest path there.

## Examples

Three runnable examples live under [`examples/`](examples/):

| Command                                                            | What it shows                                                    |
|--------------------------------------------------------------------|------------------------------------------------------------------|
| `cargo run --example console_only`                                 | Smallest builder-only setup with pretty console output and spans |
| `cargo run --example full_toml`                                    | TOML-driven setup; edit `examples/full_toml.logging.toml` to flip destinations without recompiling |
| `cargo run --example otel_resilient --features otel`               | OTLP export with the circuit breaker and multicast beacon active — run with and without a collector to see the behaviour |

## Comparison with alternatives

- **`tracing-subscriber` directly** — the canonical answer for one binary with one output. `tracing-init` shines when you have several binaries, several destinations, and want the same TOML to drive them all.
- **`tracing-bunyan-formatter`, `tracing-loki`, `tracing-gelf`** — single-destination crates. You can absolutely combine them by hand; `tracing-init` is the prebuilt composition.
- **`tracing-opentelemetry`** — the underlying integration that `tracing-init` uses for the `otel` feature; we add the circuit breaker, the beacon, the GELF correlation, and the configuration model on top.
- **`console-subscriber`** — used directly by the `tokio-console` feature; `tracing-init` adds destination-string/TOML/builder wiring so it shares the same lifecycle and configuration surface as the other layers.

## MSRV and stability

The crate tracks recent stable Rust (2021 edition). The 0.x line may make breaking changes between minor versions; see [`CHANGELOG.md`](CHANGELOG.md).

## Contributing

Issues and PRs are welcome. See [`CONTRIBUTING.md`](CONTRIBUTING.md) for the short version: open an issue first for non-trivial changes, run `cargo test --all-features` before submitting, and prefer one logical change per PR.

## Instrument a Rust test attempt

Enable the `logmon-test` feature on a test dependency to use the `logmon_test`
attribute. The attribute supplies the Rust test harness for synchronous tests
and accepts the usual Tokio test options for async tests. Async tests need a
direct Tokio dependency with its test macros enabled.

```rust
#[tracing_init::logmon_test]
fn rejects_empty_input() {
    tracing::info!("checking empty input");
}

#[tracing_init::logmon_test(flavor = "multi_thread", worker_threads = 2)]
async fn background_task() {
    tokio::spawn(async { tracing::info!("running in a detached task") }).await.unwrap();
}
```

The nextest wrapper sets `LOGMON_TEST_TRACE_ID` to a fresh 32-hex-digit
nonzero trace ID for each process. Without that variable, the test executes
with its ordinary tracing configuration. With it, the attribute installs a
process-wide subscriber, opens a `rust.test` span, and flushes the OTLP batch
when the test returns or unwinds. Each GELF record and OTLP span carries
`test_attempt_id`, including work on detached threads and tasks. New root spans
use the supplied trace ID. Explicitly propagated external parent contexts keep
their own native trace ID and the same attempt attribute. When the test owns
the end-to-end trace, set `LOGMON_TEST_SELECTOR=trace_id` on the wrapper to
produce cases that support `load_case(scope="focus")`. The default selector
`test_attempt_id` also counts process work that adopts an external trace.

When a test asserts on tracing events, run it in its own nextest process with
a native test attribute. Call `tracing_init::logmon_test_runtime::begin_with_layer`
once before creating spans or spawning work. This installs the assertion layer
as part of the global subscriber even when Logmon is disabled or unavailable.
It returns `Ok(Some(attempt))` with telemetry enabled and `Ok(None)` when only
assertion capture is available. Keep the attempt alive for the test body. Pass
it to `logmon_test_runtime::instrument` for an async body. For synchronous tests,
enter `attempt.span` for the body when the attempt is present.

`LOGMON_TEST_GELF_ADDR` selects the UDP destination (default `127.0.0.1:12201`).
`LOGMON_TEST_OTLP_ENDPOINT` selects the OTLP/HTTP base URL (default
`http://127.0.0.1:4318`). The default level is INFO and `RUST_LOG` controls the
filter. A process that exits abruptly may lose its last telemetry batch. The
nextest wrapper independently reports the test verdict and captured output.

See the [nextest wrapper guide](nextest-wrapper/README.md) for installation, profile configuration, retries and failure output.

## License

MIT — see [`LICENSE`](LICENSE).
