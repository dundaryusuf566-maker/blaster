#!/usr/bin/env python3
"""Write the static demo that GitHub Pages serves from docs/demo/.

For each demo repository this starts the real engine (`blaster ui REPO`), saves
its graph and the blast radius of every symbol (the same JSON the live map asks
for), and copies the map page with a small config that tells it to read those
files instead of a server. Nothing is computed by hand: rerun this after an
engine change and the snapshot follows.

    python3 tools/pages/build_pages.py --bin target/release/blaster \
        --demo shopfront=examples/shopfront --demo otel=../opentelemetry-demo
"""
import argparse, json, os, socket, subprocess, sys, time, urllib.parse, urllib.request
from collections import defaultdict

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))

def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0)); return s.getsockname()[1]

def get(port, path):
    with urllib.request.urlopen(f"http://127.0.0.1:{port}{path}", timeout=60) as r:
        return json.load(r)

def version():
    for line in open(os.path.join(ROOT, "Cargo.toml"), encoding="utf-8"):
        if line.startswith("version"):
            return line.split('"')[1]
    return "dev"

def encode(blast, seed_id, index, kinds, confs, code):
    """Compact form of one blast radius. A hit's path is its parent's path plus
    one edge (the engine keeps the most credible path tree), so each hit stores
    only that last edge; the page rebuilds full paths. Checked here, hit by hit."""
    seeds = [index[s["id"]] for s in blast["seeds"]]
    if not blast["hits"]:
        return None if seeds == [index[seed_id]] else {"s": seeds, "h": []}
    paths = {s["id"]: [] for s in blast["seeds"]}
    rows = []
    for h in sorted(blast["hits"], key=lambda h: (h["depth"], h["id"])):
        last = h["path"][-1]
        parent = last["dst"] if last["src"] == h["id"] else last["src"]
        if parent not in paths or paths[parent] + [last] != h["path"]:
            raise SystemExit(f"path of {h['id']} is not its parent's path plus one edge")
        paths[h["id"]] = h["path"]
        rows.append([index[h["id"]], h["confidence"], h["depth"], index[parent], index[last["src"]], index[last["dst"]],
                     code(kinds, last["kind"]), int(last["forward"]), code(confs, last["confidence"])])
    out = {"h": rows}
    if seeds != [index[seed_id]]:
        out["s"] = seeds
    return out

def build(binary, name, repo, out_root, label):
    port = free_port()
    proc = subprocess.Popen([binary, "ui", repo, "--port", str(port)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        for _ in range(600):
            try:
                graph = get(port, "/api/graph"); break
            except OSError:
                time.sleep(0.1)
        else:
            sys.exit(f"{name}: the engine did not start")
        out = os.path.join(out_root, name); os.makedirs(os.path.join(out, "blast"), exist_ok=True)
        graph["store"] = f"static snapshot of {label}"
        graph["last_update"] = None
        shards = defaultdict(dict)
        index = {n["id"]: i for i, n in enumerate(graph["nodes"])}
        kinds, confs = [], []
        code = lambda table, v: table.index(v) if v in table else (table.append(v) or len(table) - 1)
        for n in graph["nodes"]:
            b = get(port, f"/api/blast?id={n['id']}&min=0.2")
            enc = encode(b, n["id"], index, kinds, confs, code)
            if enc is not None:
                shards[n["id"][:2]][n["id"]] = enc
        graph["snapshot"] = {"kinds": kinds, "confs": confs, "shards": sorted(shards)}
        dump = lambda obj, path: open(path, "w", encoding="utf-8").write(json.dumps(obj, separators=(",", ":")))
        dump(graph, os.path.join(out, "graph.json"))
        for key, blasts in shards.items():
            dump(blasts, os.path.join(out, "blast", f"{key}.json"))
        page = open(os.path.join(ROOT, "crates/blaster-cli/ui/index.html"), encoding="utf-8").read()
        cfg = json.dumps({"base": "./", "version": version(), "label": label})
        page = page.replace("<script>", f"<script>window.BLASTER_SNAPSHOT = {cfg};</script>\n<script>", 1)
        open(os.path.join(out, "index.html"), "w", encoding="utf-8").write(page)
        size = sum(os.path.getsize(os.path.join(d, f)) for d, _, fs in os.walk(out) for f in fs)
        print(f"{name}: {len(graph['nodes'])} symbols, {len(graph['edges'])} edges, {len(shards)} shard files, {size / 1e6:.1f} MB")
    finally:
        proc.terminate(); proc.wait()

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin", required=True)
    ap.add_argument("--out", default=os.path.join(ROOT, "docs", "demo"))
    ap.add_argument("--demo", action="append", required=True, help="NAME=REPO_DIR[=LABEL]")
    a = ap.parse_args()
    for d in a.demo:
        name, repo, *label = d.split("=")
        build(a.bin, name, repo, a.out, label[0] if label else name)

if __name__ == "__main__":
    main()
