# AGENTS.md

This file provides guidance to coding agents when working with code in this repository.

## What This Project Is

The Datadog Lambda Extension ("Bottlecap") is an AWS Lambda Extension written in Rust that asynchronously collects metrics, traces, and logs from Lambda functions and forwards them to Datadog. It supports two operational modes: **On-Demand** (standard Lambda invocations) and **Managed Instance** (Lambda Managed Instances with concurrent invocations).

## Common Commands

All Rust code lives under `bottlecap/`. Run these from that directory unless noted. CI runs the same commands (`.github/workflows/rs_ci.yml`).

- Build: `cargo build`
- Test: `cargo nextest run --workspace`
- Lint: `cargo clippy --workspace --all-targets --features default`. CI also runs it with `--features default,test-mode` and with `--no-default-features --features fips`.
- Format: `cargo fmt --all -- --check`

## Testing

- Unit tests live next to the code. Integration tests are in `bottlecap/tests/`.
- Process-level tests run the real binary against a fake Lambda API and an intake that fails on demand. Read `bottlecap/tests/HARNESS.md` before you add or change one. Each reliability fix should come with one of these tests.
- Shared test inputs (telemetry batches, logs, traces, metrics, trigger events) are in `bottlecap/tests/fixtures/`. See `bottlecap/tests/fixtures/README.md`.

## Build and test fast

Opt-in shared compile cache (sccache plus one shared `CARGO_TARGET_DIR` for all worktrees). Details, measurements and the other `scripts/dev/` helpers: `scripts/dev/README.md`.

- From the repo root, in the same shell call as cargo (agent shells keep no env between calls): `eval "$(scripts/dev/setup-build-cache.sh)" && cd bottlecap && cargo build`. The first run may download sccache.
- Tests that spawn the `bottlecap` binary, and `cargo clippy`, need a per-worktree target dir: use `setup-build-cache.sh --tests` instead.
- Builds from several worktrees queue on cargo's lock (`Blocking waiting for file lock`). Do not kill them. Never `cargo clean` the shared dir.
- Run the tests the way CI does: `cargo nextest run`.

## Where New Code Goes

The `serverless-components` repo (https://github.com/DataDog/serverless-components) holds Rust crates that this extension and the Azure and Google Cloud Platform (GCP) serverless agents share, for example `dogstatsd`, `datadog-fips` and `datadog-agent-config`.

- Before you add a new functionality, check whether `serverless-components` already has it. If it does, use it from there.
- If it does not, decide whether other serverless agents can also use the code. If they can, add it to `serverless-components`, not to this repo.
- If the decision is not clear, tell the engineer to speak with the Serverless Azure and GCP team. Do the same if you must change an existing crate in `serverless-components`.

## Code Style

- Do not be overly defensive and add unnecessary checks or tests unless you have a good reason.
- Keep comments concise. Do not explain the history of a change or reference past code unless necessary.

## Pull Requests

- When creating a PR, follow the PR template at `.github/pull_request_template.md`.
- Try to keep PRs small to make review easier: usually no more than 300 lines of core code, excluding tests, dependency updates, and other generated changes.
- When making a change on a PR, update the PR title and summary if necessary.
- When reviewing a PR, make sure the PR summary accurately describes the code changes.

## Fixing RustSec Advisories

Most advisory fixes only change `bottlecap/Cargo.lock`. Run these from `bottlecap/`:

1. `cargo deny check advisories` lists the vulnerable crates. It reads the ignore list in `deny.toml`; do not add or remove ignores to make the check pass.
2. For each vulnerable crate, run `cargo update -p <crate>@<vulnerable-version>`.
3. Do not raise the version caps in `Cargo.toml`. The caps on `rustls` and `aws-lc-rs` keep the FIPS build on a certified AWS-LC module, and the cap on `rustls-native-certs` avoids a cold-start regression.
4. Run `cargo deny check advisories` again, then `dd-rust-license-tool write` to update `LICENSE-3rdparty.csv`, then build and test.
5. Fix all advisories in one PR and list each RUSTSEC id in it.

If a fix needs a `Cargo.toml` change, a new `serverless-components` revision, or has no patched release, do not work around it. Say so in the PR or report it to the engineer.

## Architecture

### Two Execution Modes

**On-Demand Mode** (standard Lambda): one concurrent execution per environment. Configurable flush strategies:
- `end` — flush only at end of invocation
- `end,<ms>` — flush at end + periodic interval
- `periodically,<ms>` — periodic blocking flushes
- `continuously,<ms>` — non-blocking background flushes
- `default` — adaptive (starts with `end`, switches to periodic after ~20 invocations)

**Managed Instance Mode** (detected via `AWS_LAMBDA_INITIALIZATION_TYPE`): multiple concurrent invocations; background continuous flushing always active.

### Core Data Flow

```
Event sources
  ├─ Lambda Extension API (INVOKE / SHUTDOWN polled via `extension::next_event`)
  ├─ Telemetry Listener   (logs from the Lambda telemetry API)
  ├─ Lifecycle Listener   (HTTP endpoints called by tracer libs: start/end invocation)
  ├─ DogStatsD Listener   (custom metrics)
  └─ Trace / OTLP agents  (traces from tracer libs)
        ↓
  Event Bus (central async distribution)
        ↓
  Aggregator Services (batch collection)
      LogsAggregatorService / TraceAggregatorService / MetricsAggregatorService
        ↓
  Flush Control (decides when to flush, per mode + strategy)
        ↓
  Flusher Services (send to Datadog intake)
      LogsFlusher / TraceFlusher / MetricsFlusher
```

### Key Source Locations (`bottlecap/src/`)

| Path | Purpose |
|------|---------|
| `bin/bottlecap/main.rs` | Entry point; initializes all subsystems for both modes |
| `config/` | Configuration parsing (flush strategy, AWS env, log level) |
| `event_bus/` | Central async event distribution |
| `lifecycle/` | Lambda invocation lifecycle events and flush control logic |
| `logs/` | Log aggregation and flushing |
| `traces/` | Trace processing, stats generation, flushing (most complex subsystem) |
| `metrics/` | Enhanced Lambda runtime metrics (lambda lifecycle, filesystem, usage). DogStatsD UDP server itself lives in the external `dogstatsd` crate |
| `otlp/` | OpenTelemetry Protocol (HTTP + gRPC) support |
| `proxy/` | HTTP proxy intercepting Lambda Runtime API requests (LWA, AppSec, trace propagation) |
| `appsec/` | Application Security Monitoring |
| `tags/` | Tag extraction and propagation |
| `fips/` | FIPS mode cryptography support |

## Gotchas

### Be careful adding logs inside the logs pipeline

The extension re-ingests its own stdout/stderr as logs, so a line logged while handling a log
(in `logs/` — processor, agent, flusher) feeds back through the same pipeline. In a
per-log-line hot path this self-amplifies into a flood of both CloudWatch and Datadog logs,
worst at `DD_LOG_LEVEL=debug`.

Avoid logging in this area unless necessary; prefer a temporary instrumented build, or surface
signal via a metric instead.
