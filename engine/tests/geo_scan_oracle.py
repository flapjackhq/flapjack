#!/usr/bin/env python3
"""Opt-in seeded HTTP differential oracle; no geo implementation is imported.

Run with --binary /absolute/path/to/flapjack --evidence /owned/empty/folder.
Uses the existing loopback engine owner; never contacts a remote engine.
"""

import argparse
from collections import Counter
import hashlib
import json
import math
from pathlib import Path
import random
import re
import sys
import subprocess
import time

# Filled relative to the repository copy, not the scratch draft.
sys.path.insert(0, str(Path(__file__).resolve().parent / "ha_slice1"))
from step1_probe import Engine, api, request


CONTROL_CHECKS = {
    "drop-hit": "ordered ids",
    "wrong-order": "ordered ids",
    "wrong-count": "count",
    "wrong-distance": "nearest eligible distance",
    "wrong-facet": "facets",
    "wrong-radius": "automatic radius",
}


def require_control_failure(control, operation):
    try:
        operation()
    except AssertionError as error:
        detail = error.args[0] if error.args else None
        check = detail[1] if isinstance(detail, tuple) and len(detail) > 1 else None
        assert check == CONTROL_CHECKS[control], (
            "unexpected control failure",
            control,
            check,
        )
        return check
    raise AssertionError(("negative control missed", control))


def distance(center, point):
    lat, lng = center
    plat, plng = point
    a = (
        math.sin(math.radians(plat - lat) / 2) ** 2
        + math.cos(math.radians(lat))
        * math.cos(math.radians(plat))
        * math.sin(math.radians(plng - lng) / 2) ** 2
    )
    return 6371000 * 2 * math.asin(math.sqrt(a))


def in_polygon(point, coords):
    lat, lng = point
    vertices = list(zip(coords[::2], coords[1::2]))
    inside = False
    for (y1, x1), (y2, x2) in zip(vertices, vertices[-1:] + vertices[:-1]):
        if (y1 > lat) != (y2 > lat) and lng < (x2 - x1) * (lat - y1) / (y2 - y1) + x1:
            inside = not inside
    return inside


def eligible(point, query, center):
    lat, lng = point
    boxes = query.get("insideBoundingBox")
    polygons = query.get("insidePolygon")
    if boxes:
        return any(
            min(b[0], b[2]) <= lat <= max(b[0], b[2])
            and min(b[1], b[3]) <= lng <= max(b[1], b[3])
            for b in boxes
        )
    if polygons:
        return any(in_polygon(point, p) for p in polygons)
    radius = query.get("aroundRadius", "all")
    return radius == "all" or distance(center, point) <= radius


def bucket(raw, precision):
    value = int(raw)
    if isinstance(precision, int):
        return value // max(10, precision)
    if precision:
        step = 10
        for row in sorted(precision, key=lambda r: r["from"]):
            if value < row["from"]:
                break
            step = max(1, row["value"])
        return value // step
    # The current scan ranks unconfigured distance at sub-metre precision.
    return raw


def center_for(query):
    # Public request precedence suppresses around even when a center is supplied.
    if query.get("insideBoundingBox") or query.get("insidePolygon"):
        return None
    return (
        tuple(map(float, query["aroundLatLng"].split(",")))
        if "aroundLatLng" in query
        else None
    )


def scan(documents, query, custom_first):
    center = center_for(query)
    matches = []
    for doc in documents.values():
        if query.get("query") and doc["title"] != query["query"]:
            continue
        if query.get("filters") and doc["bucket"] != query["filters"].split(":")[1]:
            continue
        loc = doc.get("_geoloc", [])
        loc = [loc] if isinstance(loc, dict) else loc
        points = [
            (p["lat"], p["lng"])
            for p in loc
            if isinstance(p, dict)
            and isinstance(p.get("lat"), (float, int))
            and isinstance(p.get("lng"), (float, int))
        ]
        points = [p for p in points if eligible(p, query, center)]
        if not points:
            continue
        point = min(points, key=lambda p: distance(center, p)) if center else points[0]
        raw = distance(center, point) if center else 0
        matches.append((doc, raw, point))
    automatic = None
    if center and "aroundRadius" not in query:
        ordered = sorted(int(row[1]) for row in matches)
        automatic = max(
            ordered[min(999, len(ordered) - 1)] if ordered else 0,
            query.get("minimumAroundRadius", 0),
        )
        matches = [row for row in matches if row[1] <= automatic + 1]
    precision = query.get("aroundPrecision")
    matches.sort(
        key=lambda row: (
            (row[0]["rank"], bucket(row[1], precision))
            if custom_first
            else (bucket(row[1], precision), row[0]["rank"])
        )
    )
    return matches, automatic


def compare(body, matches, automatic, query, label):
    assert body["nbHits"] == len(matches), (
        label,
        "count",
        body["nbHits"],
        len(matches),
    )
    assert body["exhaustiveNbHits"] is True, (label, "count must be exhaustive")
    expected_facets = dict(Counter(row[0]["bucket"] for row in matches))
    assert body.get("facets", {}).get("bucket", {}) == expected_facets, (
        label,
        "facets",
        body.get("facets"),
        expected_facets,
    )
    if automatic is None:
        assert "automaticRadius" not in body, (label, "unexpected automatic radius")
    else:
        assert body["automaticRadius"] == str(automatic), (
            label,
            "automatic radius",
            body.get("automaticRadius"),
            automatic,
        )
    offset = query.get("page", 0) * query["hitsPerPage"]
    page = matches[offset : offset + query["hitsPerPage"]]
    assert [h["objectID"] for h in body["hits"]] == [
        row[0]["objectID"] for row in page
    ], (
        label,
        "ordered ids",
        [h["objectID"] for h in body["hits"]],
        [row[0]["objectID"] for row in page],
    )
    for hit, (_, raw, point) in zip(body["hits"], page):
        info = hit["_rankingInfo"]
        if center_for(query) is None:
            assert info["geoDistance"] == 0, (label, "box/polygon distance")
            continue
        location = info["matchedGeoLocation"]
        # JSON float round trips can differ by one ULP across Python/serde.
        # Coordinates get sub-micrometre tolerance; integer metres stay exact.
        assert all(
            math.isclose(location[key], expected, rel_tol=0, abs_tol=1e-12)
            for key, expected in zip(("lat", "lng"), point)
        ), (label, "nearest eligible point", location, point)
        assert location["distance"] == int(raw), (
            label,
            "nearest eligible distance",
            hit["objectID"],
            location,
            raw,
        )
        quantized = bucket(raw, query.get("aroundPrecision"))
        precision = (
            (int(raw) // quantized if quantized else 1)
            if "aroundPrecision" in query
            else 1
        )
        assert info["geoPrecision"] == precision, (label, "precision", info, precision)
        assert info["geoDistance"] == int(raw) // max(1, precision), (
            label,
            "distance bucket",
            info,
            raw,
        )


def dataset(seed):
    rng = random.Random(seed)
    points = [
        (0, 0),
        (0, 0),
        (1, 1),
        (-1, -1),
        (1 + 1e-10, 1),
        (1 - 1e-10, 1),
        (90, 0),
        (-90, 0),
        (0, 180),
        (0, -180),
        (0, 179.999999),
        (0, -179.999999),
    ]
    points += [
        (rng.uniform(-8, 8), rng.uniform(-8, 8))
        if i % 3
        else (rng.uniform(-89.9, 89.9), rng.uniform(-180, 180))
        for i in range(1120)
    ]
    ranks = list(range(len(points)))
    rng.shuffle(ranks)
    result = {}
    for i, point in enumerate(points):
        loc = {"lat": point[0], "lng": point[1]}
        if i % 11 == 0:
            loc = [loc, {"lat": rng.uniform(-89, 89), "lng": rng.uniform(-180, 180)}]
        doc = {
            "objectID": f"g{i:04}",
            "title": "anchor" if i % 3 else "quiet",
            "rank": ranks[i],
            "bucket": f"b{i % 3}",
            "_geoloc": loc,
        }
        if i > 12 and i % 37 == 0:
            del doc["_geoloc"]
        result[doc["objectID"]] = doc
    return result


def queries(seed):
    shapes = [
        {"aroundLatLng": "0,0", "aroundRadius": "all"},
        {"aroundLatLng": "0,0"},
        {"aroundLatLng": "0,0", "minimumAroundRadius": 1000000},
        {"aroundLatLng": "0,0", "aroundRadius": 1},
        {"aroundLatLng": "0,0", "aroundRadius": 111194},
        {"aroundLatLng": "0,0", "aroundRadius": 111195},
        {"aroundLatLng": "0,179.9999", "aroundRadius": 10000},
        {"aroundLatLng": "89.999,120", "aroundRadius": 10000},
        {"aroundLatLng": "-89.999,-120", "aroundRadius": 10000},
        {"insideBoundingBox": [[1, 1, -1, -1]]},
        {"insideBoundingBox": [[10, 170, -10, -170]]},
        {"insideBoundingBox": [[1, 1, -1, -1], [90, 180, 89, -180]]},
        {"insidePolygon": [[1, 1, 1, -1, -1, -1, -1, 1]]},
        {"insidePolygon": [[10, 170, 10, -170, -10, -170, -10, 170]]},
        {
            "insideBoundingBox": [[1, 1, -1, -1]],
            "insidePolygon": [[40, 40, 40, 50, 50, 50]],
            "aroundLatLng": "0,0",
            "aroundRadius": 1,
        },
    ]
    rng = random.Random(seed + 1)
    for _ in range(10):
        lat, lng = rng.uniform(-89, 89), rng.uniform(-180, 180)
        shapes.append(
            {
                "aroundLatLng": f"{lat},{lng}",
                "aroundRadius": rng.choice([100000, 1000000, 10000000, "all"]),
            }
        )
    for i, shape in enumerate(shapes):
        query = {
            "query": "anchor" if i % 3 == 1 and i != 1 else "",
            "facets": ["bucket"],
            "hitsPerPage": 37,
            "getRankingInfo": True,
            "attributesToHighlight": [],
            **shape,
        }
        if i % 4 == 2:
            query["filters"] = "bucket:b2"
        if i % 4 == 0:
            query["aroundPrecision"] = 10000
        elif i % 4 == 1:
            query["aroundPrecision"] = [
                {"from": 0, "value": 10},
                {"from": 100000, "value": 1000},
            ]
        yield f"shape-{i}", query
        yield f"shape-{i}-page-2", {**query, "page": 2}


def wait_task(engine, index, task_id):
    deadline = time.monotonic() + 60
    while True:
        task = api(engine.base, f"/1/indexes/{index}/task/{task_id}")
        if task["status"] == "published":
            return
        assert task["status"] not in ("failed", "task_failed"), task
        assert time.monotonic() < deadline, "write task did not publish"
        time.sleep(0.02)


def write_batch(engine, index, requests):
    reply = api(
        engine.base, f"/1/indexes/{index}/batch", "POST", {"requests": requests}
    )
    wait_task(engine, index, reply["taskID"])



def acceleration_evidence(audit_log, use_log):
    """A requested enabled run must prove both successful audit and actual use."""
    def segments(text, message, certified=False):
        found = set()
        for line in re.sub(r"\x1b\[[0-9;]*m", "", text).splitlines():
            if message not in line or (certified and "certified=true" not in line):
                continue
            segment = re.search(r"\bsegment=([0-9a-f]{32})\b", line)
            if segment:
                found.add(segment.group(1))
        return found

    certified = segments(audit_log, "geo coverage audit completed", True)
    used = segments(use_log, "geo certified path used")
    assert used and used <= certified, "enabled oracle missing certification or certified-path use"
    return {"certifiedSegments": sorted(certified), "usedSegments": sorted(used)}


def wait_for_accelerated_probe(engine, index):
    deadline = time.monotonic() + 2
    path = Path(engine.log.name)
    while True:
        before = path.stat().st_size
        api(engine.base, f"/1/indexes/{index}/query", "POST",
            {"insideBoundingBox": [90, 180, -90, -180], "hitsPerPage": 1})
        with path.open("rb") as log:
            audit_log = log.read().decode(errors="replace")
            log.seek(before)
            use_log = log.read().decode(errors="replace")
        try:
            return acceleration_evidence(audit_log, use_log)
        except AssertionError:
            if time.monotonic() >= deadline:
                raise
            time.sleep(.02)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--evidence", type=Path, required=True)
    parser.add_argument("--geo-cell-acceleration", action="store_true")
    parser.add_argument(
        "--negative-control",
        choices=CONTROL_CHECKS,
    )
    args = parser.parse_args()
    args.evidence.mkdir(parents=True, exist_ok=False)
    binary = args.binary.resolve()
    receipt = {
        "binarySha256": hashlib.sha256(binary.read_bytes()).hexdigest(),
        "buildInfo": json.loads(
            subprocess.check_output([str(binary), "build-info", "--json"], text=True)
        ),
        "seeds": [465, 466, 1729],
        "geoCellAcceleration": args.geo_cell_acceleration,
        "queries": [],
    }
    engine = Engine(
        binary,
        args.evidence / "data",
        {
            "FLAPJACK_ENV": "development",
            "FLAPJACK_SNAPSHOT_INTERVAL_SECS": "0",
            "FLAPJACK_ANALYTICS_ENABLED": "false",
            "FLAPJACK_GEO_CELL_ACCELERATION": "1" if args.geo_cell_acceleration else "0",
            "RUST_LOG": "warn,flapjack::query::geo_acceleration=debug,flapjack::query::executor::geo=debug"
                if args.geo_cell_acceleration else "warn",
        },
    )
    injected = False
    try:
        for seed in receipt["seeds"]:
            index = f"geo-oracle-{seed}"
            documents = dataset(seed)
            write_batch(
                engine,
                index,
                [{"action": "addObject", "body": doc} for doc in documents.values()],
            )
            # Public radius 0 is refused by the ruled minimum 1 contract;
            # keep a real rejection guard instead of silently dropping the case.
            code, raw, _ = request(
                engine.base + f"/1/indexes/{index}/query",
                "POST",
                {"aroundLatLng": "0,0", "aroundRadius": 0},
            )
            refusal = json.loads(raw)
            assert code == 400 and "aroundRadius" in refusal.get("message", ""), (code, refusal)
            receipt.setdefault("zeroRadiusRefusals", []).append(index)
            for phase in ["initial", "updated"]:
                if phase == "updated":
                    deleted = list(documents)[::19]
                    changes = []
                    for name in deleted:
                        del documents[name]
                        changes.append(
                            {"action": "deleteObject", "body": {"objectID": name}}
                        )
                    for name in list(documents)[::23]:
                        documents[name] = {
                            **documents[name],
                            "_geoloc": [
                                {"lat": 0, "lng": 179.999999},
                                {"lat": 1 - 1e-10, "lng": 1},
                            ],
                        }
                        changes.append({"action": "addObject", "body": documents[name]})
                    write_batch(engine, index, changes)
                for custom_first in [False, True]:
                    settings_task = api(
                        engine.base,
                        f"/1/indexes/{index}/settings",
                        "PUT",
                        {
                            "searchableAttributes": ["title"],
                            "attributesForFaceting": ["bucket"],
                            "ranking": ["custom", "geo"]
                            if custom_first
                            else ["geo", "custom"],
                            "customRanking": ["asc(rank)"],
                            "paginationLimitedTo": 10000,
                        },
                    )
                    wait_task(engine, index, settings_task["taskID"])
                    if args.geo_cell_acceleration:
                        proof = wait_for_accelerated_probe(engine, index)
                        receipt.setdefault("accelerationProofs", []).append({
                            "index": index, "phase": phase, "customFirst": custom_first, **proof})
                    for name, query in queries(seed):
                        label = f"{seed}/{phase}/custom-first={custom_first}/{name}"
                        matches, automatic = scan(documents, query, custom_first)
                        body = api(
                            engine.base, f"/1/indexes/{index}/query", "POST", query
                        )
                        if (
                            args.negative_control
                            and not injected
                            and len(body["hits"]) >= 2
                            and (
                                args.negative_control != "wrong-radius"
                                or automatic is not None
                            )
                        ):
                            injected = True
                            if args.negative_control == "drop-hit":
                                body["hits"].pop(0)
                            elif args.negative_control == "wrong-order":
                                body["hits"][0], body["hits"][1] = (
                                    body["hits"][1],
                                    body["hits"][0],
                                )
                            elif args.negative_control == "wrong-count":
                                body["nbHits"] -= 1
                            elif args.negative_control == "wrong-distance":
                                body["hits"][0]["_rankingInfo"]["matchedGeoLocation"][
                                    "distance"
                                ] += 1
                            elif args.negative_control == "wrong-facet":
                                body["facets"]["bucket"]["b0"] = 99999
                            else:
                                body["automaticRadius"] = str(automatic + 1)
                        if injected:
                            check = require_control_failure(
                                args.negative_control,
                                lambda: compare(body, matches, automatic, query, label),
                            )
                            receipt["negativeControl"] = {
                                "kind": args.negative_control,
                                "caughtCheck": check,
                                "label": label,
                            }
                            (args.evidence / "receipt.json").write_text(
                                json.dumps(receipt, indent=2) + "\n"
                            )
                            print(f"GREEN {args.negative_control}: caught {check}")
                            return
                        compare(body, matches, automatic, query, label)
                        receipt["queries"].append(
                            {
                                "label": label,
                                "count": len(matches),
                                "automaticRadius": automatic,
                            }
                        )
        assert not args.negative_control, "negative control was not caught"
        (args.evidence / "receipt.json").write_text(
            json.dumps(receipt, indent=2) + "\n"
        )
        print(
            f"GREEN {len(receipt['queries'])} differential queries, seeds {receipt['seeds']}"
        )
    finally:
        engine.close()


if __name__ == "__main__":
    main()
