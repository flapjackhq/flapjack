#!/usr/bin/env python3
"""Report release artifacts the fenced hop does not execute, from release.yml."""
import os
from pathlib import Path
import re


EXECUTED_TARGET = "x86_64-unknown-linux-musl"


def uncovered_artifacts(release):
    # These workflow fields are deliberately literal. A dynamic value must be
    # supported here before it can silently change the published inventory.
    targets = set(re.findall(r"(?m)^\s*- target: (\S+)\s*$", release))
    if not targets or not all(re.fullmatch(r"[a-z0-9_-]+", target) for target in targets):
        raise ValueError("release target inventory is absent or no longer literal")
    artifacts = {
        f"flapjack-{target}.{'zip' if 'windows' in target else 'tar.gz'}"
        for target in targets if target != EXECUTED_TARGET
    }
    image_steps = re.split(r"(?m)^      - ", release)
    platforms = set()
    for step in image_steps:
        if not re.search(r"uses: docker/build-push-action@", step):
            continue
        values = re.findall(r"(?m)^\s+platforms: (.+)$", step)
        if len(values) != 1:
            raise ValueError("release image has no literal platform inventory")
        for platform in values[0].split(','):
            platform = platform.strip()
            if not re.fullmatch(r"[a-z0-9_-]+/[a-z0-9_/-]+", platform):
                raise ValueError("release image platform is no longer literal")
            platforms.add(platform)
    if not platforms:
        raise ValueError("release image inventory is absent")
    return sorted(artifacts) + [f"Docker image {platform}" for platform in sorted(platforms)]


def main():
    root = Path(os.environ.get("GITHUB_WORKSPACE", Path(__file__).resolve().parents[2]))
    artifacts = uncovered_artifacts((root / '.github/workflows/release.yml').read_text())
    print(f"Fenced proof coverage: ordinary CI runs its normal server build; the release hop runs flapjack-{EXECUTED_TARGET}.tar.gz.")
    print("The release hop does not execute these released artifacts:")
    for artifact in artifacts:
        print(f"- {artifact}")
    print("A passing hop does not certify fencing on these artifacts. ARM musl retains its separate compatibility gate; images are separate glibc builds.")


if __name__ == '__main__':
    main()
