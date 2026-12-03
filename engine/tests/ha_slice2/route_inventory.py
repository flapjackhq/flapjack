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

if __name__=='__main__':
    engine=Path(__file__).resolve().parents[2]
    rows=router_inventory(engine)
    print(json.dumps({'route_method_pairs':len(rows),'mutations':[row for row in rows if row[0] not in ['GET','HEAD','OPTIONS']],'batch_actions':batch_action_inventory(engine)},indent=2))
