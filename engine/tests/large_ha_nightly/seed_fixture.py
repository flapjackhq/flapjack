"""Retain one immutable local-store seed; never rewrite HA objects or certificates."""
import hashlib
import http.client
import json
from pathlib import Path, PurePosixPath
import shutil
import tarfile
from active_bytes import referenced_files
from urllib.parse import quote, urlencode, urlsplit
from urllib.request import urlopen
from xml.etree import ElementTree as ET

PRODUCT_FIXTURES = json.loads(Path(__file__).with_name('product_fixtures.json').read_text())


def require_product_metadata(metadata):
    profile = PRODUCT_FIXTURES['profiles'].get(metadata.get('fixture'))
    if profile is None:
        raise ValueError('unknown product fixture profile')
    if metadata.get('recordJsonBytes') != {'min': profile['recordBytes'], 'max': profile['recordBytes']}:
        raise ValueError('record JSON sizes differ from the selected product fixture')
    if profile['recordBytes'] > PRODUCT_FIXTURES['recordLimitBytes']:
        raise ValueError('fixture exceeds default record limit')
    if metadata.get('productionDefaults') != {'recordLimitOverride': False, 'mergeOverride': False}:
        raise ValueError('product fixture requires default record and merge controls')
    if metadata.get('settings') != PRODUCT_FIXTURES['settings']:
        raise ValueError('product fixture requires its searchable and facet settings')


def digest(path):
    result = hashlib.sha256()
    with Path(path).open('rb') as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b''):
            result.update(chunk)
    return result.hexdigest()


def object_keys(store):
    token = None
    while True:
        query = {'list-type': '2', 'prefix': store.run_prefix + '/'}
        if token:
            query['continuation-token'] = token
        code, body, _ = store.request('/' + store.bucket + '?' + urlencode(query))
        if code != 200:
            raise RuntimeError('seed object listing failed')
        root = ET.fromstring(body)
        # SeaweedFS and S3 may include the default XML namespace.
        yield from (node.text for node in root.findall('.//{*}Contents/{*}Key'))
        if root.findtext('{*}IsTruncated') != 'true':
            return
        token = root.findtext('{*}NextContinuationToken')
        if not token:
            raise ValueError('truncated seed listing has no continuation token')


def snapshot_shape(path):
    """Inspect the captured generation, without extracting or modifying its files."""
    files = {}
    metadata = None
    committed = '0'
    with tarfile.open(path, mode='r|gz') as archive:
        for member in archive:
            name = PurePosixPath(member.name)
            if name.is_absolute() or '..' in name.parts:
                raise ValueError('invalid snapshot member path')
            if not member.isfile():
                continue
            name = name.as_posix()
            if name in files:
                raise ValueError('duplicate snapshot member')
            files[name] = member.size
            if name == 'meta.json':
                metadata = json.load(archive.extractfile(member))
            elif name == 'committed_seq':
                committed = archive.extractfile(member).read().decode().strip()
    if metadata is None:
        raise ValueError('snapshot has no published Tantivy metadata')
    try:
        size = sum(files[name] for name in referenced_files(metadata))
    except KeyError as error:
        raise ValueError('snapshot lacks a published segment component') from error
    return {'segments': len(metadata['segments']), 'selectedBytes': size, 'committedSeq': committed,
            'docstoreBlockBytes': metadata.get('index_settings', {}).get('docstore_blocksize')}


def require_product_shape(shape):
    if shape['segments'] < 1 or shape['selectedBytes'] < 3 * 1024**3:
        raise ValueError('product seed needs a published segment and 3 GiB active bytes')


def retain_seed(directory, store, metadata):
    if store.real_s3:
        raise ValueError('fixed seed fixtures are local-store only')
    require_product_shape(metadata['diskShape'])
    require_product_metadata(metadata)
    directory = Path(directory)
    directory.mkdir(parents=True, exist_ok=False)
    try:
        objects = directory / 'objects'
        objects.mkdir()
        entries = []
        for number, key in enumerate(sorted(object_keys(store))):
            path = objects / str(number)
            url = store.endpoint + '/' + quote(store.bucket) + '/' + quote(key, safe='/')
            with urlopen(url, timeout=1800) as source, path.open('wb') as target:
                shutil.copyfileobj(source, target, length=1024 * 1024)
            entries.append({'key': key, 'file': str(number), 'bytes': path.stat().st_size,
                            'sha256': digest(path)})
        if not entries or metadata['snapshotKey'] not in {entry['key'] for entry in entries}:
            raise ValueError('seed snapshot is missing from retained objects')
        snapshot = next(entry for entry in entries if entry['key'] == metadata['snapshotKey'])
        shape = snapshot_shape(objects / snapshot['file'])
        require_product_shape(shape)
        metadata = {**metadata, 'diskShape': shape, 'snapshotSha256': snapshot['sha256']}
        manifest = {'version': 2, 'bucket': store.bucket, 'runPrefix': store.run_prefix,
                    'metadata': metadata, 'objects': entries}
        path = directory / 'manifest.json'
        path.write_text(json.dumps(manifest, sort_keys=True, indent=2) + '\n')
        checksum = digest(path)
        (directory / 'SHA256').write_text(checksum + '\n')
        return {**metadata, 'fixtureSha256': checksum,
                'objectBytes': sum(entry['bytes'] for entry in entries)}
    except BaseException:
        # An incomplete fixture cannot be selected accidentally on a later run.
        shutil.rmtree(directory)
        raise


def read_seed(directory):
    directory = Path(directory)
    if digest(directory / 'manifest.json') != (directory / 'SHA256').read_text().strip():
        raise ValueError('seed manifest checksum mismatch')
    manifest = json.loads((directory / 'manifest.json').read_text())
    if manifest['version'] != 2:
        raise ValueError('unknown seed fixture version')
    require_product_shape(manifest['metadata']['diskShape'])
    require_product_metadata(manifest['metadata'])
    entries = manifest['objects']
    if not entries or len({entry['key'] for entry in entries}) != len(entries):
        raise ValueError('empty or duplicate seed objects')
    if manifest['metadata']['snapshotKey'] not in {entry['key'] for entry in entries}:
        raise ValueError('seed snapshot is missing from retained objects')
    for entry in entries:
        if not entry['file'].isdigit():
            raise ValueError('invalid seed object file')
        path = directory / 'objects' / entry['file']
        if path.stat().st_size != entry['bytes'] or digest(path) != entry['sha256']:
            raise ValueError('seed object checksum mismatch')
        if not entry['key'].startswith(manifest['runPrefix'] + '/'):
            raise ValueError('seed object is outside its retained prefix')
    return manifest


def restore_seed(directory, store, scenario, fixture):
    if store.real_s3:
        raise ValueError('fixed seed fixtures are local-store only')
    manifest = read_seed(directory)
    if manifest['metadata']['scenario'] != scenario:
        raise ValueError('seed scenario differs from the measured scenario')
    if manifest['metadata']['fixture'] != fixture:
        raise ValueError('seed profile differs from the measured fixture')
    # This is a newly created disposable store, with no engine attached yet.
    # Preserve the original bucket, object names and bytes verbatim.
    store.bucket = manifest['bucket']
    store.run_prefix = manifest['runPrefix']
    store.case('gate')
    endpoint = urlsplit(store.endpoint)
    for entry in manifest['objects']:
        path = Path(directory) / 'objects' / entry['file']
        route = '/' + quote(store.bucket) + '/' + quote(entry['key'], safe='/')
        connection = http.client.HTTPConnection(endpoint.hostname, endpoint.port, timeout=1800)
        try:
            with path.open('rb') as body:
                connection.request('PUT', route, body=body,
                                   headers={'Content-Length': str(entry['bytes'])})
                response = connection.getresponse()
                response.read()
                if response.status != 200:
                    raise RuntimeError('seed object restore failed')
        finally:
            connection.close()
    return manifest['metadata'], digest(Path(directory) / 'manifest.json')
