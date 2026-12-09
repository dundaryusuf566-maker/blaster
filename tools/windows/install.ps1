# Install Blaster for the current user, no administrator rights needed:
# copies blaster.exe to %LOCALAPPDATA%\Programs\Blaster and adds that folder
# to the user PATH, so `blaster` works in every new terminal.
#
#   powershell -ExecutionPolicy Bypass -File install.ps1              install or update
#   powershell -ExecutionPolicy Bypass -File install.ps1 -Uninstall   remove both again
#
# install.cmd next to this script does the same on a double-click.
param([switch]$Uninstall)
$ErrorActionPreference = 'Stop'
$dest = Join-Path $env:LOCALAPPDATA 'Programs\Blaster'
$src = Join-Path $PSScriptRoot 'blaster.exe'

# The user PATH is read and written raw, keeping its registry type, so that
# entries such as %USERPROFILE%\bin stay unexpanded.
function Get-UserPath {
  $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment')
  $raw = [string]$key.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
  $kind = if ($raw) { $key.GetValueKind('Path') } else { [Microsoft.Win32.RegistryValueKind]::ExpandString }
  $key.Close()
  @{ Parts = @($raw -split ';' | Where-Object { $_ -ne '' }); Kind = $kind }
}
function Set-UserPath([string[]]$parts, $kind) {
  $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
  $key.SetValue('Path', ($parts -join ';'), $kind)
  $key.Close()
  # Tell Explorer, and the terminals it starts, that the environment changed.
  if (-not ('BlasterSetup.Env' -as [type])) {
    Add-Type -Namespace BlasterSetup -Name Env -MemberDefinition @'
[DllImport("user32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
public static extern System.IntPtr SendMessageTimeout(System.IntPtr hWnd, uint msg, System.UIntPtr wParam, string lParam, uint flags, uint timeout, out System.UIntPtr result);
'@
  }
  $result = [UIntPtr]::Zero
  [void][BlasterSetup.Env]::SendMessageTimeout([IntPtr]0xffff, 0x1A, [UIntPtr]::Zero, 'Environment', 2, 5000, [ref]$result)
}
$same = { param($a) $a.TrimEnd('\') -ieq $dest.TrimEnd('\') }
$path = Get-UserPath
$onPath = [bool]($path.Parts | Where-Object { & $same $_ })

if ($Uninstall) {
  if ($onPath) { Set-UserPath @($path.Parts | Where-Object { -not (& $same $_) }) $path.Kind }
  if (Test-Path $dest) { Remove-Item -Recurse -Force $dest }
  Write-Host "Blaster removed from $dest and from your PATH."
  return
}

if (-not (Test-Path $src)) { throw "blaster.exe was not found next to this script ($src). Run it from the unzipped release folder." }
New-Item -ItemType Directory -Force $dest | Out-Null
try { Copy-Item $src $dest -Force }
catch { throw "Could not copy blaster.exe to $dest. If Blaster is running (blaster ui or serve), stop it and run this again." }
if (-not $onPath) { Set-UserPath (@($path.Parts) + $dest) $path.Kind }

$exe = Join-Path $dest 'blaster.exe'
$version = & $exe --version
Write-Host ''
Write-Host "Installed $version to $dest"
Write-Host 'Open a new terminal and run:  blaster --version'
Write-Host ''
Write-Host 'To let Claude Code use Blaster, put this in a .mcp.json file at the root of your repository:'
Write-Host ('{ "mcpServers": { "blaster": { "command": "' + $exe.Replace('\', '/') + '", "args": ["serve", "."] } } }')
