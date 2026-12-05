"""Immutable artifact selection and existing-driver arguments, without big data."""
import importlib.util
from pathlib import Path
import unittest
import json
import os
import sys
import tempfile
from unittest.mock import patch
spec=importlib.util.spec_from_file_location('fixture',Path(__file__).with_name('large_ha_fixture.py'))
fixture=importlib.util.module_from_spec(spec);spec.loader.exec_module(fixture)

class SelectionTests(unittest.TestCase):
    def artifact(self):
        return {'id':12,'name':fixture.name('replace','T'),'expired':False,'workflow_run':{'id':34}}
    def producer(self):
        return {'id':34,'path':'.github/workflows/large-ha-nightly.yml','head_branch':'main','event':'workflow_dispatch','status':'completed','conclusion':'success','head_sha':'a'*40,'head_repository':{'full_name':'gridl-dev/flapjack_dev'}}
    def test_exact_completed_private_producer_is_selected(self):
        selected=fixture.select([self.artifact()],self.producer(),'replace','gate','','T')
        self.assertEqual(selected['artifact-id'],12)
        self.assertEqual(selected['run-id'],34)
    def test_prepare_never_overwrites_named_fixture(self):
        with self.assertRaisesRegex(ValueError,'already exists'):fixture.select([self.artifact()],self.producer(),'replace','prepare-seed','','T')
        self.assertEqual(fixture.select([],None,'replace','prepare-seed','','T'),{})
    def test_absence_ambiguity_expiry_and_untrusted_producer_are_red(self):
        invalid=[([],self.producer()),([self.artifact(),self.artifact()],self.producer())]
        for field,value in [('path','other.yml'),('head_branch','feature'),('conclusion','failure'),('status','in_progress'),('head_repository',{'full_name':'other/repo'})]:
            run=self.producer();run[field]=value;invalid.append(([self.artifact()],run))
        artifact=self.artifact();artifact['expired']=True;invalid.append(([artifact],self.producer()))
        for artifacts,run in invalid:
            with self.subTest(artifacts=artifacts,run=run),self.assertRaises(ValueError):fixture.select(artifacts,run,'replace','gate','','T')
    def test_explicit_run_cannot_select_another_producer(self):
        with self.assertRaises(ValueError):fixture.select([self.artifact()],self.producer(),'replace','gate','35','T')
    def test_cli_selects_and_emits_the_exact_profile_name(self):
        for profile in ('T','L'):
            with self.subTest(profile=profile),tempfile.TemporaryDirectory()as root:
                output=Path(root)/'output'
                artifact=dict(self.artifact(),name=fixture.name('replace',profile))
                with patch.object(sys,'argv',['fixture','select','--scenario','replace','--fixture-profile',profile]), \
                     patch.dict(os.environ,{'GITHUB_OUTPUT':str(output)}), \
                     patch.object(fixture,'api',side_effect=[{'total_count':1,'artifacts':[artifact]},self.producer()])as api:
                    self.assertEqual(fixture.main(),0)
                    self.assertEqual(api.call_args_list[0].args[0],
                        'actions/artifacts?name=large-ha-product-seed-v2-replace-'+profile+'&per_page=100')
                    self.assertIn('artifact-name=large-ha-product-seed-v2-replace-'+profile,output.read_text())

    def test_profiles_cannot_select_each_others_or_the_old_seed(self):
        self.assertEqual(fixture.name('replace','T'),'large-ha-product-seed-v2-replace-T')
        self.assertEqual(fixture.name('replace','L'),'large-ha-product-seed-v2-replace-L')
        for name in [fixture.name('replace','L'),'large-ha-fixed-seed-v1-replace']:
            artifact=dict(self.artifact(),name=name)
            with self.subTest(name=name),self.assertRaises(ValueError):
                fixture.select([artifact],self.producer(),'replace','gate','','T')
        with self.assertRaises(ValueError):fixture.name('replace','unknown')

    def test_commands_are_accepted_by_the_actual_driver_parser(self):
        from large_ha_nightly_test import HardSeedInputTests
        for profile in ('T','L'):
            for operation in ('prepare-seed','gate'):
                command=fixture.command('release/flapjack','/tmp/fixture','/tmp/result','replace',operation,3400,profile)
                args=HardSeedInputTests().parse(*command[6:])
                self.assertEqual(args.fixture,profile)
                self.assertEqual(args.memory_mib,3400)
                self.assertTrue(args.isolate)
                self.assertEqual(args.captures,20)
                self.assertEqual(args.prepare_seed if operation=='prepare-seed'else args.seed_fixture,Path('/tmp/fixture'))

    def test_each_profile_uses_the_existing_cap_and_all_measurement_bars(self):
        for profile in ('T','L'):
            for operation in ('prepare-seed','gate'):
                command=fixture.command('engine/release/flapjack','/tmp/fixture','/tmp/result','replace',operation,3400,profile)
                self.assertEqual(command[command.index('--fixture')+1],profile)
                argument='--prepare-seed' if operation=='prepare-seed' else '--seed-fixture'
                self.assertEqual(command[command.index(argument)+1],'/tmp/fixture')
                self.assertEqual(command[command.index('--memory-mib')+1],'3400')
                self.assertEqual(command[command.index('--captures')+1],'20')
                self.assertIn('--isolate',command)
                self.assertEqual(command[:3],['timeout','--kill-after=30s','10800s'])
        for cap in (1500,4000):
            with self.assertRaises(ValueError):fixture.command('binary','fixture','result','replace','gate',cap,'T')

if __name__=='__main__':unittest.main()
