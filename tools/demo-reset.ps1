# Reset the demo workspace: a fresh copy of examples\shopfront and no Relate store.
# Usage (from the repo root):  powershell -ExecutionPolicy Bypass -File tools\demo-reset.ps1
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$src  = Join-Path $root 'examples\shopfront'
$demo = Join-Path $root 'demo'
$dst  = Join-Path $demo 'shopfront'
New-Item -ItemType Directory -Force $demo | Out-Null
if (Test-Path $dst) { Remove-Item -Recurse -Force $dst }
Copy-Item -Recurse $src $dst
Get-ChildItem $demo -Filter 'shopfront*.rl*' -ErrorAction SilentlyContinue | Remove-Item -Recurse -Force
Write-Host 'demo\shopfront is fresh. Start the map with:'
Write-Host '  .\target\dist-build\dist\blaster.exe ui demo\shopfront --store demo\shopfront.rl'
