"""Fail-closed census of literal and provider-expanded Rust router declarations."""
import json,re
from pathlib import Path

def _without_comments(source):
    result=[];i=0
    while i<len(source):
        if source[i]=='"':
            start=i;i+=1
            while i<len(source):
                if source[i]=='\\':i+=2;continue
                if source[i]=='"':i+=1;break
                i+=1
            result.append(source[start:i]);continue
        if source.startswith('//',i):
            stop=source.find('\n',i);i=len(source) if stop<0 else stop;continue
        if source.startswith('/*',i):
            depth=1;i+=2
            while depth:
                if source.startswith('/*',i):depth+=1;i+=2
                elif source.startswith('*/',i):depth-=1;i+=2
                else:i+=1
                if i>=len(source) and depth:raise ValueError('unterminated comment')
            continue
        result.append(source[i]);i+=1
    return ''.join(result)

def _arguments(source,start):
    depth=0;i=start;parts=[];last=start;quoted=False
    while i<len(source):
        c=source[i]
        if quoted:
            if c=='\\':i+=2;continue
            if c=='"':quoted=False
        elif c=='"':quoted=True
        elif c in '([{':depth+=1
        elif c in ')]}':
            if c==')' and depth==0:
                parts.append(source[last:i].strip());return parts
            depth-=1
        elif c==',' and depth==0:parts.append(source[last:i].strip());last=i+1
        i+=1
    raise ValueError('unterminated route')

def router_inventory(engine):
    source=_without_comments((engine/'flapjack-http/src/router.rs').read_text())
    for mount in re.finditer(r'\.(route_service|nest_service|nest)\s*\(',source):
        arguments=_arguments(source,mount.end())
        normalized=[re.sub(r'\s+','',part) for part in arguments]
        if mount.group(1)!='nest' or normalized!=['"/dashboard"','Router::new().fallback(get(dashboard_handler))']:
            raise ValueError('unrecognized router mount: '+mount.group(1))
    migration=_without_comments((engine/'flapjack-http/src/handlers/migration/mod.rs').read_text())
    public=re.search(r'const PUBLIC[^=]*=\s*\[(.*?)\]',migration,re.S)
    assert public,'migration provider census must remain explicit'
    names=re.findall(r'Self::(\w+)',public.group(1))
    if not names:names=re.findall(r'AsyncMigrationSourceProvider::(\w+)',public.group(1))
    providers=[]
    for name in names:
        match=re.search(r'Self::'+name+r'\s*=>\s*Some\("([^"]+)"\)',migration)
        assert match,'unrecognized provider route: '+name
        providers.append(match.group(1))
    assert providers
    result=set();count=0
    for call in re.finditer(r'\.route\s*\(',source):
        parts=[part for part in _arguments(source,call.end()) if part]
        assert len(parts)==2,parts
        path,methods=parts;count+=1
        found=set(re.findall(r'\b(get|post|put|patch|delete|head|options|trace|connect)\s*\(',methods))
        if not found:
            assert methods in ['assets','assets.clone()'] and 'let assets = get(' in source,methods
            found={'get'}
        if path.startswith('"'):paths=[json.loads(path)]
        else:
            known={'&provider_path':'/1/migrations/{provider}', '&preview_path':'/1/migrations/{provider}/preview', '&job_path':'/1/migrations/{provider}/:job_id'}
            template=known.get(path)
            if template is None:
                m=re.fullmatch(r'&format!\("\{(job_path|provider_path)\}(/[^"{}]+)"\)',path)
                assert m,'unrecognized dynamic route: '+path
                template=known['&'+m.group(1)]+m.group(2)
            paths=[template.replace('{provider}',provider) for provider in providers]
        result.update((method.upper(),path) for method in found for path in paths)
    assert count>0
    return sorted(result)

def batch_action_inventory(engine):
    source=_without_comments((engine/'flapjack-http/src/handlers/objects/batch.rs').read_text())
    match=re.search(r'^([ \t]*)match action\.as_str\(\)\s*\{',source,re.M)
    if match is None:raise ValueError('unrecognized batch action match')
    arm_indent=len(match.group(1))+4
    actions=set();wildcard=False;pending=[]
    quoted=r'"(?:[^"\\]|\\.)*"'
    # Rustfmt may place alternative patterns on several lines. Consume the
    # complete pattern, and refuse any top-level start we cannot interpret.
    for line in source[match.end():].splitlines():
        text=line.strip()
        indent=len(line)-len(line.lstrip(' \t'))
        if indent==len(match.group(1)) and text=='}':break
        if not text:continue
        if not pending:
            if indent!=arm_indent or re.fullmatch(r'[)}\],]+',text):continue
        pending.append(text)
        if '=>' not in text:continue
        pattern=' '.join(pending).split('=>',1)[0].strip();pending=[]
        if pattern=='_':wildcard=True;continue
        if re.fullmatch(quoted+r'(?:\s*\|\s*'+quoted+r')*',pattern) is None:
            raise ValueError('unrecognized batch action pattern: '+pattern)
        actions.update(json.loads(value) for value in re.findall(quoted,pattern))
    else:raise ValueError('unterminated batch action match')
    if pending:raise ValueError('unrecognized batch action pattern: '+' '.join(pending))
    if not actions or not wildcard:raise ValueError('incomplete batch action census')
    return sorted(actions)


# A review census, not runtime authorization or a second router. Pairs are
# explicit so a new method/subroute cannot inherit a permissive prefix rule.
# This cannot discover a new semantic field on an existing route: HTTP tests
# and review remain the proof that the named check is actually enforced.
_SCOPE_CENSUS = (
    ('Path/body destination; body/stored sourceIndices[].indexName',
     'handlers/query_suggestions.rs: authorize explicit/stored source and destination names; list only permitted configs', (
        ('DELETE', '/1/configs/:indexName'),
        ('GET', '/1/configs'),
        ('GET', '/1/configs/:indexName'),
        ('GET', '/1/configs/:indexName/status'),
        ('GET', '/1/logs/:indexName'),
        ('POST', '/1/configs'),
        ('POST', '/1/configs/:indexName/build'),
        ('PUT', '/1/configs/:indexName'),
    )),
    ('—',
     'Admin credential exchange/session owner; no index target', (
        ('DELETE', '/1/dashboard/session'),
        ('POST', '/1/dashboard/session'),
    )),
    ('Path indexName',
     'auth/middleware.rs::ensure_index_access_is_allowed (parent+secured); search body indexName cannot override path; stored replica/experiment routing is server-established', (
        ('DELETE', '/1/indexes/:indexName'),
        ('GET', '/1/indexes/:indexName'),
        ('GET', '/1/indexes/:indexName/query'),
        ('POST', '/1/indexes/:indexName'),
        ('POST', '/1/indexes/:indexName/browse'),
        ('POST', '/1/indexes/:indexName/facets/:facetName/query'),
        ('POST', '/1/indexes/:indexName/query'),
    )),
    ('Path indexName',
     'auth/middleware.rs::ensure_index_access_is_allowed (parent+secured)', (
        ('DELETE', '/1/indexes/:indexName/:model/recommend/rules/:objectID'),
        ('DELETE', '/1/indexes/:indexName/:objectID'),
        ('DELETE', '/1/indexes/:indexName/rules/:objectID'),
        ('DELETE', '/1/indexes/:indexName/synonyms/:objectID'),
        ('GET', '/1/indexes/:indexName/:model/recommend/rules/:objectID'),
        ('GET', '/1/indexes/:indexName/:objectID'),
        ('GET', '/1/indexes/:indexName/export'),
        ('GET', '/1/indexes/:indexName/rules/:objectID'),
        ('GET', '/1/indexes/:indexName/settings'),
        ('GET', '/1/indexes/:indexName/snapshots'),
        ('GET', '/1/indexes/:indexName/synonyms/:objectID'),
        ('POST', '/1/indexes/:indexName/:model/recommend/rules/batch'),
        ('POST', '/1/indexes/:indexName/:model/recommend/rules/search'),
        ('POST', '/1/indexes/:indexName/:objectID/partial'),
        ('POST', '/1/indexes/:indexName/chat'),
        ('POST', '/1/indexes/:indexName/clear'),
        ('POST', '/1/indexes/:indexName/compact'),
        ('POST', '/1/indexes/:indexName/deleteByQuery'),
        ('POST', '/1/indexes/:indexName/facets/:facetName/searchForFacetValues'),
        ('POST', '/1/indexes/:indexName/import'),
        ('POST', '/1/indexes/:indexName/restore'),
        ('POST', '/1/indexes/:indexName/rules/batch'),
        ('POST', '/1/indexes/:indexName/rules/clear'),
        ('POST', '/1/indexes/:indexName/rules/search'),
        ('POST', '/1/indexes/:indexName/snapshot'),
        ('POST', '/1/indexes/:indexName/synonyms/batch'),
        ('POST', '/1/indexes/:indexName/synonyms/clear'),
        ('POST', '/1/indexes/:indexName/synonyms/search'),
        ('PUT', '/1/indexes/:indexName/:model/recommend/rules/:objectID'),
        ('PUT', '/1/indexes/:indexName/:objectID'),
        ('PUT', '/1/indexes/:indexName/:objectID/partial'),
        ('PUT', '/1/indexes/:indexName/rules/:objectID'),
        ('PUT', '/1/indexes/:indexName/synonyms/:objectID'),
    )),
    ('Path indexName',
     'auth/middleware.rs::ensure_index_access_is_allowed (parent+secured); exact-index purge, no global profile effect', (
        ('DELETE', '/1/indexes/:indexName/usertokens/:userToken'),
    )),
    ('Key restriction patterns (authority configuration)',
     'Admin-only key management; exact own-key GET is the sole scoped self-read exception', (
        ('DELETE', '/1/keys/:key'),
        ('GET', '/1/keys'),
        ('GET', '/1/keys/:key'),
        ('POST', '/1/keys'),
        ('POST', '/1/keys/:key/restore'),
        ('POST', '/1/keys/generateSecuredApiKey'),
        ('PUT', '/1/keys/:key'),
    )),
    ('—',
     'KNOWN OPEN: restricted personalization keys reach app-wide profiles/strategy; separate guard follow-up', (
        ('DELETE', '/1/profiles/:userToken'),
        ('DELETE', '/1/strategies/personalization'),
        ('GET', '/1/profiles/personalization/:userToken'),
        ('GET', '/1/strategies/personalization'),
        ('POST', '/1/strategies/personalization'),
    )),
    ('—',
     'Admin-only source-allowlist configuration', (
        ('DELETE', '/1/security/sources/:source'),
        ('GET', '/1/security/sources'),
        ('POST', '/1/security/sources/append'),
        ('PUT', '/1/security/sources'),
    )),
    ('Stored event partitions',
     'Restricted purge uses key_allows_index; does not touch global profile/notification', (
        ('DELETE', '/1/usertokens/:userToken'),
    )),
    ('Body experiment/variant names, or ID-resolved stored names',
     'Experiment owner validates all involved indexes; list filters authorized experiments', (
        ('DELETE', '/2/abtests/:id'),
        ('GET', '/2/abtests'),
        ('GET', '/2/abtests/:id'),
        ('GET', '/2/abtests/:id/results'),
        ('POST', '/2/abtests'),
        ('POST', '/2/abtests/:id/conclude'),
        ('POST', '/2/abtests/:id/start'),
        ('POST', '/2/abtests/:id/stop'),
        ('POST', '/2/abtests/estimate'),
        ('PUT', '/2/abtests/:id'),
    )),
    ('—',
     'Admin-only analytics maintenance capability', (
        ('DELETE', '/2/analytics/clear'),
        ('POST', '/2/analytics/cleanup'),
        ('POST', '/2/analytics/flush'),
        ('POST', '/2/analytics/seed'),
    )),
    ('Body customerPrefix and exact deletion.indexes[] physical index names',
     'Node administrator key in x-algolia-api-key header only; no dashboard session; validated customer prefix and exact-index collector owner (route_acl)', (
        ('POST', '/internal/user-token-deletion'),
    )),
    ('Internal path/body/query names, if any',
     'Admin or configured replication-peer capability; no ordinary scoped-key access (route_acl)', (
        ('DELETE', '/internal/cluster/peers/:node_id'),
        ('DELETE', '/internal/ha/indexes'),
        ('GET', '/internal/application-configuration'),
        ('GET', '/internal/build-info'),
        ('GET', '/internal/cluster/status'),
        ('GET', '/internal/crawler/runs/:run_id'),
        ('GET', '/internal/fault/panic'),
        ('GET', '/internal/fault/sleep'),
        ('GET', '/internal/ha/indexes'),
        ('GET', '/internal/ha/replace/:id'),
        ('GET', '/internal/ha/status'),
        ('GET', '/internal/ops'),
        ('GET', '/internal/recommendations/analytics'),
        ('GET', '/internal/release-write-fence/status'),
        ('GET', '/internal/rollup-cache'),
        ('GET', '/internal/snapshot/:tenantId'),
        ('GET', '/internal/snapshots/capability'),
        ('GET', '/internal/status'),
        ('GET', '/internal/storage'),
        ('GET', '/internal/storage/:indexName'),
        ('GET', '/internal/tenants'),
        ('POST', '/internal/analytics-rollup'),
        ('POST', '/internal/application-configuration/prepare'),
        ('POST', '/internal/cluster/peers'),
        ('POST', '/internal/crawler/runs'),
        ('POST', '/internal/crawler/runs/:run_id/ack'),
        ('POST', '/internal/crawler/runs/:run_id/cancel'),
        ('POST', '/internal/ha/indexes'),
        ('POST', '/internal/ha/promote'),
        ('POST', '/internal/ha/replace'),
        ('POST', '/internal/ha/replace/start'),
        ('POST', '/internal/ha/settle/:index'),
        ('POST', '/internal/indexes/:indexName/count'),
        ('POST', '/internal/pause/:indexName'),
        ('POST', '/internal/release-write-fence/acquire'),
        ('POST', '/internal/release-write-fence/release'),
        ('POST', '/internal/replicate'),
        ('POST', '/internal/resume/:indexName'),
        ('POST', '/internal/rotate-admin-key'),
        ('PUT', '/internal/application-configuration'),
    )),
    ('—',
     'Public health/docs/shell/ACME surface by explicit route policy; no caller-named index target', (
        ('GET', '/.well-known/acme-challenge/:token'),
        ('GET', '/api-docs/openapi.json'),
        ('GET', '/dashboard/'),
        ('GET', '/health'),
        ('GET', '/health/ready'),
        ('GET', '/swagger-ui'),
        ('GET', '/swagger-ui/'),
        ('GET', '/swagger-ui/*rest'),
    )),
    ('—',
     'Application dictionary namespace; settings/editSettings ACL, no index target', (
        ('GET', '/1/dictionaries/:_wildcard/languages'),
        ('GET', '/1/dictionaries/:_wildcard/settings'),
        ('POST', '/1/dictionaries/:dictionaryName/batch'),
        ('POST', '/1/dictionaries/:dictionaryName/search'),
        ('PUT', '/1/dictionaries/:_wildcard/settings'),
    )),
    ('Optional query index; buffered event partitions',
     'Insights checks query index and filters authorized partitions before limit', (
        ('GET', '/1/events/debug'),
    )),
    ('Enumerated index names',
     'handlers/indices.rs::list_indices: RequestKey filter before open, metadata and pagination', (
        ('GET', '/1/indexes'),
    )),
    ('Path indexName; requestId resolves existing task',
     'auth/middleware.rs::ensure_index_access_is_allowed (parent+secured); exact source receipt lookup, no caller-supplied destination', (
        ('GET', '/1/indexes/:indexName/operation'),
    )),
    ('Path indexName; resolved task endpoint owners',
     'auth/middleware.rs::ensure_index_access_is_allowed (parent+secured); #447 recorded exact owner/endpoints, no prefix', (
        ('GET', '/1/indexes/:indexName/task/:task_id'),
    )),
    ('Body target/source names or job-owned targets',
     'Admin-only route (route_acl); not a general scoped indexing credential', (
        ('GET', '/1/migrations/algolia/:job_id'),
        ('GET', '/1/migrations/bulk-replace/:job_id'),
        ('GET', '/1/migrations/meilisearch/:job_id'),
        ('GET', '/1/migrations/typesense/:job_id'),
        ('POST', '/1/algolia-list-indexes'),
        ('POST', '/1/migrate-from-algolia'),
        ('POST', '/1/migrations/algolia'),
        ('POST', '/1/migrations/algolia/:job_id/acknowledge'),
        ('POST', '/1/migrations/algolia/:job_id/cancel'),
        ('POST', '/1/migrations/algolia/:job_id/resume'),
        ('POST', '/1/migrations/algolia/list-indexes'),
        ('POST', '/1/migrations/algolia/preview'),
        ('POST', '/1/migrations/bulk-replace'),
        ('POST', '/1/migrations/bulk-replace/:job_id/cancel'),
        ('POST', '/1/migrations/meilisearch'),
        ('POST', '/1/migrations/meilisearch/:job_id/acknowledge'),
        ('POST', '/1/migrations/meilisearch/:job_id/cancel'),
        ('POST', '/1/migrations/meilisearch/:job_id/resume'),
        ('POST', '/1/migrations/meilisearch/list-indexes'),
        ('POST', '/1/migrations/meilisearch/preview'),
        ('POST', '/1/migrations/typesense'),
        ('POST', '/1/migrations/typesense/:job_id/acknowledge'),
        ('POST', '/1/migrations/typesense/:job_id/cancel'),
        ('POST', '/1/migrations/typesense/:job_id/resume'),
        ('POST', '/1/migrations/typesense/list-indexes'),
        ('POST', '/1/migrations/typesense/preview'),
    )),
    ('Resolved task owner/endpoints',
     '#447 task lookup authorizes recorded owner against parent+secured scope', (
        ('GET', '/1/task/:task_id'),
        ('GET', '/1/tasks/:task_id'),
    )),
    ('Path indexName, or global aggregate',
     'handlers/usage.rs: RequestKey check per index; restricted global aggregate refused', (
        ('GET', '/1/usage/:statistic'),
        ('GET', '/1/usage/:statistic/:indexName'),
    )),
    ('Query index; overview optional global',
     'handlers/analytics: common parent+secured query-index guard on read_endpoints and geo_endpoints; restricted global overview refused', (
        ('GET', '/2/clicks/averageClickPosition'),
        ('GET', '/2/clicks/clickThroughRate'),
        ('GET', '/2/clicks/positions'),
        ('GET', '/2/conversions/addToCartRate'),
        ('GET', '/2/conversions/conversionRate'),
        ('GET', '/2/conversions/purchaseRate'),
        ('GET', '/2/conversions/revenue'),
        ('GET', '/2/countries'),
        ('GET', '/2/devices'),
        ('GET', '/2/filters'),
        ('GET', '/2/filters/:attribute'),
        ('GET', '/2/filters/noResults'),
        ('GET', '/2/geo'),
        ('GET', '/2/geo/:country'),
        ('GET', '/2/geo/:country/regions'),
        ('GET', '/2/hits'),
        ('GET', '/2/overview'),
        ('GET', '/2/searches'),
        ('GET', '/2/searches/count'),
        ('GET', '/2/searches/noClickRate'),
        ('GET', '/2/searches/noClicks'),
        ('GET', '/2/searches/noResultRate'),
        ('GET', '/2/searches/noResults'),
        ('GET', '/2/status'),
        ('GET', '/2/users/count'),
    )),
    ('—',
     'Admin-only observability capability', (
        ('GET', '/metrics'),
    )),
    ('Body events[].index',
     'Insights preflights every event before idempotency/effects', (
        ('POST', '/1/events'),
    )),
    ('Body uid',
     'handlers/indices.rs::create_index: RequestKey check body uid before creation', (
        ('POST', '/1/indexes'),
    )),
    ('Path indexName; requests[].indexName',
     'auth/middleware.rs::ensure_index_access_is_allowed (parent+secured); exact POST /1/indexes/*/recommendations exemption: recommend validates all body targets before execution', (
        ('POST', '/1/indexes/:_wildcard/recommendations'),
    )),
    ('Path indexName; requests[].indexName (wildcard target)',
     'auth/middleware.rs::ensure_index_access_is_allowed (parent+secured); exact POST /1/indexes/*/batch exemption: all explicit batch names and cached response names before replay/effects', (
        ('POST', '/1/indexes/:indexName/batch'),
    )),
    ('Path indexName; requests[].indexName',
     'auth/middleware.rs::ensure_index_access_is_allowed (parent+secured); exact POST /1/indexes/*/objects exemption: objects::get_objects checks each body RequestKey', (
        ('POST', '/1/indexes/:indexName/objects'),
    )),
    ('Path indexName; body destination',
     'handlers/indices.rs::operation_index: RequestKey checks endpoints and copied replicas/primary before admission; core rechecks finite link names under publication fences', (
        ('POST', '/1/indexes/:indexName/operation'),
    )),
    ('Path indexName; requests[].indexName/params',
     'auth/middleware.rs::ensure_index_access_is_allowed (parent+secured); exact POST /1/indexes/*/queries exemption: search/batch preflights normalized queries before execution', (
        ('POST', '/1/indexes/:indexName/queries'),
    )),
    ('Path indexName; body replicas[]',
     'auth/middleware.rs::ensure_index_access_is_allowed (parent+secured); guard: added/removed normalized replica names; established mirroring needs primary only', (
        ('POST', '/1/indexes/:indexName/settings'),
        ('PUT', '/1/indexes/:indexName/settings'),
    )),
    ('Body tenant/job targets',
     'Private migration credential capability (route_acl), erasure/tenant/generation guards', (
        ('POST', '/1/migrations/privacy-scrub'),
    )),
 )

def _multi_index_scope_exemptions(engine):
    # Read the runtime owner, never maintain a second exemption allowlist here.
    source = _without_comments((engine/'flapjack-http/src/auth/middleware.rs').read_text())
    match = re.search(r'const MULTI_INDEX_SCOPE_EXEMPTIONS[^=]*=\s*&\[(.*?)\];', source, re.S)
    if not match:
        raise ValueError('unrecognized runtime scope exemptions')
    pair = r'\(\s*"([A-Z]+)"\s*,\s*"([^"\\]+)"\s*\)'
    entries = re.findall(pair, match.group(1))
    rest = re.sub(pair, '', match.group(1)).strip(' \r\n\t,')
    if not entries or rest or len(set(entries)) != len(entries):
        raise ValueError('unrecognized runtime scope exemption entry')
    return entries

def scope_inventory(engine):
    classifications = {}
    for names, check, pairs in _SCOPE_CENSUS:
        for pair in pairs:
            if pair in classifications:
                raise ValueError('duplicate request scope classification: '+repr(pair))
            classifications[pair] = {'method': pair[0], 'path': pair[1], 'names': names, 'check': check}
    actual = router_inventory(engine)
    missing = set(actual)-classifications.keys()
    if missing:
        raise ValueError('unclassified request scope: '+repr(sorted(missing)))
    stale = classifications.keys()-set(actual)
    if stale:
        raise ValueError('stale request scope classification: '+repr(sorted(stale)))
    for row in classifications.values():
        row['exemptions'] = []
    for method, path in _multi_index_scope_exemptions(engine):
        candidates = [(method, path.replace('/*/', '/:'+parameter+'/'))
                      for parameter in ['indexName', '_wildcard']]
        mounted = [pair for pair in candidates if pair in classifications]
        label = method+' '+path
        if len(mounted) != 1 or label not in classifications[mounted[0]]['check']:
            raise ValueError('unclassified multi-index scope exemption: '+label)
        classifications[mounted[0]]['exemptions'].append(label)
    return [classifications[pair] for pair in actual]


if __name__=='__main__':
    engine=Path(__file__).resolve().parents[2]
    rows=router_inventory(engine)
    print(json.dumps({'route_method_pairs':len(rows),'mutations':[row for row in rows if row[0] not in ['GET','HEAD','OPTIONS']],'batch_actions':batch_action_inventory(engine)},indent=2))
