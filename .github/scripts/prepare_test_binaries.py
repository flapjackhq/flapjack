"""Remove non-runtime symbols from CI programs before nextest transports them."""
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import subprocess
import sys
import time


def prepare_binaries(metadata, target):
    target = Path(target).resolve(strict=True)
    build = metadata["rust-build-meta"]
    if Path(build["target-directory"]).resolve() != target:
        raise ValueError("binary metadata belongs to a different target directory")
    binaries = metadata["rust-binaries"]
    if not isinstance(binaries, dict) or not binaries:
        raise ValueError("test binary inventory is empty")
    requested = [Path(binary["binary-path"]) for binary in binaries.values()]
    for group in build.get("non-test-binaries", {}).values():
        requested.extend(target / binary["path"] for binary in group if binary["kind"] == "bin-exe")
    requested.append(target / "debug/flapjack")
    paths = set()
    # Validate the entire inventory before touching any artifact.
    for requested_path in requested:
        try:
            path = requested_path.resolve(strict=True)
        except OSError as error:
            raise ValueError("a required archive program is missing") from error
        if not path.is_relative_to(target) or not path.is_file() or not os.access(path, os.X_OK):
            raise ValueError("archive program is not executable inside the expected target directory")
        paths.add(path)
    before = sum(path.stat().st_size for path in paths)
    started = time.monotonic()
    with ThreadPoolExecutor(max_workers=min(8, len(paths))) as workers:
        # No compiler settings or loaded code/data change. Test names and panic
        # source locations are runtime data and remain in the programs.
        list(workers.map(lambda path: subprocess.run(["strip", str(path)], check=True), sorted(paths)))
    return {"binaries": len(paths), "before_bytes": before,
            "after_bytes": sum(path.stat().st_size for path in paths),
            "seconds": time.monotonic() - started}


if __name__ == "__main__":
    metadata = json.loads(Path(sys.argv[1]).read_text())
    print(json.dumps(prepare_binaries(metadata, Path("target")), sort_keys=True))
