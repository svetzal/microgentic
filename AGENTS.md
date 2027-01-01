# Microgentic operating notes

## Product direction

Microgentic is an adaptive coding agent optimized for small models that need help
staying on task. Keep the everyday experience small, simple, and fast.
Treat `CHARTER.md` as the product charter and `PUBLIC_READINESS.md` as the backlog.

The primary development checkout is `~/Work/Projects/Personal/microgentic`.
This repository is self-contained and general. It must not name, depend on, or
assume any particular benchmark suite, experiment repository, or local path
outside itself. Experiment repositories depend on Microgentic, never the reverse.
Keep the benchmark commands usable by any benchmark harness; the current
adapters (DeepSWE/Pier and Terminal-Bench/Harbor) are the first two consumers,
not the design target.

## Runtime and UX boundaries

- Bare `microgentic` starts an ongoing conversation with no assumed work.
- `run` reads a prompt from stdin or `--prompt` and participates in shell pipes.
- `benchmark run` and `benchmark run-sequential` hand their run contract
  straight to the engineering subagent, isolated from conversation. The
  coordinator's `start_task` runs the same subagent. Do not give benchmark mode
  loop behavior of its own (see `CHARTER.md`; the migration is in
  `PUBLIC_READINESS.md`).
- Preserve validation authority, model controls, and stop rules when changing
  presentation. Compare exact provider requests when needed.
- Keep user preferences, stdin intake, and TUI history out of benchmark mode.
- Confine benchmark integration changes to adapters or `microgentic benchmark`.
  Benchmark-specific operation must not change everyday `run`, the TUI, or
  shared runtime defaults. Pass any benchmark customization explicitly through
  the benchmark entry point.
- Show evidence footers for project tools in the current exchange. Keep traces
  even when ordinary conversation does not display a footer.
- Preserve unrelated user changes and Git stashes.
- Retain the `adaptive_agent_harness` library name and compatibility executable
  until consumers complete an explicit migration. Do not install an `mg` command.

## Validation and commits

Commit after meaningful changes. Use the existing CLI UX conventions.
Run checks appropriate to the change. Before a release, run all required gates:

```sh
cargo fmt --all --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-targets --all-features
python3 -m unittest discover -s benchmarks -p 'test_collection_validation.py'
python3 -m unittest discover -s benchmarks -p 'test_terminal_outcome.py'
cargo build --locked --release --bins
mdbook build book
cargo test --locked --doc --all-features
RUSTDOCFLAGS='-D warnings' cargo doc --locked --no-deps --all-features
cargo llvm-cov --locked --all-targets --all-features --summary-only --fail-under-lines 90
cargo deny --locked check
```

The coverage gate needs `cargo-llvm-cov` 0.9.4 and the supply-chain gate needs
`cargo-deny` 0.22.3 with network access. Run coverage with `NO_COLOR` unset.
An advisory finding is fixed by an upgrade, never by an `ignore` entry in
`deny.toml`. A `cargo deny` run that cannot reach the network is a blocked check,
not a pass.

Tests do no I/O (Stacey, 2026-12-14). The suite that runs on every build and
in the gates (`cargo test --locked --all-targets --all-features`) starts no
processes, opens no terminals, pseudo-terminals, sockets or servers, reads and
writes no files (temporary files included), reads no environment variables, and
uses no real clock or sleep. Put the decision in code that takes plain data, or
drive it in process with an injected gateway and an injected clock, and test
that. The `tests/` Cargo layout is not an exception. Files and commands go
through the gateways in `src/project_io.rs`; its `memory` module has the
in-memory project and the scripted commands that tests use.

A test that needs a real terminal or OS process is an integration test. Mark it
`#[ignore = "integration: <what it needs>"]`; it runs every night and
before every release, never in the build gates. A test that skips itself when a
tool is missing is an integration test too. Keep these few. The integration
suites are `tests/tui.rs`, `tests/termination.rs`, `tests/microgentic_cli.rs`
and the ignored lib tests. One command runs them all:

```sh
cargo test --locked --all-features --tests --no-fail-fast -- --ignored --skip replay_preserved
```

`.github/workflows/nightly.yml` runs that command every night on each shipped
platform. A failure opens or updates the issue "Nightly integration suite
failed", assigned to the repository owner. Before a release, run the command
yourself as well as the gates above. `TMPDIR` must have no `.git`, `.jj` or
`Cargo.toml` in it or in any directory above it; tests that need a directory
outside a project fail there.

The two `replay_preserved` lib tests stay manual, because they need a preserved
trace, named by `HARNESS_FILE_OBSERVATION_REPLAY_TRACE`.

The single-test commands below are for diagnosis.

The Unix descendant-timeout checks use a real shell, FIFO readiness, and process
groups, with Tokio's clock paused and advanced by the test. To run just both
ignored paths:

```sh
cargo test --locked --all-features --lib tools::tests::descendant_timeout:: -- --ignored
```

The gate covers both timeout decisions in process with
`tools::tests::a_shell_command_times_out_at_its_limit_and_not_before`.

Unix input polling runs in process with
`cargo test --locked --all-features --lib tui::input::tests`.
`interrupted_wait_only_spends_the_remaining_timeout_and_returns_idle` and
`typed_input_is_ready_on_the_first_poll` use scripted poll results and
simulated time. To run just the executable terminal input and hang-up checks:

```sh
cargo test --locked --all-features --test tui tui_opens_without_a_provider_and_restores_the_terminal -- --ignored --exact
cargo test --locked --all-features --test tui tui_ends_when_its_terminal_hangs_up -- --ignored --exact
```

To run just the real agent reload and conversation-file persistence check:

```sh
cargo test --locked --all-features --test tui tui_session_commands_use_the_real_files -- --ignored --exact
```

The `trace::tests::public_recorder_writes_scripted_timestamps_and_events_in_order`
and `trace::tests::public_recorders_number_collisions_and_preserve_the_existing_trace`
tests drive the public recorder with in-memory project files and scripted UTC
times. To run just the real-filesystem exclusive-create check:

```sh
cargo test --locked --all-features --lib trace::tests::rapid_and_concurrent_recorders_share_a_directory -- --ignored --exact
```

Even there, make no real network connections: use the socket-free gateway
doubles, FIFO/readiness handshakes instead of settling delays, and no
wall-clock thresholds as behavioral evidence. Use Rust tests and the existing
`tests/support/` workspace fixtures; do not add Python scripts under `tests/`.

Benchmark continuity runs in-process with
`cargo test --locked --lib cli::benchmark_continuity`. Fixed gateway request,
packet and ledger expectations retain their existing versioned specification;
see `tests/README.md` for its coverage and limits. Registered experiment harnesses
in `fixtures/recovery/` and `fixtures/progress/` stay unchanged in Python and are
not invoked by repository tests. Stacey decided on 2026-10-15 that registered
experiments retain and hash-register those files. Do not port them unless she
revisits that decision.

Provider fixtures use in-process gateway/transport doubles. Do not start local
models for routine checks. Preserve model patience and let the runtime own stop
policy during live runs. Local-model comparisons stay within Qwen unless the
user requests otherwise.

The collection-validation gate uses in-memory Git and checker responses. Run
its opt-in integration suite from the repository root with Python, Git, a
writable temporary directory, Node.js, and the experiment's pinned TypeScript
parser. Set `MICROGENTIC_TEST_JS_CHECKER` to the checker command as a JSON array
and set `MICROGENTIC_TYPESCRIPT_PATH` if Node needs an explicit parser path.

```sh
PYTHONPATH=benchmarks python3 -m unittest collection_validation_integration
```

See [collection validation](benchmarks/collection-validation.md) for setup and
the case mapping. CI and the required gates run only the in-memory suite.

## Local install and CI

Install locally with Cargo, not by waiting for a published release:

```sh
git worktree add --detach /tmp/mg-install <commit>
cargo install --locked --path /tmp/mg-install --target-dir target/install --force
git worktree remove /tmp/mg-install
```

Run every gate in `.hone-gates.json` on that revision immediately before you
install it; a local install is a deployment. Install from a committed revision,
not from a working tree that another agent may be editing. Do not reuse
`target/install` for a `cargo test` in the main checkout afterwards: the test
binaries bake in the worktree's `CARGO_MANIFEST_DIR`, Cargo does not rebuild
them for the new path, and every fixture-reading and provenance test fails on
a directory that no longer exists. `~/.cargo/bin` comes before Homebrew on the
PATH here, so the Cargo build replaces the Homebrew one without an uninstall.

Every push and tag starts GitHub Actions. Let those runs finish, including for
intermediate versions; never cancel them. Do not wait on them either: push, then
continue local work and local installs. Check a run's result later, when its
outcome decides the next step (for example, before updating the Homebrew tap).

## Documentation site

User documentation is an mdBook in `book/`. The `deploy-docs` job in
`.github/workflows/ci.yml` publishes it to <https://vetzal.ca/microgentic/>
after every push to `main` that passes CI. When a change alters what users see
or do, update the matching page in `book/src/` in the same commit.
`book/src/changelog.md` includes `CHANGELOG.md`; do not copy entries into it.
Use the mdBook version that CI pins (`MDBOOK_VERSION`, 0.5.4 today).

## Release process

See `RELEASING.md`. Public binaries need an embedded source revision, native
platform checks, checksums, and a smoke test outside the build checkout.
Publishing requires user authorization; a direct request to publish supplies it.
Never replace an existing release tag or asset silently. Update the Homebrew tap
only after the corresponding release assets pass validation.
