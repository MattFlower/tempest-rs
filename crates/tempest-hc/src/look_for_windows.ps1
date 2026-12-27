# Says that this is Windows, and where things are. Lines of UTF-8: a marker,
# the processor, the home folder, and where Git for Windows is (empty if it is
# not installed).
$ErrorActionPreference = 'SilentlyContinue'
$ProgressPreference = 'SilentlyContinue'
$arch = $env:PROCESSOR_ARCHITEW6432
if (-not $arch) { $arch = $env:PROCESSOR_ARCHITECTURE }
# As Git takes it: its own settings and keys are looked for there.
$folder = $env:HOME
if (-not ($folder -and [IO.Path]::IsPathRooted($folder) -and [IO.Directory]::Exists($folder))) {
  $folder = $env:USERPROFILE
}
$roots = @()
$git = Get-Command git.exe -CommandType Application | Select-Object -First 1
if ($git) {
  # A shim of a package manager is not where Git is; Git itself knows.
  $programs = & $git.Path --exec-path
  if ($programs) { $roots += "$programs\..\..\.." }
}
foreach ($key in 'HKLM:\SOFTWARE\GitForWindows', 'HKCU:\SOFTWARE\GitForWindows') {
  $installed = (Get-ItemProperty $key).InstallPath
  if ($installed) { $roots += $installed }
}
$found = ''
foreach ($root in $roots) {
  if ([IO.File]::Exists("$root\bin\sh.exe") -and [IO.File]::Exists("$root\cmd\git.exe")) {
    $found = [IO.Path]::GetFullPath($root)
    break
  }
}
$said = ('TEMPEST_WINDOWS', $arch, $folder, $found -join "`n") + "`n"
$bytes = [Text.Encoding]::UTF8.GetBytes($said)
[Console]::OpenStandardOutput().Write($bytes, 0, $bytes.Length)
