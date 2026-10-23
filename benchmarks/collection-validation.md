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

Run Python and real-Git regressions with:

```sh
python3 -m unittest discover -s benchmarks -p test_collection_validation.py -v
```

For the JavaScript cases, set `MICROGENTIC_TEST_JS_CHECKER` to a JSON array
containing the explicitly pinned checker command. The suite reports a skip if
none is supplied; an experiment must run these checks with its actual parser
before admitting JavaScript test changes. A receipt requiring canonical replay
is not itself independent verification that the replay happened.
