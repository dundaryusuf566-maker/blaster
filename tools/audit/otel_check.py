"""Independent check of the protobuf claims Blaster makes on the
OpenTelemetry Demo (docs/AUDIT-OTEL.md).

It re-derives, from pb/demo.proto and the naming rules of protoc-gen-go and
ts-proto (not from Blaster's code), which generated field corresponds to which
proto field, and checks every PROTO payload link and every field bridge that
`blaster contracts --format tsv` reports. It also counts the bridges that
should exist (every proto field, between every pair of generated copies).

    blaster contracts path/to/opentelemetry-demo --format tsv > otel.tsv
    python3 tools/audit/otel_check.py path/to/opentelemetry-demo otel.tsv
"""
import csv, re, sys, collections
R = sys.argv[1].rstrip('/') + '/'
TSV = sys.argv[2]
src = open(R + 'pb/demo.proto').read()
src = re.sub(r'//.*', '', src)
msgs = {}
for m in re.finditer(r'message\s+(\w+)\s*\{', src):
    # naive brace match (no nested messages in demo.proto)
    i = m.end(); depth = 1; j = i
    while depth:
        if src[j] == '{': depth += 1
        elif src[j] == '}': depth -= 1
        j += 1
    body = src[i:j-1]
    fields = {}
    for f in re.finditer(r'(?:repeated\s+|optional\s+)?(?:map<[^>]+>|[\w.]+)\s+(\w+)\s*=\s*(\d+)', body):
        fields[f.group(1)] = int(f.group(2))
    msgs[m.group(1)] = fields

def go_name(snake):   # protoc-gen-go GoCamelCase
    out = ''; up = True
    for ch in snake:
        if ch == '_': up = True; continue
        out += ch.upper() if up else ch; up = ch.isdigit()
    return out
def ts_name(snake):   # ts-proto camelCase
    p = snake.split('_'); return p[0] + ''.join(x[:1].upper() + x[1:] for x in p[1:])

def resolve(side, msg):
    """side: 'svc lang `qn` (file:line)'; returns proto field number or None."""
    m = re.match(r'(\S+) (\S+) `([^`]+)` \(([^:)]+)', side)
    svc, lang, qn, f = m.groups()
    owner, field = qn.rsplit('.', 1)
    owner_msg = re.split(r'[#./]', owner)[-1]
    if owner_msg != msg: return None, f'owner {owner_msg} != {msg}'
    for snake, num in msgs[msg].items():
        want = {'proto': snake, 'go': go_name(snake), 'typescript': ts_name(snake)}.get(lang)
        if want == field: return num, ''
    return None, f'no proto field named like {field} ({lang})'

rows = list(csv.DictReader(open(TSV), delimiter='\t'))
bad = []; ok = collections.Counter()
for r in rows:
    if r['kind'] == 'bridge' and not r['contract'].startswith('PROTO /'):
        ok['bridge (JSON over HTTP, by hand)'] += 1
    elif r['kind'] == 'bridge':
        msg = r['contract'].split('.')[-1]
        na, wa = resolve(r['a'], msg); nb, wb = resolve(r['b'], msg)
        if na is not None and na == nb: ok['bridge'] += 1
        else: bad.append(('bridge', r['a'], r['b'], wa or wb or f'field {na} != {nb}'))
    elif r['kind'] == 'payload' and r['contract'].startswith('PROTO'):
        msg = r['contract'].split('.')[-1]
        m = re.match(r'(\S+) (\S+) `([^`]+)` \(([^:)]+)', r['a']); svc, lang, qn, f = m.groups()
        name = re.split(r'[#./]', qn)[-1]
        gen = f.endswith('.pb.go') or '/protos/' in f or f.endswith('.proto')
        if r['contract'].startswith('PROTO /grpc.'): ok['payload (grpc infrastructure, by hand)'] += 1
        elif name == msg and gen and msg in msgs: ok['payload'] += 1
        else: bad.append(('payload', r['contract'], r['a'], f'name={name} gen={gen}'))
    elif r['kind'] == 'payload' and not r['contract'].startswith('GRPC /'):
        ok['payload (JSON over HTTP, by hand)'] += 1
    elif r['kind'] == 'payload':  # GRPC rpc request/response
        m = re.search(r'service\s+(\w+)\s*\{', src)
        rpc = r['contract'].split('/')[-1]
        sig = re.search(r'rpc\s+' + rpc + r'\s*\(\s*(\w+)\s*\)\s*returns\s*\(\s*(\w+)', src)
        name = re.split(r'[#./]', r['a'].split('`')[1])[-1]
        if 'grpc.health' in r['contract']: ok['payload-health'] += 1
        elif sig and name in sig.groups(): ok['payload'] += 1
        else: bad.append(('payload', r['contract'], r['a'], 'not in rpc signature'))
print('confirmed:', dict(ok))
print('not confirmed:', len(bad))
for b in bad[:40]:
    print('  ', b)

# Recall: every proto field, between every pair of sides carrying its message.
sides = collections.defaultdict(set)
for r in rows:
    if r['kind'] == 'payload' and r['contract'].startswith('PROTO /'):
        sides[r['contract'].split('.')[-1]].add(' '.join(r['a'].split(' ')[:2]))
found = collections.Counter()
for r in rows:
    if r['kind'] == 'bridge' and r['contract'].startswith('PROTO /'):
        msg = r['contract'].split('.')[-1]
        if msg not in msgs:
            continue
        na, _ = resolve(r['a'], msg); nb, _ = resolve(r['b'], msg)
        if na is not None and na == nb:
            found[(msg, na)] += 1
expected = 0; missing = []
for msg, s in sides.items():
    k = len(s)
    for f, n in msgs.get(msg, {}).items():
        e = k * (k - 1) // 2
        expected += e
        if found[(msg, n)] < e:
            missing.append((msg, f, found[(msg, n)], e))
print(f'proto field bridges: {sum(found.values())} of {expected} expected')
for m in missing:
    print('   missing', m)
