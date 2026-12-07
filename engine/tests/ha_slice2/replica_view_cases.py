"""HA standard replicas are primary-backed, settings-only derived views."""
import json
import shutil
import time
from step1_probe import api, request, ensure_writer


class ReplicaViewCases:
    def configure_ha_views(self, writer):
        self.assertEqual(self.batch(writer, [
            {'objectID': 'low', 'price': 1, 'category': 'keep'},
            {'objectID': 'high', 'price': 9, 'category': 'keep'},
            {'objectID': 'mid', 'price': 5, 'category': 'other'},
        ])[0], 200)
        code, raw, _ = request(writer.base + '/1/indexes/docs/settings', 'PUT', {
            'replicas': ['price-a', 'price-b'], 'customRanking': ['desc(price)'],
            'attributesForFaceting': ['category'],
        })
        self.assertEqual(code, 200, raw)
        self.wait_settings_published(writer, json.loads(raw)['taskID'])

    def ha_view_family(self, engine):
        return {item['name']: item for item in api(engine.base, '/1/indexes')['items']
                if item['name'] in ('docs', 'price-a', 'price-b')}

    def wait_ha_view_family(self, engine, names, entries):
        deadline = time.monotonic() + 20
        while True:
            family = self.ha_view_family(engine)
            if set(family) == set(names) and all(item['entries'] == entries for item in family.values()):
                break
            self.assertLess(time.monotonic(), deadline, family)
            time.sleep(.03)
        for name, item in family.items():
            if name == 'docs':
                continue
            self.assertEqual(item['primary'], 'docs')
            self.assertNotIn('virtual', item)
            settings = api(engine.base, f'/1/indexes/{name}/settings')
            self.assertEqual(settings['primary'], 'docs')
            self.assertIsNone(settings.get('replicas'))
            self.assertEqual(settings['customRanking'], ['desc(price)'])
        self.assertNotIn('_flapjack_ha_replicas', api(engine.base, '/1/indexes/docs/settings'))
        return family

    def assert_view_hits(self, engine, names, expected):
        for name in names:
            result = api(engine.base, f'/1/indexes/{name}/query', 'POST',
                         {'query': '', 'facets': ['category']})
            self.assertEqual(result['nbHits'], len(expected))
            self.assertEqual([row['objectID'] for row in result['hits']], expected)
            self.assertEqual(result['facets'], {'category': {'keep': len(expected) - 1, 'other': 1}})

    def test_ha_replica_namespace_cannot_steal_primary_or_become_primary(self):
        writer = self.engine()
        self.configure_ha_views(writer)
        before = (self.root / 'data/price-a/settings.json').read_bytes()
        code, raw, _ = self.register(writer, self.registration_body(
            tenant='price-a', identity='would-be-primary'))
        self.assertEqual(code, 409, raw)
        self.assertEqual((self.root / 'data/price-a/settings.json').read_bytes(), before)
        code, raw, _ = self.register(writer, self.registration_body(
            tenant='other', identity='other-primary'))
        self.assertEqual(code, 202, raw)
        self.wait_registered(writer, tenant='other')
        ensure_writer(writer, 'other')
        code, raw, _ = request(writer.base + '/1/indexes/other/batch', 'POST', {
            'requests': [{'action': 'addObject', 'body': {'objectID': 'other-only', 'marker': 'other'}}]})
        self.assertEqual(code, 200, raw)
        self.wait_settings_published(writer, json.loads(raw)['taskID'], tenant='other')
        code, raw, _ = request(writer.base + '/1/indexes/docs/settings', 'PUT', {'replicas': ['other']})
        self.assertIn(code, (400, 409), raw)
        self.assertEqual(api(writer.base, '/1/indexes/other/other-only')['marker'], 'other')
        self.wait_ha_view_family(writer, ['docs', 'price-a', 'price-b'], 3)
        self.assert_view_hits(writer, ['docs', 'price-a', 'price-b'], ['high', 'mid', 'low'])

    def test_ha_replica_views_follow_restore_promote_and_drop(self):
        writer = self.engine()
        follower = self.engine('view-follower', promote=False)
        self.configure_ha_views(writer)
        names = ['docs', 'price-a', 'price-b']
        for engine in [writer, follower]:
            self.wait_ha_view_family(engine, names, 3)
            self.assert_view_hits(engine, names, ['high', 'mid', 'low'])
        api(writer.base, '/1/indexes/docs/snapshot', 'POST', {})
        fresh = self.engine('view-restored', promote=False)
        self.wait_ha_view_family(fresh, names, 3)
        self.assert_view_hits(fresh, names, ['high', 'mid', 'low'])
        for folder in ['data', 'view-follower', 'view-restored']:
            for name in names[1:]:
                self.assertEqual({p.name for p in (self.root / folder / name).iterdir()}, {'settings.json'})
        self.assertEqual(self.promote(follower, 2)[0], 200)
        after = self.batch(follower, [{'objectID': 'after', 'price': 42, 'category': 'keep'}])
        self.assertEqual(after[0], 200, (after[1], self.status(follower)))
        self.wait_settings_published(follower, json.loads(after[1])['taskID'])
        # A superseded writer is deliberately quarantined, even with no dirty
        # suffix. Reopen it through the established rebuild-on-restart path.
        deadline = time.monotonic() + 10
        while self.status(writer)['state'] != 'needs_rebuild':
            self.assertLess(time.monotonic(), deadline, self.status(writer))
            time.sleep(.02)
        writer.process.kill()
        writer.process.wait()
        writer = self.engine('data', promote=False)
        self.wait_ha_view_family(writer, names, 4)
        change = self.metadata_call(follower, 'PUT', 'settings', {'replicas': ['price-a']})
        self.wait_settings_published(follower, change['taskID'])
        for engine, folder in [(follower, 'view-follower'), (writer, 'data'), (fresh, 'view-restored')]:
            # The parent map becomes visible before sidecar cleanup completes.
            # Wait for this settings row's publication on every copy first.
            self.wait_replica_task_published(engine, change['taskID'])
            self.wait_ha_view_family(engine, ['docs', 'price-a'], 4)
            self.assert_view_hits(engine, ['docs', 'price-a'], ['after', 'high', 'mid', 'low'])
            self.assertEqual(request(engine.base + '/1/indexes/price-b/query', 'POST', {'query': ''})[0], 404)
            self.assertFalse((self.root / folder / 'price-b').exists())

    def test_ha_replica_recovery_after_append_builds_views_before_watermark(self):
        gate = self.root / 'replica-recovery-effect'
        writer = self.engine(extra_env={'FLAPJACK_HA_TEST_METADATA_EFFECT_GATE': str(gate)})
        self.assertEqual(self.batch(writer, [
            {'objectID': 'low', 'price': 1, 'category': 'keep'},
            {'objectID': 'high', 'price': 9, 'category': 'keep'},
            {'objectID': 'mid', 'price': 5, 'category': 'other'},
        ])[0], 200)
        gate.with_suffix('.armed').write_text('hold')
        code, raw, _ = request(writer.base + '/1/indexes/docs/settings', 'PUT', {
            'replicas': ['price-a', 'price-b'], 'customRanking': ['desc(price)'],
            'attributesForFaceting': ['category'],
        })
        self.assertEqual(code, 200, raw)
        deadline = time.monotonic() + 10
        while not gate.with_suffix('.reached').exists():
            self.assertLess(time.monotonic(), deadline, 'metadata row never reached pre-effect gate')
            time.sleep(.01)
        row = int(gate.with_suffix('.reached').read_text())
        self.assertLess(int((self.root / 'data/docs/committed_seq').read_text()), row)
        self.assertFalse((self.root / 'data/price-a').exists())
        writer.process.kill()
        writer.process.wait()
        reopened = self.engine('data')
        self.wait_ha_view_family(reopened, ['docs', 'price-a', 'price-b'], 3)
        self.assert_view_hits(reopened, ['docs', 'price-a', 'price-b'], ['high', 'mid', 'low'])
        self.assertGreaterEqual(int((self.root / 'data/docs/committed_seq').read_text()), row)
        fresh = self.engine('view-recovery-restored', promote=False)
        self.wait_ha_view_family(fresh, ['docs', 'price-a', 'price-b'], 3)
        self.assert_view_hits(fresh, ['docs', 'price-a', 'price-b'], ['high', 'mid', 'low'])

    def test_ha_replica_public_settings_read_uses_primary_map(self):
        writer = self.engine()
        self.configure_ha_views(writer)
        sidecar = self.root / 'data/price-a/settings.json'
        derived = json.loads(sidecar.read_text())
        derived['customRanking'] = ['asc(price)']
        sidecar.write_text(json.dumps(derived))
        settings = api(writer.base, '/1/indexes/price-a/settings')
        self.assertEqual(settings['customRanking'], ['desc(price)'])
        self.assert_view_hits(writer, ['price-a'], ['high', 'mid', 'low'])

    def test_ha_replica_views_are_not_physical_storage_inventory(self):
        writer = self.engine()
        self.configure_ha_views(writer)
        code, raw, _ = request(writer.base + '/internal/storage')
        self.assertEqual(code, 200, raw)
        counts = {item['id']: item['doc_count'] for item in json.loads(raw)['tenants']}
        self.assertEqual(counts['docs'], 3)
        self.assertNotIn('price-a', counts)
        self.assertNotIn('price-b', counts)

    def test_ha_replica_orphan_sidecar_never_overrides_canonical_primary(self):
        writer = self.engine()
        self.configure_ha_views(writer)
        sidecar = (self.root / 'data/price-a/settings.json').read_bytes()
        change = self.metadata_call(writer, 'PUT', 'settings', {'replicas': ['price-b']})
        self.wait_settings_published(writer, change['taskID'])
        folder = self.root / 'data/price-a'
        self.assertFalse(folder.exists())
        # A stale derived file is not authority to restore a detached alias.
        folder.mkdir()
        (folder / 'settings.json').write_bytes(sidecar)
        code, raw, _ = request(writer.base + '/1/indexes/price-a/query', 'POST', {'query': ''})
        self.assertEqual(code, 404, raw)
        self.assertNotIn('price-a', self.ha_view_family(writer))
        self.assertEqual(request(writer.base + '/1/indexes/price-a/settings')[0], 404)
        code, raw, _ = self.register(writer, self.registration_body(
            tenant='price-a', identity='orphan-must-not-skip-restore'))
        self.assertEqual(code, 409, raw)
        writer.process.kill()
        writer.process.wait()
        writer = self.engine('data')
        self.assertFalse(folder.exists())
        self.assertEqual(self.contents(writer), {
            'low': {'objectID': 'low', 'price': 1, 'category': 'keep'},
            'high': {'objectID': 'high', 'price': 9, 'category': 'keep'},
            'mid': {'objectID': 'mid', 'price': 5, 'category': 'other'},
        })

    def test_ha_replica_views_materialize_after_live_registration(self):
        writer = self.engine()
        self.configure_ha_views(writer)
        api(writer.base, '/1/indexes/docs/snapshot', 'POST', {})
        target = self.engine('view-live-registration', promote=False,
                             extra_env={'FLAPJACK_HA_INDEX_IDENTITIES': None})
        self.assertEqual(self.ha_view_family(target), {})
        code, raw, _ = self.register(target, self.registration_body())
        self.assertEqual(code, 202, raw)
        self.wait_registered(target)
        self.wait_ha_view_family(target, ['docs', 'price-a', 'price-b'], 3)
        self.assert_view_hits(target, ['docs', 'price-a', 'price-b'], ['high', 'mid', 'low'])
        registry=json.loads((self.root/'view-live-registration'/'.ha-indexes.json').read_text())
        self.assertEqual(set(registry['indexes']),{'docs'})
        primary=self.status(target)
        for name in ['price-a', 'price-b']:
            self.assertEqual({p.name for p in (self.root / 'view-live-registration' / name).iterdir()},
                             {'settings.json'})
            # Status resolves the view owner without creating another HA index.
            view=api(target.base, '/internal/ha/status?tenant_id=' + name)
            for field in ['identity','source_seq','last_applied_slot','role','writable']:
                self.assertEqual(view[field],primary[field])

    def test_ha_replica_views_rebuild_startup_and_leave_with_primary(self):
        writer = self.engine()
        self.configure_ha_views(writer)
        names = ['docs', 'price-a', 'price-b']
        self.wait_ha_view_family(writer, names, 3)
        follower = self.engine('view-remove', promote=False)
        self.wait_ha_view_family(follower, names, 3)
        deadline = time.monotonic() + 15
        while True:
            code, raw, _ = self.remove_registration(follower)
            if code in (200, 404):
                break
            self.assertEqual(code, 503, raw)
            self.assertLess(time.monotonic(), deadline, raw)
            time.sleep(.02)
        for name in names:
            self.assertFalse((self.root / 'view-remove' / name).exists())
        self.wait_ha_view_family(writer, names, 3)
        writer.process.kill()
        writer.process.wait()
        path = self.root / 'data/price-a'
        self.assertEqual({p.name for p in path.iterdir()}, {'settings.json'})
        shutil.rmtree(path)
        restarted = self.engine('data')
        self.wait_ha_view_family(restarted, names, 3)
        self.assert_view_hits(restarted, names, ['high', 'mid', 'low'])
        self.assertEqual(self.retire_until_done(restarted), 200)
        for name in names:
            self.assertFalse((self.root / 'data' / name).exists())
