# ARCNIX_WINDOWS_TERMINAL_PROFILES_V1
function Find-ProfileExe($candidates) {
    foreach ($candidate in $candidates) {
        if ($candidate -match '^(?:[A-Za-z]:[\\/]|\\\\)' -and [IO.File]::Exists($candidate)) {
            return $candidate
        }
    }
}

$roots = @($env:ProgramW6432, $env:ProgramFiles, [Environment]::GetEnvironmentVariable('ProgramFiles(x86)')) |
    Where-Object { $_ }
$pwsh = @($roots | ForEach-Object { "$_\PowerShell\7\pwsh.exe" })
$pwsh += @($env:Path -split ';' | Where-Object { $_ } | ForEach-Object { "$_\pwsh.exe" })
$git = @($roots | ForEach-Object { "$_\Git\bin\bash.exe" })
if ($env:LOCALAPPDATA) { $git += "$env:LOCALAPPDATA\Programs\Git\bin\bash.exe" }

$profiles = [ordered]@{
    powershell = Find-ProfileExe "$env:SystemRoot\System32\WindowsPowerShell\v1.0\powershell.exe"
    pwsh = Find-ProfileExe $pwsh
    cmd = Find-ProfileExe "$env:SystemRoot\System32\cmd.exe"
    'git-bash' = Find-ProfileExe $git
}
foreach ($id in @($profiles.Keys)) {
    if (!$profiles[$id]) { $profiles.Remove($id) }
}
