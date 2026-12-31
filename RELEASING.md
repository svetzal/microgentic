# Releasing Microgentic

Microgentic publishes versioned binaries through GitHub Releases and `svetzal/tap`.
The initial version is `0.1.0`. It is an early release under active development.

## Supported packages

| Archive | Platform |
| --- | --- |
| `microgentic-darwin-arm64.tar.gz` | Apple Silicon, macOS 15 or later |
| `microgentic-darwin-x64.tar.gz` | Intel Mac, macOS 15 or later |
| `microgentic-linux-x64.tar.gz` | Linux x86-64 with glibc 2.35 or later |

Each archive includes `microgentic`, the compatibility executable, the license,
and `release.json`. The manifest records the source revision and binary checksums.
`SHA256SUMS` records the archive checksums. Windows and Linux ARM packages remain
outside the current release matrix. Source builds need Rust 1.101 or later and
network access to crates.io for the locked dependencies.

## Cut a release

Publishing needs user authorization. A direct request to publish supplies it.

1. Update the version in `Cargo.toml`.
2. Update `Cargo.lock` with Cargo.
3. Move the `Unreleased` entries in `CHANGELOG.md` under a new `[VERSION] - DATE`
   section and update the comparison links. Packaging fails without that
   section, and the release workflow publishes it as the GitHub release notes.
4. Run the gates in `AGENTS.md`, then the integration suite. Do not release if
   either fails. `AGENTS.md` states what `TMPDIR` must not contain.

   ```sh
   cargo test --locked --all-features --tests --no-fail-fast -- --ignored --skip replay_preserved
   ```

5. Commit the release preparation.
6. Push the commit to `main`, and create and push an annotated `vVERSION` tag
   at that commit. The tag starts the release workflow. Do not wait for the
   `main` CI run first: the release workflow runs the same platform checks and
   publishes nothing unless all of them pass. It does not run the integration
   suite, so step 4 must have passed on this commit's code.
7. Install the release locally with Cargo (see `AGENTS.md`) and continue work.
   Let both workflow runs finish; never cancel them.
8. Later, when the release workflow has passed, download the archives and
   `SHA256SUMS`, and check the archive checksums.
9. Update `Formula/microgentic.rb` in `svetzal/homebrew-tap` with the version and
   checksums.
10. Test the formula before publishing the tap commit.

If the release workflow fails, nothing is published. Fix the cause, then cut a
new patch version rather than replacing the tag.

The tag must match the Cargo version. The workflow checks formatting, lint,
tests, collection validation, and installed binaries on native runners.
It publishes assets only after all platform jobs pass. The integration suite is
not one of those jobs: it runs every night on the same platforms
(`.github/workflows/nightly.yml`) and by hand in step 4. Each release build
embeds `MICROGENTIC_RELEASE_REVISION`; development builds retain live-checkout
provenance.
Release packaging refuses a dirty source checkout or mismatched revision.

The tap update is a separate, reviewed commit. The release workflow needs no
credential that can write another repository. Future releases use the same steps.
Never replace an existing release tag or asset silently.

## Check the installation

```sh
brew install svetzal/tap/microgentic
brew test svetzal/tap/microgentic
microgentic --version
microgentic setup --apply
microgentic
```

Provider setup needs a running oMLX, Ollama, vLLM, or LM Studio server when you
send a request.
Setup itself makes no provider request. `mg` remains an optional user-defined alias.
The compatibility executable preserves the old launch form for benchmark consumers.

Uninstall with `brew uninstall microgentic`. Saved configuration and traces remain
in their documented XDG locations so an upgrade or reinstall can retain them.
