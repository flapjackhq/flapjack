"""Measure one published Tantivy segment generation, excluding staging and oplogs."""
import json
from pathlib import Path
import stat
import sys


# Flapjack's indexed/stored/fast schema uses these Tantivy 0.26 components.
# A delete component exists only when the published segment has delete metadata.
COMPONENTS = ("idx", "pos", "fast", "fieldnorm", "term", "store")


def referenced_files(metadata):
    for segment in metadata["segments"]:
        segment_id = segment["segment_id"].replace("-", "")
        if len(segment_id) != 32 or any(c not in "0123456789abcdef" for c in segment_id):
            raise ValueError("invalid published Tantivy segment id")
        for extension in COMPONENTS:
            yield f"{segment_id}.{extension}"
        deletes = segment.get("deletes")
        if deletes is not None:
            yield f"{segment_id}.{int(deletes['opstamp'])}.del"


def active_bytes(directory, attempts=32):
    directory = Path(directory)
    metadata_path = directory / "meta.json"
    for _ in range(attempts):
        before = metadata_path.read_bytes()
        files = referenced_files(json.loads(before))
        try:
            total = 0
            for name in files:
                path = directory / name
                info = path.stat()
                if not stat.S_ISREG(info.st_mode):
                    raise ValueError(f"published segment component is not a file: {path}")
                total += info.st_size
        except FileNotFoundError:
            # Retirement is only an explanation if publication actually moved.
            # A missing file still referenced by this generation is an error.
            if metadata_path.read_bytes() == before:
                raise
            continue
        if metadata_path.read_bytes() == before:
            return total
    raise RuntimeError("Tantivy metadata kept changing; active bytes were not measured")


if __name__ == "__main__":
    print(active_bytes(sys.argv[1]))
