#!/usr/bin/env bash

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_DIR="$(cd "$SCRIPT_DIR/../.." && pwd)"
CI_WORKFLOW="$REPO_DIR/.github/workflows/ci.yml"
NIGHTLY_WORKFLOW="$REPO_DIR/.github/workflows/nightly.yml"
RUST_TESTS_WORKFLOW="${FLAPJACK_RUST_TESTS_WORKFLOW:-$REPO_DIR/.github/workflows/rust-tests.yml}"
PRIVATE_WORKFLOW="$REPO_DIR/.github/workflows/private-ci.yml"

TESTS_RUN=0
TESTS_PASSED=0
TESTS_FAILED=0

pass() {
  TESTS_RUN=$((TESTS_RUN + 1))
  TESTS_PASSED=$((TESTS_PASSED + 1))
  printf '  [PASS] %s\n' "$1"
}

fail() {
  TESTS_RUN=$((TESTS_RUN + 1))
  TESTS_FAILED=$((TESTS_FAILED + 1))
  printf '  [FAIL] %s\n' "$1"
}

section() {
  printf '\n\033[1m%s\033[0m\n' "$1"
}

assert_contains() {
  local file_path="$1"
  local pattern="$2"
  local description="$3"
  if grep -Eq "$pattern" "$file_path"; then
    pass "$description"
  else
    fail "$description"
  fi
}

# TODO: Document emit_binding_signals.
emit_binding_signals() {
  printf '__BINDING_SIGNAL__job_block_unique=%s\n' "$1"
  printf '__BINDING_SIGNAL__canonical_prebuild_present=%s\n' "$2"
  printf '__BINDING_SIGNAL__canonical_capped_present=%s\n' "$3"
  printf '__BINDING_SIGNAL__prebuild_before_capped=%s\n' "$4"
}

# TODO: Document read_numeric_signal.
read_numeric_signal() {
  local signal_output="$1"
  local signal_name="$2"
  printf '%s\n' "$signal_output" | awk -F= -v signal_name="$signal_name" '
    $1 == signal_name {
      value = $2
    }
    END {
      print value + 0
    }
  '
}

# TODO: Document read_named_signal.
read_named_signal() {
  local signal_output="$1"
  local signal_name="$2"
  printf '%s\n' "$signal_output" | awk -F= -v signal_name="$signal_name" '
    $1 == signal_name {
      value = $2
    }
    END {
      print value
    }
  '
}

# TODO: Document extract_matching_step_block.
extract_matching_step_block() {
  local file_path="$1"
  local step_name="$2"
  local command_signature="$3"
  awk -v step="$step_name" -v command="$command_signature" '
    function flush_candidate(   normalized) {
      if (have_candidate != 1) {
        return
      }
      normalized = candidate_run
      gsub(/[[:space:]]+/, " ", normalized)
      sub(/^ /, "", normalized)
      sub(/ $/, "", normalized)
      if (candidate_name == step && normalized == command) {
        if (match_count == 0) {
          printf "%s", candidate_block
          first_match_start_line = candidate_start_line
        }
        match_count++
      }
      have_candidate = 0
      candidate_name = ""
      candidate_block = ""
      candidate_run = ""
      candidate_start_line = 0
      in_multiline_run = 0
      multiline_indent = -1
    }

    {
      line = $0
      line_indent = match(line, /[^ ]/) - 1
      if (line ~ /^[[:space:]]*$/) {
        line_indent = -1
      }

      if (have_candidate == 1 && in_multiline_run == 1) {
        if (line ~ /^[[:space:]]*$/) {
          # Ignore blank lines inside multiline run values.
        } else if (line_indent <= multiline_indent && line ~ /^[[:space:]]*[^#-]/) {
          in_multiline_run = 0
        } else if (line_indent > multiline_indent) {
          run_line = line
          sub(/^[[:space:]]+/, "", run_line)
          if (run_line ~ /^#/) {
            next
          }
          if (candidate_run != "") {
            candidate_run = candidate_run " " run_line
          } else {
            candidate_run = run_line
          }
          next
        }
      }

      if (line ~ /^[[:space:]]*-[[:space:]]*name:[[:space:]]*/) {
        flush_candidate()
        have_candidate = 1
        candidate_start_line = NR
        candidate_block = line "\n"
        candidate_name = line
        sub(/^[[:space:]]*-[[:space:]]*name:[[:space:]]*/, "", candidate_name)
        next
      }

      if (have_candidate == 1) {
        if (line ~ /^[[:space:]]*-[[:space:]]*[^ ]/) {
          flush_candidate()
        }
      }

      if (have_candidate == 1) {
        candidate_block = candidate_block line "\n"

        if (line ~ /^[[:space:]]*run:[[:space:]]*[^[:space:]>|].*$/) {
          run_line = line
          sub(/^[[:space:]]*run:[[:space:]]*/, "", run_line)
          candidate_run = run_line
          next
        }

        if (line ~ /^[[:space:]]*run:[[:space:]]*[>|][-+]?[[:space:]]*$/) {
          in_multiline_run = 1
          multiline_indent = line_indent
          next
        }
      }
    }

    END {
      flush_candidate()
      printf "\n__MATCH_COUNT__=%d\n", match_count
      printf "__FIRST_MATCH_START_LINE__=%d\n", first_match_start_line
    }
  ' "$file_path"
}

# TODO: Document extract_matching_job_block.
extract_matching_job_block() {
  local file_path="$1"
  local job_key="$2"
  awk -v target_job="$job_key" '
    function flush_target() {
      if (in_target_job == 1) {
        if (match_count == 0) {
          printf "%s", target_block
        }
        match_count++
      }
      in_target_job = 0
      target_block = ""
    }

    {
      line = $0
      if (line ~ /^  [A-Za-z0-9_-]+:[[:space:]]*$/) {
        job_name = line
        sub(/^  /, "", job_name)
        sub(/:[[:space:]]*$/, "", job_name)
        if (in_target_job == 1 && job_name != target_job) {
          flush_target()
        }
        if (job_name == target_job) {
          in_target_job = 1
          target_block = line "\n"
          next
        }
      }

      if (in_target_job == 1) {
        target_block = target_block line "\n"
      }
    }

    END {
      flush_target()
      printf "\n__JOB_MATCH_COUNT__=%d\n", match_count
    }
  ' "$file_path"
}

# TODO: Document assert_capped_job_prebuild_binding.
assert_capped_job_prebuild_binding() {
  local workflow_file="$1"
  local workflow_label="$2"
  local job_key="$3"
  local capped_step_name="$4"
  local capped_step_command="$5"
  local prebuild_step_name="$6"
  local prebuild_command="$7"
  local signal_job_block_unique="0"
  local signal_canonical_prebuild_present="0"
  local signal_canonical_capped_present="0"
  local signal_prebuild_before_capped="0"

  local job_block_file
  job_block_file="$(mktemp)"
  extract_matching_job_block "$workflow_file" "$job_key" > "$job_block_file"

  local job_match_count
  job_match_count="$(grep -Eo '__JOB_MATCH_COUNT__=[0-9]+' "$job_block_file" | head -n1 | cut -d= -f2)"
  job_match_count="${job_match_count:-0}"

  local sanitized_job_block
  sanitized_job_block="$(mktemp)"
  grep -v '^__' "$job_block_file" > "$sanitized_job_block"

  if [ "$job_match_count" -eq 1 ]; then
    signal_job_block_unique="1"
    pass "$workflow_label defines exactly one '$job_key' job block for capped-test assertions"
  else
    fail "$workflow_label defines exactly one '$job_key' job block for capped-test assertions"
    if [ "${EMIT_BINDING_SIGNALS:-0}" = "1" ]; then
      emit_binding_signals \
        "$signal_job_block_unique" \
        "$signal_canonical_prebuild_present" \
        "$signal_canonical_capped_present" \
        "$signal_prebuild_before_capped"
    fi
    rm -f "$job_block_file" "$sanitized_job_block"
    return
  fi

  local prebuild_block_file
  prebuild_block_file="$(mktemp)"
  extract_matching_step_block "$sanitized_job_block" "$prebuild_step_name" "$prebuild_command" > "$prebuild_block_file"
  local prebuild_match_count
  prebuild_match_count="$(grep -Eo '__MATCH_COUNT__=[0-9]+' "$prebuild_block_file" | head -n1 | cut -d= -f2)"
  prebuild_match_count="${prebuild_match_count:-0}"
  if [ "$prebuild_match_count" -eq 1 ]; then
    signal_canonical_prebuild_present="1"
    pass "$workflow_label '$job_key' contains '$prebuild_step_name' with canonical prebuild command"
  else
    fail "$workflow_label '$job_key' contains '$prebuild_step_name' with canonical prebuild command"
  fi

  local capped_block_file
  capped_block_file="$(mktemp)"
  extract_matching_step_block "$sanitized_job_block" "$capped_step_name" "$capped_step_command" > "$capped_block_file"
  local capped_match_count
  capped_match_count="$(grep -Eo '__MATCH_COUNT__=[0-9]+' "$capped_block_file" | head -n1 | cut -d= -f2)"
  capped_match_count="${capped_match_count:-0}"
  if [ "$capped_match_count" -eq 1 ]; then
    signal_canonical_capped_present="1"
    pass "$workflow_label '$job_key' contains capped step '$capped_step_name' with canonical nextest command"
  else
    fail "$workflow_label '$job_key' contains capped step '$capped_step_name' with canonical nextest command"
  fi

  local prebuild_match_start_line
  prebuild_match_start_line="$(grep -Eo '__FIRST_MATCH_START_LINE__=[0-9]+' "$prebuild_block_file" | head -n1 | cut -d= -f2)"
  prebuild_match_start_line="${prebuild_match_start_line:-0}"
  local capped_match_start_line
  capped_match_start_line="$(grep -Eo '__FIRST_MATCH_START_LINE__=[0-9]+' "$capped_block_file" | head -n1 | cut -d= -f2)"
  capped_match_start_line="${capped_match_start_line:-0}"

  local ordering_ok="0"
  if [ "$prebuild_match_start_line" -gt 0 ] && [ "$capped_match_start_line" -gt 0 ] && [ "$prebuild_match_start_line" -lt "$capped_match_start_line" ]; then
    ordering_ok="1"
  fi
  if [ "$ordering_ok" = "1" ]; then
    signal_prebuild_before_capped="1"
    pass "$workflow_label '$job_key' runs '$prebuild_step_name' before '$capped_step_name'"
  else
    fail "$workflow_label '$job_key' runs '$prebuild_step_name' before '$capped_step_name'"
  fi

  if [ "${EMIT_BINDING_SIGNALS:-0}" = "1" ]; then
    emit_binding_signals \
      "$signal_job_block_unique" \
      "$signal_canonical_prebuild_present" \
      "$signal_canonical_capped_present" \
      "$signal_prebuild_before_capped"
  fi

  rm -f "$job_block_file" "$sanitized_job_block" "$prebuild_block_file" "$capped_block_file"
}

# TODO: Document assert_duplicate_step_name_regression_fixture.
assert_duplicate_step_name_regression_fixture() {
  local fixture_file
  fixture_file="$(mktemp)"
  cat > "$fixture_file" <<'YAML'
jobs:
  fixture-job:
    runs-on: ubuntu-latest
    steps:
      - name: Build vector-search test binaries
        run: cargo build -p flapjack
      - name: Fast tests (vector-search)
        run: cargo nextest run -p flapjack
      - name: Fast tests (vector-search)
        run: cargo nextest run -p flapjack -p flapjack-http --features vector-search
      - name: Build vector-search test binaries
        run: cargo nextest run -p flapjack -p flapjack-http --features vector-search -P ci --no-run
YAML

  local binding_output
  binding_output="$(
    EMIT_BINDING_SIGNALS=1 assert_capped_job_prebuild_binding \
      "$fixture_file" \
      "fixture.yml" \
      "fixture-job" \
      "Fast tests (vector-search)" \
      "cargo nextest run -p flapjack -p flapjack-http --features vector-search" \
      "Build vector-search test binaries" \
      "cargo nextest run -p flapjack -p flapjack-http --features vector-search -P ci --no-run"
  )"

  local signal_job_block_unique
  signal_job_block_unique="$(read_numeric_signal "$binding_output" "__BINDING_SIGNAL__job_block_unique")"
  local signal_canonical_prebuild_present
  signal_canonical_prebuild_present="$(read_numeric_signal "$binding_output" "__BINDING_SIGNAL__canonical_prebuild_present")"
  local signal_canonical_capped_present
  signal_canonical_capped_present="$(read_numeric_signal "$binding_output" "__BINDING_SIGNAL__canonical_capped_present")"
  local signal_prebuild_before_capped
  signal_prebuild_before_capped="$(read_numeric_signal "$binding_output" "__BINDING_SIGNAL__prebuild_before_capped")"

  local fixture_outcome="fail"
  if [ "$signal_job_block_unique" -eq 1 ] && [ "$signal_canonical_prebuild_present" -eq 1 ] && [ "$signal_canonical_capped_present" -eq 1 ] && [ "$signal_prebuild_before_capped" -eq 0 ]; then
    fixture_outcome="pass"
    pass "duplicate step-name fixture rejects canonical prebuild-after-capped ordering"
  else
    fail "duplicate step-name fixture rejects canonical prebuild-after-capped ordering"
  fi

  if [ "${EMIT_DUPLICATE_FIXTURE_OUTCOME:-0}" = "1" ]; then
    printf '__DUPLICATE_FIXTURE_OUTCOME__=%s\n' "$fixture_outcome"
  fi

  rm -f "$fixture_file"
}

# TODO: Document assert_duplicate_step_fixture_guards_wrong_failure_mode.
assert_duplicate_step_fixture_guards_wrong_failure_mode() {
  local original_binding_function
  original_binding_function="$(declare -f assert_capped_job_prebuild_binding)"

  # Simulate a broken canonical extractor that still emits the expected ordering failure.
  assert_capped_job_prebuild_binding() {
    printf '  [FAIL] fixture.yml '\''fixture-job'\'' contains '\''Build vector-search test binaries'\'' with canonical vector-search prebuild command\n'
    printf '  [FAIL] fixture.yml '\''fixture-job'\'' contains capped vector-search step '\''Fast tests (vector-search)'\'' with canonical nextest command\n'
    printf '  [FAIL] fixture.yml '\''fixture-job'\'' runs '\''Build vector-search test binaries'\'' before '\''Fast tests (vector-search)'\''\n'
  }

  local fixture_output
  fixture_output="$(EMIT_DUPLICATE_FIXTURE_OUTCOME=1 assert_duplicate_step_name_regression_fixture)"
  local fixture_outcome
  fixture_outcome="$(read_named_signal "$fixture_output" "__DUPLICATE_FIXTURE_OUTCOME__")"
  if [ "$fixture_outcome" = "fail" ]; then
    pass "duplicate step-name fixture rejects ordering failures when canonical binding checks fail"
  else
    fail "duplicate step-name fixture rejects ordering failures when canonical binding checks fail"
  fi

  eval "$original_binding_function"
}

# TODO: Document assert_duplicate_step_fixture_ignores_helper_prose_changes.
assert_duplicate_step_fixture_ignores_helper_prose_changes() {
  local original_binding_function
  original_binding_function="$(declare -f assert_capped_job_prebuild_binding)"

  # Simulate helper message rewording while preserving canonical binding outcomes.
  assert_capped_job_prebuild_binding() {
    printf '__BINDING_SIGNAL__job_block_unique=1\n'
    printf '__BINDING_SIGNAL__canonical_prebuild_present=1\n'
    printf '__BINDING_SIGNAL__canonical_capped_present=1\n'
    printf '__BINDING_SIGNAL__prebuild_before_capped=0\n'
    printf 'CHECK: canonical prebuild located\n'
    printf 'CHECK: canonical capped step located\n'
    printf 'CHECK: ordering mismatch detected\n'
  }

  local fixture_output
  fixture_output="$(EMIT_DUPLICATE_FIXTURE_OUTCOME=1 assert_duplicate_step_name_regression_fixture)"
  local fixture_outcome
  fixture_outcome="$(read_named_signal "$fixture_output" "__DUPLICATE_FIXTURE_OUTCOME__")"
  if [ "$fixture_outcome" = "pass" ]; then
    pass "duplicate step-name fixture accepts structured canonical-binding signals despite helper prose changes"
  else
    fail "duplicate step-name fixture accepts structured canonical-binding signals despite helper prose changes"
  fi

  eval "$original_binding_function"
}

assert_wrong_job_same_name_fixture() {
  local fixture_file
  fixture_file="$(mktemp)"
  cat > "$fixture_file" <<'YAML'
jobs:
  target-job:
    steps:
      - name: Build remaining test binaries
        run: cargo build -p flapjack-server
      - name: All tests (remaining)
        run: cargo nextest run -p flapjack-server -p flapjack-ssl -p flapjack-replication -P ci --no-fail-fast
  decoy-job:
    steps:
      - name: Build remaining test binaries
        run: cargo nextest run -p flapjack-server -p flapjack-ssl -p flapjack-replication -P ci --no-run
YAML

  local binding_output
  binding_output="$(
    EMIT_BINDING_SIGNALS=1 assert_capped_job_prebuild_binding \
      "$fixture_file" \
      "fixture.yml" \
      "target-job" \
      "All tests (remaining)" \
      "cargo nextest run -p flapjack-server -p flapjack-ssl -p flapjack-replication -P ci --no-fail-fast" \
      "Build remaining test binaries" \
      "cargo nextest run -p flapjack-server -p flapjack-ssl -p flapjack-replication -P ci --no-run"
  )"

  if [ "$(read_numeric_signal "$binding_output" "__BINDING_SIGNAL__job_block_unique")" -eq 1 ] \
    && [ "$(read_numeric_signal "$binding_output" "__BINDING_SIGNAL__canonical_prebuild_present")" -eq 0 ] \
    && [ "$(read_numeric_signal "$binding_output" "__BINDING_SIGNAL__canonical_capped_present")" -eq 1 ] \
    && [ "$(read_numeric_signal "$binding_output" "__BINDING_SIGNAL__prebuild_before_capped")" -eq 0 ]; then
    pass "same-named prebuild in another job cannot satisfy the capped job binding"
  else
    fail "same-named prebuild in another job cannot satisfy the capped job binding"
  fi

  rm -f "$fixture_file"
}

# TODO: Document assert_step_contract.
assert_step_contract() {
  local workflow_file="$1"
  local workflow_label="$2"
  local step_name="$3"
  local command_signature="$4"
  local expected_timeout="${5:-10}"

  local block_file
  block_file="$(mktemp)"
  extract_matching_step_block "$workflow_file" "$step_name" "$command_signature" > "$block_file"

  local match_count
  match_count="$(grep -Eo '__MATCH_COUNT__=[0-9]+' "$block_file" | head -n1 | cut -d= -f2)"
  match_count="${match_count:-0}"

  if [ "$match_count" -eq 1 ]; then
    pass "$workflow_label resolves '$step_name' to exactly one step using canonical command"
    pass "$workflow_label defines target step '$step_name' with canonical nextest command"
  else
    fail "$workflow_label resolves '$step_name' to exactly one step using canonical command"
    fail "$workflow_label defines target step '$step_name' with canonical nextest command"
    rm -f "$block_file"
    return
  fi

  if grep -v '^__' "$block_file" | sed -nE 's/^[[:space:]]*timeout-minutes:[[:space:]]*(.*)$/\1/p' | grep -Fxq "$expected_timeout"; then
    pass "$workflow_label '$step_name' enforces timeout-minutes: $expected_timeout"
  else
    fail "$workflow_label '$step_name' enforces timeout-minutes: $expected_timeout"
  fi

  rm -f "$block_file"
}

# TODO: Document assert_job_contains_pattern.
assert_job_contains_pattern() {
  local workflow_file="$1"
  local workflow_label="$2"
  local job_key="$3"
  local pattern="$4"
  local description="$5"

  local job_block_file
  job_block_file="$(mktemp)"
  extract_matching_job_block "$workflow_file" "$job_key" > "$job_block_file"

  local job_match_count
  job_match_count="$(grep -Eo '__JOB_MATCH_COUNT__=[0-9]+' "$job_block_file" | head -n1 | cut -d= -f2)"
  job_match_count="${job_match_count:-0}"
  if [ "$job_match_count" -ne 1 ]; then
    fail "$description"
    rm -f "$job_block_file"
    return
  fi

  # Consume the full block: grep -q can SIGPIPE the producer under pipefail.
  if grep -v '^__' "$job_block_file" | grep -E "$pattern" > /dev/null; then
    pass "$description"
  else
    fail "$description"
  fi

  rm -f "$job_block_file"
}

# TODO: Document assert_named_step_order_in_job.
assert_named_step_order_in_job() {
  local workflow_file="$1"
  local workflow_label="$2"
  local job_key="$3"
  local first_step_name="$4"
  local second_step_name="$5"

  local job_block_file
  job_block_file="$(mktemp)"
  extract_matching_job_block "$workflow_file" "$job_key" > "$job_block_file"

  local job_match_count
  job_match_count="$(grep -Eo '__JOB_MATCH_COUNT__=[0-9]+' "$job_block_file" | head -n1 | cut -d= -f2)"
  job_match_count="${job_match_count:-0}"
  if [ "$job_match_count" -ne 1 ]; then
    fail "$workflow_label '$job_key' defines named steps '$first_step_name' and '$second_step_name' in order"
    rm -f "$job_block_file"
    return
  fi

  local sanitized_job_block
  sanitized_job_block="$(mktemp)"
  grep -v '^__' "$job_block_file" > "$sanitized_job_block"

  local first_line
  first_line="$(grep -nF -- "- name: $first_step_name" "$sanitized_job_block" | head -n1 | cut -d: -f1)"
  local second_line
  second_line="$(grep -nF -- "- name: $second_step_name" "$sanitized_job_block" | head -n1 | cut -d: -f1)"
  first_line="${first_line:-0}"
  second_line="${second_line:-0}"

  if [ "$first_line" -gt 0 ] && [ "$second_line" -gt 0 ] && [ "$first_line" -lt "$second_line" ]; then
    pass "$workflow_label '$job_key' runs '$first_step_name' before '$second_step_name'"
  else
    fail "$workflow_label '$job_key' runs '$first_step_name' before '$second_step_name'"
  fi

  rm -f "$job_block_file" "$sanitized_job_block"
}

# A quiet grep can close a successful pipe before its producer drains a large job.
assert_large_job_pattern_fixture() {
  local fixture_file
  fixture_file="$(mktemp)"
  awk 'BEGIN {
    print "jobs:"
    print "  target-job:"
    print "    timeout-minutes: 60"
    for (i = 0; i < 20000; i++)
      print "    # padding to exceed pipe capacity and expose early consumer exit reliably"
  }' > "$fixture_file"

  if (
    TESTS_FAILED=0
    assert_job_contains_pattern "$fixture_file" "fixture.yml" "target-job" '^    timeout-minutes: 60$' "large matching job" > /dev/null
    [ "$TESTS_FAILED" -eq 0 ]
  ); then
    pass "large job fixture accepts a present budget without a broken pipe"
  else
    fail "large job fixture accepts a present budget without a broken pipe"
  fi
  if (
    TESTS_FAILED=0
    assert_job_contains_pattern "$fixture_file" "fixture.yml" "target-job" '^    timeout-minutes: 61$' "large mismatching job" > /dev/null
    [ "$TESTS_FAILED" -eq 1 ]
  ); then
    pass "large job fixture still rejects an absent budget"
  else
    fail "large job fixture still rejects an absent budget"
  fi
  rm -f "$fixture_file"
}

section "Rust test timeout acceptance contract"
assert_large_job_pattern_fixture
assert_duplicate_step_name_regression_fixture
assert_duplicate_step_fixture_guards_wrong_failure_mode
assert_duplicate_step_fixture_ignores_helper_prose_changes
assert_wrong_job_same_name_fixture
assert_step_contract "$CI_WORKFLOW" "ci.yml" "Build candidate core test binary" 'exec python3 tests/extract_candidate_binary.py --build candidate_build.json "$GITHUB_OUTPUT"' "30"
assert_step_contract "$PRIVATE_WORKFLOW" "private-ci.yml" "Build candidate core test binary" 'exec python3 tests/extract_candidate_binary.py --build candidate_build.json "$GITHUB_OUTPUT"' "30"
assert_step_contract "$CI_WORKFLOW" "ci.yml" "Candidate test-tier inventory" "python3 tests/test_ci_test_tiers.py --verify" "10"
assert_step_contract "$CI_WORKFLOW" "ci.yml" "Candidate core tests" 'timeout --kill-after=60s 600s python3 tests/run_candidate_tests.py "${{ steps.candidate-build.outputs.executable }}"' "11"
assert_step_contract "$PRIVATE_WORKFLOW" "private-ci.yml" "Candidate core tests" 'timeout --kill-after=60s 600s python3 tests/run_candidate_tests.py "$RUNNER_TEMP/candidate-core/core-tests" --shard "$CORE_SHARD"' "11"
assert_job_contains_pattern "$PRIVATE_WORKFLOW" "private-ci.yml" "candidate" '^    timeout-minutes:[[:space:]]*45$' "private candidate job allows setup and cleanup outside compilation and execution caps"
assert_step_contract "$RUST_TESTS_WORKFLOW" "rust-tests.yml" "Run the complete shard from the archive" 'cargo nextest run --config-file "$RUNNER_TEMP/nextest.toml" -P ci --no-fail-fast --archive-file tests.tar.zst --workspace-remap "$PWD" --extract-to "$PWD" --partition "hash:${SHARD}/${SHARD_COUNT}"' '${{ !inputs.workspace && inputs.lane == '\''remaining'\'' && 10 || inputs.workspace && 45 || 20 }}'
for caller in "$CI_WORKFLOW:rust-tests-all" "$NIGHTLY_WORKFLOW:rust-all-tests" "$PRIVATE_WORKFLOW:rust-all"; do
  workflow="${caller%:*}"
  job="${caller##*:}"
  assert_job_contains_pattern "$workflow" "$(basename "$workflow")" "$job" '^[[:space:]]*uses: \./\.github/workflows/rust-tests\.yml$' "$(basename "$workflow") '$job' delegates to the bounded archive workflow"
done
assert_job_contains_pattern "$RUST_TESTS_WORKFLOW" "rust-tests.yml" "build" '^    timeout-minutes:[[:space:]]*75$' "archive jobs allow setup and upload outside the cold-build budget"
assert_job_contains_pattern "$RUST_TESTS_WORKFLOW" "rust-tests.yml" "build" '^        timeout-minutes:[[:space:]]*60$' "archive construction retains its bounded 60-minute cold-build budget"
assert_job_contains_pattern "$RUST_TESTS_WORKFLOW" "rust-tests.yml" "test" '^    needs:[[:space:]]*build$' "shards wait for successful archive construction"
for job in build test; do
  if [ "$job" = build ]; then
    assert_job_contains_pattern "$RUST_TESTS_WORKFLOW" "rust-tests.yml" "$job" '^[[:space:]]*name: rust-tests-\$\{\{ inputs\.workspace && '\''workspace'\'' \|\| inputs\.lane \}\}$' "monolithic producer retains the complete feature-lane artifact"
  else
    assert_job_contains_pattern "$RUST_TESTS_WORKFLOW" "rust-tests.yml" "$job" '^[[:space:]]*name: \$\{\{ inputs\.group-binaries && format\(.*matrix\.slot\) \|\| format\(.*inputs\.lane\) \}\}$' "consumer binds its validated physical slot or the complete monolithic feature lane"
  fi
  assert_job_contains_pattern "$RUST_TESTS_WORKFLOW" "rust-tests.yml" "$job" '^[[:space:]]+sudo apt-get clean$' "'$job' retains its conditional free-disk command"
done
assert_job_contains_pattern "$RUST_TESTS_WORKFLOW" "rust-tests.yml" "test" '^        if: \(inputs.workspace \|\| inputs.lane == .vector.\) && !inputs.group-binaries$' "monolithic vector and workspace shards retain required free-disk setup"
for caller in "$PRIVATE_WORKFLOW:rust-all" "$CI_WORKFLOW:rust-validation"; do
  workflow="${caller%:*}"
  job="${caller##*:}"
  assert_job_contains_pattern "$workflow" "$(basename "$workflow")" "$job" '^      archive-runner: \$\{\{ matrix\.lane == .vector. && .flapjack-archive-8. \|\| .ubuntu-latest. \}\}$' "$(basename "$workflow") '$job' gives only the qualified vector lane the larger runner"
done
assert_job_contains_pattern "$RUST_TESTS_WORKFLOW" "rust-tests.yml" "test" '^[[:space:]]*tool:[[:space:]]*cargo-audit,cargo-deny[[:space:]]*$' "shards install cargo-audit and cargo-deny before security tests"
assert_named_step_order_in_job "$RUST_TESTS_WORKFLOW" "rust-tests.yml" "test" "Install audit tools used by security tests" "Run the complete shard from the archive"
assert_step_contract "$RUST_TESTS_WORKFLOW" "rust-tests.yml" "Verify and run the complete executable group" 'python3 "$RUNNER_TEMP/group_test_archives.py" run group-plan.json "$SHARD" "$RUNNER_TEMP/nextest.toml"' '${{ !inputs.workspace && inputs.lane == '\''remaining'\'' && 10 || inputs.workspace && 45 || 20 }}'
assert_named_step_order_in_job "$RUST_TESTS_WORKFLOW" "rust-tests.yml" "test" "Install audit tools used by security tests" "Verify and run the complete executable group"
assert_step_contract "$RUST_TESTS_WORKFLOW" "rust-tests.yml" "Ensure capacity for the selected executable group" 'status=0 python3 "$RUNNER_TEMP/group_test_archives.py" capacity group-plan.json "$SHARD" || status=$? if [ "$status" = 3 ]; then sudo rm -rf /usr/share/dotnet /usr/local/lib/android /opt/ghc /opt/hostedtoolcache sudo apt-get clean df -h . python3 "$RUNNER_TEMP/group_test_archives.py" capacity group-plan.json "$SHARD" else test "$status" = 0 fi' "5"
assert_named_step_order_in_job "$RUST_TESTS_WORKFLOW" "rust-tests.yml" "test" "Ensure capacity for the selected executable group" "Install audit tools used by security tests"

section "Playwright browser install timeout contract"
assert_step_contract "$CI_WORKFLOW" "ci.yml" "Install console Playwright browser" "npx playwright install chromium" "5"
assert_step_contract "$CI_WORKFLOW" "ci.yml" "Install dashboard page Playwright browser" "npx playwright install chromium" "5"
assert_step_contract "$CI_WORKFLOW" "ci.yml" "Install dashboard full Playwright browser" "npx playwright install chromium" "5"
assert_step_contract "$CI_WORKFLOW" "ci.yml" "Install dashboard integration Playwright browser" "npx playwright install chromium" "5"
assert_step_contract "$CI_WORKFLOW" "ci.yml" "Install SDK Playwright browser" "npx playwright install chromium" "5"
assert_step_contract "$NIGHTLY_WORKFLOW" "nightly.yml" "Install dashboard nightly Playwright browser" "npx playwright install chromium" "5"

printf '\n\033[1mResults: %d/%d passed\033[0m\n' "$TESTS_PASSED" "$TESTS_RUN"
if [ "$TESTS_FAILED" -gt 0 ]; then
  printf '\033[0;31m%d test(s) failed\033[0m\n' "$TESTS_FAILED"
  exit 1
fi
printf '\033[0;32mAll tests passed\033[0m\n'
