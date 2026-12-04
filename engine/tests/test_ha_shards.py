"""Every HTTP protocol test must execute exactly once across the HA shards."""
import unittest
from ha_shards import select_tests


class HaShards(unittest.TestCase):
    def test_split_prefix_fixture_keeps_measured_runner_as_cases_are_added(self):
        heavy = 'test_ha_task_split_across_log_objects_is_not_published_from_a_prefix'
        for added in range(12):
            names = sorted([heavy, *[f'test_protocol_{i:03}' for i in range(206)],
                            *[f'test_added_{i:03}' for i in range(added)]])
            shards = [select_tests(names, f'{i}/8') for i in range(1, 9)]
            self.assertIn(heavy, shards[0])
            self.assertEqual(sorted(n for shard in shards for n in shard), names)
            self.assertLessEqual(max(map(len, shards)) - min(map(len, shards)), 1)

    def test_complete_disjoint_balanced_and_repeatable(self):
        names = [f"test_protocol_{i:03}" for i in range(207)]
        for count in (1, 4, 6, 8):
            shards = [select_tests(names, f"{i}/{count}") for i in range(1, count + 1)]
            self.assertEqual(sorted(n for shard in shards for n in shard), names)
            self.assertEqual(len({n for shard in shards for n in shard}), len(names))
            self.assertLessEqual(max(map(len, shards)) - min(map(len, shards)), 1)
            self.assertEqual(shards, [select_tests(names, f"{i}/{count}") for i in range(1, count + 1)])

    def test_unsharded_preserves_the_requested_order(self):
        names = ["test_z", "test_a"]
        self.assertEqual(select_tests(names, None), names)

    def test_invalid_shard_never_silently_selects_zero_tests(self):
        for shard in ("", "0/4", "5/4", "1/0", "1/-2", "oops", "1/2/3", "1.5/4"):
            with self.subTest(shard=shard), self.assertRaises(ValueError):
                select_tests(["test_a", "test_b"], shard)


if __name__ == "__main__":
    unittest.main()
