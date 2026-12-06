# Same-worker search baseline

Manual/private report only: dispatch **Competitor search baseline** with a full
SHA reachable from private `main`. It builds a plain release/vector binary;
no fault features. One eight-core measurement job per corpus runs Flapjack,
Typesense, then Meilisearch sequentially on that **same** VM. This is not a
required check or nightly, and it has no release or deployment effects.

The Dec 6 12:31 coordinator query list supersedes the earlier proposed ranked,
faceted and distinct extras. It uses the eight named core bodies and all thirty
`search_speed.run.queries()['two-words']` bodies. Records come unchanged from
`search_speed.run.product` and `search_speed.natural.prepare`: 3,005,333 synthetic
records / 3,000,000,416 record-JSON bytes, and 5,090,436 WDC records /
3,000,000,558 bytes. The natural JSONL hash is checked. No padding or duplicates.
Typesense additionally requires an `id` alias of `objectID`.

Only the six searchable fields, in the owner's order, are selected. Ranking,
typo/prefix/candidate defaults and cutoffs remain native; no custom ranking is
added to this unranked #381 comparison. Settings readback is retained. These
engines do not have identical tokenization, word dropping, weighting or ranking.
Typesense's default candidate stopping is compared separately with
`exhaustive_search=true`. No timings from different modes are pooled.
Meilisearch keeps its default search cutoff (null means 1500 ms), typo lengths
5/9, ranking rules and pagination settings. Its `estimatedTotalHits` stays an
estimate even when it equals a known count. Typesense's `found` has no independent
count-exhaustiveness flag: record unknown unless it reports a cutoff (then
inexact). `exhaustive_search` alone is not a guarantee of identical recall.
Flapjack's reported exhaustive flag is retained as reported, including false.

All requests use identical one-attempt urllib HTTP/1 connections to Docker's
loopback-published bridge ports. Header time ends before reading the body. Every
query has three isolated samples and one twenty-call wave, so p95 and p99 at
n=3 are the maximum, not a precise tail estimate. This bounded sample plan was
fixed before any at-size measurement; it gives early comparisons even on
main’s slow multi-word path. The natural set still has all thirty distinct
bodies (90 isolated calls total). First calls are retained; no warmup calls are
discarded. Default result caches remain active. Each individual raw sample also
retains processing time, count, exactness/cutoff fields and returned IDs. No
response bodies, keys or documents enter the artifacts. Failures and censored
300 s socket-ceiling observations remain separate from successful latency
percentiles. After an unanswered call, HTTP 408 or HTTP 504, the owned container restarts
on its same data before the next planned row, so abandoned work cannot bias later shapes.
A deadline response retains its status/header clock; no more samples of that row
are sent. The failed sample is never resent or discarded; a stopped/OOM container leaves
later rows unmeasured. Metadata counts are rechecked after isolation; missing
acknowledged records stop the entire experiment. A
partial table cannot be described as a complete baseline.

The common 10,000-record import batch is acknowledged before the next batch.
Every asynchronous task is waited to published/succeeded; every Typesense JSONL
import response must accept every row. Exact metadata counts must equal the
source before timing. Ingest seconds include these waits, not corpus preparation
or container startup. RSS is sampled in memory from the owned container process
and descendants every 100 ms; shared pages can be counted more than once. The
common memory cap reserves 3 GiB of physical RAM / 2 GiB of currently available
RAM for the host, and is recorded. Container OOM state, acknowledged record count,
peak/end RSS and available RAM distinguish an experiment limit from a general
capacity claim. All containers run as the hosted runner UID/GID in `/data`; files remain owned
by the runner, ownership is checked, and data is deleted after each owned
container stops. No root cleanup or broad permission repair is needed. A 5M OOM does
not stop the separate 3M fixture job.

`smoke=true` validates APIs, decoding and cleanup with 50 synthetic records. It
is labeled smoke throughout and cannot count as a size measurement. It runs
all query shapes and both Typesense modes, with one isolated sample and twenty
concurrent calls per body. No local Docker or Rust build is needed for the
focused Python tests:

```
python3 -m unittest discover -s engine/tests/competitor_baseline -p 'test_*.py'
actionlint .github/workflows/competitor-baseline.yml
```

Official images are pinned by stable tag and OCI index digest, resolved Dec 6:
[Typesense 30.2](https://github.com/typesense/typesense/releases/tag/v30.2) and
[Meilisearch 1.59.0](https://github.com/meilisearch/meilisearch/releases/tag/v1.59.0).
See [Typesense search](https://typesense.org/docs/30.2/api/search.html),
[Meilisearch settings](https://www.meilisearch.com/docs/reference/api/settings/list-all-settings)
and [Meilisearch search](https://www.meilisearch.com/docs/reference/api/search/search-with-post).
Future version comparisons must update the pinned images and record the change;
existing artifacts identify the original versions, settings and actual image IDs.
