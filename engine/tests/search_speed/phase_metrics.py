"""Deltas of existing search metrics; inclusive timers are never added together."""
import json
import math
import re

HISTOGRAMS = {
    'flapjack_query_phase_seconds', 'flapjack_rank_wait_seconds',
    'flapjack_search_pre_executor_seconds', 'flapjack_search_second_run_seconds',
    'flapjack_search_variant_seconds',
}
COUNTERS = {
    'flapjack_ranking_route_total', 'flapjack_search_stop',
    'flapjack_search_collector_fallback_total',
    'flapjack_search_second_run_total', 'flapjack_search_second_run_gate_total',
    'flapjack_search_count_fallbacks', 'flapjack_tagged_word_todays_path_searches',
    'flapjack_tagged_word_searches', 'flapjack_tagged_several_word_searches',
    'flapjack_search_walked_records', 'flapjack_search_walk_rounds',
    'flapjack_search_second_run_variants_sum', 'flapjack_search_second_run_variants_count',
}
LINE = re.compile(r'^([a-zA-Z_:][a-zA-Z0-9_:]*)(?:\{(.*)\})?\s+(\S+)(?:\s+\d+)?$')
LABEL = re.compile(r'([a-zA-Z_][a-zA-Z0-9_]*)="((?:\\.|[^"\\])*)"')


def selected(name):
    return name in COUNTERS or any(name == family + suffix
                                   for family in HISTOGRAMS for suffix in ('_sum', '_count'))


def parse_snapshot(text):
    result = {}
    for line in text.splitlines():
        if not line or line.startswith('#'):
            continue
        match = LINE.fullmatch(line)
        if not match:
            raise ValueError('malformed metrics sample')
        name, raw_labels, raw_value = match.groups()
        if not selected(name):
            continue
        labels, at = {}, 0
        for label in LABEL.finditer(raw_labels or ''):
            separator = raw_labels[at:label.start()].strip()
            if (at == 0 and separator) or (at != 0 and separator != ','):
                raise ValueError('malformed metric labels')
            key, value = label.groups()
            if key in labels:
                raise ValueError('duplicate metric label')
            labels[key] = json.loads('"' + value + '"')
            at = label.end()
        if (raw_labels or '')[at:].strip() not in ('', ','):
            raise ValueError('malformed metric labels')
        value = float(raw_value)
        if not math.isfinite(value) or value < 0:
            raise ValueError('non-finite or negative search metric')
        if (name in COUNTERS or name.endswith('_count')) and not value.is_integer():
            raise ValueError('non-integral search counter')
        key = name, tuple(sorted(labels.items()))
        if key in result:
            raise ValueError('duplicate metrics series')
        result[key] = value
    return result


def delta(before, after):
    result = {}
    for key in before.keys() | after.keys():
        if key not in after or after[key] < before.get(key, 0):
            raise ValueError('search metric disappeared or reset')
        result[key] = after[key] - before.get(key, 0)
    return result


class PhaseRows:
    def __init__(self, rows):
        self.rows = rows
        self.totals = {}

    def add(self, kind, size, before, after, requests):
        changes = delta(before, after)
        count, totals = self.totals.setdefault((kind, size), [0, {}])
        for key, value in changes.items():
            totals[key] = math.fsum((totals.get(key, 0), value))
        self.totals[kind, size][0] = count + requests
        self.rows.setdefault(kind, {})[size] = self.summary(count + requests, totals)

    @staticmethod
    def summary(requests, totals):
        phases, counters = [], []
        for (name, label_pairs), value in sorted(totals.items()):
            labels = dict(label_pairs)
            if name in COUNTERS:
                counters.append(dict(metric=name, labels=labels, count=int(value)))
            elif name.endswith('_sum'):
                family = name[:-4]
                count = totals.get((family + '_count', label_pairs))
                if count is None or count != int(count):
                    raise ValueError('missing or non-integral phase observation count')
                if count == 0 and value != 0:
                    raise ValueError('phase time without an observation')
                phases.append(dict(metric=family, labels=labels, seconds=value,
                                   observations=int(count), observed=count > 0,
                                   mean_ms_per_request=value * 1000 / requests if count else None,
                                   mean_ms_per_observation=value * 1000 / count if count else None))
            elif (name[:-6] + '_sum', label_pairs) not in totals:
                raise ValueError('missing phase seconds sum')
        return dict(requests=requests, phases=phases, counters=counters,
                    timing_observed=any(p['observed'] for p in phases))


def render(rows):
    lines = ['\nPhase totals divided by observed HTTP requests (inclusive/parallel phases overlap; do not add).',
             '| Shape | Size | Metric / labels | Observations | Mean ms / request |',
             '| --- | --- | --- | ---: | ---: |']
    for kind, sizes in rows.items():
        for size, row in sizes.items():
            if not row['phases']:
                lines.append(f'| {kind} | {size} | no timing phase observed | 0 | not observed |')
            for phase in row['phases']:
                mean = phase['mean_ms_per_request']
                value = 'not observed' if mean is None else f'{mean:.3f}'
                lines.append(f'| {kind} | {size} | {phase["metric"]} {json.dumps(phase["labels"],sort_keys=True)} | {phase["observations"]} | {value} |')
            for counter in row['counters']:
                lines.append(f'| {kind} | {size} | {counter["metric"]} {json.dumps(counter["labels"],sort_keys=True)} delta={counter["count"]:g} | count | n/a |')
    return '\n'.join(lines)
