# Build a self-contained Windows release of Blaster.
#   powershell -ExecutionPolicy Bypass -File tools\build-release.ps1
# Output: dist\blaster-<version>-windows-x64.zip (+ .sha256). The binary is
# linked with the static C runtime, so it runs without any Visual C++ install.
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

$ver = (Select-String -Path Cargo.toml -Pattern '^version = "(.+)"' | Select-Object -First 1).Matches[0].Groups[1].Value
$name = "blaster-$ver-windows-x64"
Write-Host "Building $name ..."

$env:RUSTFLAGS = '-C target-feature=+crt-static'
cargo build --profile dist -p blaster-cli --target-dir target\dist-build
$code = $LASTEXITCODE
Remove-Item Env:\RUSTFLAGS
if ($code -ne 0) { throw 'cargo build failed' }

$stage = Join-Path 'dist' $name
if (Test-Path $stage) { Remove-Item -Recurse -Force $stage }
New-Item -ItemType Directory -Force $stage | Out-Null
Copy-Item 'target\dist-build\dist\blaster.exe' $stage
Copy-Item README.md, QUICKSTART.md $stage
Copy-Item 'tools\windows\install.ps1', 'tools\windows\install.cmd' $stage
Copy-Item -Recurse examples (Join-Path $stage 'examples')
Copy-Item -Recurse docs (Join-Path $stage 'docs')
# The demo video is linked from the README; it does not need to ship in every archive.
Remove-Item -Recurse -Force (Join-Path $stage 'docs\media') -ErrorAction SilentlyContinue
# The browser demo (docs/demo, docs/index.html) is served by GitHub Pages, not shipped.
Remove-Item -Recurse -Force (Join-Path $stage 'docs\demo'), (Join-Path $stage 'docs\index.html'), (Join-Path $stage 'docs\.nojekyll') -ErrorAction SilentlyContinue
@'
{
  "mcpServers": {
    "blaster": {
      "command": "C:/path/to/blaster.exe",
      "args": ["serve", "C:/path/to/your/repo", "--store", "C:/path/to/your/repo/.blaster.rl"]
    }
  }
}
'@ | Set-Content -Encoding utf8 (Join-Path $stage 'mcp.example.json')

# Smoke test the packaged binary before zipping it.
$bin = Join-Path $stage 'blaster.exe'
& $bin --version
if ($LASTEXITCODE -ne 0) { throw 'smoke test failed: --version' }
$out = (& $bin analyze (Join-Path $stage 'examples\shopfront') internal/model.Order.TotalCents --min 0.8) -join "`n"
if ($LASTEXITCODE -ne 0 -or -not ($out -match '28 cross-language bridges')) { throw "smoke test failed: analyze`n$out" }
Write-Host 'Smoke test passed (21 files, 5 languages, 28 bridges).'

$zip = "dist\$name.zip"
if (Test-Path $zip) { Remove-Item $zip }
# A freshly built exe can stay locked for a moment (antivirus scan right after
# the smoke test ran it), so zipping is retried a few times before giving up.
for ($try = 1; ; $try++) {
  try { Compress-Archive -Path $stage -DestinationPath $zip -ErrorAction Stop; break }
  catch {
    if (Test-Path $zip) { Remove-Item $zip }
    if ($try -ge 6) { throw }
    Write-Host "zip attempt $try failed ($($_.Exception.Message.Trim())), retrying in 3 s"
    Start-Sleep -Seconds 3
  }
}
$hash = (Get-FileHash $zip -Algorithm SHA256).Hash.ToLower()
"$hash  $name.zip" | Set-Content -Encoding ascii "$zip.sha256"
$size = [math]::Round((Get-Item $zip).Length / 1MB, 1)
Write-Host "OK: $zip ($size MB)"
Write-Host "sha256 $hash"
