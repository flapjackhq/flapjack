#!/usr/bin/env python3
"""Fail-closed ownership contract for Flapjack test execution tiers."""

import argparse
import importlib.util
import json
import os
import re
import subprocess
import sys
import tempfile
import unittest
from unittest import mock
from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]
MANIFEST_PATH = ROOT / "engine/tests/ci_test_tiers.json"
WORKFLOWS = (
    ".github/workflows/ci.yml",
    ".github/workflows/private-ci.yml",
    ".github/workflows/large-ha-nightly.yml",
    ".github/workflows/ci-red.yml",
    ".github/workflows/candidate-lifecycle.yml",
    ".github/workflows/rust-tests.yml",
    ".github/workflows/docker.yml",
    ".github/workflows/nightly.yml",
    ".github/workflows/union.yml",
    ".github/workflows/test-installer.yml",
    ".github/workflows/release.yml",
    ".github/workflows/release-build-validation.yml",
)
TOPOLOGY_AUTHORITIES = (
    ".github/workflows/ci.yml",
    ".github/workflows/candidate-lifecycle.yml",
    ".github/workflows/nightly.yml",
    ".github/workflows/union.yml",
    ".github/workflows/release.yml",
    ".github/workflows/release-build-validation.yml",
    ".github/workflows/README.md",
    "engine/docs2/3_IMPLEMENTATION/DEPLOYMENT.md",
)
# Historical receipts must keep exact identities intact. Test fixtures also retain
# the forbidden spelling so they can prove the production guards reject it.
RETIRED_TOPOLOGY_HISTORY_PREFIXES = (
    ".mike/",
    "chats/",
    "chatting/",
    "docs/live-state/",
    "docs/reference/research/",
    "engine/docs/research/",
    "engine/docs2/4_EVIDENCE/",
    "engine/loadtest/results/",
    "engine/state/",
    "implemented/",
    "s/file_bundler/",
)
RETIRED_TOPOLOGY_NEGATIVE_CONTROLS = {
    "engine/tests/test_ci_test_tiers.py",
    "engine/tests/test_install.sh",
    "scripts/tests/publish_guard_test.sh",
    "scripts/tests/publish_public_candidate_test.sh",
}
RETIRED_STAGE_ROOTS = ("stage_01", "stage_03", "stage_04", "stage_05", "stage_06")
RETIRED_STAGING_IDENTITY = "gridl-staging"
REQUIRED_RISKS = {
    "core_search_index",
    "durability",
    "auth_tenant",
    "api_compat",
    "startup_wiring",
    "test_harness_integrity",
    "vector_isolation",
    "process_global_isolation",
    "dashboard",
    "console",
    "sdks",
    "installer",
    "migration",
    "union",
    "release",
}
JOB_RE = re.compile(r"^  ([A-Za-z0-9_-]+):\s*$", re.MULTILINE)
IGNORE_FN_RE = re.compile(
    r'#\[ignore(?:\s*=\s*"[^"]*")?\]\s*'
    r'(?:#\[[^\]]+\]\s*)*'
    r'(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+([A-Za-z0-9_]+)',
    re.MULTILINE,
)


class ContractError(AssertionError):
    """Raised when the tier manifest and executable owners diverge."""


def load_manifest(path=MANIFEST_PATH):
    with Path(path).open(encoding="utf-8") as handle:
        return json.load(handle)


def workflow_job_blocks(root=ROOT):
    blocks = {}
    for relative in WORKFLOWS:
        text = (Path(root) / relative).read_text(encoding="utf-8")
        for job_name, block in _jobs_from_workflow(text).items():
            blocks[f"{relative}#{job_name}"] = block
    return blocks


def _top_level_block(text, key):
    """Return one top-level YAML mapping without accepting same-named job content."""
    match = re.search(rf"^{re.escape(key)}:\s*$", text, re.MULTILINE)
    if match is None:
        raise ContractError(f"workflow has no top-level {key!r} mapping")
    remainder = text[match.end():]
    next_mapping = re.search(r"^[A-Za-z0-9_-]+:\s*$", remainder, re.MULTILINE)
    return remainder[: next_mapping.start() if next_mapping else len(remainder)]


def _event_block(on_block, event):
    match = re.search(rf"^  {re.escape(event)}:(?:\s*#.*)?\s*$", on_block, re.MULTILINE)
    if match is None:
        return None
    remainder = on_block[match.end():]
    next_event = re.search(r"^  [A-Za-z0-9_-]+:", remainder, re.MULTILINE)
    return remainder[: next_event.start() if next_event else len(remainder)]


def _workflow_events(text):
    on_block = _top_level_block(text, "on")
    return set(re.findall(r"^  ([A-Za-z0-9_-]+):", on_block, re.MULTILINE))


def _push_branches(text):
    push_block = _event_block(_top_level_block(text, "on"), "push")
    if push_block is None:
        return []
    inline = re.search(r"^    branches:\s*\[([^]]*)\]\s*$", push_block, re.MULTILINE)
    if inline:
        return [item.strip().strip("'\"") for item in inline.group(1).split(",")]
    branches = re.search(r"^    branches:\s*$", push_block, re.MULTILINE)
    if branches is None:
        return []
    remainder = push_block[branches.end():]
    lines = []
    for line in remainder.splitlines():
        if re.match(r"^    [A-Za-z0-9_-]+:", line):
            break
        item = re.match(r"^      -\s+(.+?)\s*$", line)
        if item:
            lines.append(item.group(1).strip("'\""))
    return lines


def _jobs_from_workflow(text):
    jobs_marker = re.search(r"^jobs:\s*$", text, re.MULTILINE)
    if jobs_marker is None:
        raise ContractError("workflow has no jobs mapping")
    jobs_text = text[jobs_marker.end():]
    # The aggregate denominator must not silently shrink when a valid YAML job key
    # uses syntax outside our deliberately small parser (for example, a quoted key).
    headers = [
        line
        for line in jobs_text.splitlines()
        if line.startswith("  ")
        and not line.startswith("   ")
        and line[2:].strip()
        and not line[2:].startswith("#")
    ]
    unsupported = [
        header
        for header in headers
        if not re.fullmatch(r"  [A-Za-z0-9_-]+:\s*", header)
    ]
    if unsupported:
        raise ContractError(f"workflow has unsupported job headers: {unsupported}")
    matches = list(JOB_RE.finditer(jobs_text))
    return {
        match.group(1): jobs_text[
            match.start(): matches[index + 1].start()
            if index + 1 < len(matches)
            else len(jobs_text)
        ]
        for index, match in enumerate(matches)
    }


def _job_needs(job):
    inline = re.search(r"^    needs:\s*\[([^]]*)\]\s*$", job, re.MULTILINE)
    if inline:
        return {item.strip() for item in inline.group(1).split(",") if item.strip()}
    single = re.search(r"^    needs:\s*([A-Za-z0-9_-]+)\s*$", job, re.MULTILINE)
    if single:
        return {single.group(1)}
    needs = re.search(r"^    needs:\s*$", job, re.MULTILINE)
    if needs is None:
        return set()
    dependencies = set()
    for line in job[needs.end():].splitlines():
        if re.match(r"^    [A-Za-z0-9_-]+:", line):
            break
        item = re.match(r"^      -\s+([A-Za-z0-9_-]+)\s*$", line)
        if item:
            dependencies.add(item.group(1))
    return dependencies


def topology_texts(root=ROOT):
    return {
        relative: (Path(root) / relative).read_text(encoding="utf-8")
        for relative in TOPOLOGY_AUTHORITIES
    }


def verify_retired_staging_absence(root=ROOT, identity_paths=None):
    """Reject live staging artifacts without rewriting immutable history or test oracles."""
    root = Path(root)
    stale_roots = [name for name in RETIRED_STAGE_ROOTS if (root / name).exists()]

    if identity_paths is None:
        # Git grep reads only tracked files, avoiding operator-local secrets and build output.
        excluded_pathspecs = [
            f":(exclude){prefix}**" for prefix in RETIRED_TOPOLOGY_HISTORY_PREFIXES
        ]
        excluded_pathspecs.extend(
            f":(exclude){relative}"
            for relative in sorted(RETIRED_TOPOLOGY_NEGATIVE_CONTROLS)
        )
        result = subprocess.run(
            [
                "git",
                "-C",
                str(root),
                "grep",
                "-Ilz",
                "-F",
                RETIRED_STAGING_IDENTITY,
                "--",
                ".",
                *excluded_pathspecs,
            ],
            capture_output=True,
        )
        if result.returncode not in {0, 1}:
            raise ContractError("cannot inspect tracked files for retired staging identity")
        identity_paths = [
            value.decode("utf-8")
            for value in result.stdout.split(b"\0")
            if value
        ]

    stale_identity_paths = [
        relative
        for relative in identity_paths
        if relative not in RETIRED_TOPOLOGY_NEGATIVE_CONTROLS
        and not any(
            relative.startswith(prefix) for prefix in RETIRED_TOPOLOGY_HISTORY_PREFIXES
        )
    ]

    if stale_roots or stale_identity_paths:
        raise ContractError(
            "retired staging topology remains active: "
            f"roots={stale_roots} identity_paths={stale_identity_paths}"
        )


def verify_public_candidate_topology(root=ROOT, texts=None):
    """Keep candidate validation complete without broadening release/recurring triggers."""
    texts = topology_texts(root) if texts is None else texts
    ci = texts[".github/workflows/ci.yml"]
    ci_events = _workflow_events(ci)
    if ci_events != {"push", "workflow_dispatch", "workflow_call"}:
        raise ContractError(f"public CI events must remain push-only plus private validation dispatch/reuse, found {sorted(ci_events)}")
    branches = _push_branches(ci)
    if branches != ["main", "public-candidate/**"]:
        raise ContractError(
            "public CI push branches must be exactly main and public-candidate/**, "
            f"found {branches}"
        )
    if not re.search(r"^permissions:\s*\n  contents:\s*read\s*$", ci, re.MULTILINE):
        raise ContractError("public CI must default to contents: read")

    concurrency = _top_level_block(ci, "concurrency")
    candidate_push = "github.event_name == 'push' && startsWith(github.ref, 'refs/heads/public-candidate/')"
    if ("group: ci-${{ " + candidate_push + " && github.ref || github.run_id }}" not in concurrency
            or "cancel-in-progress: ${{ " + candidate_push + " }}" not in concurrency):
        raise ContractError("only superseded candidate pushes may cancel another CI run")
    lifecycle = texts[".github/workflows/candidate-lifecycle.yml"]
    if _workflow_events(lifecycle) != {"pull_request_target"}:
        raise ContractError("candidate cancellation must use trusted base-branch lifecycle events")
    for fragment in (
        "types: [opened, ready_for_review, closed]",
        "ref: ${{ github.event.repository.default_branch }}",
        "persist-credentials: false",
        "github.event.pull_request.head.repo.full_name == github.repository",
        "actions: write",
        "pull-requests: read",
        "PR_ACTION: ${{ github.event.action }}",
    ):
        if fragment not in lifecycle:
            raise ContractError(f"trusted candidate cancellation is missing: {fragment}")
    jobs = _jobs_from_workflow(ci)
    ci_check = jobs.get("check-repo", "")
    public_if = re.search(r"^          if (.+)$", ci_check, re.MULTILINE)
    public_check = public_if[0] if public_if else ""
    if (
        "ACTUAL_REPOSITORY: ${{ github.repository }}" not in ci_check
        or "ACTUAL_EVENT: ${{ github.event_name }}" not in ci_check
        or '[ "$ACTUAL_EVENT" = "push" ]' not in public_check
        or '[ "$ACTUAL_REPOSITORY" = "flapjackhq/flapjack" ]' not in public_check
    ):
        raise ContractError("public CI repository identity must be env-bound before shell use")
    gate = jobs.get("public-candidate-gate")
    if gate is None:
        raise ContractError("public CI is missing the public-candidate-gate job")
    measurement_workflow = texts[".github/workflows/release-build-validation.yml"]
    if _workflow_events(measurement_workflow) != {"workflow_dispatch"}:
        raise ContractError("release build measurement must remain manual validation only")
    measurement_jobs = _jobs_from_workflow(measurement_workflow)
    measurement = measurement_jobs.get("build", "")
    allowed_measurement_if = (
        "    if: github.event_name == 'workflow_dispatch' && "
        "((github.repository == 'flapjackhq/flapjack' && !contains(inputs.release-target, '-linux-musl')) "
        "|| (github.repository == 'gridl-dev/flapjack_dev' && contains(inputs.release-target, '-linux-musl')))"
    )
    if set(measurement_jobs) != {"build"} or allowed_measurement_if not in measurement.splitlines():
        raise ContractError("release build measurement must remain manual public-desktop/private-Linux validation only")
    for required in (
        "          ref: ${{ inputs.source-ref }}",
        '          test "$(git rev-parse HEAD)" = "$SOURCE_SHA"',
        "          save-if: ${{ github.repository == 'flapjackhq/flapjack' && github.ref == 'refs/heads/main' }}",
    ):
        if required not in measurement:
            raise ContractError("release build measurement must bind exact source and forbid private cache publication")
    if (not re.search(r"^permissions:\s*\n  contents:\s*read\s*$", measurement_workflow, re.MULTILINE)
            or "      contents: read" not in measurement
            or re.search(r"\bwrite\b|secrets\.|action-gh-release|docker/|gh release create|name: (?:Public|Private) candidate gate", measurement_workflow)):
        raise ContractError("release build measurement must have no publishing authority or protected check")
    expected_dependencies = set(jobs) - {
        "public-candidate-gate", "rust-validation", "validation-status",
    }
    actual_dependencies = _job_needs(gate)
    if actual_dependencies != expected_dependencies:
        raise ContractError(
            "Public candidate gate dependencies drift: "
            f"missing={sorted(expected_dependencies - actual_dependencies)} "
            f"unexpected={sorted(actual_dependencies - expected_dependencies)}"
        )
    if "if: always() && ((github.repository == 'flapjackhq/flapjack' && github.event_name == 'push') || (github.repository == 'gridl-dev/flapjack_dev' && github.event_name == 'push' && github.ref == 'refs/heads/main' && inputs.private-main))" not in gate:
        raise ContractError("Public candidate gate must have a job-level if: always()")
    required_gate_fragments = (
        "name: Public candidate gate",
        "NEEDS_JSON: ${{ toJSON(needs) }}",
        'result.get("result") != "success"',
        "flapjackhq/flapjack",
        "refs/heads/public-candidate/",
    )
    for fragment in required_gate_fragments:
        if fragment not in gate:
            raise ContractError(f"Public candidate gate is missing fail-closed fragment: {fragment}")
    for relative in (".github/workflows/nightly.yml", ".github/workflows/union.yml"):
        events = _workflow_events(texts[relative])
        if events != {"schedule", "workflow_dispatch"}:
            raise ContractError(
                f"{relative} must remain scheduled/manual public-main validation, found {sorted(events)}"
            )
        recurring_check = _jobs_from_workflow(texts[relative]).get("check-repo", "")
        safe_fragments = (
            "ACTUAL_REPOSITORY: ${{ github.repository }}",
            "ACTUAL_REF: ${{ github.ref }}",
            '[ "$ACTUAL_REPOSITORY" = "flapjackhq/flapjack" ]',
            '[ "$ACTUAL_REF" = "refs/heads/main" ]',
        )
        if any(fragment not in recurring_check for fragment in safe_fragments):
            raise ContractError(f"{relative} must refuse non-main manual dispatches")

    release = texts[".github/workflows/release.yml"]
    if _workflow_events(release) != {"workflow_dispatch"}:
        raise ContractError("release.yml must remain workflow_dispatch-only")
    release_validation = _jobs_from_workflow(release).get("validate_release_version", "")
    ref_binding = "ACTUAL_REF: ${{ github.ref }}"
    main_ref_guard = 'if [[ "$ACTUAL_REF" != "refs/heads/main" ]]; then'
    if ref_binding not in release_validation or main_ref_guard not in release_validation:
        raise ContractError("release validation must refuse dispatch from a non-main ref")

    active_paths = (
        ".github/workflows/ci.yml",
        ".github/workflows/nightly.yml",
        ".github/workflows/union.yml",
        ".github/workflows/README.md",
        "engine/docs2/3_IMPLEMENTATION/DEPLOYMENT.md",
    )
    stale = [path for path in active_paths if "gridl-staging/flapjack" in texts[path]]
    if stale:
        raise ContractError(f"active workflow/topology authorities still name staging: {stale}")

    workflow_readme = texts[".github/workflows/README.md"]
    for fragment in ("public-candidate/**", "Public candidate gate", "publish_public_candidate.sh"):
        if fragment not in workflow_readme:
            raise ContractError(f"workflow README is missing candidate publication guidance: {fragment}")
    deployment = texts["engine/docs2/3_IMPLEMENTATION/DEPLOYMENT.md"]
    for fragment in ("gridl-dev/flapjack_dev", "flapjackhq/flapjack", "public-candidate/"):
        if fragment not in deployment:
            raise ContractError(f"deployment topology is missing: {fragment}")


def ignored_tests(root=ROOT):
    discovered = set()
    engine_root = Path(root) / "engine"
    for directory, child_dirs, filenames in os.walk(engine_root):
        # Build output can contain copied source and is neither a test owner nor
        # stable input. Pruning here keeps the contract fast on warm worktrees.
        child_dirs[:] = [
            name for name in child_dirs if name not in {".git", "node_modules", "target"}
        ]
        # Pinned dependency crates are excluded from the engine workspace;
        # their upstream ignored tests are not owned by our execution tiers.
        if Path(directory) == engine_root:
            child_dirs[:] = [name for name in child_dirs if name != "vendor"]
        for filename in filenames:
            if not filename.endswith(".rs"):
                continue
            path = Path(directory) / filename
            text = path.read_text(encoding="utf-8")
            relative = path.relative_to(root).as_posix()
            for name in IGNORE_FN_RE.findall(text):
                discovered.add((relative, name))
    return discovered


def local_runner_path(root=ROOT):
    """Resolve the owned source runner or Debbie's public remap."""
    root = Path(root)
    source_runner = root / "engine/_dev/s/test"
    public_runner = root / "engine/s/test"
    if source_runner.exists():
        if not source_runner.is_file():
            raise ContractError(
                "local runner layout is unsupported: engine/_dev/s/test is not a file"
            )
        return source_runner
    if public_runner.exists():
        if not public_runner.is_file():
            raise ContractError(
                "local runner layout is unsupported: engine/s/test is not a file"
            )
        return public_runner
    raise ContractError(
        "local runner is missing from both engine/_dev/s/test and engine/s/test"
    )


def verify_local_runner(root=ROOT, runner_text=None, named_source_text=None):
    """Keep the documented default gate out of unsafe in-process HTTP unions."""
    runner_path = local_runner_path(root)
    runner_text = (
        runner_path.read_text(encoding="utf-8")
        if runner_text is None
        else runner_text
    )
    unsafe_http_lines = [
        line.strip()
        for line in runner_text.splitlines()
        if "cargo test" in line and "--lib" in line and "-p flapjack-http" in line
    ]
    if unsafe_http_lines:
        raise ContractError(
            "local runner contains unsafe in-process flapjack-http lib ownership: "
            f"{unsafe_http_lines}"
        )

    core_owner = "cargo test --lib -p flapjack -p flapjack-replication"
    if runner_text.count(core_owner) != 1:
        raise ContractError(
            "local runner must own the flapjack core and replication libs exactly once"
        )
    http_owner = "cargo nextest run -P ci -p flapjack-http --lib"
    if runner_text.count(http_owner) != 1:
        raise ContractError(
            "local runner must own the complete process-isolated flapjack-http lib surface "
            "exactly once"
        )
    integration_owner = "cargo nextest run --no-fail-fast"
    runner_commands = [line.strip() for line in runner_text.splitlines()]
    if runner_commands.count(integration_owner) != 1:
        raise ContractError(
            "local runner must run its integration surface exactly once without fail-fast"
        )

    console_commands = (
        'npm --prefix "$ENGINE_DIR/console" run test:unit:run',
        'npm --prefix "$ENGINE_DIR/console" run check',
        'npm --prefix "$ENGINE_DIR/console" run build',
        'npm --prefix "$ENGINE_DIR/console" run lint:browser-tests:unmocked',
        'npm --prefix "$ENGINE_DIR/console" run test:browser:unmocked',
    )
    console_start = "# -- Console checks --"
    console_end = "# -- End console checks --"
    if runner_text.count(console_start) != 1 or runner_text.count(console_end) != 1:
        raise ContractError("local runner must contain one bounded Console checks section")
    console_text = runner_text.split(console_start, 1)[1].split(console_end, 1)[0]
    runner_lines = [line.strip() for line in runner_text.splitlines()]
    for command in console_commands:
        count = runner_lines.count(command)
        if count != 1:
            raise ContractError(
                f"local runner Console checks must execute {command!r} exactly once "
                f"(found {count})"
            )

    named_source_path = (
        Path(root)
        / "engine/flapjack-http/src/handlers/migration/async_status_tests.rs"
    )
    named_source_text = (
        named_source_path.read_text(encoding="utf-8")
        if named_source_text is None
        else named_source_text
    )
    specimen = "stale_generation_cannot_mutate_terminal_or_ack_state_for_any_provider"
    if named_source_text.count(f"fn {specimen}") != 1:
        raise ContractError(
            "named interference specimen is missing or ambiguous; reconcile its "
            "process-isolated flapjack-http owner"
        )


def verify_rust_shard_routing(jobs, workflow):
    if "      run-tests:\n        type: boolean\n        default: true\n" not in workflow:
        raise ContractError("Rust shard execution must default to enabled")
    private = jobs[".github/workflows/private-ci.yml#rust-all"]
    if "run-tests: ${{ github.event_name != 'push' || github.ref != 'refs/heads/main' }}" not in private:
        raise ContractError("only private main pushes may skip Rust shards")
    for owner in (".github/workflows/ci.yml#rust-tests-all", ".github/workflows/ci.yml#rust-validation", ".github/workflows/nightly.yml#rust-all-tests"):
        if "run-tests:" in jobs[owner]:
            raise ContractError(f"{owner} must always execute the complete shards")


def verify(root=ROOT, manifest_path=MANIFEST_PATH, jobs=None, actual_ignored=None):
    scan_live_tree = jobs is None and actual_ignored is None
    verify_local_runner(root)
    verify_public_candidate_topology(root)
    if scan_live_tree:
        verify_retired_staging_absence(root)
    manifest = load_manifest(manifest_path)
    if manifest.get("schema_version") != 1:
        raise ContractError("test-tier manifest schema_version must be 1")

    tiers = manifest.get("tier_order", [])
    if len(tiers) != len(set(tiers)) or not tiers:
        raise ContractError("tier_order must be a non-empty unique closed set")

    classes = manifest.get("classes", [])
    class_ids = [entry.get("id") for entry in classes]
    if len(class_ids) != len(set(class_ids)) or None in class_ids:
        raise ContractError("every test class must have one unique id")

    jobs = workflow_job_blocks(root) if jobs is None else jobs
    verify_rust_shard_routing(jobs, (Path(root) / ".github/workflows/rust-tests.yml").read_text())
    owned_jobs = set()
    risks = set()
    for entry in classes:
        tier = entry.get("minimum_tier")
        if tier not in tiers:
            raise ContractError(f"{entry['id']} has unknown minimum tier {tier!r}")
        owner_jobs = entry.get("owner_jobs", [])
        if not owner_jobs:
            raise ContractError(f"{entry['id']} has no executable owner job")
        for owner in owner_jobs:
            if owner in owned_jobs:
                raise ContractError(f"workflow job has more than one class owner: {owner}")
            if owner not in jobs:
                raise ContractError(f"manifest owner job does not exist: {owner}")
            owned_jobs.add(owner)
        combined_owner_text = "\n".join(jobs[owner] for owner in owner_jobs)
        for fragment in entry.get("required_fragments", []):
            if fragment not in combined_owner_text:
                raise ContractError(
                    f"{entry['id']} owner jobs are missing required fragment: {fragment}"
                )
        owner_lines = [line.strip() for line in combined_owner_text.splitlines()]
        for command in entry.get("required_exact_commands", []):
            count = owner_lines.count(command)
            if count != 1:
                raise ContractError(
                    f"{entry['id']} owner must execute {command!r} exactly once "
                    f"(found {count})"
                )
        for source_contract in entry.get("source_contracts", []):
            source_path = Path(root) / source_contract["path"]
            if not source_path.is_file():
                raise ContractError(
                    f"{entry['id']} source contract does not exist: "
                    f"{source_contract['path']}"
                )
            source_text = source_path.read_text(encoding="utf-8")
            for fragment in source_contract.get("required_fragments", []):
                if fragment not in source_text:
                    raise ContractError(
                        f"{entry['id']} source contract is missing required fragment: "
                        f"{fragment}"
                    )
        risks.update(entry.get("risks", []))

    infrastructure = set(manifest.get("infrastructure_jobs", []))
    overlap = owned_jobs & infrastructure
    if overlap:
        raise ContractError(f"jobs cannot be both test owners and infrastructure: {sorted(overlap)}")
    unclassified = set(jobs) - owned_jobs - infrastructure
    stale = (owned_jobs | infrastructure) - set(jobs)
    if unclassified or stale:
        raise ContractError(
            f"workflow job classification drift: unclassified={sorted(unclassified)} stale={sorted(stale)}"
        )

    missing_risks = REQUIRED_RISKS - risks
    if missing_risks:
        raise ContractError(f"required candidate/complete risks are unowned: {sorted(missing_risks)}")

    ignored_entries = manifest.get("ignored_tests", [])
    ignored_ids = [(entry["source"], entry["name"]) for entry in ignored_entries]
    if len(ignored_ids) != len(set(ignored_ids)):
        raise ContractError("ignored-test ownership entries must be unique")
    for entry in ignored_entries:
        if entry.get("minimum_tier") not in tiers:
            raise ContractError(
                f"ignored test {entry['name']} has unknown minimum tier "
                f"{entry.get('minimum_tier')!r}"
            )
    expected_ignored = set(ignored_ids)
    actual_ignored = ignored_tests(root) if actual_ignored is None else actual_ignored
    if actual_ignored != expected_ignored:
        raise ContractError(
            "ignored-test ownership drift: "
            f"unclassified={sorted(actual_ignored - expected_ignored)} "
            f"stale={sorted(expected_ignored - actual_ignored)}"
        )

    archive = jobs[".github/workflows/rust-tests.yml#build"]
    shards = jobs[".github/workflows/rust-tests.yml#test"]
    for owner in (".github/workflows/ci.yml#rust-tests-all", ".github/workflows/nightly.yml#rust-all-tests", ".github/workflows/private-ci.yml#rust-all"):
        if "uses: ./.github/workflows/rust-tests.yml" not in jobs[owner]:
            raise ContractError(f"{owner} must use the shared complete Rust test owner")
    for fragment in (
        "cargo nextest archive --config-file \"$RUNNER_TEMP/nextest.toml\" --locked -p flapjack -p flapjack-http --features vector-search -P ci",
        "cargo nextest archive --config-file \"$RUNNER_TEMP/nextest.toml\" --locked -p flapjack-server -p flapjack-ssl -p flapjack-replication -P ci",
        "cargo nextest archive --config-file \"$RUNNER_TEMP/nextest.toml\" --locked --workspace -P ci",
    ):
        if fragment not in archive:
            raise ContractError(f"Rust archive coverage is missing required fragment: {fragment}")
    for owner in (".github/workflows/ci.yml#rust-tests-all", ".github/workflows/ci.yml#rust-validation", ".github/workflows/private-ci.yml#rust-all"):
        for fragment in ("fail-fast: false", "lane: [vector, remaining]", "lane: ${{ matrix.lane }}"):
            if fragment not in jobs[owner]:
                raise ContractError(f"{owner} must preserve independent complete feature lanes: {fragment}")
    if _job_needs(shards) != {"build"} or "        lane:" in archive or "        lane:" in shards:
        raise ContractError("each lane's shards must depend only on its own archive")
    clippy_commands = lambda block: [" ".join(run.split()) for run in re.findall(
        r"^        run: >\n((?:          .*\n)+)", block, re.MULTILINE
    ) if "cargo clippy" in run]
    public_clippy = clippy_commands(jobs[".github/workflows/ci.yml#clippy"])
    if len(public_clippy) != 2 or clippy_commands(jobs[".github/workflows/private-ci.yml#clippy"]) != public_clippy:
        raise ContractError("private Clippy must match both public commands and all flags")
    private_gate = jobs[".github/workflows/private-ci.yml#check"]
    if (_job_needs(private_gate) != {"paths", "candidate", "core", "clippy", "ha-build", "ha", "rust-all"}
            or "name: Private candidate gate" not in private_gate
            or "if: always()" not in private_gate
            or "python3 .github/scripts/private_gate.py" not in private_gate):
        raise ContractError("the protected private gate must require routing, candidate build, both core shards, Clippy, shared HA build, HA shards, broad Rust tests")
    for fragment in ("id: partitions", "python3 .github/scripts/rust_partitions.py", "RUST_TEST_PARTITIONS: ${{ inputs.partitions }}", "partitions: ${{ steps.partitions.outputs.partitions }}", "partition-count: ${{ steps.partitions.outputs.count }}"):
        if fragment not in archive:
            raise ContractError(f"Rust partition plan is not validated and bound: {fragment}")
    for fragment in ("--no-fail-fast", '--partition "hash:${SHARD}/${SHARD_COUNT}"', "shard: ${{ fromJSON(needs.build.outputs.partitions) }}", "SHARD_COUNT: ${{ needs.build.outputs.partition-count }}", "--workspace-remap", "--extract-to", "fail-fast: false"):
        if fragment not in shards:
            raise ContractError(f"Rust shard coverage is missing required fragment: {fragment}")
    verify_grouped_archives(jobs)


def verify_grouped_archives(jobs):
    archive = jobs[".github/workflows/rust-tests.yml#build"]
    shards = jobs[".github/workflows/rust-tests.yml#test"]
    private = jobs[".github/workflows/private-ci.yml#rust-all"]
    for owner, fragments in (
        (private, ("group-binaries: true",)),
        (archive, ('python3 "$RUNNER_TEMP/group_test_archives.py" build',
                   "groups: ${{ steps.archive.outputs.groups }}", "id: archive")),
        (shards, ("include: ${{ fromJSON(needs.build.outputs.groups || '[]') }}",
                  'python3 "$RUNNER_TEMP/group_test_archives.py" run group-plan.json "$SHARD"',
                  'python3 "$RUNNER_TEMP/group_test_archives.py" capacity group-plan.json "$SHARD"',
                  "if: inputs.group-binaries", "if: ${{ !inputs.group-binaries }}")),
    ):
        for fragment in fragments:
            if fragment not in owner:
                raise ContractError(f"Grouped archive coverage is missing required binding: {fragment}")
    # Every bounded physical slot has a separate artifact. Consumers must not
    # download one aggregate artifact containing all the executable groups.
    for slot in range(9):
        if (f"name: rust-tests-${{{{ inputs.lane }}}}-{slot}" not in archive
                or f"engine/archive-{slot}.tar.zst" not in archive):
            raise ContractError("Grouped archive coverage omits a physical upload slot")
    if "format('rust-tests-{0}-{1}', inputs.lane, matrix.slot)" not in shards:
        raise ContractError("Grouped archive coverage must download only its selected slot")


class TestTierContract(unittest.TestCase):
    def test_grouped_shards_cannot_bypass_inventory_verification(self):
        jobs = workflow_job_blocks()
        owner = ".github/workflows/rust-tests.yml#test"
        jobs[owner] = jobs[owner].replace('group_test_archives.py" run', 'group_test_archives.py" unchecked')
        with self.assertRaisesRegex(ContractError, "Grouped archive coverage"):
            verify_grouped_archives(jobs)

    def test_rust_shards_cannot_use_a_fixed_denominator_for_a_dynamic_plan(self):
        jobs = workflow_job_blocks()
        owner = ".github/workflows/rust-tests.yml#test"
        jobs[owner] = jobs[owner].replace('hash:${SHARD}/${SHARD_COUNT}', 'hash:${SHARD}/4')
        with self.assertRaisesRegex(ContractError, "Rust shard coverage"):
            verify(jobs=jobs)

    def test_rust_shards_cannot_skip_partition_plan_validation(self):
        jobs = workflow_job_blocks()
        owner = ".github/workflows/rust-tests.yml#build"
        jobs[owner] = jobs[owner].replace('python3 .github/scripts/rust_partitions.py', 'true')
        with self.assertRaisesRegex(ContractError, "Rust partition plan"):
            verify(jobs=jobs)

    def test_nightly_search_cannot_drop_its_shrinking_known_red_verdict(self):
        jobs = workflow_job_blocks()
        key = ".github/workflows/large-ha-nightly.yml#search"
        original = jobs[key]
        jobs[key] = jobs[key].replace("--known-red engine/tests/nightly_known_red.json", "", 1)
        self.assertNotEqual(jobs[key], original)
        with self.assertRaises(ContractError):
            verify(jobs=jobs)

    def test_private_gate_cannot_drop_clippy(self):
        jobs = workflow_job_blocks()
        owner = ".github/workflows/private-ci.yml#check"
        original = jobs[owner]
        jobs[owner] = jobs[owner].replace(", clippy", "", 1)
        self.assertNotEqual(jobs[owner], original)
        with self.assertRaisesRegex(ContractError, "protected private gate"):
            verify(jobs=jobs)

    def test_private_clippy_cannot_omit_a_public_flag(self):
        jobs = workflow_job_blocks()
        owner = ".github/workflows/private-ci.yml#clippy"
        jobs[owner] = jobs[owner].replace("--all-targets", "", 1)
        with self.assertRaisesRegex(ContractError, "private Clippy must match"):
            verify(jobs=jobs)

    def test_shards_cannot_wait_for_another_lanes_archive(self):
        jobs = workflow_job_blocks()
        owner = ".github/workflows/rust-tests.yml#test"
        jobs[owner] = jobs[owner].replace("needs: build", "needs: [build, another-lane]")
        with self.assertRaisesRegex(ContractError, "only on its own archive"):
            verify(jobs=jobs)

    def test_shard_execution_cannot_default_to_disabled(self):
        jobs = workflow_job_blocks()
        workflow = (ROOT / ".github/workflows/rust-tests.yml").read_text()
        workflow = workflow.replace("run-tests:\n        type: boolean\n        default: true", "run-tests:\n        type: boolean\n        default: false")
        with self.assertRaisesRegex(ContractError, "default to enabled"):
            verify_rust_shard_routing(jobs, workflow)

    def test_only_private_main_pushes_can_disable_shards(self):
        for owner in (".github/workflows/private-ci.yml#rust-all", ".github/workflows/ci.yml#rust-tests-all", ".github/workflows/ci.yml#rust-validation", ".github/workflows/nightly.yml#rust-all-tests"):
            jobs = workflow_job_blocks()
            if owner.startswith(".github/workflows/private-ci"):
                jobs[owner] = jobs[owner].replace("github.event_name != 'push' || github.ref != 'refs/heads/main'", "false")
            else:
                jobs[owner] += "      run-tests: false\n"
            with self.subTest(owner=owner), self.assertRaises(ContractError):
                verify_rust_shard_routing(jobs, (ROOT / ".github/workflows/rust-tests.yml").read_text())

    def test_backend_environment_contract_runs_in_both_runner_layouts(self):
        spec = importlib.util.spec_from_file_location(
            "backend_contract", ROOT / "engine/tests/test_dashboard_e2e_backend_contract.py"
        )
        backend = importlib.util.module_from_spec(spec)
        self.addCleanup(sys.modules.pop, spec.name, None)
        sys.modules[spec.name] = backend
        spec.loader.exec_module(backend)
        contract = json.loads(backend.CONTRACT_PATH.read_text())
        source = local_runner_path().read_text()
        for layout in ("engine/_dev/s/test", "engine/s/test"):
            with self.subTest(layout=layout), tempfile.TemporaryDirectory() as directory:
                runner = Path(directory) / layout
                runner.parent.mkdir(parents=True)
                runner.write_text(source)
                with mock.patch.object(backend, "REPO_ROOT", Path(directory)):
                    self.assertEqual(backend.check_unified_runner_backend(contract), [])
                    runner.write_text(source.replace(
                        "FLAPJACK_NODE_ID=", "FJ_BROKEN_NODE_ID=",
                    ))
                    self.assertTrue(backend.check_unified_runner_backend(contract))

    def topology_mutation(self, relative, old, new):
        texts = topology_texts()
        mutated = texts[relative].replace(old, new, 1)
        self.assertNotEqual(texts[relative], mutated, f"mutation must change {relative}")
        texts[relative] = mutated
        return texts

    def test_live_manifest_and_workflows_converge(self):
        verify()

    def test_retired_staging_identity_in_active_path_fails(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            active = root / ".debbie/post-sync.sh"
            active.parent.mkdir(parents=True)
            active.write_text(RETIRED_STAGING_IDENTITY, encoding="utf-8")
            with self.assertRaisesRegex(ContractError, "identity_paths"):
                verify_retired_staging_absence(root, identity_paths=[".debbie/post-sync.sh"])

    def test_retired_stage_root_fixture_fails(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "stage_03").mkdir()
            with self.assertRaisesRegex(ContractError, "stage_03"):
                verify_retired_staging_absence(root, identity_paths=[])

    def test_retired_identity_scan_prunes_exclusions_before_git_reads(self):
        with tempfile.TemporaryDirectory() as directory:
            result = subprocess.CompletedProcess(
                args=[],
                returncode=0,
                stdout=b"chats/incident.md\0scripts/tests/publish_guard_test.sh\0",
            )
            with mock.patch.object(subprocess, "run", return_value=result) as git_grep:
                verify_retired_staging_absence(directory)

            command = git_grep.call_args.args[0]
            separator = command.index("--")
            pathspecs = command[separator + 1:]
            self.assertEqual(pathspecs[0], ".")
            self.assertIn(":(exclude)chats/**", pathspecs)
            self.assertIn(
                ":(exclude)scripts/tests/publish_guard_test.sh",
                pathspecs,
            )

    def test_retired_staging_history_and_negative_controls_are_preserved(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            preserved = (
                "chats/incident.md",
                "engine/docs2/4_EVIDENCE/receipt.md",
                "scripts/tests/publish_guard_test.sh",
            )
            for relative in preserved:
                candidate = root / relative
                candidate.parent.mkdir(parents=True, exist_ok=True)
                candidate.write_text(RETIRED_STAGING_IDENTITY, encoding="utf-8")
            verify_retired_staging_absence(root, identity_paths=preserved)

    def test_candidate_branch_trigger_cannot_be_removed(self):
        texts = self.topology_mutation(
            ".github/workflows/ci.yml", "      - public-candidate/**\n", ""
        )
        with self.assertRaisesRegex(ContractError, "push branches must be exactly"):
            verify_public_candidate_topology(texts=texts)

    def test_untrusted_pull_request_trigger_is_rejected(self):
        texts = self.topology_mutation(
            ".github/workflows/ci.yml", "on:\n", "on:\n  pull_request:\n",
        )
        with self.assertRaisesRegex(ContractError, "push-only"):
            verify_public_candidate_topology(texts=texts)

    def test_private_dispatch_cannot_enable_public_secret_jobs(self):
        texts = self.topology_mutation(
            ".github/workflows/ci.yml", ' && [ "$ACTUAL_EVENT" = "push" ]', ""
        )
        with self.assertRaisesRegex(ContractError, "repository identity"):
            verify_public_candidate_topology(texts=texts)

    def test_release_measurement_accepts_only_the_ruled_private_linux_scope(self):
        verify_public_candidate_topology()
        relative = ".github/workflows/release-build-validation.yml"
        mutations = (
            ("&& contains(inputs.release-target, '-linux-musl')", ""),
            ("ref: ${{ inputs.source-ref }}", "ref: main"),
            ("github.repository == 'flapjackhq/flapjack' && github.ref == 'refs/heads/main'", "github.ref == 'refs/heads/main'"),
        )
        for before, after in mutations:
            with self.subTest(mutation=before):
                texts = self.topology_mutation(relative, before, after)
                with self.assertRaises(ContractError):
                    verify_public_candidate_topology(texts=texts)

    def test_release_measurement_cannot_gain_an_automatic_trigger(self):
        texts = self.topology_mutation(
            ".github/workflows/release-build-validation.yml", "on:\n", "on:\n  push:\n",
        )
        with self.assertRaisesRegex(ContractError, "manual validation only"):
            verify_public_candidate_topology(texts=texts)

    def test_release_measurement_cannot_gain_publishing_authority(self):
        for mutation in ("      contents: write", "      packages: write", "      credential: ${{ secrets.GHCR_TOKEN }}", "    name: Public candidate gate"):
            with self.subTest(mutation=mutation):
                texts = self.topology_mutation(
                    ".github/workflows/release-build-validation.yml", "      contents: read", mutation,
                )
                with self.assertRaisesRegex(ContractError, "no publishing authority or protected check"):
                    verify_public_candidate_topology(texts=texts)

    def test_manual_validation_cannot_supersede_candidate_push_ci(self):
        texts = self.topology_mutation(
            ".github/workflows/ci.yml",
            "github.event_name == 'push' && startsWith(github.ref, 'refs/heads/public-candidate/')",
            "startsWith(github.ref, 'refs/heads/public-candidate/')",
        )
        with self.assertRaisesRegex(ContractError, "only superseded candidate pushes"):
            verify_public_candidate_topology(texts=texts)

    def test_main_ci_runs_cannot_cancel_each_other(self):
        texts = self.topology_mutation(
            ".github/workflows/ci.yml", "&& github.ref || github.run_id", "&& github.ref || github.ref",
        )
        with self.assertRaisesRegex(ContractError, "only superseded candidate pushes"):
            verify_public_candidate_topology(texts=texts)

    def test_cancellation_cannot_execute_candidate_branch_code(self):
        texts = self.topology_mutation(
            ".github/workflows/candidate-lifecycle.yml",
            "ref: ${{ github.event.repository.default_branch }}",
            "ref: ${{ github.event.pull_request.head.sha }}",
        )
        with self.assertRaisesRegex(ContractError, "trusted candidate cancellation"):
            verify_public_candidate_topology(texts=texts)

    def test_cancellation_cannot_lose_supersession_or_closed_events(self):
        for events in ("[opened, ready_for_review]", "[closed]"):
            texts = self.topology_mutation(
                ".github/workflows/candidate-lifecycle.yml",
                "types: [opened, ready_for_review, closed]", f"types: {events}",
            )
            with self.assertRaisesRegex(ContractError, "trusted candidate cancellation"):
                verify_public_candidate_topology(texts=texts)

    def test_aggregate_gate_cannot_drop_a_required_job(self):
        texts = self.topology_mutation(
            ".github/workflows/ci.yml", "      - rust-tests-all\n", ""
        )
        with self.assertRaisesRegex(ContractError, "gate dependencies drift"):
            verify_public_candidate_topology(texts=texts)

    def test_aggregate_denominator_rejects_unsupported_job_header(self):
        texts = self.topology_mutation(
            ".github/workflows/ci.yml",
            "jobs:\n",
            "jobs:\n  hidden-job: # valid YAML, unsupported parser shape\n"
            "    runs-on: ubuntu-latest\n",
        )
        with self.assertRaisesRegex(ContractError, "unsupported job headers"):
            verify_public_candidate_topology(texts=texts)

    def test_aggregate_gate_always_condition_must_remain_job_level(self):
        texts = self.topology_mutation(
            ".github/workflows/ci.yml",
            "    name: Public candidate gate\n    if: always() && ((github.repository == 'flapjackhq/flapjack' && github.event_name == 'push') || (github.repository == 'gridl-dev/flapjack_dev' && github.event_name == 'push' && github.ref == 'refs/heads/main' && inputs.private-main))\n",
            "    name: Public candidate gate\n",
        )
        with self.assertRaisesRegex(ContractError, "job-level if: always"):
            verify_public_candidate_topology(texts=texts)

    def test_staging_identity_cannot_return_to_active_topology(self):
        texts = self.topology_mutation(
            "engine/docs2/3_IMPLEMENTATION/DEPLOYMENT.md",
            "flapjackhq/flapjack",
            "gridl-staging/flapjack",
        )
        with self.assertRaisesRegex(ContractError, "still name staging"):
            verify_public_candidate_topology(texts=texts)

    def test_recurring_workflow_rejects_any_extra_automatic_trigger(self):
        texts = self.topology_mutation(
            ".github/workflows/nightly.yml", "on:\n", "on:\n  pull_request:\n"
        )
        with self.assertRaisesRegex(ContractError, "scheduled/manual public-main"):
            verify_public_candidate_topology(texts=texts)

    def test_recurring_workflow_cannot_accept_non_main_dispatch(self):
        texts = self.topology_mutation(
            ".github/workflows/union.yml",
            ' && [ "$ACTUAL_REF" = "refs/heads/main" ]',
            "",
        )
        with self.assertRaisesRegex(ContractError, "refuse non-main manual dispatches"):
            verify_public_candidate_topology(texts=texts)

    def test_recurring_ref_expression_must_be_env_bound(self):
        texts = self.topology_mutation(
            ".github/workflows/nightly.yml",
            "          ACTUAL_REF: ${{ github.ref }}\n",
            "",
        )
        with self.assertRaisesRegex(ContractError, "refuse non-main manual dispatches"):
            verify_public_candidate_topology(texts=texts)

    def test_release_cannot_gain_an_automatic_trigger(self):
        texts = self.topology_mutation(
            ".github/workflows/release.yml", "on:\n", "on:\n  push:\n"
        )
        with self.assertRaisesRegex(ContractError, "workflow_dispatch-only"):
            verify_public_candidate_topology(texts=texts)

    def test_release_main_ref_guard_cannot_be_removed(self):
        texts = self.topology_mutation(
            ".github/workflows/release.yml",
            '          if [[ "$ACTUAL_REF" != "refs/heads/main" ]]; then\n',
            "",
        )
        with self.assertRaisesRegex(ContractError, "refuse dispatch from a non-main ref"):
            verify_public_candidate_topology(texts=texts)

    def test_release_ref_expression_must_be_env_bound(self):
        texts = self.topology_mutation(
            ".github/workflows/release.yml",
            "          ACTUAL_REF: ${{ github.ref }}\n",
            "",
        )
        with self.assertRaisesRegex(ContractError, "refuse dispatch from a non-main ref"):
            verify_public_candidate_topology(texts=texts)

    def test_unknown_workflow_job_is_rejected(self):
        jobs = workflow_job_blocks()
        jobs[".github/workflows/ci.yml#new_unowned_test"] = "  new_unowned_test:\n"
        with self.assertRaisesRegex(ContractError, "new_unowned_test"):
            verify(jobs=jobs)

    def test_unknown_ignored_test_is_rejected(self):
        expected = {
            (entry["source"], entry["name"])
            for entry in load_manifest()["ignored_tests"]
        }
        mutated = set(expected)
        mutated.add(("engine/src/new_tests.rs", "silently_skipped"))
        with self.assertRaisesRegex(ContractError, "silently_skipped"):
            verify(actual_ignored=mutated)

    def test_ignored_discovery_excludes_dependencies_but_keeps_owned_tests(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for relative in ("engine/src/owned.rs", "engine/vendor/tantivy/src/upstream.rs"):
                path = root / relative
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text("#[test]\n#[ignore]\nfn ignored_fixture() {}\n")
            self.assertEqual(
                ignored_tests(root),
                {("engine/src/owned.rs", "ignored_fixture")},
            )

    def test_public_complete_owners_cannot_regress_to_fail_fast(self):
        owner = ".github/workflows/rust-tests.yml#test"
        jobs = workflow_job_blocks()
        jobs[owner] = jobs[owner].replace(" --no-fail-fast", "", 1)
        with self.assertRaisesRegex(ContractError, "missing required fragment"):
            verify(jobs=jobs)

    def test_console_ci_owner_rejects_omitted_and_duplicated_commands(self):
        console_class = next(
            entry for entry in load_manifest()["classes"] if entry["id"] == "console"
        )
        for command in console_class["required_exact_commands"]:
            with self.subTest(command=command, mutation="omitted"):
                jobs = workflow_job_blocks()
                owner = ".github/workflows/ci.yml#console"
                mutated = jobs[owner].replace(f"          {command}\n", "", 1)
                self.assertNotEqual(jobs[owner], mutated)
                jobs[owner] = mutated
                with self.assertRaisesRegex(ContractError, "exactly once .*found 0"):
                    verify(jobs=jobs)

            with self.subTest(command=command, mutation="duplicated"):
                jobs = workflow_job_blocks()
                owner = ".github/workflows/ci.yml#console"
                mutated = jobs[owner].replace(
                    f"          {command}\n",
                    f"          {command}\n          {command}\n",
                    1,
                )
                self.assertNotEqual(jobs[owner], mutated)
                jobs[owner] = mutated
                with self.assertRaisesRegex(ContractError, "exactly once .*found 2"):
                    verify(jobs=jobs)

    def test_console_local_runner_rejects_omitted_and_duplicated_commands(self):
        commands = (
            'npm --prefix "$ENGINE_DIR/console" run test:unit:run',
            'npm --prefix "$ENGINE_DIR/console" run check',
            'npm --prefix "$ENGINE_DIR/console" run build',
            'npm --prefix "$ENGINE_DIR/console" run lint:browser-tests:unmocked',
            'npm --prefix "$ENGINE_DIR/console" run test:browser:unmocked',
        )
        runner = local_runner_path().read_text(encoding="utf-8")
        prefix, console_and_suffix = runner.split("# -- Console checks --", 1)
        console, suffix = console_and_suffix.split("# -- End console checks --", 1)
        for command in commands:
            with self.subTest(command=command, mutation="omitted"):
                mutated_console = console.replace(f"  {command}\n", "", 1)
                mutated = (
                    prefix
                    + "# -- Console checks --"
                    + mutated_console
                    + "# -- End console checks --"
                    + suffix
                )
                self.assertNotEqual(runner, mutated)
                with self.assertRaisesRegex(ContractError, "exactly once .*found 0"):
                    verify_local_runner(runner_text=mutated)

            with self.subTest(command=command, mutation="duplicated"):
                mutated_console = console.replace(
                    f"  {command}\n", f"  {command}\n  {command}\n", 1
                )
                mutated = (
                    prefix
                    + "# -- Console checks --"
                    + mutated_console
                    + "# -- End console checks --"
                    + suffix
                )
                self.assertNotEqual(runner, mutated)
                with self.assertRaisesRegex(ContractError, "exactly once .*found 2"):
                    verify_local_runner(runner_text=mutated)

            with self.subTest(command=command, mutation="duplicated_outside_owner"):
                mutated = f"{command}\n{runner}"
                with self.assertRaisesRegex(ContractError, "exactly once .*found 2"):
                    verify_local_runner(runner_text=mutated)

    def test_local_runner_rejects_flapjack_http_in_the_in_process_lib_union(self):
        runner = local_runner_path().read_text(encoding="utf-8")
        mutated = runner.replace(
            "cargo test --lib -p flapjack -p flapjack-replication",
            "cargo test --lib -p flapjack -p flapjack-http -p flapjack-replication",
            1,
        )
        self.assertNotEqual(runner, mutated, "runner mutation must change the live command")
        with self.assertRaisesRegex(ContractError, "unsafe in-process flapjack-http"):
            verify_local_runner(runner_text=mutated)

    def test_local_runner_requires_complete_isolated_flapjack_http_lib_ownership(self):
        runner = local_runner_path().read_text(encoding="utf-8")
        mutated = runner.replace(
            "cargo nextest run -P ci -p flapjack-http --lib",
            "true # removed flapjack-http lib owner",
            1,
        )
        self.assertNotEqual(runner, mutated, "runner mutation must remove the live owner")
        with self.assertRaisesRegex(ContractError, "process-isolated flapjack-http"):
            verify_local_runner(runner_text=mutated)

    def test_local_runner_named_interference_specimen_remains_owned(self):
        source = (
            ROOT
            / "engine/flapjack-http/src/handlers/migration/async_status_tests.rs"
        ).read_text(encoding="utf-8")
        mutated = source.replace(
            "stale_generation_cannot_mutate_terminal_or_ack_state_for_any_provider",
            "renamed_without_reconciling_the_runner_contract",
            1,
        )
        self.assertNotEqual(source, mutated, "source mutation must remove the live specimen")
        with self.assertRaisesRegex(ContractError, "named interference specimen"):
            verify_local_runner(named_source_text=mutated)

    def test_local_runner_integration_owner_cannot_regress_to_fail_fast(self):
        runner = local_runner_path().read_text(encoding="utf-8")
        mutated = runner.replace(
            "  cargo nextest run --no-fail-fast\n",
            "  cargo nextest run\n",
            1,
        )
        self.assertNotEqual(runner, mutated, "runner mutation must restore fail-fast")
        with self.assertRaisesRegex(ContractError, "without fail-fast"):
            verify_local_runner(runner_text=mutated)

    def test_local_runner_path_prefers_owned_source_runner(self):
        with tempfile.TemporaryDirectory() as temp:
            source = Path(temp) / "engine/_dev/s/test"
            public = Path(temp) / "engine/s/test"
            source.parent.mkdir(parents=True)
            public.parent.mkdir(parents=True)
            source.write_text("#!/bin/bash\n", encoding="utf-8")
            public.write_text("#!/bin/bash\n", encoding="utf-8")
            self.assertEqual(local_runner_path(temp), source)

    def test_local_runner_path_accepts_public_mirror_layout(self):
        with tempfile.TemporaryDirectory() as temp:
            public = Path(temp) / "engine/s/test"
            public.parent.mkdir(parents=True)
            public.write_text("#!/bin/bash\n", encoding="utf-8")
            self.assertEqual(local_runner_path(temp), public)

    def test_local_runner_path_rejects_missing_layout(self):
        with tempfile.TemporaryDirectory() as temp:
            with self.assertRaisesRegex(ContractError, "missing from both"):
                local_runner_path(temp)

    def test_local_runner_path_rejects_unsupported_source_shape(self):
        with tempfile.TemporaryDirectory() as temp:
            source = Path(temp) / "engine/_dev/s/test"
            public = Path(temp) / "engine/s/test"
            source.mkdir(parents=True)
            public.parent.mkdir(parents=True, exist_ok=True)
            public.write_text("#!/bin/bash\n", encoding="utf-8")
            with self.assertRaisesRegex(ContractError, "unsupported"):
                local_runner_path(temp)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--verify", action="store_true")
    args = parser.parse_args()
    if args.verify:
        try:
            verify()
        except (ContractError, OSError, ValueError, KeyError) as error:
            print(f"FAIL: {error}", file=sys.stderr)
            return 1
        print("PASS: every test class, workflow job, risk, and ignored test has an explicit tier owner")
        return 0
    unittest.main(argv=[sys.argv[0]])
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
