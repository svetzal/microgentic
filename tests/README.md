# CLI and terminal coverage

## The test I/O rule

Tests do no I/O (Stacey, 2026-12-14). The gate
`cargo test --locked --all-targets --all-features` starts no processes, opens
no terminals or sockets, reads and writes no files, reads no environment
variables and uses no real clock or sleep. A test that needs a real terminal
or OS process is an integration test: it carries
`#[ignore = "integration: <what it needs>"]` and runs every night and
before every release, never in the build gates. One command runs every suite in
the table:

```sh
cargo test --locked --all-features --tests --no-fail-fast -- --ignored --skip replay_preserved
```

`.github/workflows/nightly.yml` runs it on each shipped platform and reports a
failure in an issue assigned to the repository owner. The commands in the table
run one suite each, for diagnosis.

| Integration suite | Command | What it needs |
| --- | --- | --- |
| `tests/tui.rs` | `cargo test --all-features --test tui -- --ignored` | A pseudo-terminal, the executable, its worker processes, session files and signals |
| `tests/termination.rs` | `cargo test --all-features --test termination -- --ignored` | The executable, its project commands, named pipes and signals |
| `tests/microgentic_cli.rs` | `cargo test --all-features --test microgentic_cli -- --ignored` | The executable's exit status and its configuration file |
| Unix descendant timeouts | `cargo test --locked --all-features --lib tools::tests::descendant_timeout:: -- --ignored` | A shell, `mkfifo`, and process groups |
| Ignored lib tests | `cargo test --locked --all-features --lib -- --ignored --skip replay_preserved` | A shell, `patch`, Git, named pipes, process groups, symbolic links and file locks |

The two `replay_preserved` lib tests stay manual, because they need a preserved
trace, named by `HARNESS_FILE_OBSERVATION_REPLAY_TRACE`.

Files and commands go through the gateways in `src/project_io.rs`. Its `memory`
module holds the in-memory project and the scripted commands that the gate's
tests use. Symbolic links exist only in the integration tests.

Every effect of a run is a field of `RunIo`: files, commands, environment
lookup, working directory, wall clock, model gateways and the termination watch.
Public functions such as `agent::run_agent` pass `RunIo::real()` to the function
that does the work, for example `run_agent_in`. Tests call that same function
with other values. No code looks an effect up from a task or thread, and no
production code is compiled out under test: `tests/structural_coupling.rs`
rejects `task_local!`, `.try_with(` and `cfg(not(test))` in these modules.

The wall clock is the `Clock` trait. `memory::SteppingClock` gives a fixed time,
or a new time at each reading where one workspace needs different file names.
Durations and timeouts use Tokio's clock, which tests pause and advance.

The recovery caller tests exercise the `agent::run_agent` path through an
injected worker gateway. The gateway scripts failures built in memory with
Mojentic's `Failure::new` and `Failure::with_cause`. For wire events,
`reqwest::Request::new` creates a request value whose body the in-memory wire
observer consumes. This path performs no client construction, certificate
loading or network I/O.

## Trace recording

The tests in `trace::tests` use a fixed clock by default. Two tests drive
`TraceRecorder::create_in`, which public `TraceRecorder::create` wraps, with
in-memory project files and scripted UTC times.

| Test | Coverage |
| --- | --- |
| `public_recorder_writes_scripted_timestamps_and_events_in_order` | The literal nanosecond filename and ordered JSONL records with the exact timestamp, kind, and payload from `event` and `value_event`. |
| `public_recorders_number_collisions_and_preserve_the_existing_trace` | Literal numbered filenames, creation order in the directory listing, and the original bytes of a pre-existing trace after another recorder writes an event. |

The opt-in filesystem test uses the fixed clock so that sequential and
concurrent recorders contend for names at the same instant.

```sh
cargo test --locked --all-features --lib trace::tests::rapid_and_concurrent_recorders_share_a_directory -- --ignored --exact
```

## CLI contract intake

| Former `tests/microgentic_cli.rs` case | In-process replacement |
| --- | --- |
| `prompt_must_match_an_authoritative_contract_before_a_run_is_created` | `cli::command_line::mismatched_contract_prompt_is_rejected_before_creating_the_trace_directory` drives `microgentic run` through CLI parsing and dispatch. The real dispatch error carries the contract-authority diagnostic and maps to exit status 1. The exact explicit trace path remains absent, including as an empty directory, and the gateway receives no provider request. |

## Recovery caller boundary and worker characterization

Stacey's revised 2026-10-19 boundary supersedes the earlier retirement of
Microgentic's recovery consumption. `src/recovery_test_io.rs` calls
`agent::run_agent_at`, the function behind public `agent::run_agent`, through its
settings validation, completion controls, actual `WorkerGateway`, tool dispatch,
trace binding and evidence settlement. The test passes its double in as
`RunIo::models` (`src/model_gateways.rs`) and pauses Tokio's clock.
`ModelGateways::worker` is the only step that differs from a shipped run: there,
`ProviderGateways` puts Mojentic's recovery gateway inside the `WorkerGateway`.
Policy construction is shared, including the actual operator-admission callback.
The build resolves Mojentic 4.0.2, which adds the public `Failure::new` and
`Failure::with_cause` constructors for callers such as Microgentic.

The double emits Mojentic lifecycle-bearing completions and wire-observer
inputs in process. `failure_fixture` builds each `RecoveryError` from a
`Failure` value with the same metadata and wrapped causes as the previous
fixture. The registered harnesses in `fixtures/recovery/` and
`fixtures/progress/` remain preserved outside repository test execution.

Focused command: `cargo test --locked --lib recovery_test_io`.
All R labels below name tests in that module:

| Label | Test suffix after `public_run_` | `run_agent` call line at `9863f0a` | Reachability |
| --- | --- | --- | --- |
| R1 | `rejects_fragmented_credentials_before_tool_execution` | 469 | Scripted stream rejects contaminated semantic output. |
| R2 | `retains_complete_lifecycle_identity_and_exact_capture_without_optional_metrics` | 556 | Successful scripted stream writes captures through the memory project. |
| R3 | `capture_failure_rejects_completed_tools` | 610 | Scripted capture settlement fails after the observer has run. |
| R4 | `dropped_reasoning_stream_retains_ordered_cancellation_and_capture` | 691 | Scripted stream drop emits cancellation evidence and settles the capture. |
| R5 | `settlement_uses_exactly_five_seconds_of_injected_time` | 641 | Scripted stream omits the terminal event and the test advances the paused clock. |
| R6 | `propagates_all_terminal_outcomes_with_full_failure_payloads_both_providers` | 976 | Calls `failure` before dispatch for each provider and outcome. |
| R7 | `tool_fragments_are_not_executed_and_completed_tool_executes_once` | 1024 | Executes the completed tool through scripted commands. |
| R8 | `filters_credentials_in_every_semantic_and_tool_fragment_channel` | 1120 | Scripted stream rejects contaminated semantic and tool data. |
| R9 | `admission_binds_full_failure_digest_and_attempt_identity` | 1243 | Calls `failure` before dispatch. The contaminated-header case also calls it through the wire observer rejection and skips the admission command. |
| R10 | `validates_every_recovery_setting_before_dispatch_or_trace_creation` | 1323 | Settings validation returns before gateway selection or trace creation. |
| R11 | `wire_credentials_are_redacted_in_exactly_identified_captures` | 1369 | Calls `failure` during the scripted stream when the wire observer rejects the credential. |
| R12 | `retains_retry_identities_ordered_lifecycle_metrics_and_both_capture_bodies` | 1493 | Calls `failure` before dispatch to script the first attempt's lifecycle. |
| R13 | `safe_prefix_mismatch_and_empty_fragments_preserve_visible_bytes` | 1412 | Scripted stream completes after emitting safe fragments. |
| R14 | `failure_without_identity_uses_history_for_settlement_and_retains_absent_evidence` | 1545 | Calls `failure` before dispatch, then clears its identity. |
| R15 | `preserves_permanent_status_and_partial_output_failure_evidence` | 1600 | Calls `failure` before dispatch for each status. |
| R16 | `safe_tool_key_boundaries_keep_truncated_fragments_inert` | 1662 | The completed-call variant executes through scripted commands. The fragment-only variant completes without executing a tool. |
| R17 | `rejects_an_admission_command_that_never_answers` | 1714 | `reject_pending_admission` calls `failure` before dispatch. The scripted command times out on the paused clock. |
| R18 | `cancellation_before_terminal_delivery_prevents_completed_tool_execution` | 1809 | Scripted cancellation stops delivery of the completed tool. |

The executable-override regression
`public_run_uses_injected_gateway_without_consulting_executable_overrides`
exercises the run with a successful scripted completion and environment
tripwires for both overrides. Provider construction and the overrides belong to
`ProviderGateways`, which the injected gateways replace. `RunIo` supplies
in-memory project operations, an empty environment by default, a fixed UTC clock
and a termination watch that never fires.
`a_termination_signal_cancels_the_request_and_names_itself_in_the_outcome`
passes in a watch that reports signal 15. Real signals stay in
`tests/termination.rs`. The untyped and cancelled output-limit cases also use the
in-memory fixture. The separately ignored real-process admission case uses
`reject_pending_admission` with its real command gateway.

### Recovery construction contract

The required build gate runs
[`recovery_error_construction.rs`](recovery_error_construction.rs) against the
locked registry artifact. The compile-time
[contract](contracts/recovery_error_construction_v1.json) is the exact Mojentic
`recovery-error-construction-v1` JSON. The test checks its SHA-256
`55f33ea3df9d84ee38772cd9a50c0e049ba5b817afe0a8b8f00a8303b44272f2` and verifies
`without_cause`, `direct_typed_cause`, `typed_cause_inside_io_error`,
`private_text_cause`, and `last_cause_wins`. Each case checks constructor
defaults, cause inspection and the serialized failure and history. The private
text case also establishes that the cause remains readable by explicit
inspection while absent from ordinary serialization, Debug and Display.

The Mojentic 4.0.2 registry artifact identifies provider commit
`2748baf0ec33edc434c6ac6e55c837524181f12c`. Its release run passed both the
source tests and extracted-package contract verification.
[Provider release test job](https://github.com/svetzal/mojentic-ru/actions/runs/51852080099/job/160307277224)

At the public `run_agent` boundary, changing the inner
`CompletionDecodeError::Length` to text in the same wrapped I/O error made
`public_run_output_limit_explains_reasoning_and_partial_output_without_replay`
fail at `lost output limit diagnosis` (exit 101). Restoring the typed cause
passed (exit 0). The two providers, two stream shapes, no-retry assertion and
unfinished-tool marker checks use the injected gateway and memory project.
The landed consumer commit is `06097bf81aaec11b2c257a98e16dbd4cf1d74dba`.
Its binary source diff against `c68af41ba3f04cf286fbce28b0bd5902cf746e7c`,
excluding `.hone-gates.json`, matches the recorded SHA-256
`89bbe55dc13e60a6b95dd43f87753e00b7c76ce2824fc10b7549015308a491fc`.
[The gate record](../.hone-gates.json) retains the consumer results and the
earlier verification for `9863f0a`.

The following inventory characterizes every `CASES` entry, including expansion
of `CREDENTIAL_REGRESSIONS`, `BOUNDARY_CREDENTIALS` and `BOUNDARY_CONTROLS`.
The original runs each case for both provider HTTP adapters. The replacement
checks shared Microgentic consumption; R6 also selects each provider explicitly.
Provider-specific parsing, retry policy and remote behavior are explicitly
retired here, not proved by the consumer double.

| Former `worker_conformance.py` case | Replacement evidence | Ownership/disposition |
| --- | --- | --- |
| `503_success` | R12; R9 | Exact ordered lifecycle, distinct attempt identities, stable logical identity, two captured bodies and metrics retained. HTTP resend policy and identical provider-encoded retry requests retired. |
| `disabled` | R6; R10; R7 | Default no-recovery settings, exhausted error, no capture and actual tool journey retained; provider one-attempt dispatch policy retired. |
| `one_attempt_capture` | R2; R6 | Capture with recovery disabled, exact metadata/bodies, absent optional metrics and exhausted error retained; HTTP attempt selection retired. |
| `persistent504` | R6; R12 | Exhausted typed error and multi-attempt identity/accounting/capture retained; selection of three HTTP attempts and retry history construction retired. |
| `reject` | R9; R6 | Actual Microgentic operator callback rejects proof; full input/digest and typed admission-rejected error retained. |
| `plain_allow` | R9 | Unbound allow proof rejected by actual operator callback; exact callback input retained. |
| `wrong_digest` | R9 | Incorrect request digest rejected by actual operator callback; exact callback input retained. |
| `pending` | R17; R6 | Actual operator callback remains pending (scripted in the gate, on a FIFO in the integration test); injected five-second timeout rejects, with no replay. Provider admission scheduling retired. |
| `no_admission` | R6 | Absent admission settings and full admission-required error retained; provider requirement classification retired. |
| `retry_seconds_inside` | R12; R6 | Full delay/retry lifecycle and terminal delay-ceiling/budget errors retained. Parsing Retry-After seconds/dates, eligibility and scheduling belong to Mojentic; retired here. |
| `retry_date_inside` | R12; R6 | Full delay/retry lifecycle and terminal delay-ceiling/budget errors retained. Parsing Retry-After seconds/dates, eligibility and scheduling belong to Mojentic; retired here. |
| `retry_seconds_outside_ceiling` | R12; R6 | Full delay/retry lifecycle and terminal delay-ceiling/budget errors retained. Parsing Retry-After seconds/dates, eligibility and scheduling belong to Mojentic; retired here. |
| `retry_date_outside_ceiling` | R12; R6 | Full delay/retry lifecycle and terminal delay-ceiling/budget errors retained. Parsing Retry-After seconds/dates, eligibility and scheduling belong to Mojentic; retired here. |
| `retry_seconds_outside_budget` | R12; R6 | Full delay/retry lifecycle and terminal delay-ceiling/budget errors retained. Parsing Retry-After seconds/dates, eligibility and scheduling belong to Mojentic; retired here. |
| `retry_date_outside_budget` | R12; R6 | Full delay/retry lifecycle and terminal delay-ceiling/budget errors retained. Parsing Retry-After seconds/dates, eligibility and scheduling belong to Mojentic; retired here. |
| `cancel_request` | R4; R6; R18; executable `termination` tests | Ordered failed/cancelled payloads on stream drop, cancellation token before terminal tools, settlement and process signals retained. HTTP request/admission/backoff/terminal-body cancellation checkpoint selection belongs to Mojentic; retired here. |
| `cancel_admission` | R4; R6; R18; executable `termination` tests | Ordered failed/cancelled payloads on stream drop, cancellation token before terminal tools, settlement and process signals retained. HTTP request/admission/backoff/terminal-body cancellation checkpoint selection belongs to Mojentic; retired here. |
| `cancel_backoff` | R4; R6; R18; executable `termination` tests | Ordered failed/cancelled payloads on stream drop, cancellation token before terminal tools, settlement and process signals retained. HTTP request/admission/backoff/terminal-body cancellation checkpoint selection belongs to Mojentic; retired here. |
| `cancel_terminal` | R4; R6; R18; executable `termination` tests | Ordered failed/cancelled payloads on stream drop, cancellation token before terminal tools, settlement and process signals retained. HTTP request/admission/backoff/terminal-body cancellation checkpoint selection belongs to Mojentic; retired here. |
| `cancel_terminal_body` | R4; R6; R18; executable `termination` tests | Ordered failed/cancelled payloads on stream drop, cancellation token before terminal tools, settlement and process signals retained. HTTP request/admission/backoff/terminal-body cancellation checkpoint selection belongs to Mojentic; retired here. |
| `partial_reasoning` | R4; R6; R15; R16 | Partial text/progress and interrupted error retention; incomplete tools remain inert. Provider partial-frame decoding and interruption classification retired. |
| `partial_content` | R4; R6; R15; R16 | Partial text/progress and interrupted error retention; incomplete tools remain inert. Provider partial-frame decoding and interruption classification retired. |
| `partial_tool` | R4; R6; R15; R16 | Partial text/progress and interrupted error retention; incomplete tools remain inert. Provider partial-frame decoding and interruption classification retired. |
| `keepalive` | R12; `cli::recovery_prerequisites` | Ordered normalized progress/metrics, no invented semantic progress and exact terminal accounting retained. Parsing provider keepalive frames retired. |
| `protocol` | R6; R15 | Typed failure propagation, optional evidence and partial output retained; malformed provider frame decoding/classification retired. |
| `permanent_400` | R15; R6 | Exact status, permanent classification, partial-output progress, typed failure and rendered partial text retained. HTTP status/framing/truncation classification retired. |
| `permanent_401` | R15; R6 | Exact status, permanent classification, partial-output progress, typed failure and rendered partial text retained. HTTP status/framing/truncation classification retired. |
| `permanent_403` | R15; R6 | Exact status, permanent classification, partial-output progress, typed failure and rendered partial text retained. HTTP status/framing/truncation classification retired. |
| `permanent_400_truncated` | R15; R6 | Exact status, permanent classification, partial-output progress, typed failure and rendered partial text retained. HTTP status/framing/truncation classification retired. |
| `permanent_401_truncated` | R15; R6 | Exact status, permanent classification, partial-output progress, typed failure and rendered partial text retained. HTTP status/framing/truncation classification retired. |
| `permanent_403_truncated` | R15; R6 | Exact status, permanent classification, partial-output progress, typed failure and rendered partial text retained. HTTP status/framing/truncation classification retired. |
| `credential_header` | R9 | Actual wire observer marks echoed header as identifying metadata redacted; operator callback is not launched. HTTP authentication/header validation belongs to Mojentic. |
| `credential_raw` | R11 | Fragmented raw bytes rejected and capture replaced by exact credential-withheld bytes and metadata; no completed tool execution. |
| `credential_semantic` | R1; R8 | Cross-fragment and cross-channel credentials reject public run before completed tools; trace and reconstructed renderer text remain safe. |
| `credential_error` | R11; R6 | Credential-bearing error body withheld; safe typed error serialized. Provider error-body classification is retired. |
| `capture_failure` | R3 | Destination becomes unwritable after accepted wire evidence; actual finish/settlement rejects completion, persists observer-failed outcome and blocks tools. |
| `tool_once` | R7; R12 | Actual shell marker equals exactly one execution; partial fragments never dispatch; literal call ID and complete assistant tool call preserved in follow-up request. HTTP retry placement retired. |
| `stream_drop_cap` | R4; R5 | Actual reasoning cap drops gateway stream; full ordered failed/cancelled lifecycle, exact capture, progress and next-turn completion retained. Missing terminal evidence rejects after exactly five injected seconds. |
| `empty_content_prefix_control` | R13 | Empty content fragments and prefix mismatch preserve exact visible text without contamination or retry. |
| `credential_reasoning_interleaved` | R8; R1; R11 | Gateway fragments, completed tools and renderer privacy retained; provider SSE/NDJSON decoding retired. |
| `credential_content_interleaved` | R8; R1; R11 | Gateway fragments, completed tools and renderer privacy retained; provider SSE/NDJSON decoding retired. |
| `credential_tool_arguments` | R8; R1; R11 | Gateway fragments, completed tools and renderer privacy retained; provider SSE/NDJSON decoding retired. |
| `credential_tool_name` | R8; R1; R11 | Gateway fragments, completed tools and renderer privacy retained; provider SSE/NDJSON decoding retired. |
| `credential_tool_id` | R8; R1; R11 | Gateway fragments, completed tools and renderer privacy retained; provider SSE/NDJSON decoding retired. |
| `credential_tool_completed` | R8; R1; R11 | Gateway fragments, completed tools and renderer privacy retained; provider SSE/NDJSON decoding retired. |
| `credential_tool_escaped` | R8; R1; R11 | Gateway fragments, completed tools and renderer privacy retained; provider SSE/NDJSON decoding retired. |
| `credential_tool_mixed` | R8; R1; R11 | Gateway fragments, completed tools and renderer privacy retained; provider SSE/NDJSON decoding retired. |
| `credential_tool_key_boundary_truncated` | R8; R1; R11 | Gateway fragments, completed tools and renderer privacy retained; provider SSE/NDJSON decoding retired. |
| `credential_tool_key_boundary_completed` | R8; R1; R11 | Gateway fragments, completed tools and renderer privacy retained; provider SSE/NDJSON decoding retired. |
| `credential_tool_key_boundary_escape_tail` | R8; R1; R11 | Gateway fragments, completed tools and renderer privacy retained; provider SSE/NDJSON decoding retired. |
| `tool_key_boundary_control_truncated` | R16; R7 | Safe key-boundary fragments remain inert; completed tool executes once. Provider completion-marker/parser classification retired. |
| `tool_key_boundary_control_completed` | R16; R7 | Safe key-boundary fragments remain inert; completed tool executes once. Provider completion-marker/parser classification retired. |

`validate_cli` scenarios `disabled_tuning`, `zero_attempts`, `zero_budget`,
`delay_order`, `tool_admission`, `tool_capture` and `parent_capture` map one for
one to R10: exact diagnostic, empty gateway requests and no trace creation.
`tests/microgentic_cli.rs::recovery_help_explains_wire_attempts_and_examples`
retains executable help success, empty stderr, Wire attempts and Examples.

The original assertions after `run_case` dispatch are characterized as follows:

| Meaningful original assertion family | Replacement or explicit retirement |
| --- | --- |
| No server-handler failures; exact POST route, HTTP body length/authentication; worker SHA and sanitized child environment | Mojentic/OS harness diagnostics retired. No network or old-binary equivalence is claimed. |
| Request count, identical retry bytes, stream field, nonempty tools and provider-specific control fields | HTTP resend/encoding belongs to Mojentic and is retired. R1 captures complete model/control debug fields; `cli::gateway_requests`, `cli::benchmark_continuity` and `cli::recovery_prerequisites` retain exact complete messages, descriptors and controls. R7 retains tool result wiring. |
| Exactly one trace; recovery flags/attempt count; logical IDs stable and attempt IDs distinct; wire-attempt ledger | R2/R12 compare complete ordered lifecycle payloads with literal full UUIDs and wire-attempt numbers, exact capture paths/bytes and accounting. R9 checks actual configured attempt limit in run.started; R10 rejects settings before traces. |
| Admission input has exactly failure and digest; prior identity, digest and zero observed progress; reject bare allow, wrong digest, pending and contaminated identifying metadata | R9 checks the complete independently specified input and actual callback decisions; R17 controls its pending deadline. Mojentic's decision to request admission is retired. |
| Exact final failure, permanent HTTP statuses/classification, meaningful observed partial progress | R6 compares full typed errors and trace payloads for all ten outcomes and both providers. R15 retains exact 400/401/403, observed/delivered bytes and tool progress; R14 retains absent identity/status/phase/metrics and history fallback. Provider classification is an input, not a verified result. |
| One attempt-failed before cancelled, no success for dropped attempt; terminal raw byte count, no partial/contaminated tool dispatch | R4 compares the entire lifecycle sequence, full progress and both distinct request identities. R18 covers cancellation after provider success before queued terminal tools are consumed. R1/R3/R7/R8/R16 check real marker-file effects and inert fragments. Executable signal/process-group tests remain. |
| DONE, one or two successful completions, request depths 0/1, native reasoning, provider metrics eval 7/prompt 11/TPS 7.0 | R2/R4/R7/R12 assert actual final summaries; R12 checks final metrics once with exact duration/counts and no duplicate raw metrics. Existing CLI request/prerequisite tests retain ordered progress, native history and depths. |
| Renderer succeeds, Request recovery cards, partial content/reasoning, no reconstructed secret across text/tool fields, safe prefix mismatch | R8 renders actual caller traces and reconstructs complete semantic text; R15 checks exact rendered partial text. R13 checks exact safe visible text; existing ordinary-noop/UTF-8 filter tests remain supplemental. |
| Credential-free stdout/stderr/artifacts, no replay/admission after contamination, meaningful progress for contaminated fields | Public errors, actual trace/renderer text, inert tool effects and one incoming completion are checked in R1/R8/R11. R9 blocks admission on contaminated headers. R4/R15 retain observed progress. Raw provider observation construction is retired; `cli::recovery_prerequisites` retains captured CLI output privacy. |
| Completed captures count, exact/redacted flags, original request SHA, exact request/response bytes, cancellation prefix length, no pending files | R2/R12 assert complete literal capture identities, request/response bytes and exact metadata. R11 asserts exact withheld bytes, hash and redacted/nonexact metadata. R4 asserts exact partial capture bytes matching terminal progress. R3 tests actual persistence failure. |

No cross-repository boundary changed. The consumer fixtures are not a
provider-verified Mojentic contract set. Mojentic provider verification is
outside this repository and is not claimed. Retained executable contracts are
`microgentic_benchmark_continuity.v1`, SHA-256
`6d106ed8ca6393de4d2186aba9904370a18253cc445f3d8df6111b314c1ec241`,
and `microgentic_terminal_outcome_contract.v1`, SHA-256
`6c8afe8fe658944da93d4b8f582d74e20a16d8ef59b1dfa3f128592df1183f37`.
The first runs in the Rust gate; the second is verified by its Rust producer
and Python consumer tests in this same repository. Both sides are tested on the
same working revision, based on delivered trunk
`19d98ce2789f6918947868e8587a3614e35d83f9`; Foundry owns committing the changes.
These unchanged local contracts do not verify the Mojentic dependency.

The hardest acceptance probe disables only WorkerGateway's content credential
filter, observes a completed shell tool write its marker (rejection), then
restores the filter and observes the same public run reject before execution.
The five-second evidence drain and operator wait use the shipped Tokio timeouts;
the tests pause and advance Tokio's clock.

## Remaining timing and I/O audit

Cargo's `tests/` layout is not permission to use real network
infrastructure, in the gates or in the integration suites. The required Rust and
benchmark Python test sources were searched for sockets/servers, real sleeps
and elapsed-time assertions. Registered experiment fixtures are preserved and
excluded from repository test invocation.

| Existing test | Retained deterministic evidence |
| --- | --- |
| `cli::command_line::the_conversation_without_a_terminal_points_at_run_and_exits_one` | The dispatcher receives "no terminal" as a value and fails with the run diagnostic, empty stdout and status 1. The executable's own status is in the integration suite. |
| `tools::tests::descendant_timeout::timed_out_{declared_probe,shell_command}_kills_descendant_process_group` | Ignored Unix checks in `tests/support/descendant_timeout.rs`. Descendant FIFO readiness precedes manual advancement by 999 ms and then 1 ms. The one-second diagnostic, absence of a released survivor's marker, and writer EOF prove group cleanup. |
| `tools::tests::a_shell_command_times_out_at_its_limit_and_not_before` | In-memory command never returns. Both the ordinary and declared paths stay pending at 999 ms and report the one-second timeout at 1,000 ms. |
| `tui::input::tests::interrupted_wait_only_spends_the_remaining_timeout_and_returns_idle` | The scripted poll checks the supplied descriptor and `POLLIN` on both calls. After 12 ms of simulated time and an interruption, the budgets are exactly 30 ms and 18 ms. A poll with no events returns `Idle`. |
| `tui::input::tests::typed_input_is_ready_on_the_first_poll` | The scripted poll receives the supplied descriptor, `POLLIN` and 30 ms. One readable result returns `Ready`. |
| `tui::input::tests::a_hang_up_closes_even_with_bytes_waiting` | The scripted wait returns `Closed` for a hang-up, including when the same poll reports readable bytes. |
| `trace::tests::runs_at_the_same_instant_get_distinct_files_in_order` | Fixed timestamp, twelve unique files and exact creation/name order; no throughput threshold. |
| Executable signal, TUI and FIFO support | The ignored suites exercise real signal and process-group delivery, descriptor readiness, FIFO gates and terminal restoration. Condition-variable deadlines detect missing events. |

The TUI evidence inventory's shell example now names
`read -r release < tool-control`, matching the actual synchronized journey.
Production monotonic clocks, signal grace periods and observational command
strings are not test sleeps. Disabling only the process-group kill makes both
descendant timeout tests reject the surviving process marker; restoring SIGKILL
retains the same checks. No new dependency or Tokio feature is needed.

### I/O checker findings and reachability

The Guidelines `use-purpose-specific-test-layers` check reports no outside call
in the tests under `src`. The helpers that only the ignored suites run are in
`tests/support/`. The library compiles the two scripted gateways from there, so
that the spawned executable can use them. The regular build runs only their
in-memory tests. The table lists each outside call in these helpers, and the one
request value that the recovery tests build and never send.

The executable overrides require Unix, `termination-test-provider` and the
`microgentic_termination_test_build` cfg. `build.rs` emits that cfg only when
Cargo's `PROFILE` is `debug`. The ignored `tests/termination.rs` cases launch
the executable with `MICROGENTIC_TERMINATION_SCRIPT`. The ignored
`tests/tui.rs` cases supply `MICROGENTIC_TUI_SCRIPT` when launching the TUI and
workers. The environment keys select prepared fixture directories.

- Only `ProviderGateways::worker` reaches
  `termination_test_provider::override_gateway` and then
  `tui_test_provider::gateway`. In-process tests pass in other gateways. The
  termination override reads the fixture command and opens the control and event
  FIFOs.
- The TUI override, through `ProviderGateways::direct`, also serves
  `ContextWindow::discover_in` from CLI run and conversation setup, and `sessions::refresh_intent` from the TUI session
  summary refresh. Its metadata, summary completion and streaming operations
  touch the fixture directory after the override reads the script variable.
  Context discovery and CLI outcome tests call `ContextWindow::discover_in` with
  the injected outcome gateway and a paused clock. The in-process session
  tests exercise summarization with an injected gateway.
- Both ignored timeout cases call `assert_timeout_kills_descendants` with
  `Some("timeout-probe")` or `None` and enter the same private
  `ShellCommandTool::shell_effect` as the in-memory test. The integration helper
  lives under `tests/support/` and is included in the Unix lib test build so it
  can reuse `shell_effect`. The cases pause and advance Tokio's clock.
- `Gateway::complete_stream_with_recovery` constructs the request value in the
  scripted `Step::Wire` arm and attaches the supplied byte body.
  `WireObserver::observe` passes `WireEvent::Request` to `Evidence`, which reads
  the bytes, filters credentials and records the digest and capture through the
  in-memory project. The URL is fixture data. This path creates no client,
  opens no connection and sends no request.

| Location | Source expression and effect |
| --- | --- |
| `tests/support/termination_test_provider.rs:24` | `std::fs::read_to_string(root.join("command"))` reads the ignored termination fixture's command. |
| `tests/support/termination_test_provider.rs:25` | `OpenOptions::new().read(true).write(true).open(root.join("control"))` opens the termination control FIFO. |
| `tests/support/termination_test_provider.rs:29` | `OpenOptions::new().write(true).open(root.join("events"))` opens the termination event FIFO. |
| `tests/support/termination_test_provider.rs:37` | `FifoReceiver::from_owned_fd(control.into())` wraps the already-open termination control FIFO. |
| `tests/support/termination_test_provider.rs:38` | `FifoSender::from_owned_fd(events.into())` wraps the already-open termination event FIFO. |
| `tests/support/tui_test_provider.rs:31` | `std::fs::OpenOptions::new().create(true).append(true).open(self.0.join("metadata.jsonl"))` opens the context lookup log. |
| `tests/support/tui_test_provider.rs:37` | `std::fs::read(self.0.join("metadata.json"))` reads the context lookup reply. |
| `tests/support/tui_test_provider.rs:57` | `std::fs::OpenOptions::new().create(true).append(true).open(self.0.join("summary_requests.jsonl"))` opens the intent summary request log. |
| `tests/support/tui_test_provider.rs:64` | `std::fs::read(self.0.join("metadata.json"))` reads the scripted intent summary. |
| `tests/support/tui_test_provider.rs:123` | `std::process::Command::new("mkfifo").arg(&reply).status()` creates the stream reply FIFO. |
| `tests/support/tui_test_provider.rs:130` | `std::fs::OpenOptions::new().read(true).write(true).open(&reply)` opens the stream reply FIFO. |
| `tests/support/tui_test_provider.rs:136` | `std::fs::OpenOptions::new().write(true).open(root.join("requests"))` opens the stream request FIFO. |
| `tests/support/tui_test_provider.rs:146` | `FifoReceiver::from_owned_fd(reader.into())` wraps the already-open stream reply FIFO. |
| `tests/support/descendant_timeout.rs:14` | `tempfile::tempdir()` creates the workspace for each opt-in timeout path. |
| `tests/support/descendant_timeout.rs:17` | `std::process::Command::new("mkfifo").arg(temp.path().join(name)).status()` creates its two FIFOs. |
| `tests/support/descendant_timeout.rs:24` | `std::fs::OpenOptions::new().read(true).write(true).open(temp.path().join("control"))` opens the timeout control FIFO. |
| `tests/support/descendant_timeout.rs:33` | `std::fs::File::open(events)` opens the FIFO that reports descendant readiness and EOF. |
| `src/recovery_test_io.rs:174` | `reqwest::Request::new(reqwest::Method::POST, "http://unused.invalid/completion".parse().unwrap())` creates the value for the in-memory wire observer. |

## Recovery prerequisite characterization

This inventory was made before replacing `tests/recovery_prerequisites.rs`.
The replacement lives in `src/cli/recovery_prerequisites.rs` under `cfg(test)`.

| Original evidence | Disposition |
| --- | --- |
| `reviewed_recovery_stream_preserves_worker_frame_progress`: clean child environment; HTTP POST route, body length and framing; three identical encoded requests | Retire provider-owned transport diagnostics under Stacey's 2026-10-18 removal of real-connection tests. |
| Legacy stream: four progress frames, initial zero content/thinking/tools and not done; one metrics frame with eval count 7 and 7 tokens/s | Preserve Microgentic's consumption of independently specified progress and metrics through the CLI gateway replacement. |
| Raw recovery: stable identity and wire attempt 1 on progress/metrics/completion; exact reasoning and DONE; no tools or failure; raw byte count; terminal usage 7/11 and eval duration 1,000,000,000 ns; ordered progress/progress/reasoning/progress/content/progress/metrics/completed | Provider parsing belongs to Mojentic. Microgentic identity, byte accounting, terminal evidence and recovery event consumption are retained by the recovery caller tests above; normalized telemetry remains in this prerequisite suite. |
| Raw and convenience progress/metrics equal legacy after discarding client timing; persisted response/request bodies and assertions identifying reviewed revision | Retire cross-adapter comparisons and diagnostic artifacts. A scripted gateway does not verify Mojentic, recovery conformance, HTTP encoding or stream decoding. |
| `actual_worker_provider_paths_preserve_progress_prerequisites`: Python subprocess succeeds; both provider cases complete | Replace with separate Ollama and oMLX cases through the production CLI parser/dispatcher and public agent API. |
| Python handler: expected route, oMLX Bearer credential, no handler failures; subprocess exit 0; exactly one request; DONE summary; exactly one trace | Preserve dispatcher success, complete single gateway request, DONE and single trace. Route/authentication and process/environment plumbing are provider/OS diagnostics, retired. |
| Python artifact loop: secret absent from stdout, stderr, trace, response and every request | Preserve absence from captured stdout/stderr, trace, gateway input and scripted response artifacts. No HTTP headers or environment are serialized by the replacement. |
| Python reasoning/tools/controls: native thinking event, stream true, nonempty tools, interaction limit 1; Ollama think true and num_predict 8192; oMLX max_tokens 8192, enable_thinking true, preserve_thinking true | Preserve native reasoning, limit and actual interaction count 1, complete tool descriptors and completion controls; verify Microgentic's provider-control trace. HTTP stream and field encoding remain Mojentic-owned. |
| Python Ollama telemetry: four progress payloads, first content/thinking/tools all zero; one metrics payload, eval 7, prompt 11, throughput 7.0 | Preserve full ordered progress payloads and provider metrics with independent literal expectations, including durations and optional fields. |
| Python response/request/stdout/stderr/assertion files and worker executable SHA-256 | Use temporary CLI artifacts and Rust assertions; no frozen binary provenance claim. Registered Python harness and its inputs remain unchanged. |

The worker matrix is replaced by the recovery caller tests above. No
application/repository boundary changes or Mojentic provider verification are
claimed by these consumer tests.

Replacement evidence (`cargo test --locked --lib cli::recovery_prerequisites`):

| Replacement case | Independently specified evidence |
| --- | --- |
| `ollama_baseline_preserves_ordered_progress_and_metrics` | One complete request for `synthetic-model`, all tool descriptors, literal system/user messages for `Finish with DONE.`, temperature 1.0, context 32768, output limit 8192, enabled reasoning, preserved reasoning, interaction limit 1; every other completion option specified. One actual interaction and one trace, final summary DONE. Provider controls: `think: true`, `num_predict: 8192`, `num_ctx: 32768`. |
| Same Ollama case, ordered telemetry | Progress frames 1–4: `(content_chars, thinking_chars, done)` = `(0,0,false)`, `(0,20,false)`, `(4,0,false)`, `(0,0,true)`; both tool counts zero throughout. States WaitingForFirstToken, Generating, Generating, DoneFrame; cumulative and per-call frame counts 1–4. Event order: progress, progress, thinking, progress, content (`agent.stream.chunk`), progress, metrics. Native reasoning preview is `Synthetic reasoning.` (20 chars). |
| Same Ollama case, metrics and throughput | Exact metrics payload: prompt count 11, eval count 7, total/load/prompt/eval durations 2,000,000,000 / 100,000,000 / 400,000,000 / 1,000,000,000 ns, throughput 7.0; turn 1, depth 0, thinking 20, packet multi-file-edit, expected output 4096, context band unknown. The throughput trace and single persisted sample retain independently expected provider/model/count/duration/budget values. Timestamp and host identity are not fixed; persisted sample must equal its trace record. |
| `omlx_baseline_preserves_native_reasoning_and_controls` | Same complete request, DONE, one interaction/trace and native reasoning; provider controls `max_tokens: 8192`, `enable_thinking: true`, absent named effort (`null`), `chat_template_kwargs: {preserve_thinking: true}`. Thinking precedes content; no progress/metrics fabricated for this provider and no throughput file. |
| Both cases, credential boundary | The injected `RunIo::variable` supplies a private canary, which `RunIo::credentials` reads, without process environment mutation. Stdout, stderr, trace, scripted response and complete captured request exclude it. This proves credential-free Microgentic artifacts at this boundary, not HTTP authentication. |

The complete messages and descriptors reuse the existing versioned
`tests/fixtures/benchmark_continuity.json` request specification
(`microgentic_benchmark_continuity.v1`), without changing that fixture or its
expectations. Provider-control trace version is `provider_request.v1`.
The gateway replies are consumer inputs, not provider-verified contracts.
There is no changed external boundary and no new paired contract verification
claim. The recovery caller tests above retain Microgentic identity, byte
accounting, terminal evidence and optional fields. Provider decoding and
raw/convenience/legacy equivalence remain outside this suite. The registered
conformance harness files are unchanged.

## Gateway request migration

`src/cli/gateway_requests.rs` drives the real argument parser, dispatcher and
the function behind public `run_agent` with the injected `LlmGateway` double.
`src/semantic_advisory.rs` exercises public `request_semantic_advisory` with its
in-process structured-completion gateway. Neither replacement opens sockets,
starts a provider, invokes Python, sleeps, or asserts wall-clock timing. The
remaining `tests/omlx_gateway.rs` case is intentionally socket-free serialization
coverage. The private server, HTTP reader, metadata polling, response encoders
and process launch helpers from that file have been removed; shared support in
`tests/support/fixtures.rs` remains in use by the integration suites; the TUI server and old terminal
driver have now been removed (see the TUI characterization below).

Characterization of every case remaining before this migration:

| Original `tests/omlx_gateway.rs` case | Preserved assertions and replacement evidence | Transport-only assertions retired |
| --- | --- | --- |
| `microgentic_and_legacy_entry_points_preserve_exact_provider_requests` | `modern_and_legacy_contract_requests_are_complete_and_equal`: both providers, malformed personal config ignored, Unicode guidance, explicit workspace, DONE, modern/legacy token and interaction aliases. Both complete requests match independent expectations, including literal `inspect-1` on assistant and tool result, then match across dispatch paths. Existing `benchmark_continuity` also fixes complete requests, packets and ledgers for contract/goal/sequential modes. | Executable startup and HTTP route/auth/framing; no claim of testing an old external executable. |
| `saved_defaults_and_stdin_prompt_reach_the_public_worker_without_stdout_noise` | `saved_setup_and_unicode_stdin_keep_stdout_and_workspace_clean`: real setup persists provider/model/effort; saved-default/stdin and explicit-argument runs each independently match a complete expected request, including literal conversational system guidance, multiline Unicode input, all descriptors (including calculate), model, controls and optional-field presence/absence. Exact plain stdout, metadata model, two traces and empty workspace remain checked for both providers. | OS stdin pipe plumbing and HTTP metadata/chat exchange. The dispatcher takes stdin as a reader. |
| `built_worker_preserves_entry_stash_and_rejects_new_stash_both_providers` | `entry_stash_is_preserved_and_new_stash_rejects_done_both_providers`: real dispatcher, Git inventory and shell tool; complete expected sequences for the preserved-entry case (one request) and new-stash case (initial, tool continuation, repair). Exact entry inventory, literal `stash-tool` IDs in assistant and tool messages, full serialized shell result, DONE history and repair text are specified independently. Original object IDs, final summary and rejection trace remain checked for both providers. Existing `run_outcomes` separately fixes withheld-stash outcome/exit policy. | Provider encoding of the shell tool response. |
| `worker_effort_and_token_budgets_reach_omlx_on_the_wire` | `worker_efforts_and_both_token_flags_reach_the_gateway`: absent, disabled, low, medium, high, xhigh and enabled effort; both output-token aliases; exact complete requests including every completion control and descriptor, model, temperature and context. Trace packets separately fix provider-control mappings and exclude `test-key`. | HTTP `stream`, oMLX field placement and omission of Ollama fields; Mojentic owns those translations. |
| `omlx_tool_results_survive_but_native_reasoning_is_only_traced` | `literal_ids_and_reasoning_survive_tools_and_outer_turns`: literal `inspect-1`, exact tool result, reasoning absent by default from complete subsequent requests and retained in trace. Covers both token aliases in the controls test. | SSE parsing and wire `tool_call_id` spelling. Normalized gateway messages carry the literal ID in `tool_calls`. |
| `ollama_named_efforts_reach_the_wire_without_collapsing` | Direct Mojentic-only test deleted under the mission instruction. The worker effort test independently retains Microgentic's exact named/boolean/absent effort choices for both providers at its gateway boundary. | Entire direct `OllamaGateway::complete` HTTP test: no Microgentic behavior exercised. No fake is claimed to verify Mojentic's HTTP implementation. |
| `native_reasoning_history_and_xhigh_round_trip` | Retained unchanged in `tests/omlx_gateway.rs`: native reasoning serialization, absence of `thinking`, xhigh deserialization. | None. |
| `structured_advisories_use_omlx_output_budgets` | `semantic_advisory::tests::structured_advisory_preserves_complete_request_and_response`: public API, complete model/messages/schema/completion captured at gateway, 256 output tokens, 0.2 temperature, no effort/profile, zero tool iterations, accepted proposal returned. Existing advisory tests retain input-limit rejection before invocation and trace isolation. | oMLX JSON-schema HTTP encoding, wire-only field names/omissions. The gateway's structured method has no tools parameter. |
| `native_reasoning_survives_tools_outer_turns_and_context_accounting` | `literal_ids_and_reasoning_survive_tools_and_outer_turns`: three complete independently specified requests, both providers, full transcript, retention off/on with and without qwen3.8 profile, two distinct reasoning sentinels and no aggregate assistant duplicate, exact reasoning character accounting in tool and outer-turn ledgers, preserve-thinking trace controls. | SSE reasoning delta decoding and provider-specific history field naming. |
| `qwen_profile_rejects_high_before_connecting` | `qwen_profile_rejects_high_before_gateway_invocation`: actual dispatch returns unsupported-profile error for both providers, with no gateway request or metadata discovery. The driver returns the real error rather than fabricating an outcome/status. | Connection-refused sentinel address and subprocess error printing. |
| `ollama_worker_preserves_native_reasoning_and_records_provider_controls` | Same full three-request reasoning matrix and effort test retain off/on behavior, exact model/context/output/temperature/effort, literal tool IDs and separate Ollama trace-control assertions. | NDJSON decoding, `thinking` wire name and absence of oMLX-only wire fields. |

vLLM and LM Studio use `src/openai_compatible.rs` to prepare their requests
for Mojentic recovery. These tests use the production
`RecoveryProvider::prepare_recovery` and `LlmGateway` entry points with live
clients disabled. They run in process without constructing an HTTP client
or loading certificates.

- `the_prepared_request_carries_the_dialect_body_to_the_chat_endpoint`
  checks the POST URL, exact headers, and full JSON in both streaming modes.
- `no_authorization_header_is_sent_without_a_key` covers absent and blank
  credentials.
- `the_prepared_request_preserves_history_sampling_tools_and_schema` covers
  assistant reasoning history, sampling options, explicit empty tools and
  schema precedence.
- `only_a_direct_request_that_does_not_stream_has_a_timeout` checks the
  600-second direct timeout and the unbounded worker and streaming requests.
- `completions_outside_recovery_are_refused_before_any_request` checks text,
  JSON, JSON with evidence, chunk streaming and event streaming refusals for
  both providers.

Run them with `cargo test --locked --all-features --lib openai_compatible::tests`.
The adapter also tests the body rewrite, trace controls and LM Studio window
parser. `vllm_baseline_records_the_controls_of_its_dialect`,
`lmstudio_baseline_records_the_controls_of_its_dialect` and the two
`an_everyday_run_discovers_the_context_window_*` cases drive the dispatcher
with the scripted gateway. None of this runs against a vLLM or LM Studio
server, and Mojentic's reading of their replies is not verified here.

The already landed `cli::capped_reasoning` coverage below remains unchanged.
Expected messages and tool descriptors reuse
`tests/fixtures/benchmark_continuity.json` (`microgentic_benchmark_continuity.v1`,
SHA-256 `6d106ed8ca6393de4d2186aba9904370a18253cc445f3d8df6111b314c1ec241`).
Additional expected IDs, empty-tree and shell results, continuation/repair text,
controls and optional native reasoning fields are literal test inputs. Everyday
system guidance and the additional calculate descriptor are literal specifications
in `gateway_requests.rs`, independent of production builders. Stash expectations
derive only repository paths and object IDs from separate Git queries; they never
use runtime inventory/message builders or captured requests. Expectations are
never copied from captures or masked. Complete gateway requests, rather than trace
snapshots, establish request behavior. Traces additionally establish observability
and context accounting. Sensitivity probes reject independently introduced
conversational system-message and calculate-descriptor regressions, a changed
scripted stash-tool ID, and separate corruption of assistant and tool stash IDs.
Restoring each input or
implementation passes the focused suite. This proves request-oracle sensitivity
at the in-process gateway boundary; it does not verify HTTP encoding.

Focused verification: `cargo test --locked --lib cli::gateway_requests`,
`cargo test --locked --lib semantic_advisory::tests`,
`cargo test --locked --lib cli::capped_reasoning`,
`cargo test --locked --lib cli::benchmark_continuity`, and
`cargo test --locked --test omlx_gateway`. The full required test gate runs all
of these. Run the gateway focus with `OMLX_API_KEY=test-key` to additionally check
credential exclusion with the original sentinel configured in the environment.

These are internal Microgentic regression specifications, not a new or changed
cross-repository executable contract. Mojentic remains pinned by `Cargo.lock`
at 3.0.1; no dependency sources or external repositories are changed. External
provider verification is **not available here**: this suite does not verify
Mojentic's HTTP serialization, auth, SSE/NDJSON decoding or provider-server
behavior. Coordinating a shared versioned executable contract and provider-side
verification in Mojentic remains necessary before claiming HTTP compatibility.
The existing terminal-outcome cross-language contract and its Rust/Python gates
remain unchanged.

## Capped reasoning

`src/cli/capped_reasoning.rs` replaces only
`tests/omlx_gateway.rs::capped_partial_reasoning_is_not_retained_as_completed_native_history`.
The test parses the compatibility executable's `run --experiment` arguments and
uses the real dispatcher and the function behind public `run_agent` with the
injected `LlmGateway` double. It opens no sockets and starts no subprocess or provider.

| Former evidence | Replacement evidence |
| --- | --- |
| SSE reasoning delta containing `PARTIAL_REASONING_SENTINEL`, followed by a DONE reply | Gateway `Thinking` chunk with the identical text, followed by `Content("DONE")`; HTTP decoding is outside this runtime test's boundary. |
| `--preserve-reasoning --max-thinking-only-tokens 1`, medium effort, 8192 output tokens, three iterations | Identical CLI controls through the dispatcher; summary also confirms reasoning preservation is enabled. |
| Two HTTP requests, sentinel absent from the second request's messages | Two captured complete gateway requests; sentinel absent from the entire second request, including native history. |
| Trace retains sentinel and `llm.thinking_only_stream.action_transitioned` | Both trace assertions retained against the actual run trace. |
| Successful subprocess exit and DONE line | Successful dispatcher exit and exact `DONE` final summary. |

Run `cargo test --locked --lib cli::capped_reasoning`; the required all-targets
test gate includes it. The acceptance probe rejected the same stream with a cap
of 8192 because completed reasoning entered the second request, then passed with
cap 1. This characterizes runtime interruption and history retention, without
claiming to verify Mojentic's HTTP transport. The remaining `omlx_gateway` case tests serialization without connections;
the obsolete server helpers are gone. No external application contract changed.

`src/cli/run_outcomes.rs` replaces the former `tests/run_outcomes.rs` integration
suite. All 13 test names are retained under `cli::run_outcomes`. They parse real
CLI arguments, run the same dispatcher as `cli::run`, call public `run_agent`,
and capture its actual output writers and returned `ExitCode`. They read terminal
JSONL traces written by the agent. No test constructs an agent summary or calls
an outcome classifier as a substitute for execution.

| Former behavior (test name stem) | Replacement evidence |
| --- | --- |
| `a_completed_reply_exits_zero_with_a_replied_outcome_{omlx,ollama}` | Everyday prompt: JSON outcome and terminal trace, plain reply, no diagnostic, exit 0; metadata lookup hits the double. |
| `an_accepted_done_exits_zero_with_a_done_outcome_{omlx,ollama}` | Task DONE: contract outcome and terminal trace, no diagnostic, exit 0; legacy JSON and exit 0. |
| `a_fail_reply_exits_three_except_in_benchmark_and_compatibility_modes_{omlx,ollama}` | FAIL: exact plain and JSON output, evidence path and diagnostic, exit 3; benchmark and legacy retain JSON and exit 0 without the public diagnostic. |
| `an_unvalidated_edit_before_done_exits_four_as_withheld_by_validation_{omlx,ollama}` | Real file edit before DONE: validation withholding, exact detail and diagnostic, terminal trace, exit 4. |
| `a_new_stash_before_done_exits_four_as_withheld_by_the_stash_gate` | Real Git stash: repeated DONE withheld, exact request count, stash identity detail, terminal trace, exit 4; stash remains. |
| `an_unrun_probe_before_done_exits_four_as_withheld_by_the_probe_gate` | Explicit contract with an unrun probe: named missing probe, withholding trace, exit 4. |
| `an_exhausted_iteration_budget_exits_five_{omlx,ollama}` | Actual list/read tools and replies: two-turn budget, exact call count, stop detail and diagnostic, terminal trace, exit 5. |
| `repeated_empty_responses_exit_five_as_an_empty_response_hard_stop` | Three empty gateway streams: exact call count and stop detail, terminal trace, exit 5. |

`src/outcome_test_io.rs` implements the Mojentic `LlmGateway` boundary. The last
scripted stream repeats, matching the former mock server. Tool calls run through
the real tool dispatch. Expected terminal kinds and identifying outcome fields
come from `benchmarks/fixtures/terminal_outcome_contract.json`, version
`microgentic_terminal_outcome_contract.v1`: `done`, `failed`,
`withheld_validation`, `withheld_stash`, `withheld_probes`, `iteration_budget`,
and `empty_response`. The Python consumer passes each named case from its
embedded copy to `classify_terminal` and checks the exact label. The required
Rust test gate uses compile-time inclusion to compare the Python literal byte
for byte with the canonical fixture. Both suites use in-memory data at test
runtime. The Python suite also covers old untyped traces, optional detail/reason
fields, unknown outcomes and error handling.

The gateway is passed in as `RunIo::models`, including for metadata discovery.
It stands in for the whole worker gateway, so these suites do not cover
`WorkerGateway`; the recovery caller tests do. Unexpected advisory, listing and embedding requests fail in the
double before any transport. Stdin defaults to empty and can be supplied per
execution; state lives in the in-memory workspace. Metadata answers are normalized
`ModelContextWindow` values. The driver captures model names, actual messages,
complete tool descriptors, completion controls and metadata model arguments. `RunIo` supplies the working directory and the environment, so tests
never change those of the process.
Streams are immediately ready. There are no sockets, servers, Python harnesses,
sleeps, or assertions about elapsed time in this suite.

The doubles and the CLI test modules are guarded by `cfg(test)`. Release
builds cannot select a double through flags, configuration or environment.
The dispatcher takes `RunIo`, stdin and the output writers as parameters, in
production and under test; public API signatures remain unchanged.

Run producer verification with `cargo test --locked --lib cli::run_outcomes`
and consumer verification with
`python3 -m unittest discover -s benchmarks -p 'test_terminal_outcome.py'`.
Both are included in the required gates (the producer through the all-targets
Rust test gate). Record the contract SHA-256 and tested source revision alongside
the gate results. Foundry tasks report the base commit plus their uncommitted
source changes until Foundry finalizes them.

`src/cli/run_report.rs` replaces `tests/run_report.rs`. All ten original case
names are retained under `cli::run_report`. Before migration, the cases below
were characterized by their assertions; the replacement retains those assertions
and adds direct filesystem evidence. Both suites share
`src/cli/test_support.rs`, extracted from the landed outcome driver without
changing its execution path. The report suite uses actual CLI argument parsing,
dispatch, tool handling, output writers and returned exit codes. No report or
summary is fabricated, and no renderer is called directly.

| Former behavior (test name stem) | Replacement evidence |
| --- | --- |
| `an_edit_then_a_check_reports_the_change_and_the_command_{omlx,ollama}` | Actual edit and grep; exact `changes` and `checks` objects including null fields; exit 0; JSON has no plain report; exact plain reply and stderr report. Edited file contains the replacement text. |
| `edits_already_in_the_working_tree_are_flagged_and_untouched_ones_are_not_changes` | Temporary Git baseline, tracked dirty `a.txt` and untracked `scratch.txt`; real edit and resulting contents; exact pre-run dirt list; only `a.txt` reported, with attribution; exact plain report. |
| `files_a_shell_command_creates_and_deletes_are_reported` | Real shell creates `new.txt` and removes `old.txt`; exact sorted change records and observational command/exit 0. Contents, deletion and untouched `keep.txt` checked on disk. |
| `declared_probes_report_which_passed_and_which_did_not_run` | Actual `execute_probe`: passed command and unrun command with null exit; exact checks object and no changes; exit 4, probe gate; plain report precedes withholding diagnostic. |
| `a_source_edit_without_a_passing_check_is_unchecked` | Real source edit and successful observational grep; edited source read from disk; exact changed path and unchecked path; plain unchecked warning survives successful command. |
| `a_plain_reply_reports_nothing_{omlx,ollama}` | Exact empty file/check arrays and complete snapshot; JSON exit 0; plain reply with no report. |
| `a_trace_directory_inside_the_project_is_not_a_change` | Nested and project-root trace directories; actual trace exists under selected path; actual edited file contents and exact singleton change list exclude trace files. |
| `an_unrun_file_assertion_probe_is_reported_as_not_run` | Passed command probe and unrun `file_text_equals` probe; exact declared records including null exit; JSON exit 4 and exact plain report. |

Run report verification with `cargo test --locked --lib cli::run_report`.
The all-targets Rust test gate runs both migrated suites. The gateway double,
state, stdin and filesystem fixtures are shared; neither migrated suite
opens sockets, starts servers or Python harnesses, sleeps, or measures wall time.
Provider selection coverage is retained for both oMLX and Ollama; these are
gateway conformance tests, not HTTP wire-format tests. The provider transport
and cross-repository executable contracts are unchanged by this migration.
Only `tests/support/fixtures.rs` retains callers, including the unchanged
termination suite; the obsolete server, terminal driver and module were removed.

`src/cli/everyday_runs.rs` replaces all 19 cases from `tests/everyday_runs.rs`.
The following characterization was made from the original assertions before
migration. All original test names are retained under `cli::everyday_runs`.
Each case parses CLI arguments and dispatches through the same entry as the
public CLI, reaching `run_agent_in` (or the conversation worker entry).
The shared driver supplies stdin and gateways without changing process cwd or
environment. User guidance lives beside the explicitly selected in-memory config;
its complete absolute identity is asserted, rather than masked or counted alone.

| Former behavior (test name stem) | Replacement evidence |
| --- | --- |
| `calculate_answers_batches_and_stays_out_of_benchmark_runs_{omlx,ollama}` | Exact calculation batch values, malformed bracket error with columns, mixed successful/error batch, and tool-result success sequence in the real trace. Captured calculator descriptor includes expression type and required field. Exact final reply; benchmark captured descriptors exclude calculate. |
| `project_guidance_reaches_everyday_runs_and_conversations_{omlx,ollama}` | Actual system/user messages: ordered user/root guidance, pending nested index, nested content delivered after a real file read and only once, and exact candidate paths/statuses/hash presence. Exact residency activation identities, nested reference path/via/turn, pinned root/tool, current prompt and standing-context accounting. Guidance-disabled request keeps identical full tool descriptors and has no guidance trace. Two CLI worker exchanges use the same on-disk session, retain the first assistant response, and deliver changed root guidance plus the update notice on the second request. Real session history and unchanged notes checked on disk. |
| `a_plain_question_takes_one_request_{omlx,ollama}` | Both explicit prompt and stdin: literal captured user message, everyday system prompt, available read tool, exact plain stdout (leading blank stream chunks removed), no task continuation. |
| `a_question_needing_one_tool_takes_two_requests_{omlx,ollama}` | Real read_file result containing the file's pace reaches the next captured request; exact plain reply and no task instructions. |
| `a_work_request_edits_checks_and_reports_naturally_{omlx,ollama}` | Real edit_file and shell grep; file contains the new greeting, check output reaches the next request, exact plain reply and everyday request policy. |
| `a_review_keeps_stdin_as_reference_material_{omlx,ollama}` | Exact labelled reference message from stdin, exact plain reply, no adapter probe, and fenced shell command leaves no file behind. |
| `the_legacy_binary_keeps_the_task_path_for_a_plain_prompt_{omlx,ollama}` | Compatibility entry: actual first task-template message, later continuation message, two allowed iterations and captured tool set without calculate. |
| `an_everyday_run_discovers_the_context_window_{omlx,ollama}` | Captured metadata calls name test-model; absent metadata yields unknown window and discovery error. Normalized provider window produces exact source/field/tokens, Ollama requested-window cap and advertised capacity, and real ledger accounting. Entire captured requests (messages, descriptors, model and all completion controls) stay equal with/without metadata; explicit assertions retain num_ctx 32768, max_tokens 16384 and temperature 1. Gateway timing metrics reach the real trace with exact first-token kind and numeric timing fields. |
| `an_ollama_num_ctx_parameter_is_the_discovered_window` | Normalized gateway metadata with model_num_ctx alone or alongside a larger maximum: actual CLI runs account against 16384, retain parameters.num_ctx as source field, and omit advertised_tokens. This verifies Microgentic's precedence after normalization. |
| `residency_settings_come_from_flags_then_config_then_defaults` | Actual CLI runs with explicit config, individual flag overrides and missing config; exact residency limits/fractions and explicit-setting trace presence agree with the ledger. |
| `benchmark_runs_record_explicit_residency_settings_only` | Explicit setting recorded only when passed; ledger has neither residency nor residency_settings, and no metadata calls occur. Personal config settings/model, user/project guidance and nonempty stdin are supplied and excluded from captured benchmark requests; calculate stays excluded. |

Run this suite with `cargo test --locked --lib cli::everyday_runs`.
Conversation state takes the same path in these tests as in a shipped run.
The landed outcome and report suites still share the same driver and fixtures,
and remain part of the all-targets gate.

Requests here are snapshots at `LlmGateway`, not fabricated HTTP bodies.
Completion controls include the full `CompletionConfig` debug representation
(for fields without serde) plus directly asserted scalar controls. Metadata and
`StreamMetrics` fixtures are normalized gateway inputs: these tests prove
Microgentic consumes and traces them, not that Mojentic parses HTTP correctly.
Removed server-only assertions are the exact `/v1/models` GET and `/api/show`
JSON body, and parsing of Ollama's textual `parameters.num_ctx` alongside
`model_info` capacity. Those belong to Mojentic's transport coverage; this fake
provides no evidence about that parsing. SSE/NDJSON parsing and client timing
measurement are likewise outside the replacement evidence. The exclusively
unused server num_ctx setter and plumbing were removed; shared window/listing,
fixtures retain their callers. The TUI migration below replaces the remaining
server and terminal support.

No application/repository boundary, contract version, dependency, feature or
public API changes. The existing executable outcome contract remains
`microgentic_terminal_outcome_contract.v1`, SHA-256
`6c8afe8fe658944da93d4b8f582d74e20a16d8ef59b1dfa3f128592df1183f37`.
Both the Rust producer suite and Python consumer suite verify it in this
repository's required gates. No external provider verification is claimed.

The TUI migration below completes removal of that server and terminal support.
Registered Python recovery/progress harnesses and experiment inputs are unchanged.

## Agent files

`src/cli/agent_runs.rs` drives `run --agent` and the conversation worker through
the real parser and dispatcher with the injected gateway double. Each case
compares complete gateway requests from the same scripted journey with and
without `--agent`: the requests must be equal except for the system message,
which must equal the request without the flag plus the expected agent text,
inserted before the project guidance heading. The everyday coordinator gets the
one-line subagent note; the engineering subagent and the conversation worker
get the whole section. Both traces' `context.agent.loaded` payloads are compared
whole. Rejection cases (benchmark, advanced, `run-sequential`, compatibility
executable, unknown name, missing file, over-budget body) assert the exact error,
no gateway request and no trace. Requests without `--agent` stay pinned by the
existing literal everyday expectations in `cli::gateway_requests` and the
unchanged `microgentic_benchmark_continuity.v1` fixture. Agent files live in
the in-memory workspace beside its configuration file, and the run sees no
environment variables, so name lookup never reaches the developer's
`~/.claude/agents/`. Run `cargo test --locked --lib cli::agent_runs`.

## Benchmark continuity

`src/cli/benchmark_continuity.rs` replaces `tests/benchmark_continuity.rs`.
All six permanent test names are retained under `cli::benchmark_continuity`.
Each provider (oMLX and Ollama) runs contract, goal, and sequential cases through
real argument parsing and CLI dispatch into public `run_agent`/`run_sequential`.
Both the normal executable's historical top-level verbs and the compatibility
executable are compared with `benchmark run` or `benchmark run-sequential`.
No socket, server, child binary, Python harness, sleep, process environment/cwd
mutation or wall-clock assertion is used by this suite.

The original cases and ignored comparison were characterized before migration:

| Original assertion / guarantee | Executable replacement |
| --- | --- |
| Contract/goal/sequential × two providers (six permanent tests): full HTTP JSON equality between legacy and benchmark commands | Same named cases compare **complete actual gateway inputs**, independently captured by `OutcomeIo::complete_stream`, across both dispatch paths and the compatibility executable. Each input also equals a fixed expectation, including exact Unicode messages, `inspection` assistant and tool-result IDs, arguments, descriptors, provider default model, and every completion control. |
| Full assembled packets and context ledgers equal | Complete values equal across dispatches **and** fixed expectations for each case/provider/call; packet content is checked separately from captured gateway requests. |
| Ambient invalid personal config, nonempty stdin, project AGENTS.md, and nonexistent unused goal must not affect benchmark requests | Actual CLI receives each input; the contract wins over the unused goal. Invalid config cannot be loaded successfully. Complete fixed requests exclude ambient input and project guidance (the list_tree result still legitimately lists AGENTS.md). No personal state directory exists. |
| No session events, discovered-window/residency trace events, or residency/known_window ledger fields | Same trace/ledger exclusions, fixed full ledgers, and zero captured metadata-discovery calls. |
| Sequential attempts share a trace directory but never a trace file | Exact path distinctness and common parent, without timing assumptions. Each real trace is read. |
| Sequential fresh context: first two requests equal the next two | Same whole-request assertion plus four fixed request/packet/ledger expectations; the second attempt restarts with the initial messages and no earlier assistant/tool history. |
| Summary keys cannot shrink; only outcome/changes/checks may be added | Fixed required legacy summary keys, allowing only those three additive keys; sequential summary keys are independently fixed. Final text is exactly `Inspecting.\nDONE`. |
| Sequential final_summary, accepted_done, independent_exact, terminal_error, pre/post artifact, artifact_unchanged agree; stop reason and confirmed success fixed | Original comparisons retained. Fixed expectations additionally check every deterministic attempt field: ordinal, unchanged streak, repair counters, probes, explicit failure, observed tokens and outcome. Runtime values are not asserted; trace files are verified separately. |
| Ignored historical comparison's benchmark mode: all six cases, request/packet/ledger equality, additive summary compatibility, attempt fields | Permanent cases plus fixed expectations retain these Microgentic guarantees at the gateway boundary. Arbitrary old executables are no longer run or claimed verified. |
| Ignored historical comparison's conversation mode: contract `run --prompt` isolation for both providers | Now permanent `contract_conversation_isolation_both_providers`, with full fixed request/packet/ledger assertions, metadata/state/trace exclusions and compatibility-executable dispatch. This is task isolation when a contract/experiment is supplied, not an everyday conversation session. |
| Old driver probes --help for --json, selects binaries via CONTINUITY_* variables and prints binary SHA-256/report schema | Retired with the historical driver. These identify external executable comparisons, not runtime compatibility behavior; there is no replacement historical-binary report or claim of verifying an unavailable old revision. |
| Provider-specific HTTP serialization, SSE/NDJSON stream parsing and encoding of tool IDs | Transport-only coverage retired from this suite. Actual normalized LlmGateway messages, IDs, descriptors and completion controls are retained exactly. Mojentic owns HTTP serialization/parsing; no external Mojentic verification is claimed. TUI and termination now use socket-free gateway doubles as described below. |

Fixed expectations live in `tests/fixtures/benchmark_continuity.json`, version
`microgentic_benchmark_continuity.v1`, SHA-256
`6d106ed8ca6393de4d2186aba9904370a18253cc445f3d8df6111b314c1ec241`.
The baseline was re-recorded when the task-mode system and run prompts and the
repair-ladder suffix became language-neutral (they no longer name Rust or
Cargo); earlier benchmark requests are not byte-identical to this version.
Shared descriptors and completion controls
are stored once and expanded into complete requests; contract and goal messages
are literal, provider model names and packet controls are explicit. No value is
masked or dynamically copied from a captured request. Sequential expectations
repeat the contract's two exact inputs. The fixture was checked against every
case/provider capture through the dispatcher; traces never substitute for
requests observed at the gateway. Update expectations only after reviewing the
entire behavior change, not by automatically accepting a new capture.

Run `cargo test --locked --lib cli::benchmark_continuity`; it is included in
`cargo test --locked --all-targets --all-features`, the repository's required gate.
The acceptance probe first rejected a helper replacing `inspection` with
`call-list_tree`, then passed with the explicit ID preserved. Existing callers
of `tool()` retain their `call-{name}` IDs. Only the unused server-side
`last_tool_result` and `tool_names` definitions were removed; their live
replacements remain in `src/cli/everyday_runs.rs`.

The module registration and driver are `cfg(test)`, as is `OutcomeIo` in
`src/lib.rs`. Sequential attempts write to the dispatcher's stdout writer, and
`retry::run_sequential_in` takes the working directory from `RunIo`, in release
builds and under test alike.
This fixture is an internal regression specification, not a changed contract
between repositories. The existing terminal-outcome contract and its Rust/Python
producer/consumer verification remain unchanged and run in the required gates.

## Real-process termination

`tests/termination.rs` is an integration suite. Its four tests cover the six
original cases: the oMLX and Ollama variants of the same case now run in one
test, because the scripted gateway replaces either provider's gateway. Run them
with `cargo test --all-features --test termination -- --ignored`. They are not
part of the gates. Without the nondefault feature this test target has no
cases.

| Original case | Replacement evidence |
| --- | --- |
| SIGTERM during oMLX streaming | A real `microgentic run --provider omlx` consumes content, then the gateway reports stream readiness through a FIFO. SIGTERM must produce status 143 and `cancelled by SIGTERM`. |
| SIGTERM during Ollama streaming | The same handshake through `--provider ollama`, with exact status 143 and cancellation diagnostic. |
| SIGHUP during oMLX streaming | The same content/readiness handshake, delivered SIGHUP, exact status 129 and `cancelled by SIGHUP`. |
| SIGTERM during an oMLX project command | The real shell tool starts a shell and a blocked descendant. The descendant reports readiness through a separate FIFO; both retain its writer. After SIGTERM, require status 143, the cancellation diagnostic, and EOF with no survivor message. |
| SIGTERM during an Ollama project command | The same command/descendant handshake and cleanup assertions through `--provider ollama`. |
| Inherited SIGHUP-ignore, then SIGTERM | The spawned CLI inherits `SIG_IGN` before exec. After stream readiness, deliver SIGHUP and release another content chunk. A second event is emitted only after that chunk is consumed. Then require SIGTERM status 143 and its cancellation diagnostic. This proves progress after SIGHUP, beyond an immediate liveness check. |

The command descendant blocks on another FIFO. After CLI completion the test
releases that read: any survivor writes `survived` and exits, producing a
behavioral failure rather than leaving the test waiting forever for EOF.
Temporarily replacing the production process-group SIGKILL with signal 0
rejected with `a project process survived cancellation: survived`; restoring
the group kill passed. Discarding inherited SIGHUP-ignore also rejected with
status 129 instead of 143. The production dispatcher, signal registration,
signal-to-cancellation token, tool execution, process-group kill, and two-second
shutdown bound are retained. No timing assertion, polling, sleep, socket,
server, Python process, or local model is used. No timing behavior is asserted,
so these tests need no simulated time. The CI job timeout remains the outer
watchdog for a broken handshake; the tests themselves have no elapsed-time
success or failure criterion.

`tests/support/termination_test_provider.rs` supplies a cancellation-aware `LlmGateway`
inside the spawned process. It reads a command script and uses named pipes for
coordination. It substitutes the model boundary after signal registration;
the existing `cfg(test)` dispatcher driver would bypass that registration.
It reuses the workspace fixture and the existing normalized tool-call shape
and literal `call-shell_command` ID. An explicit context window avoids provider
metadata I/O. The double honors the same cancellation token as the production
gateway, including a request after a cancelled tool. It does not verify
Mojentic's recovery engine, HTTP serialization, SSE/NDJSON decoding, or remote
provider behavior. Both provider selections are exercised against normalized
gateway behavior, with no claim of external provider contract verification.
No cross-repository contract changes are introduced; existing benchmark request
oracles and the terminal-outcome contract remain unchanged.

Readiness delivery is also exercised through `LlmGateway::complete_stream` in
`termination_test_provider::tests`, with an in-process replacement for the pipe
I/O boundary. The regression supplies false writable readiness (`WouldBlock`),
partial writes, and backpressure after partial progress for both `stream-ready`
and `stream-advanced`. Each write must receive exactly the unwritten suffix;
the accumulated bytes must equal `stream-ready\nstream-advanced\n` exactly
once and in order. Pending readiness prevents the next content from reaching
the caller, and the control read checks the complete first event before allowing
continued content. Readiness futures yield via the executor without timers,
real pipes, sleeps, or wall-clock assertions. Separate cases propagate terminal
readiness errors, terminal write errors, and zero-byte writes, including errors
after partial progress on each event. The backpressure case fails against the
single-attempt emitter and passes with readiness waits and suffix retries.
Run `cargo test --locked --lib --features termination-test-provider
termination_test_provider::tests`; the required all-feature test gate includes
these regressions, which do no I/O.

The feature defaults off. `build.rs` permits its hook only in the development
profile, and the module and injection site additionally require that feature
and Unix. Release-profile builds exclude the hook even with `--all-features`
and even if a builder enables release debug assertions. Neither environment
variables nor CLI arguments can activate code absent from the binary. Release
verification builds both normal and all-feature release binaries and checks
that the activation environment-variable name and scripted-provider diagnostics
are absent from both executables. The TUI test gateway uses the same release
exclusion, and its activation names are checked too. Registered Python harnesses
are untouched.

## Terminal journeys

The conversation's screens are proved in process. `src/tui/journeys.rs` sends
keys and pastes through the event loop's own handler (`handle_event`), applies
worker events through its presenter (`apply_event`), and parses each frame's
bytes (`paint`) with `vt100`. The time is a value the test passes in. The loop
reads the real clock once per turn and passes it on; the former
`MICROGENTIC_TUI_CLOCK` file clock is removed. Nothing in these tests opens a
terminal, starts a process, reads the environment or touches a file.

Run the Unix input wait cases in process with scripted polls and simulated
time. The ignored executable journeys exercise actual terminal input and
hang-up wiring in the integration suite. These commands run just those cases:

```sh
cargo test --locked --all-features --lib tui::input::tests
cargo test --locked --all-features --test tui tui_opens_without_a_provider_and_restores_the_terminal -- --ignored --exact
cargo test --locked --all-features --test tui tui_ends_when_its_terminal_hangs_up -- --ignored --exact
```

`tests/tui.rs` keeps the journeys that need the real terminal or a real
worker process, as integration tests. It still uses `tests/support/tui_test_provider.rs`
inside the worker process (activated by `MICROGENTIC_TUI_SCRIPT`), for streams,
context-window lookups and session summaries. The TUI's model listing no
longer consults it: in-process tests give the session a finished listing.

| Original PTY case (34) | Evidence now |
| --- | --- |
| `tui_opens_without_a_provider_and_restores_the_terminal` | Integration test of the same name: raw mode, resize, pasted Unicode, Esc exit and restored termios. In process: `journeys::the_resting_screen_greets_and_marks_ready_in_one_synchronized_frame` (welcome, green bold marker, colour, one synchronized frame) and `journeys::a_tiny_terminal_still_shows_pasted_unicode_in_the_input`. |
| `an_empty_no_color_keeps_colour`, `no_color_removes_colour_but_keeps_labels_and_attributes` | `journeys::no_color_removes_colour_but_keeps_labels_and_attributes`; `styled::tests::no_color_disables_colour_only_when_present_and_nonempty`. The read of `NO_COLOR` itself is startup wiring. `canvas::tests::explicit_palettes_write_exact_synchronized_frame_bytes` checks both explicit palettes through the production frame writer, including text, indexed foreground colours, bold, resets before plain text and synchronized update boundaries. |
| `tui_chats_naturally_and_can_perform_work_when_requested_{omlx,ollama}` | Integration test `tui_chats_naturally_and_can_perform_work_when_requested` (both providers). In process: `journeys::ordinary_chat_shows_no_evidence_line`. |
| `[legacy_]tui_streams_and_keeps_native_history_{omlx,ollama}` | Integration test `tui_streams_and_keeps_native_history` (both executables, both providers), including the `microgentic_tui_gateway.v1` request specification below. |
| `session_resume_restores_{completed_conversation_omlx,interrupted_conversation_ollama}` | Integration test `session_resume_restores_completed_and_interrupted_conversations`. |
| `tui_slash_commands_stay_local_{omlx,ollama}` | `journeys::slash_commands_stay_local_and_change_the_settings_the_bar_shows` (help, unknown command and effort, both pickers with keys, status bar), `journeys::each_message_starts_a_worker_with_the_sessions_current_settings`, `tui::tests::active_runs_refuse_commands_except_help`, `tui::session::tests` (guidance report, model change and `/clear` start a new conversation, effort keeps it), `tui::commands::tests::messages_stay_literal_and_double_slash_escapes_one_slash`. The session-command persistence assertions are listed below. |
| `tui_model_listing_errors_leave_the_conversation_usable_both_providers` | `journeys::a_failed_model_listing_is_reported_and_the_input_stays_usable`; `tui::tests::a_cancelled_or_failed_listing_never_opens_a_picker`. |
| `tui_shows_each_tool_call_as_one_live_line_{omlx,ollama}` | `journeys::tool_calls_spin_while_they_run_and_resolve_in_place_with_coloured_marks` (spinner moves with the given time, both calls run at once, green and red marks, calculator result, evidence line); `tui::history::tests`, `tui::tool_lines::tests`. |
| `tui_status_bar_shows_{git_state_and_a_known_context_window,only_what_it_knows_outside_git}` | `journeys::the_status_bar_shows_identity_git_state_and_a_known_window_in_colour`; `tui::status_bar::tests`; `tui::tests::the_gauge_follows_ledger_events_and_resets_with_the_conversation`. The in-process `journeys::git_status_after_exchange_*` tests drive the production TUI turn with scripted results and decode its emitted frame bytes. Successful and stopped exchanges request a refresh at the exact project root and still display the exact old Git segment in the completion frame. The next idle turn emits no frame while Git is pending. With input, time and terminal size held fixed, the turn that receives the result emits a frame with the exact new branch and counts, or removes the Git segment when the result has no status. |
| `tui_works_as_an_agent_file_{omlx,ollama}` | `journeys::each_message_starts_a_worker_with_the_sessions_current_settings` (`--agent`); `tui::status_bar::tests::the_agent_shows_by_name_beside_the_guidance_hint_and_outlasts_the_folder`; `tui::session::tests::agent_reports_no_selection_then_reloads_the_selected_file_and_reports_its_loss`; `cli::agent_runs::the_conversation_worker_gets_the_whole_body`. |
| `tui_launch_animation_settles_on_the_resting_screen` | `journeys::the_launch_animation_plays_then_settles_on_the_resting_screen`; `tui::launch::tests`. |
| `tui_launch_animation_is_skipped_by_a_key_that_still_lands` | `journeys::a_key_skips_the_launch_animation_and_still_lands_in_the_input`. |
| `tui_streams_thinking_live_and_collapses_it_{omlx,ollama}` | `journeys::thinking_streams_dim_and_collapses_to_one_line_above_its_tools`; `tui::history::tests`, `tui::thinking::tests`. |
| `tui_wraps_replies_at_words_and_keeps_indentation_{omlx,ollama}` | `journeys::replies_wrap_at_words_and_keep_their_indentation`; `tui::wrap::tests`. |
| `tui_context_panel_shows_the_latest_request_{omlx,ollama}` | `journeys::ctrl_o_opens_the_context_panel_beside_the_conversation_and_says_when_it_cannot`; `tui::tests` panel layout, Ctrl-O and `/context` cases; `tui::context_panel::tests`; `conversation::tests::each_assembled_request_reaches_the_view_as_a_bounded_snapshot`. |
| `tui_shows_the_discovered_window_and_residency_{omlx,ollama}` | Integration test `tui_keeps_the_discovered_window_with_the_conversation` (one discovery per conversation, kept in the session file, shown as a percentage). Presentation: `conversation::tests::a_known_window_and_standing_items_reach_the_view`, `tui::context_panel::tests`, `context_window::tests`. |
| `tui_ends_when_its_terminal_hangs_up` | Integration test of the same name. |
| `tui_ends_on_a_termination_signal_and_restores_the_terminal` | Integration test of the same name. |
| `tui_ends_on_sigterm_while_a_reply_streams` | Integration test of the same name. |
| `tui_shell_mode_runs_commands_and_returns_to_agent_entry` | `journeys::shell_mode_opens_from_a_key_or_a_paste_and_ctrl_c_returns_to_the_agent`. Running the command: `journeys::a_shell_command_runs_as_typed_in_the_project_and_shows_how_it_ended`, `journeys::a_shell_command_in_a_missing_project_reports_that_it_did_not_start` and `journeys::ctrl_c_kills_a_shell_command_once_and_keeps_what_it_printed`, with scripted commands. The ignored `tui::tests::shell_*` tests run a real shell and its descendants. |

The conversation starts its worker, its shell commands and `git status` through
the command gateway in `src/project_io.rs`, so the gate scripts them:

| Assertion | Test |
| --- | --- |
| A message starts the executable in the project with `worker_arguments`, outside its own process group, and its JSON lines reach the screen. | `journeys::a_message_runs_the_worker_and_shows_the_events_it_prints` |
| A worker that cannot start, and one that prints a malformed line, are each reported. | `journeys::a_worker_that_cannot_start_is_reported`, `journeys::a_malformed_worker_line_is_a_run_error` |
| Ctrl-C interrupts the worker once and never kills it. | `journeys::ctrl_c_interrupts_the_worker_and_never_kills_it` |
| The status bar's Git request has its exact arguments, directory and environment, and gives nothing on exit 128 or after two seconds of simulated time. | `tui::status_bar::tests::git_status_*` |
| `/guidance` reads the session's own files and shows the user file under the given `HOME`. | `tui::session::tests::guidance_lists_the_projects_files_and_shows_the_user_file_under_home` |
| The session's own files hold the agent file and the saved conversation. | `tui::session::tests::the_sessions_own_files_hold_the_agent_and_the_conversation` |

Trace commands read and write through the file gateway. `trace_analysis::tests`
and `transcript::tests` cover them in memory. The ignored
`transcript::tests::the_real_walk_finds_hidden_traces_and_ignore_rules_need_a_repository`
runs the same cases as its in-memory counterpart against a real directory. It
needs a temporary directory outside any repository; set `TMPDIR` if `/tmp` has a
`.git`.

The session cases below submit slash-command text through the TUI's Enter path
in process. They start with an explicit config path and a conversation path.
The effects double captures the paths and full conversation payloads sent to
persistence and the inputs to the Git and guidance refreshes.

| Assertion | Test |
| --- | --- |
| `/agent` with no selection displays the usage hint and requests no read. With a selection, it reloads the exact path and displays the exact updated report. An unavailable file displays the path and error and keeps the selection. | `tui::session::tests::agent_reports_no_selection_then_reloads_the_selected_file_and_reports_its_loss` |
| Selecting the current model keeps the conversation. Changing it drops the conversation and displays the reset notice. Neither selection writes a file. | `tui::session::tests::selecting_the_current_model_keeps_the_conversation_and_changing_it_resets` |
| The `/agent`, `/model`, `/effort`, `/clear` journey writes exactly the updated conversation payload to its existing path and keeps its messages. `/clear` restores the welcome, keeps the current preferences, and requests Git and guidance refreshes for the project and guidance beside the explicit config. | `tui::session::tests::effort_saves_only_the_conversation_and_keeps_its_history` |
| A failed save attempts the intended payload at the conversation path and keeps the stored conversation, current effort and visible history. The error appears in the transcript. | `tui::session::tests::a_failed_effort_save_reports_the_error_and_keeps_the_current_effort` |
| Returning to default before the conversation file exists keeps the conversation path and changes the effort without a write. | `tui::session::tests::effort_can_return_to_default_before_the_conversation_file_exists` |
| The context gauge clears when the conversation resets and reflects the next model's known or unknown window. | `tui::tests::the_gauge_follows_ledger_events_and_resets_with_the_conversation` |

The executable check exercises rereading an edited agent file and saving effort
through the real filesystem adapter. It compares the saved conversation payload
and confirms that clearing leaves the conversation and config files' bytes
intact. It uses a socket-free worker gateway and runs in the integration
suite. To run just this check:

```sh
cargo test --locked --all-features --test tui tui_session_commands_use_the_real_files -- --ignored --exact
```

The CLI cases in `tests/microgentic_cli.rs` moved the same way.
`cli::command_line` proves the grammar, help text, prompt intake, contract
match, terminal requirement, setup settings and error-to-status mapping with
plain values. The integration suite keeps two tests: the real executable's
exit statuses with their diagnostics, and setup's preview and `--apply`
against its configuration file.

`tests/fixtures/tui_gateway.json` is the internal regression specification
`microgentic_tui_gateway.v1` (SHA-256
`29c923b7ec46df41c3a20209d15bbd5a017e29ac07a06a8f6b205350ef72a875`). It specifies the entire initial request and
follow-up native history, including literal consolidated-observation ID, read
signature, Unicode content and optional-field omissions. The descriptor list
reuses `microgentic_benchmark_continuity.v1` from
`tests/fixtures/benchmark_continuity.json`, adding the literal conversational
calculator descriptor. All four executable/provider history journeys compare
complete requests with this specification. Expectations are reviewed literals;
identifiers are never masked or copied from the observed request. Stream chunks
are gateway inputs, not a claim of verification of Mojentic's HTTP implementation.

`tests/tui_support/pty.rs` records completed DEC synchronized updates and wakes
waiters with a condition variable. Its timeout is a missing-event watchdog,
never a settling delay or a behavioral wall-clock assertion. Child completion
uses blocking process wait, hangup uses descriptor readiness, and stream
progress uses explicit gates.

The test feature defaults off. The TUI gateway and its injection sites require
Unix, the feature and the development-profile cfg from `build.rs`. They are
absent from release builds, including release builds with all features.

Required final verification (also defined in `.hone-gates.json`):

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-targets --all-features
cargo build --locked --release --bins
python3 -m unittest discover -s benchmarks -p 'test_collection_validation.py'
python3 -m unittest discover -s benchmarks -p 'test_terminal_outcome.py'
mdbook build book
cargo test --locked --doc --all-features
RUSTDOCFLAGS='-D warnings' cargo doc --locked --no-deps --all-features
cargo llvm-cov --locked --all-targets --all-features --summary-only --fail-under-lines 90
cargo deny --locked check
```

The coverage gate needs `cargo-llvm-cov` 0.9.4 and the supply-chain gate needs
`cargo-deny` 0.22.3 with network access. Run coverage with `NO_COLOR` unset.

The collection-validation gate supplies literal Git tree records, blob contents,
and checker results to the production validator through subprocess doubles.
The opt-in suite exercises real Git wiring and the JavaScript parser. From the
repository root, run it with Python, Git, a writable temporary directory, Node.js,
and the experiment's pinned TypeScript parser. Set
`MICROGENTIC_TEST_JS_CHECKER` to the checker command as a JSON array and
`MICROGENTIC_TYPESCRIPT_PATH` if the parser needs an explicit module path.

```sh
PYTHONPATH=benchmarks python3 -m unittest collection_validation_integration
```

See [collection validation](../benchmarks/collection-validation.md) for the
checker setup and the mapping from former I/O cases to their current tests.

Also build `cargo build --locked --release --all-features --bins` and inspect
both binaries for absence of `MICROGENTIC_TUI_SCRIPT` and
`MICROGENTIC_TERMINATION_SCRIPT` to check release exclusion.
