# Reset the demo workspace: a fresh copy of examples\shopfront and no Relate store.
# Usage (from the repo root):  powershell -ExecutionPolicy Bypass -File tools\demo-reset.ps1
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$src  = Join-Path $root 'examples\shopfront'
$demo = Join-Path $root 'demo'
$dst  = Join-Path $demo 'shopfront'
New-Item -ItemType Directory -Force $dst | Out-Null
# Mirror in place instead of deleting the folder, so the reset also works while
# an editor (VS Code) has demo\shopfront open: robocopy /MIR overwrites changed
# files and removes extra ones but never removes the folder itself.
robocopy $src $dst /MIR /NFL /NDL /NJH /NJS /NP | Out-Null
if ($LASTEXITCODE -ge 8) { throw "robocopy failed with exit code $LASTEXITCODE" }
$global:LASTEXITCODE = 0
Get-ChildItem $demo -Filter 'shopfront*.rl*' -ErrorAction SilentlyContinue | Remove-Item -Recurse -Force
Write-Host 'demo\shopfront is fresh. Start the map with:'
Write-Host '  .\target\dist-build\dist\blaster.exe ui demo\shopfront --store demo\shopfront.rl'
