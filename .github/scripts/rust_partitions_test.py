"""A complete nextest plan cannot omit or repeat a hash partition."""
import json
import unittest
from rust_partitions import partition_plan

class RustPartitions(unittest.TestCase):
    def test_complete_plans_preserve_every_partition(self):
        for count in (1, 4, 8, 12):
            parts = list(range(1, count + 1))
            self.assertEqual(partition_plan(json.dumps(parts)), {"partitions": parts, "count": count})

    def test_missing_repeated_reordered_or_noninteger_partitions_are_refused(self):
        for value in ([], [1,1], [1,3], [2,1], [0], [-1], [True], [1.0], ["1"], {}, None):
            with self.subTest(value=value), self.assertRaises(ValueError):
                partition_plan(json.dumps(value))
        with self.assertRaises(ValueError):
            partition_plan("not json")

if __name__ == "__main__":
    unittest.main()
