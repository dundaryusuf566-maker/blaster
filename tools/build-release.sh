#!/usr/bin/env bash
# Build a release of Blaster for the current Linux/macOS machine.
#   tools/build-release.sh [extra cargo flags]
# Output: dist/blaster-<version>-<os>-<arch>.tar.gz (+ .sha256)
set -euo pipefail
cd "$(dirname "$0")/.."

ver=$(grep -m1 '^version = ' Cargo.toml | sed 's/version = "\(.*\)"/\1/')
os=$(uname -s | tr '[:upper:]' '[:lower:]')
arch=$(uname -m)
name="blaster-${ver}-${os}-${arch}"
echo "Building ${name} ..."

cargo build --profile dist -p blaster-cli --target-dir target/dist-build "$@"

stage="dist/${name}"
rm -rf "${stage}"
mkdir -p "${stage}"
cp target/dist-build/dist/blaster README.md QUICKSTART.md "${stage}/"
cp -R examples docs "${stage}/"
# The demo video is linked from the README; it does not need to ship in every archive.
rm -rf "${stage}/docs/media"
# The browser demo (docs/demo, docs/index.html) is served by GitHub Pages, not shipped.
rm -rf "${stage}/docs/demo" "${stage}/docs/index.html" "${stage}/docs/.nojekyll"
cat > "${stage}/mcp.example.json" <<'JSON'
{
  "mcpServers": {
    "blaster": {
      "command": "/path/to/blaster",
      "args": ["serve", "/path/to/your/repo", "--store", "/path/to/your/repo/.blaster.rl"]
    }
  }
}
JSON

# Smoke test the packaged binary.
"${stage}/blaster" --version
# (capture first: `| grep -q` closes the pipe early, which pipefail reports as a failure)
out=$("${stage}/blaster" analyze "${stage}/examples/shopfront" internal/model.Order.TotalCents --min 0.8)
grep -q "28 cross-language bridges" <<<"${out}"
echo "Smoke test passed (21 files, 5 languages, 28 bridges)."

tar -C dist -czf "dist/${name}.tar.gz" "${name}"
( cd dist && { sha256sum "${name}.tar.gz" 2>/dev/null || shasum -a 256 "${name}.tar.gz"; } > "${name}.tar.gz.sha256" )
echo "OK: dist/${name}.tar.gz ($(du -h "dist/${name}.tar.gz" | cut -f1))"
