# Flapjack CI/CD Workflows

This directory contains GitHub Actions workflows that are synced to the public `flapjackhq/flapjack` repository.

## How It Works

1. **Development (`flapjackhq/flapjack_dev`)**: Actions checks PRs and `main`.
   **Private candidate gate** is the single required check and runs again for
   native merge-queue groups (`strict=false`). Broad Rust tests run on PRs;
   `main` pushes call the complete shared candidate graph after merging,
   outside the protected queue path. The public-candidate publisher requires
   that exact main commit's latest complete run to be green. The canonical local runner remains:
   ```bash
   ./engine/s/test --ci
   ```

2. **Public repo (`flapjackhq/flapjack`)**: CI runs automatically
   - On every push to `main`
   - On every trusted `public-candidate/**` branch produced by
     `scripts/publish_public_candidate.sh`
   - Nightly at 2 AM UTC on public `main` (comprehensive test suite)

## Workflows

### ci.yml - Continuous Integration

Runs the same complete job graph on public `main` and trusted
`public-candidate/**` branches, and through `workflow_call` on every private
`main` push. The stable **Public candidate gate** fails unless
every expected job succeeds, so branch protection needs only one durable check
name.

Newer pushes supersede older CI on the same candidate branch. Closing a trusted
candidate PR also cancels its unfinished CI through `candidate-lifecycle.yml`,
which reads base-branch code and checks the PR's live state before cancellation.

**Tests included:**
- Rust engine (rustfmt, clippy, fast tests)
- Rust engine (all tests)
- Dashboard (unit tests, build, page tests)
- Dashboard full and integration tests (requires Algolia secrets)
- Official Algolia client and InstantSearch contract tests

**Repository Check:**
`ci.yml` keeps reference integration jobs on trusted public pushes or the
explicit private-main call. Its boolean input distinguishes that call from the
inert direct private push, so each main merge runs the complete graph once.
Private PRs and merge groups keep their existing checks and read-only test
permissions. The caller forwards only the two named Algolia reference inputs.
Foreign repositories run neither gate.

### private-ci.yml / rust-tests.yml / ci-red.yml

The private gate requires the contract/Rustfmt/core job and Clippy to succeed.
Clippy uses the public workflow's exact commands. The core job's 40-minute budget separates the 30-minute cold-compilation cap from the existing
300-second core execution cap; each fast job retains its own dependency cache.
The core build uses `exec python3 tests/extract_candidate_binary.py --build` to own
and stop its compiler process group before returning or publishing the JSON handoff.
Known docs/SDK-only diffs skip Rust tests. New mirror candidates compare against
their main merge base and ignore validated sync provenance; unknown and
provenance-only diffs run Rust tests. Private maintainers can also dispatch
`ci.yml` with an exact `source-ref` SHA;
the workflow checks out that revision, runs the full sharded suite and reports
**Sharded Rust tests** on that commit. The complete Rust
suite builds nextest archives once per feature lane, then runs four hash shards
with `--no-fail-fast`. Each lane owns its archive-to-shard dependency, so its
shards can start while the other lane is still building. Private archives begin
after path routing, alongside the candidate and Clippy jobs. PRs use the existing private archive calls. Main's shared graph owns both
archives and their shards, including main cache writes; the legacy private
calls skip main to avoid duplicate artifact names. Nightly uses the same archive runner for the default
workspace. Integration-test server binaries travel inside the archive.
The vector fixture keeps workspace crates unoptimized, matching its original dev
build, while using the test profile's optimized third-party dependencies. The
following test compilation reuses those dependencies without combining features.
Archive construction has a 60-minute limit within a 75-minute job so runner setup
and artifact upload do not consume the compile budget.

An hourly private job and private-CI completion events record current red CI
in private Beads. It deduplicates open defects by repository, workflow and
branch, reads trusted `main` code, and never executes PR artifacts. Public
nightly and union failures are included. No private ledger is synced publicly.

### nightly.yml - Comprehensive Nightly Tests

Runs every night at 2 AM UTC on the public repo only.

**Additional coverage:**
- All Rust tests (not just fast subset)
- Dashboard integration tests
- Cross-platform installer tests

## Sync Process

From a clean, published private `main`, render an exact public candidate against
a clean clone of `flapjackhq/flapjack`:

```bash
scripts/publish_public_candidate.sh /path/to/clean/flapjackhq/flapjack
```

The publisher first requires the newest exact-source `Private CI` main-push
run to complete successfully, including its shared **Public candidate gate**
in the current attempt. Missing, running, failed, cancelled or skipped proof
refuses before rendering or pushing a public branch. An older green run cannot
hide a newer red one. `Record red CI` already records failures when `Private CI`
completes. The protected merge queue keeps its existing fast prerequisites.

The publisher opens or reuses a candidate PR. It never merges, tags, releases,
or deploys. Merge the reviewed public PR only after **Public candidate gate** is
green.

Intel macOS releases cross-compile on Apple Silicon and execute their build-info
attestation under Rosetta before packaging. The Intel artifact names, manifest
format and checksum sidecars remain unchanged.

For build measurements without publishing, dispatch `release-build-validation.yml` on public `main`
with `source-ref` set to that exact commit and `release-target` set to
`x86_64-apple-darwin` or `x86_64-pc-windows-msvc`. This job has read-only
repository permissions, calls the same release build/package helper and uploads temporary validation artifacts.
It uses the release dependency cache, so a subsequent successful measurement can
show warm-cache behavior. This separate workflow emits no protected candidate
check and does not change the private sharded validation dispatch.

The release workflow resolves the previous three stable published releases for
each Linux target before packaging. Exact manifest and executable digests are
selected automatically, independently verified by the build helper, and shared
with the mandatory compatibility gate. `engine/tests/upgrade_smoke.sh` seeds two
indexes with documents, settings, synonyms and rules using each old executable;
the candidate must preserve reads/search behavior on the same directory and
support the declared rollback after a new write. A failed populated edge blocks
publication. The checked-in compatibility map is a local packaging baseline;
public releases use the automatically resolved source, so it cannot go stale.

The CI-status preflight also accepts a successful `ci.yml` push from a trusted
candidate with exactly the same Git tree as the release target. It examines the
100 most recent successful pushes; ordinary exact-SHA success and explicit
failed-run acknowledgement retain their existing checks. Docker candidate builds
start after version, CI and credential preflights. Stable image tags still wait
for the successful release and its full compatibility gates.

## Required GitHub Secrets

The public repository (`flapjackhq/flapjack`) and private main caller
(`flapjackhq/flapjack_dev`) both require these reference integration inputs in
Actions secrets. Existing fixtures fail closed when they are absent:

- `ALGOLIA_APP_ID` - For integration tests
- `ALGOLIA_ADMIN_KEY` - For integration tests

## Local Development

To run the full test suite locally in the private dev repo:

```bash
# Run the CI-aligned suite (unit + integ + server + dashboard)
./engine/s/test --ci

# Run the broad local suite (everything except Algolia-gated lane)
./engine/s/test --all

# With Algolia credentials for integration tests
export ALGOLIA_APP_ID="your-app-id"
export ALGOLIA_ADMIN_KEY="your-admin-key"
./engine/s/test --all --sdk-algolia
```

Rust setup reads `engine/rust-toolchain.toml`. On fresh GitHub-hosted runners,
cache preparation keeps only that active pinned toolchain in the normal Rustup
directory. The cache action hashes all installed toolchains, so unrelated bundled
stable/nightly versions cannot change its key. The helper refuses operator or
persistent self-hosted environments. Main writes dependency caches; other CI refs
restore only.

## Workflow Design

The workflows use a tiered approach:

- **Complete push CI**: The same required jobs on trusted candidates and `main`
- **Stable aggregate**: One fail-closed branch-protection result
- **Nightly tests**: Broader Rust, dashboard, installer, and migration coverage on public `main`

The public **Public candidate gate** remains the release check for the mirror;
private PR checks and merging belong to the private development repository.

The vector archive uploads `vector-cargo-timings` with Cargo HTML reports for
both its server fixture and test archive compilation. Timestamped reports are
retained for 30 days to inspect which crates and test binaries dominate the build.
Archive logs include the CPU model, core/thread counts and available disk.

Remaining shards omit disk cleanup after passing cold and warm hosted trials.
Vector and workspace shards retain cleanup because the vector trial exhausted
standard-runner disk without it. Already-compressed nextest archives use artifact
transport compression level 0.

Only private vector archives use the `flapjack-archive-8` hosted runner;
keep its Ubuntu image aligned with the standard Ubuntu runner so their binaries
and dependency caches stay compatible. Feature archives use the host's available
CPUs, while workspace archives retain two build jobs. Test shards stay on standard
runners. Larger archive hosts have enough measured free space to omit cleanup.

Remaining archives stay on standard runners: the latest 8-core warm build took
1m58s versus the fastest standard control's 3m40s, a 46.4% improvement that missed
the 50% retention threshold. The earlier exactly-50% sample remains trial evidence.

The configured pool has 8 vCPUs, 32 GB RAM, 300 GB disk and a limit of two
concurrent archive jobs. Concurrent PR queue latency was not measured in the
bounded trial. Retain a lane on this pool only when its cold and warm build steps
are at least 50% shorter than the standard runner; recheck after compiler or
profile changes. Candidate tests and Clippy continue to use standard runners.

Private PRs also run the complete HA HTTP fault/review/revision suite against a
disposable SeaweedFS store in `HA local protocol suite`. Its engine has the
fault-injection feature; no cloud credentials or cloud requests are used. The
large snapshot proof is explicit and excluded from this routine suite. Check
this job and the broad Rust shards before merging HA changes, in addition to
the protected candidate gate.

### Linux-first releases

The Release workflow publishes the tag, notes, and both Linux packages after
version, exact predecessor compatibility, GHCR credential, and source CI gates
pass. macOS Intel, macOS ARM, and Windows each use the same build steps as Linux,
but attach their assets independently after their own build and the Linux release
succeed. Waiting or failed desktop runners do not delay Linux publication or
stable Linux image promotion. The workflow remains incomplete/red until every
platform finishes; inspect the target's attachment job before announcing its
artifact. Late attachment verifies that the existing tag points at this exact
source and preserves the published title and notes. A failed attachment can be
rerun against the same workflow source and version.
