# Geo scan oracle and CI test gates

Run from the repository root with an existing local engine binary and a new,
owned evidence folder:

```sh
nice -n 10 python3 engine/tests/geo_scan_oracle.py \
  --binary /absolute/path/to/flapjack --evidence /owned/new/folder
```

This harness starts one authenticated loopback engine using the existing
`ha_slice1.step1_probe.Engine` process owner, writes disposable deterministic
records, and closes its exact process in `finally`. It does not use cloud
resources. It changes no geo product code and enables no new query path.

Seeds 465, 466 and 1729 each contain 1,132 records, including multiple locations,
missing locations, coincident points, inclusive box/radius boundaries,
quantization-adjacent coordinates, both poles and the date line. The independent
Python scan imports no engine geometry/ranking implementation. It exercises
radius/all/automatic/minimum radius, boxes, polygons, public shape precedence,
text, filters, pagination, distance precision and ranking-criterion precedence.
The same checks run after real updates/deletes. All 600 queries require ordered
IDs, exact counts/facets, exact integer distances and automatic radius; matched
coordinate floats allow 1e-12 degrees for Python/serde round trips. The automatic
case crosses 1,000 eligible records and checks the current 1,000th-distance rule.
This pins current behavior, including planar polygons and min/max longitude
boxes; it does not change their date-line semantics.

`--negative-control` accepts `drop-hit`, `wrong-order`, `wrong-count`,
`wrong-distance`, `wrong-facet` and `wrong-radius`. Each deliberately corrupts a
real engine reply and succeeds only when the corresponding named assertion fires.
A missed mutation or a different failed check exits nonzero.
These are comparator checks, not claims that product code was mutated. Receipt
JSON records the binary hash/build identity, seeds and every successful query.
Both this script (600 queries plus all six typed negative controls) and
`format_gate_probe.py` run through `run_geo_test_gates.py` in private HA shard 1
and the shared CI `Build server binary` job, using each lane's real candidate.
Receipts are uploaded even after a failure. The format probe verifies startup
and reset-admin-key refuse unsupported data without changing its bytes/names;
subprocess key output is captured and never logged. Run the same CI gates locally:

```sh
python3 engine/tests/run_geo_test_gates.py --binary /absolute/path/to/flapjack \
  --evidence /owned/new/folder
```

No speed conclusion follows from this correctness harness.

The public radius minimum is 1 meter: the smallest successful radius case uses 1,
and an additional real zero-radius request per seed must return 400 naming
`aroundRadius`. The 600 successful differential queries remain, including the
shape-precedence case with a valid radius that the box overrides. Core geometry tests retain
exact zero-radius coverage outside the public request validator.
