#Requires -Version 7.4
<#
.SYNOPSIS
Replay fixed, local Telegram updates against an installed Rust app in a fresh instance.
#>
[CmdletBinding(DefaultParameterSetName = 'Mixed')]
param(
    [Parameter(Mandatory)] [string] $Application,
    [Parameter(Mandatory)] [Alias('PingPackage')] [string] $PingComponent,
    [Parameter(Mandatory, ParameterSetName = 'Mixed')] [string] $ArchiveDirectory,
    [Parameter(ParameterSetName = 'Mixed')] [string] $LegacyHost,
    [Parameter(Mandatory, ParameterSetName = 'Native')] [switch] $NativeOnly
)
$ErrorActionPreference = 'Stop'
$fixtures = Join-Path $PSScriptRoot 'fixtures'
$app = (Resolve-Path -LiteralPath $Application).Path
$ping = (Resolve-Path -LiteralPath $PingComponent).Path
if ([IO.Directory]::Exists($ping)) {
    $manifest = Join-Path $ping 'plugin.toml'
    $ping = Join-Path $ping 'plugin.wasm'
} else {
    $manifest = Join-Path $PSScriptRoot '../examples/ping/plugin.toml'
}
if ($LegacyHost) { $LegacyHost = (Resolve-Path -LiteralPath $LegacyHost).Path }

$root = [IO.Directory]::CreateTempSubdirectory('pagermaid-rust-replay-').FullName
try {
    $installed = Join-Path $root 'plugins'
    if (-not $NativeOnly) {
        & (Join-Path $PSScriptRoot 'prepare-samples.ps1') -ArchiveDirectory $ArchiveDirectory -Destination $installed
    }
    $package = [IO.Directory]::CreateDirectory((Join-Path $installed 'ping')).FullName
    [IO.File]::Copy($manifest, (Join-Path $package 'plugin.toml'))
    [IO.File]::Copy($ping, (Join-Path $package 'plugin.wasm'))

    $responseFile = Join-Path $fixtures 'responses.ndjson'
    $expected = [IO.File]::ReadAllLines((Join-Path $fixtures 'expected.ndjson'))
    if ($NativeOnly) {
        $lines = @([IO.File]::ReadAllLines($responseFile) | Where-Object { ($_ | ConvertFrom-Json).expect.op -ne 'raw' })
        $responseFile = Join-Path $root 'native-responses.ndjson'
        [IO.File]::WriteAllLines($responseFile, [string[]] $lines)
        $expected = @($expected | Where-Object { ($_ | ConvertFrom-Json).action.op -ne 'raw' })
    }
    $wantedCount = if ($NativeOnly) { 1 } else { 5 }
    if ($expected.Count -ne $wantedCount) { throw "Expected $wantedCount records in the fixture, found $($expected.Count)." }

    $start = [Diagnostics.ProcessStartInfo]::new($app)
    $start.WorkingDirectory = $root
    $start.UseShellExecute = $false
    $start.RedirectStandardInput = $true
    $start.RedirectStandardOutput = $true
    $start.RedirectStandardError = $true
    $start.StandardOutputEncoding = $start.StandardErrorEncoding = [Text.UTF8Encoding]::new($false, $true)
    $start.Environment.Clear()
    foreach ($key in @('PATH', 'PATHEXT', 'SystemRoot', 'SystemDrive', 'ComSpec', 'WINDIR',
                       'PROCESSOR_ARCHITECTURE', 'NUMBER_OF_PROCESSORS', 'LANG', 'LC_ALL',
                       'LD_LIBRARY_PATH', 'DYLD_LIBRARY_PATH', 'VIRTUAL_ENV', 'PYTHONHOME')) {
        $value = [Environment]::GetEnvironmentVariable($key)
        if ($value) { $start.Environment[$key] = $value }
    }
    foreach ($key in @('HOME', 'USERPROFILE', 'APPDATA', 'LOCALAPPDATA', 'TEMP', 'TMP', 'TMPDIR')) {
        $start.Environment[$key] = $root
    }
    $start.Environment['PYTHONNOUSERSITE'] = '1'
    $start.Environment['PYTHONDONTWRITEBYTECODE'] = '1'
    $start.Environment['PYTHONUTF8'] = '1'

    $arguments = @('--root', $root)
    if ($LegacyHost) { $arguments += @('--legacy-host', $LegacyHost) }
    $arguments += @('replay', (Join-Path $fixtures 'events.ndjson'), '--responses', $responseFile)
    foreach ($arg in $arguments) { $start.ArgumentList.Add($arg) }

    $process = [Diagnostics.Process]::Start($start)
    try {
        $process.StandardInput.Close()
        $out = $process.StandardOutput.ReadToEndAsync()
        $err = $process.StandardError.ReadToEndAsync()
        if (-not $process.WaitForExit(120000)) {
            $process.Kill($true)
            $process.WaitForExit()
            throw 'Offline replay timed out after 120 seconds.'
        }
        $output = $out.GetAwaiter().GetResult()
        $diagnostics = $err.GetAwaiter().GetResult()
        if ($process.ExitCode) { throw "Replay exited $($process.ExitCode). $diagnostics$output" }
        if ($diagnostics.Trim()) { Write-Host $diagnostics.TrimEnd() }
    } finally {
        $process.Dispose()
    }

    $reader = [IO.StringReader]::new($output)
    for ($i = 0; $i -lt $expected.Count; $i++) {
        $line = $reader.ReadLine()
        if ($null -eq $line) { throw "Expected $($expected.Count) actions, observed $i." }
        $want = [System.Text.Json.Nodes.JsonNode]::Parse($expected[$i])
        $actual = [System.Text.Json.Nodes.JsonNode]::Parse($line)
        if (-not [System.Text.Json.Nodes.JsonNode]::DeepEquals($want, $actual)) {
            throw "Action $($i + 1) differs. Expected $($expected[$i]), observed $line"
        }
    }
    if ($null -ne $reader.ReadLine()) { throw 'Unexpected extra replay output after the last action.' }
    Write-Host "Matched $($expected.Count) ordered offline actions."
} finally {
    [IO.Directory]::Delete($root, $true)
}
