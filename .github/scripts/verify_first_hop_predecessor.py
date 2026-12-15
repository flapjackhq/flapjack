#!/usr/bin/env python3
"""Verify published 1.0.36 before executing it in the bounded first-hop proof."""
import argparse
import hashlib
import importlib.machinery
import importlib.util
import json
from pathlib import Path

PUBLISHED_36 = dict(version='1.0.36',revision='fab7c36d041e137114d58535d8a7695b05ae8773',
                    target='x86_64-unknown-linux-musl',
                    archive_sha256='d16a775050ebf4cd1e27d713d4199f2f891373d5575cb5f910c4a52d9ae3fa68',
                    manifest_sha256='055c679dee6c1ad74e90964205f8e5e56ad849c9c2a85c27da8c8757e43e46d7')


def digest(path):
    if path.is_symlink() or not path.is_file():
        raise ValueError('published input must be a regular file')
    result=hashlib.sha256()
    with path.open('rb') as stream:
        for data in iter(lambda:stream.read(1024*1024),b''):result.update(data)
    return result.hexdigest()


def runtime_owner():
    owner=Path(__file__).resolve().parents[2]/'engine/package/release_artifact_runtime_gate'
    loader=importlib.machinery.SourceFileLoader('first_hop_runtime_owner',str(owner))
    spec=importlib.util.spec_from_loader(loader.name,loader)
    runtime=importlib.util.module_from_spec(spec);loader.exec_module(runtime)
    return runtime


def verify(directory, output, expected=None):
    expected=PUBLISHED_36 if expected is None else expected
    runtime=runtime_owner()
    name='flapjack-'+expected['target']
    manifest_path=directory/(name+'.manifest.json');archive=directory/(name+'.tar.gz')
    if digest(manifest_path)!=expected['manifest_sha256'] or digest(archive)!=expected['archive_sha256']:
        raise ValueError('published archive or manifest digest differs')
    manifest=runtime.load_manifest(manifest_path);artifact=manifest['artifact'];build=manifest['build']
    if (any(build.get(k)!=expected[k] for k in ('version','revision','target'))
            or build.get('revisionKnown') is not True or build.get('profile')!='release'
            or artifact.get('target')!=expected['target'] or artifact.get('profile')!='release'
            or artifact.get('file')!=archive.name or artifact.get('sha256')!=expected['archive_sha256']):
        raise ValueError('published version, source, target or profile differs')
    sidecar=Path(str(archive)+'.sha256').read_text().split()
    if sidecar!=[expected['archive_sha256'],archive.name]:
        raise ValueError('published checksum sidecar differs')
    output.mkdir(parents=True,exist_ok=False)
    runtime.extract(archive,output)
    binary=output/'flapjack';binary_digest=digest(binary)
    if binary_digest!=artifact.get('binarySha256'):
        raise ValueError('published executable digest differs')
    runtime.attest(binary,manifest_path)
    return dict(build=build,archiveSha256=expected['archive_sha256'],manifestSha256=expected['manifest_sha256'],binarySha256=binary_digest)


def main(argv=None):
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument('directory',type=Path);parser.add_argument('output',type=Path)
    args=parser.parse_args(argv);print(json.dumps(verify(args.directory,args.output),sort_keys=True))
    return 0


if __name__=='__main__':
    raise SystemExit(main())
