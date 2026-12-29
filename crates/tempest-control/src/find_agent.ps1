# Finds the program called $name, which is set before this, and says how to start it
# without a shell: one word a line, in UTF-8.
#
# npm installs a `.cmd` file, which only `cmd` can run and which passes on
# neither line breaks nor every character of an argument. What it would start
# is named in it, so that is what is said.
#
# Ends with 3 if the program is not there, and with 4, saying where it is, if
# there is no telling how to start it.
$ErrorActionPreference = 'SilentlyContinue'
$ProgressPreference = 'SilentlyContinue'

function Say($words, $code) {
  $bytes = [Text.Encoding]::UTF8.GetBytes(($words -join "`n") + "`n")
  [Console]::OpenStandardOutput().Write($bytes, 0, $bytes.Length)
  exit $code
}

# As a terminal opened now would have it, not as it was when herdr-core was
# started; then where the agents' installers put them.
$paths = @(
  [Environment]::GetEnvironmentVariable('Path', 'Machine')
  [Environment]::GetEnvironmentVariable('Path', 'User')
)
if (-not ($paths -join '')) { $paths = @($env:Path) }
$paths += "$env:USERPROFILE\.local\bin", "$env:APPDATA\npm"
# A folder with a `;` in its name is quoted there.
$folders = $paths | ForEach-Object { [regex]::Matches("$_", '(?:[^;"]|"[^"]*"?)+') } |
  ForEach-Object { [Environment]::ExpandEnvironmentVariables($_.Value.Replace('"', '').Trim()).TrimEnd('\') } |
  Where-Object { $_ -and [IO.Path]::IsPathRooted($_) } |
  Select-Object -Unique

function Find($file) {
  foreach ($folder in $folders) {
    if ([IO.File]::Exists("$folder\$file")) { return "$folder\$file" }
  }
}

# A line that starts what the file is for, and nothing that only looks like one:
#   "%_prog%" --some-flag "%dp0%\node_modules\agent\cli.js" %*
# What npm puts before it on that line is allowed for. Arguments after `%*` are
# not: they would have to come after those the agent is given.
$before = 'endlocal\s*&\s*goto\s+#_undefined_#\s+2>nul\s*\|\|\s*title\s+%comspec%\s*&\s*'
$here = '%~?dp0%?\\?'
$call = "(?i)^\s*(?:$before)?@?(?:call\s+)?(?:""%_prog%""|""${here}node\.exe""|node(?:\.exe)?(?=\s))?" +
  "(?<flags>(?:\s+-[^\s""]+)*)\s*""$here(?<target>[^""%]+)""\s+%\*\s*$"

foreach ($folder in $folders) {
  if ([IO.File]::Exists("$folder\$name.exe")) { Say "$folder\$name.exe" 0 }
  $shim = "$folder\$name.cmd"
  if (-not [IO.File]::Exists($shim)) { continue }
  # Which of its lines is run can depend on anything, so all that pass on the
  # arguments have to start the same.
  $ways = @([IO.File]::ReadAllLines($shim) |
    Where-Object { $_.Contains('%*') -and $_ -notmatch '^\s*@?\s*(::|(rem|echo)\b)' } |
    ForEach-Object {
      $found = [regex]::Match($_, $call)
      if ($found.Success) { $found.Groups['flags'].Value.Trim() + "`n" + $found.Groups['target'].Value }
      else { '' }
    } | Select-Object -Unique)
  if ($ways.Count -eq 1 -and $ways[0]) {
    $flags, $target = $ways[0].Split("`n")
    $target = [IO.Path]::GetFullPath((Join-Path $folder $target))
    $node = "$folder\node.exe"
    if (-not [IO.File]::Exists($node)) { $node = Find 'node.exe' }
    if ([IO.File]::Exists($target)) {
      if ($target -like '*.exe') { Say $target 0 }
      if ($node -and $target -match '\.[cm]?js$') {
        $flags = $flags.Split([char[]]" `t", [StringSplitOptions]::RemoveEmptyEntries)
        Say (@($node) + @($flags) + @($target)) 0
      }
    }
  }
  # A terminal would start this one, not what a later folder has.
  Say $shim 4
}
exit 3
