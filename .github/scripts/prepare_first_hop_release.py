"""Attest the exact musl archive consumed by the release publisher before proof."""
import json
from pathlib import Path
import sys
from verify_first_hop_predecessor import digest, runtime_owner


def prepare(directory, output, source):
    runtime = runtime_owner()
    name = 'flapjack-x86_64-unknown-linux-musl'
    manifest_path = directory / (name + '.manifest.json')
    manifest_sha = digest(manifest_path)
    manifest = runtime.load_manifest(manifest_path)
    build, artifact = manifest['build'], manifest['artifact']
    if (build.get('revision') != source or build.get('revisionKnown') is not True
            or build.get('profile') != 'release' or artifact.get('profile') != 'release'
            or build.get('target') != 'x86_64-unknown-linux-musl'
            or artifact.get('target') != build['target'] or artifact.get('file') != name + '.tar.gz'):
        raise ValueError('release archive source, profile or target differs')
    archive = directory / artifact['file']
    archive_sha = digest(archive)
    if archive_sha != artifact['sha256']:
        raise ValueError('release archive digest differs')
    output.mkdir(exist_ok=False)
    runtime.extract(archive, output)
    binary = output / 'flapjack'
    binary_sha = digest(binary)
    if binary_sha != artifact['binarySha256']:
        raise ValueError('release binary digest differs')
    runtime.attest(binary, manifest_path)
    return dict(archiveSha256=archive_sha, manifestSha256=manifest_sha, binarySha256=binary_sha, build=build)


if __name__ == '__main__':
    print(json.dumps(prepare(Path(sys.argv[1]), Path(sys.argv[2]), sys.argv[3]), sort_keys=True))
