"""Published predecessor verification must finish before a byte is executed."""
import hashlib
import importlib.util
import io
import json
from pathlib import Path
import tarfile
import tempfile
import unittest
from unittest.mock import patch

PATH=Path(__file__).with_name('verify_first_hop_predecessor.py')


class PublishedFirstHop(unittest.TestCase):
    def module(self):
        spec=importlib.util.spec_from_file_location('first_hop_predecessor',PATH)
        module=importlib.util.module_from_spec(spec);spec.loader.exec_module(module)
        return module

    def fixture(self, root, member='./flapjack'):
        marker=root/'executed'
        build=dict(schemaVersion=1,version='1.0.36',revision='fab7c36d041e137114d58535d8a7695b05ae8773',revisionKnown=True,
                   profile='release',target='x86_64-unknown-linux-musl')
        payload=('#!/usr/bin/env python3\nimport json\nfrom pathlib import Path\n'+
                 f'Path({str(marker)!r}).touch()\nprint(json.dumps({build!r}))\n').encode()
        archive=root/'flapjack-x86_64-unknown-linux-musl.tar.gz'
        with tarfile.open(archive,'w:gz') as tar:
            directory=tarfile.TarInfo('.');directory.type=tarfile.DIRTYPE;tar.addfile(directory)
            binary=tarfile.TarInfo(member);binary.size=len(payload);binary.mode=0o755;tar.addfile(binary,io.BytesIO(payload))
        artifact=dict(file=archive.name,target=build['target'],profile='release',sha256=hashlib.sha256(archive.read_bytes()).hexdigest(),binarySha256=hashlib.sha256(payload).hexdigest())
        manifest=root/'flapjack-x86_64-unknown-linux-musl.manifest.json'
        manifest.write_text(json.dumps(dict(schemaVersion=2,artifact=artifact,build=build,compatibility={})))
        Path(str(archive)+'.sha256').write_text(artifact['sha256']+'  '+archive.name+'\n')
        expected=dict(version=build['version'],revision=build['revision'],target=build['target'],archive_sha256=artifact['sha256'],manifest_sha256=hashlib.sha256(manifest.read_bytes()).hexdigest())
        return marker,archive,manifest,expected

    def test_valid_published_tuple_uses_the_existing_runtime_owner(self):
        module=self.module()
        with tempfile.TemporaryDirectory() as directory:
            root=Path(directory);marker,archive,manifest,expected=self.fixture(root)
            result=module.verify(root,root/'runtime',expected)
            self.assertTrue(marker.exists());self.assertEqual(result['build']['revision'],expected['revision'])
            self.assertEqual(result['archiveSha256'],expected['archive_sha256'])

    def test_corrupt_archive_and_wrong_source_are_refused_before_execution(self):
        module=self.module()
        for fault in ('archive','manifest','revision','sidecar'):
            with self.subTest(fault=fault),tempfile.TemporaryDirectory() as directory:
                root=Path(directory);marker,archive,manifest,expected=self.fixture(root)
                if fault=='archive':archive.write_bytes(archive.read_bytes()+b'changed')
                elif fault=='manifest':manifest.write_bytes(manifest.read_bytes()+b'\n')
                elif fault=='sidecar':Path(str(archive)+'.sha256').write_text('0'*64+'  '+archive.name+'\n')
                else:
                    data=json.loads(manifest.read_text());data['build']['revision']='a'*40;manifest.write_text(json.dumps(data));expected['manifest_sha256']=hashlib.sha256(manifest.read_bytes()).hexdigest()
                with self.assertRaises((ValueError,SystemExit)):module.verify(root,root/'runtime',expected)
                self.assertFalse(marker.exists())

    def test_binary_digest_is_checked_before_build_identity_execution(self):
        module=self.module()
        with tempfile.TemporaryDirectory() as directory:
            root=Path(directory);marker,archive,manifest,expected=self.fixture(root)
            data=json.loads(manifest.read_text());data['artifact']['binarySha256']='0'*64;manifest.write_text(json.dumps(data));expected['manifest_sha256']=hashlib.sha256(manifest.read_bytes()).hexdigest()
            with self.assertRaises((ValueError,SystemExit)):module.verify(root,root/'runtime',expected)
            self.assertFalse(marker.exists())

    def test_existing_extractor_refuses_an_escaping_archive(self):
        module=self.module()
        with tempfile.TemporaryDirectory() as directory:
            root=Path(directory);marker,archive,manifest,expected=self.fixture(root,'../outside')
            with self.assertRaises((ValueError,SystemExit)):module.verify(root,root/'runtime',expected)
            self.assertFalse((root.parent/'outside').exists());self.assertFalse(marker.exists())

    def test_cli_defaults_use_the_real_published_coordinates(self):
        # Fake archive bytes isolate the default policy coordinates; the other
        # controls exercise real hashing, extraction and execution ordering.
        module=self.module()
        with tempfile.TemporaryDirectory()as directory:
            root=Path(directory);marker,archive,manifest,_=self.fixture(root)
            archive_pin='d16a775050ebf4cd1e27d713d4199f2f891373d5575cb5f910c4a52d9ae3fa68'
            manifest_pin='055c679dee6c1ad74e90964205f8e5e56ad849c9c2a85c27da8c8757e43e46d7'
            value=json.loads(manifest.read_text());value['artifact']['sha256']=archive_pin
            manifest.write_text(json.dumps(value));Path(str(archive)+'.sha256').write_text(archive_pin+'  '+archive.name+'\n')
            native_digest=module.digest
            def published_digest(path):
                if path==archive:return archive_pin
                if path==manifest:return manifest_pin
                return native_digest(path)
            with patch.object(module,'digest',side_effect=published_digest):
                self.assertEqual(module.main([str(root),str(root/'runtime')]),0)
            self.assertTrue(marker.exists())


if __name__=='__main__':unittest.main()
