# Flapjack CI/CD Workflows

This directory contains GitHub Actions workflows that are synced to the public `flapjackhq/flapjack` repository.

## How It Works

1. **Private development**: Actions checks PRs and `main`.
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

The publisher creates one candidate branch per private source SHA and pushes it
once. CI for superseded or closed candidates runs to completion; it is not cancelled.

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
Private PRs and merge groups add the same fenced proof when Rust is selected,
reusing their shared HA artifact with read-only test permissions. The caller forwards only the two named Algolia reference inputs.
Foreign repositories run neither gate.

Every complete candidate also runs the fenced HA first hop from the exact published
1.0.36 Linux artifact, using the existing normal server build. Published archive,
manifest and binary digests are checked before execution. Both complete case JSONs, for the acknowledged
prefix and blocked unconfirmed suffix, must explicitly record a pass; a failed, skipped or cancelled
first-hop job refuses the Public candidate gate. This is a functional check, not
a release-profile timing measurement. The release workflow separately proves the
exact x86_64 musl archive it will publish through the same fenced cases; an input
cannot skip that job. A failed CI acknowledgement also requires the named first-hop
job to have succeeded. Both the release publisher and Docker candidate-tag
preparation retain the default success condition and depend on the hop, so a red
or skipped hop blocks candidate-image pushes as well as stable publication.
<!-- fenced-proof-coverage:start -->
Fenced proof coverage: ordinary CI runs its existing normal server build; the
release hop runs flapjack-x86_64-unknown-linux-musl.tar.gz. The release hop does
not execute these released artifacts (the gate derives this inventory from
`release.yml`; its contract test checks these entries against the same source):

- flapjack-aarch64-unknown-linux-musl.tar.gz
- flapjack-x86_64-apple-darwin.tar.gz
- flapjack-aarch64-apple-darwin.tar.gz
- flapjack-x86_64-pc-windows-msvc.zip
- Docker image linux/amd64
- Docker image linux/arm64

ARM musl retains its separate same-directory/predecessor compatibility gate.
Both images are separate glibc builds. A passing hop does not certify fencing on
the artifacts listed above.
<!-- fenced-proof-coverage:end -->

#467 follows #466, and release waits for a green hop on main.
Observed native collection cost: 0.92 runner-minutes, including 0.50 in the cases.
The existing shared builder took 7.13 minutes; those observed components sum to
8.05 minutes for the new queue dependency, before runner scheduling.

### private-ci.yml / rust-tests.yml / ci-red.yml

The private PR gate requires the contract/Rustfmt/core builder, both candidate core shards, Clippy, both Rust feature lanes and all eight HA shards to succeed. Missing, failed or cancelled families fail the aggregate.
Clippy uses the public workflow's exact commands. The builder's 45-minute budget retains its 30-minute cold-compilation cap. It publishes one default-feature core executable; two standard runners verify its checksum and source before running disjoint stable hash partitions of the ordinary inventory. Shard 1 also runs the journal, bounded-executor and phase-budget families in their existing separate processes. Each shard retains the 600-second execution cap (an 11-minute step); an assertion failure does not cancel another group or shard. The public candidate graph is unchanged.
The core build uses `exec python3 tests/extract_candidate_binary.py --build` to own
and stop its compiler process group before returning or publishing the JSON handoff.
Known docs/SDK-only diffs skip Rust tests. New mirror candidates compare against
their main merge base and ignore validated sync provenance; unknown and
provenance-only diffs run Rust tests. Private maintainers can also dispatch
`ci.yml` with an exact `source-ref` SHA;
the workflow checks out that revision, runs the full sharded suite and reports
**Sharded Rust tests** on that commit. The complete Rust
suite builds test executables once per feature lane. Private CI transports one
library archive to complete hash partitions (four vector, one remaining), then
runs disjoint integration executable groups without case partitions. Inventory
checks precede execution, and every grouped build runs a miniature real-archive
coverage proof plus a scheduler-isolation proof. The browse-scalability and crash
durability executables retain isolated groups; every Rust consumer uses a standard
runner, keeping consumer work out of the archive builders' larger-runner pool. The shared fault build uses two compiler jobs on a standard runner, and all
HA consumers use standard runners after flushing their verified binary. Within this PR graph, vector archive construction and the candidate core builder
use the existing eight-core pool. The two core test halves stay on standard runners. Offline transport
cases still run once. No new runners are provisioned.

Each grouped archive carries a measured unpacked footprint and digest. Consumers
require that footprint plus an 8 GiB disk reserve; the original SDK cleanup is a
checked fallback for insufficient space. Default/public callers keep complete
monolithic hash partitions and their overlapping cleanup preparation. Every route
uses `--no-fail-fast` and retains its original execution budget.
Each lane owns its archive-to-shard dependency, so its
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
each Linux target before packaging, plus the explicitly pinned 1.0.36 routine
predecessor floor when it is outside that window (without duplication). Exact manifest and executable digests are
selected automatically, independently verified by the build helper, and shared
with the mandatory compatibility gate. `engine/tests/upgrade_smoke.sh` seeds two
indexes with documents, settings, synonyms and rules using each old executable;
the candidate must preserve reads/search behavior on the same directory and
support the declared rollback after a new write. A failed populated edge blocks
publication. Ordinary first-hop CI also checks a same-directory single-node
upgrade from the verified published 1.0.36, before its two existing fenced HA
cases. Crossing the fence floor requires stopping and restoring the pre-upgrade
backup rather than restarting the old binary on new data. The checked-in compatibility map is a local packaging baseline;
public releases use the automatically resolved source, so it cannot go stale.

The CI-status preflight also accepts a successful `ci.yml` push from a trusted
candidate with exactly the same Git tree as the release target. It examines the
100 most recent successful pushes; ordinary exact-SHA success and explicit
failed-run acknowledgement retain their existing checks. Docker candidate builds
start after version, CI and credential preflights. Stable image tags still wait
for the successful release and its full compatibility gates.

## Required GitHub Secrets

The public repository (`flapjackhq/flapjack`) and private main caller
(the private development repository) both require these reference integration inputs in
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

Private vector archives and the candidate core builder use the
`flapjack-archive-8` hosted runner. Keep its Ubuntu image aligned with
`ubuntu-latest`: the standard-runner core halves execute the builder’s binary,
and dependency caches must stay compatible. Feature archives use the host's available
CPUs, while workspace archives retain two build jobs. Test shards stay on standard
runners. Larger archive hosts have enough measured free space to omit cleanup.

Remaining archives stay on standard runners: the latest 8-core warm build took
1m58s versus the fastest standard control's 3m40s, a 46.4% improvement that missed
the 50% retention threshold. The earlier exactly-50% sample remains trial evidence.

The configured pool has 8 vCPUs, 32 GB RAM, 300 GB disk and a limit of two
concurrent archive jobs. Concurrent PR queue latency was not measured in the
bounded trial. Retain a lane on this pool only when its cold and warm build steps
are at least 50% shorter than the standard runner; recheck after compiler or
profile changes. Candidate core test halves and Clippy continue to use standard runners.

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


### Shared HA engine and PR timing

The private workflow builds the fault-test engine once on a standard runner with
two compiler jobs. A dedicated test-profile dependency cache is written only by
main pushes.
The build job runs `Fence settle router contracts` with `vector-search,fault-injection`
and checks the real candidate's build-info against the same closed feature check
used by release packaging. Only the test binary's extra `fault-injection` feature
is allowed; this check does not publish a release artifact.
The artifact records the executed build identity and SHA-256; each consumer checks
both against its exact workflow source before the protocol suite runs. Eight independent local
stores run disjoint round-robin portions of the complete HTTP test list. Offline
transport tests run once, on shard one. No test retries or changed time limits are
used. The fault engine includes vector search, matching the published feature and
covering vector-aware HA paths; the default core and separate Rust feature lanes
remain in place.

The topology and fixture capacity are described in the private CI section above.
A validated contiguous partition list and exhaustive, disjoint binary inventory
drive the matrix; missing, repeated or malformed assignments refuse execution.
Compiler profiles, assertions and execution deadlines are unchanged. Merge queues retain the focused candidate graph; exact main
pushes retain the complete shared publication graph and warm the HA build cache.
Grouped test programs are compacted after compilation using nextest's complete
binary inventory, including the standalone fixture and non-test tools. Transport
omits non-runtime symbol tables and debug sections; loaded instructions and data,
test names, panic source locations, compiler settings and fixture optimization
remain unchanged. Symbolic native backtraces require an unstripped local rebuild.
A local archive round-trip checks that Cargo preserves the compact programs and
that normal and expected-panic tests plus the fixture still execute.

Monolithic shard cleanup starts as a detached job while the archive downloads.
Its atomic completion status must report success before tool installation,
extraction or tests. Grouped consumers use the measured capacity check and the
same cleanup commands as a fallback; an unsuccessful check or cleanup fails the job.

Manual dispatch of private-ci.yml executes the same full PR graph for controlled
first-attempt timing samples, including all HA and Rust shards.
