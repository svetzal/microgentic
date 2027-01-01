//! Structural guard for `GENERALIZATION_PLAN.md` Slice 3 ("Extract Coding
//! Policy"): the runtime core must contain no Rust/Cargo/Bevy/test-runner
//! names. Domain-specific literals belong behind `crate::profile`.
//!
//! This test reads each core production source file, strips out
//! `#[cfg(test)] mod tests { ... }` blocks (whose unit tests are explicitly
//! allowed to reference languages/tools they exercise), and asserts the
//! absence of a fixed list of forbidden domain tokens using a
//! case-insensitive, word-boundary-aware substring search — so build-time
//! identifiers like `CARGO_MANIFEST_DIR`/`CARGO_PKG_VERSION` (which contain
//! "cargo" only as a sub-word inside a larger identifier, not as a
//! standalone word) do not false-positive.
//!
//! Exclusions, and why:
//! - `src/profile/**` — this *is* the coding domain profile; it is expected,
//!   required, and allowed to name Rust/Cargo/etc explicitly.
//! - `src/baseline.rs` — embeds the preserved 30-cell demo matrix, whose
//!   task identities (e.g. `"rust-binary-search-tree"`) are historical
//!   evidence data, not runtime policy.
//! - `fixtures/**`, `baseline/**` (the preserved-evidence directory) — data,
//!   not runtime source.
//! - Build/provenance metadata (`env!("CARGO_MANIFEST_DIR")`,
//!   `env!("CARGO_PKG_VERSION")`) — these are the harness's own Rust build
//!   identifiers, inherent to how *any* Rust crate is built, not domain
//!   policy about what a coding profile validates. They are naturally
//!   excluded by the word-boundary check rather than a path exclusion, since
//!   "cargo" only appears as a sub-word of a larger identifier.

/// Pair each path with its text, embedded at build time so these tests read
/// no files.
macro_rules! sources {
    ($($path:literal),+ $(,)?) => {
        &[$(($path, include_str!(concat!("../", $path)))),+]
    };
}

/// The agent runtime: the turn loop in `src/agent.rs` and its modules.
const AGENT_SOURCES: &[(&str, &str)] = sources![
    "src/agent.rs",
    "src/agent/context_ledger.rs",
    "src/agent/file_observations.rs",
    "src/agent/model_call.rs",
    "src/agent/progress.rs",
    "src/agent/prompts.rs",
    "src/agent/run_setup.rs",
    "src/agent/runner_activity.rs",
    "src/agent/stream_events.rs",
    "src/agent/stream_policy.rs",
    "src/agent/throughput.rs",
    "src/agent/tool_calls.rs",
    "src/agent/tool_result_compaction.rs",
    "src/agent/turn_policy.rs",
    "src/agent/validation_ledger.rs",
];

/// The project tools: `src/tools.rs` and its modules.
const TOOLS_SOURCES: &[(&str, &str)] = sources![
    "src/tools.rs",
    "src/tools/edit.rs",
    "src/tools/patch.rs",
    "src/tools/patch_text.rs",
    "src/tools/probe.rs",
    "src/tools/read.rs",
    "src/tools/shell.rs",
    "src/tools/text_edit.rs",
    "src/tools/workspace_view.rs",
];

/// Modules that decide from plain data and must have no effects.
const EFFECT_FREE_SOURCES: &[(&str, &str)] = sources![
    "src/runtime.rs",
    "src/agent/stream_policy.rs",
    "src/agent/turn_policy.rs",
    "src/tools/patch_text.rs",
    "src/tools/text_edit.rs",
];

/// Core production source files that must contain no domain-specific
/// literals. `src/profile/**`, `src/baseline.rs` are intentionally excluded
/// (see module doc).
/// The agent's own files are in [`AGENT_SOURCES`], the tools' in
/// [`TOOLS_SOURCES`].
const CORE_SOURCES: &[(&str, &str)] = sources![
    "src/acceptance_plan.rs",
    "src/acceptance_proposal.rs",
    "src/project_io.rs",
    "src/contract.rs",
    "src/cli.rs",
    "src/cli/inspection_commands.rs",
    "src/cli/planning_commands.rs",
    "src/cli/run_commands.rs",
    "src/cli/session_commands.rs",
    "src/trace.rs",
    "src/trace_analysis.rs",
    "src/runtime_events.rs",
    "src/runtime.rs",
    "src/initial_context.rs",
    "src/semantic_advisory.rs",
    "src/provenance.rs",
    "src/retry.rs",
    "src/lib.rs",
    "src/main.rs",
];

/// Forbidden domain tokens: coding-language/build-tool/test-runner names
/// that must not appear in the generic runtime core.
const FORBIDDEN_TOKENS: &[&str] = &[
    "cargo", "bevy", "rust", "rustc", "rustfmt", "clippy", "pytest", "npm", "pnpm", "yarn",
    "go test", "gradle", "mvn", "mix test", "rspec",
];

/// Remove every top-level `#[cfg(test)]\nmod tests { ... }` block from
/// `source`, up to the closing `}` in column 0, so nested blocks go with it.
/// Any other `#[cfg(test)]` item stays, along with the production code after
/// it.
fn strip_test_modules(source: &str) -> String {
    let mut result = String::new();
    let mut rest = source;
    loop {
        let Some(attr_offset) = rest.find("#[cfg(test)]") else {
            result.push_str(rest);
            break;
        };
        let after_attr = &rest[attr_offset + "#[cfg(test)]".len()..];
        if !after_attr.trim_start().starts_with("mod tests") {
            result.push_str(&rest[..attr_offset + "#[cfg(test)]".len()]);
            rest = after_attr;
            continue;
        }
        let Some(brace_rel_offset) = after_attr.find('{') else {
            result.push_str(&rest[..attr_offset + "#[cfg(test)]".len()]);
            rest = after_attr;
            continue;
        };
        let open_brace = attr_offset + "#[cfg(test)]".len() + brace_rel_offset;

        // Keep everything before the attribute.
        result.push_str(&rest[..attr_offset]);

        // The module's own `}` is the only one in column 0. Counting braces
        // instead would trip over the ones in test strings.
        let close_brace = rest[open_brace..]
            .find("\n}")
            .map_or(rest.len(), |offset| open_brace + offset + "\n}".len());

        rest = &rest[close_brace..];
    }
    result
}

#[test]
fn runtime_reducer_and_policy_are_effect_free() {
    let forbidden = [
        "use mojentic",
        "use tokio",
        "use std::fs",
        "use std::process",
        "use std::time",
        "use jiff",
        "use tracing",
        "crate::trace::",
        "crate::profile::",
        "crate::profile",
        // Effects can also arrive by full path or through a parent module.
        ".await",
        "Instant::now",
        "Timestamp::now",
        "std::env",
        "TraceRecorder",
        "ToolScope",
        "ProjectIo",
        "use super::*",
    ];
    for (path, source) in EFFECT_FREE_SOURCES {
        let production = strip_test_modules(source);
        let found = forbidden
            .iter()
            .filter(|token| production.contains(**token))
            .collect::<Vec<_>>();
        assert!(
            found.is_empty(),
            "{path} must not use provider, filesystem, subprocess, clock, environment, tracing, or profile effects: {found:?}"
        );
    }
}

#[test]
fn orchestration_adapters_do_not_reintroduce_transition_state() {
    let forbidden = [
        (TOOLS_SOURCES, "struct ToolPolicyState"),
        (AGENT_SOURCES, "struct ActionBoundaryNoActionTracker"),
        (AGENT_SOURCES, "struct RepairNoActionTracker"),
    ];
    for (sources, token) in forbidden {
        for (path, source) in sources {
            assert!(
                !strip_test_modules(source).contains(token),
                "{path} must delegate transition ownership to RuntimeState: found {token}"
            );
        }
    }
}

/// Case-insensitive, word-boundary-aware substring search: `needle` must be
/// preceded and followed by a non-alphanumeric, non-underscore character (or
/// the start/end of the haystack) to count as a match. This lets
/// `CARGO_MANIFEST_DIR` avoid matching `cargo` (no boundary before the `_`)
/// while `Cargo.toml`, `cargo test`, and `"npm run"` all still match.
fn contains_word(haystack: &str, needle: &str) -> bool {
    let haystack_lower = haystack.to_ascii_lowercase();
    let needle_lower = needle.to_ascii_lowercase();
    let hay = haystack_lower.as_bytes();
    let need = needle_lower.as_bytes();
    if need.is_empty() || need.len() > hay.len() {
        return false;
    }
    let is_word_byte = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    for start in 0..=(hay.len() - need.len()) {
        if &hay[start..start + need.len()] != need {
            continue;
        }
        let before_ok = start == 0 || !is_word_byte(hay[start - 1]);
        let end = start + need.len();
        let after_ok = end == hay.len() || !is_word_byte(hay[end]);
        if before_ok && after_ok {
            return true;
        }
    }
    false
}

#[test]
fn core_runtime_files_contain_no_domain_specific_literals() {
    let mut failures = Vec::new();

    for (relative_path, source) in CORE_SOURCES
        .iter()
        .chain(AGENT_SOURCES)
        .chain(TOOLS_SOURCES)
    {
        let stripped = strip_test_modules(source);

        for token in FORBIDDEN_TOKENS {
            if contains_word(&stripped, token) {
                failures.push(format!("{relative_path}: forbidden token {token:?}"));
            }
        }
    }

    assert!(
        failures.is_empty(),
        "core runtime files must contain no Rust/Cargo/Bevy/test-runner names \
         outside #[cfg(test)] mod tests blocks (GENERALIZATION_PLAN.md Slice 3):\n{}",
        failures.join("\n")
    );
}

#[test]
fn core_runtime_has_no_second_domain_identity_or_benchmark_literals() {
    let guarded: &[(&str, &str)] =
        sources!["src/runtime.rs", "src/contract.rs", "src/trace_analysis.rs",];
    let forbidden = ["text_transform", "Project Aurora", "brief.md", "Mia Chen"];
    let mut failures = Vec::new();
    for (relative, source) in guarded.iter().chain(AGENT_SOURCES).chain(TOOLS_SOURCES) {
        let production = strip_test_modules(source);
        for literal in forbidden {
            if production.contains(literal) {
                failures.push(format!("{relative}: {literal:?}"));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "generic runtime contains second-domain coupling: {}",
        failures.join(", ")
    );
}

#[test]
fn resolved_run_orchestration_never_reselects_a_default_or_coding_profile() {
    let forbidden = [
        "default_profile(",
        "profile::coding",
        "run_coding_agent",
        "coding_tools",
    ];
    for (path, source) in AGENT_SOURCES {
        let production = strip_test_modules(source);
        let found = forbidden
            .iter()
            .filter(|token| production.contains(**token))
            .collect::<Vec<_>>();
        assert!(
            found.is_empty(),
            "{path}: resolved run orchestration must use the contract-selected profile: {found:?}"
        );
    }
}

/// Modules that take their effects as parameters.
const INJECTED_SOURCES: &[(&str, &str)] = sources![
    "src/acceptance_interactions.rs",
    "src/acceptance_plan.rs",
    "src/acceptance_proposal.rs",
    "src/cli.rs",
    "src/cli/inspection_commands.rs",
    "src/cli/planning_commands.rs",
    "src/cli/run_commands.rs",
    "src/cli/session_commands.rs",
    "src/context_window.rs",
    "src/conversation.rs",
    "src/model_gateways.rs",
    "src/openai_compatible.rs",
    "src/preferences.rs",
    "src/project_io.rs",
    "src/recovery.rs",
    "src/retry.rs",
    "src/semantic_advisory.rs",
    "src/sessions.rs",
    "src/signals.rs",
    "src/trace.rs",
    "src/tui/history.rs",
    "src/tui/mod.rs",
    "src/tui/session.rs",
];

#[test]
fn effects_are_parameters_and_never_looked_up_or_swapped_under_test() {
    let forbidden = ["task_local!", ".try_with(", "cfg(not(test))"];
    let mut failures = Vec::new();
    for (path, source) in INJECTED_SOURCES
        .iter()
        .chain(AGENT_SOURCES)
        .chain(TOOLS_SOURCES)
    {
        let production = strip_test_modules(source);
        for token in forbidden {
            if production.contains(token) {
                failures.push(format!("{path}: {token}"));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "tests must run the shipped code; pass the effect in through `RunIo`:\n{}",
        failures.join("\n")
    );
}

/// Modules outside [`AGENT_SOURCES`] and [`TOOLS_SOURCES`] that emit or read
/// trace events.
const TRACE_EVENT_SOURCES: &[(&str, &str)] = sources![
    "src/conversation.rs",
    "src/recovery.rs",
    "src/residency.rs",
    "src/retry.rs",
    "src/trace.rs",
    "src/trace_analysis.rs",
    "src/transcript.rs",
    "examples/provider_benchmark.rs",
];

/// The event names that `source` defines as `pub const NAME: &str = "value";`,
/// on one line or two. The schema version and the `tool.` prefix are not event
/// names.
fn event_names(source: &str) -> Vec<&str> {
    source
        .split("\npub const ")
        .skip(1)
        .filter_map(|item| {
            let (name, rest) = item.split_once(": &str =")?;
            let value = rest.trim_start().strip_prefix('"')?.split_once('"')?.0;
            (!["RUNTIME_EVENT_SCHEMA_VERSION", "TOOL_CALL_KIND_PREFIX"].contains(&name))
                .then_some(value)
        })
        .collect()
}

#[test]
fn emitters_and_readers_share_the_trace_event_constants() {
    let names = event_names(include_str!("../src/runtime_events.rs"));
    for known in [
        "run.finished",
        "tool.execute_probe",
        "agent.validation.repair_depth_hard_failed",
    ] {
        assert!(names.contains(&known), "{known} was not found: {names:?}");
    }

    let mut failures = Vec::new();
    for (path, source) in TRACE_EVENT_SOURCES
        .iter()
        .chain(AGENT_SOURCES)
        .chain(TOOLS_SOURCES)
    {
        let production = strip_test_modules(source);
        for name in &names {
            if production.contains(&format!("\"{name}\"")) {
                failures.push(format!("{path}: {name:?}"));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "use the constant from `src/runtime_events.rs` for these event names:\n{}",
        failures.join("\n")
    );
}

#[test]
fn event_names_reads_one_and_two_line_constants_only() {
    let source = "use a::B;\npub const RUNTIME_EVENT_SCHEMA_VERSION: &str = \"v1\";\npub const A: &str = \"a.one\";\n/// Doc.\npub const B: &str =\n    \"b.two\";\npub const TOOL_CALL_KIND_PREFIX: &str = \"tool.\";\nfn f() { g(\"c.three\") }\n";
    assert_eq!(event_names(source), ["a.one", "b.two"]);
}

/// The files behind `source`'s own `mod name;` lines, for a parent module at
/// `src/<parent>.rs`.
fn child_module_paths(parent: &str, source: &str) -> Vec<String> {
    source
        .lines()
        .filter(|line| !line.starts_with(char::is_whitespace))
        .filter_map(|line| {
            let (visibility, name) = line.strip_suffix(';')?.split_once("mod ")?;
            (visibility.is_empty() || visibility.starts_with("pub")).then_some(name)
        })
        .map(|name| format!("src/{parent}/{name}.rs"))
        .collect()
}

#[test]
fn every_agent_and_tools_module_is_guarded() {
    for (parent, sources) in [("agent", AGENT_SOURCES), ("tools", TOOLS_SOURCES)] {
        let root = format!("src/{parent}.rs");
        let (_, source) = sources
            .iter()
            .find(|(path, _)| *path == root)
            .unwrap_or_else(|| panic!("{root} must be in its own source list"));
        let missing = child_module_paths(parent, source)
            .into_iter()
            .filter(|module| !sources.iter().any(|(path, _)| path == module))
            .collect::<Vec<_>>();
        assert!(
            missing.is_empty(),
            "add these modules to the source list that has {root}: {missing:?}"
        );
    }
}

#[test]
fn child_module_paths_reads_module_lines_only() {
    let source = "mod a;\npub(crate) mod b;\nuse self::a::X;\n// mod c;\n#[cfg(test)]\nmod tests {\n    mod d;\n}\n";
    assert_eq!(
        child_module_paths("agent", source),
        ["src/agent/a.rs", "src/agent/b.rs"]
    );
}

#[test]
fn strip_test_modules_removes_nested_braces_and_keeps_surrounding_code() {
    let source = "fn a() {}\n#[cfg(test)]\nmod tests {\n    fn helper() { if true { 1 } else { 2 } }\n    const X: &str = \"cargo test\";\n}\nfn b() {}\n";
    let stripped = strip_test_modules(source);
    assert!(stripped.contains("fn a() {}"));
    assert!(stripped.contains("fn b() {}"));
    assert!(!stripped.contains("cargo"));
    assert!(!stripped.contains("mod tests"));
}

#[test]
fn strip_test_modules_ignores_unbalanced_braces_in_test_strings() {
    for brace in ["{", "}"] {
        let source = format!(
            "fn a() {{}}\n#[cfg(test)]\nmod tests {{\n    const B: &str = \"{brace}\";\n    const X: &str = \"cargo test\";\n}}\nfn b() {{}}\n"
        );
        let stripped = strip_test_modules(&source);
        assert!(stripped.contains("fn a() {}"));
        assert!(stripped.contains("fn b() {}"));
        assert!(!stripped.contains("cargo"));
    }
}

#[test]
fn strip_test_modules_keeps_production_code_after_another_test_only_item() {
    let source = "#[cfg(test)]\nfn helper() {}\nfn production() {}\n#[cfg(test)]\nmod tests {\n    fn t() {}\n}\n";
    let stripped = strip_test_modules(source);
    assert!(stripped.contains("fn production() {}"));
    assert!(!stripped.contains("mod tests"));
}

#[test]
fn word_boundary_search_ignores_cargo_as_a_sub_word_of_a_larger_identifier() {
    assert!(!contains_word("env!(\"CARGO_MANIFEST_DIR\")", "cargo"));
    assert!(!contains_word("env!(\"CARGO_PKG_VERSION\")", "cargo"));
    assert!(contains_word("run cargo test now", "cargo"));
    assert!(contains_word("Cargo.toml", "cargo"));
}
