# Preserving tests during research collection

`collection_validation.py` is a research-adapter check, independent of the model
runtime. Call it against the registered baseline and the committed collected
revision after verifying the full Git workspace and binary patch.

The returned receipt distinguishes unchanged entries, extended files and added
files. Original file paths, modes and types remain protected. Supported Python
and JavaScript changes retain original test identities and assertion structure
while adding tests, assertions or literal cases. Predicate conjunction and
JavaScript strict-equality strengthening are recognized. Changed assertions that
cannot be established as extensions are rejected rather than guessed safe.
Renames, removed assertions, skipped original tests, weakened predicates and
wrappers that swallow assertion failures are rejected.

Python uses its standard AST. For changed JavaScript, supply an explicit
`javascript_checker` command running `test_preservation.cjs` with a pinned
TypeScript parser. It reads original/collected source as JSON on stdin and emits
a preservation result on stdout. Set `MICROGENTIC_TYPESCRIPT_PATH` when the parser
is not on Node's ordinary module path. No dependency is downloaded by the guard.
Unchanged files and Python checks do not need Node.

Structural checks cannot prove arbitrary semantic implication or control all
side effects in new tests. Every accepted collection must also replay the frozen
original suite in a separate pristine environment against the collected source.
Restore the original test tree and test/build configuration there, remove added
discovery hooks, and avoid sharing files or processes with the augmented suite.
Use this canonical result for original-test coverage and regression attribution.
Record augmented-test results separately; they must not replace the oracle.
Preserve the unmodified collected workspace, patch and both validation reports.

The CI gate runs the validator with in-memory Git tree records, blobs, and
JavaScript checker responses. It also runs the Python AST regressions.

```sh
python3 -m unittest discover -s benchmarks -p test_collection_validation.py -v
```

Run the integration suite explicitly from the repository root. It requires
Python, Git, a writable temporary directory, Node.js, and the experiment's pinned
TypeScript parser. Install or locate that parser beforehand and substitute its
absolute module path in the command below.

```sh
export MICROGENTIC_TYPESCRIPT_PATH=/absolute/path/to/node_modules/typescript
export MICROGENTIC_TEST_JS_CHECKER='["node","benchmarks/test_preservation.cjs"]'
PYTHONPATH=benchmarks python3 -m unittest collection_validation_integration
```

Use `collection_validation_integration.GitWiringTests` as the suite name to
run just the Git check. Run the full suite with the experiment's actual parser
before admitting JavaScript test changes. The independent canonical replay
still runs separately and produces its own result.

### Regression coverage

The former real-Git cases run in `CollectionValidationBoundaryTests`. The
replacement methods keep the original names.

| Former case | Gate test | Retained integration check |
| --- | --- | --- |
| Added feature test | `test_added_feature_schema_test_is_allowed` | |
| Unchanged originals | `test_unchanged_tests_are_allowed` | |
| Modified original with a new test | `test_original_modified_even_with_added_test_is_rejected` | |
| Deletion | `test_original_deletion_is_rejected` | |
| Rename | `test_original_rename_is_rejected` | |
| Mode change | `test_original_mode_change_is_rejected` | |
| Symlink replacement | `test_original_symlink_replacement_is_rejected` | |
| Invalid baseline | `test_invalid_baseline_fails_closed` | |
| Changed path with a tab and newline | `test_tab_and_newline_paths_are_not_split` | `GitWiringTests.test_tab_and_newline_paths_are_not_split` |

The gate also covers an unchanged original, an extended original, and an added
test in a single receipt in `test_valid_extension_preserves_the_full_receipt`.

The former pinned-parser cases keep their names in the opt-in
`JavaScriptExtensions` suite.

- `test_existing_file_additions_and_stronger_cases`
- `test_strict_equality_and_extra_predicate`
- `test_removed_and_weakened_assertions`
- `test_parameter_cases_cannot_be_removed`
- `test_conjunction_cannot_be_replaced_with_disjunction`
- `test_concise_assertion_can_gain_additional_checks_without_losing_async_wait`
- `test_formatting_only_allowed`

The gate covers the validator's side of the checker protocol with
`test_javascript_checker_acceptance_records_the_extension` (including the exact
JSON input), `test_javascript_checker_rejection_fails_closed`, and
`test_javascript_checker_command_failure_is_propagated`.
