# S3 recovery harness — Linux / us-east-1

Run manually on the authorized Linux test server, from this branch's `engine/`
directory. This sheet does not provision a server or bucket. Use an existing
test bucket in `us-east-1`; its role/profile needs ListBucket for the test prefix
and GetObject/PutObject beneath it. Use a server IAM role or a preconfigured
noninteractive AWS profile: the harness uses Botocore's standard credential chain.
Reserve a disposable scratch filesystem (suggested: 80 GiB free, 32 GiB RAM).

```sh
# In the supplied checkout's engine/ directory:
python3 -m venv target/ha-s3-venv
target/ha-s3-venv/bin/pip install -r tests/ha_slice1/requirements-s3.txt
cargo build --locked --release -j 2 -p flapjack-server --features fault-injection

# Set these two values for this authorized run; do not use a customer prefix.
export HA_TEST_S3_BUCKET='REPLACE_WITH_EXISTING_TEST_BUCKET'
export HA_TEST_S3_PREFIX='ha-slice1/manual-run-001'
export HA_TEST_S3_REGION='us-east-1'
mkdir -p target/ha-work
uname -a > target/ha-host.txt
lscpu >> target/ha-host.txt
free -b >> target/ha-host.txt
df -B1 . target/ha-work >> target/ha-host.txt

# Item 2: correctness, failure injection, conditional-create race and latency.
target/ha-s3-venv/bin/python tests/ha_slice1/run.py --store s3 \
  --work-dir target/ha-work --output "$HOME/.matt/evidence/ha-slice1c-20261127/ha-s3-proof-001"

# Item 3: 16,384 × 65,536 serialized bytes = 1 GiB, plus a post-snapshot tail.
target/ha-s3-venv/bin/python tests/ha_slice1/run.py --store s3 --large \
  --documents 16384 --document-bytes 65536 --peak-memory kernel \
  --work-dir target/ha-work --output "$HOME/.matt/evidence/ha-slice1c-20261127/ha-s3-large-001"
```

Use a new empty output directory each time. The harness appends a unique run ID
and case namespace beneath `HA_TEST_S3_PREFIX`, retains S3 objects, and never
creates/deletes buckets or deletes objects. It starts no local object store in
S3 mode. Normal engine requests go directly to S3; fault cases use a loopback
forwarding proxy backed by the same bucket. Temporary credential files are 0600,
refreshed from the SDK chain, and removed with the engine processes on exit.
The `fault-injection` feature enables the post-journal/pre-PUT crash checkpoint.

Bring back both output directories, command exit codes, and `target/ha-host.txt`.
`run.json` records binary revision/digest/profile, region and run prefix.
From `measurements.json`: pass/fail output, all 200 receipts, missing effects,
conditional-create statuses/unchanged bytes, retry/late-original results, and
flag-off/on latency mean/p50/p95 (50 samples after 5 warmups).
From `large-measurements.json`: document count/size and source/index bytes;
snapshot bytes, export time and **upload time**; snapshot-window **peak RSS**
and baseline/method; restore **snapshot download**, **install**, **log replay**,
publication and total time, replayed objects/entries, restored count and parity.

Linux peak measurement resets `VmHWM` with `clear_refs=5` at snapshot start and
reads the kernel high-water counter at completion, not before/after RSS samples
([kernel reference](https://docs.kernel.org/filesystems/proc.html)). Failure to
read/reset it fails the run. This targets engine HTTP; front-door validation is
separate. No real-S3 or staging run was performed while preparing this sheet.

Local follow-up modes (no AWS): `run.py --small-records --peak-memory sampled`
on macOS (`kernel` on Linux) defaults to 1 GiB of 1 KiB varied records and 5,000
update/delete tail operations. `run_review.py target/release/flapjack --output
TARGET --batch-limit` measures the observed 10-second client-batch boundary.
All runners default to an on-disk `target/ha-work` or `target/ha-review-work`.

Current local Linux memory acceptance (no AWS), after building the Linux binary
in named `fj-ha-slice1c-target` and cargo cache `fj-ha-slice1c-cargo` volumes:

```sh
python3 tests/ha_slice1/run_low_memory.py \
  --work-dir "$HOME/.matt/evidence/ha-slice1c-20261127/linux-work" \
  --output "$HOME/.matt/evidence/ha-slice1c-20261127/linux-large-new"
```

The engine uses exactly `--memory=1500m --memory-swap=1500m`. Keep the three
`*-cgroup.json` records, `memory.events` counts, first-write time, ingest refusal
counts, snapshot/restore timings and full comparison result. A failed ingest is
reported with its last confirmed document count and kernel peak; do not increase
the limit or tune the workload to hide it. All evidence output must be outside
the repository.

Build the local Linux acceptance binary from the current engine checkout:

```sh
docker build -f tests/ha_slice1/Dockerfile.low_memory -t fj-ha-slice1c-linux:local .
docker volume create fj-ha-slice1c-cargo
docker volume create fj-ha-slice1c-target
docker run --rm --name fj-ha-slice1c-build \
  -e FLAPJACK_BUILD_REVISION="$(git rev-parse HEAD)" \
  -v "$(git rev-parse --show-toplevel):/work" \
  -v fj-ha-slice1c-cargo:/usr/local/cargo \
  -v fj-ha-slice1c-target:/work/engine/target \
  fj-ha-slice1c-linux:local \
  cargo build --locked --release -j 2 -p flapjack-server --features fault-injection
```

The runner keeps ingest and snapshot in one process. On Linux 6.8 the cgroup
`memory.peak` file cannot be reset, so the snapshot boundary's value is labelled
as cumulative high water. Restore uses a fresh container. Inspect all three raw
counter records and `memory.events` rather than substituting sampled RSS.
