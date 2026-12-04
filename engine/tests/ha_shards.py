"""Complete balanced shards, with the measured heavy fixture on runner one."""
import re


def select_tests(names, shard=None):
    names = list(names)
    if shard is None:
        return names
    match = re.fullmatch(r"([1-9][0-9]*)/([1-9][0-9]*)", shard)
    if match is None:
        raise ValueError("shard must be INDEX/COUNT with 1 <= INDEX <= COUNT")
    index, count = map(int, match.groups())
    if index > count:
        raise ValueError("shard index exceeds count")
    heavy = 'test_ha_task_split_across_log_objects_is_not_published_from_a_prefix'
    if heavy in names:
        names.remove(heavy)
        names.insert(0, heavy)
    return names[index - 1::count]
