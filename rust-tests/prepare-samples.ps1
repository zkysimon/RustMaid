#Requires -Version 7.4
<#
.SYNOPSIS
Stage the two reviewed legacy callbacks in a fixture directory using a local catalog ZIP.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)] [string] $ArchiveDirectory,
    [Parameter(Mandatory)] [string] $Destination
)
$ErrorActionPreference = 'Stop'
$fixtures = Join-Path $PSScriptRoot 'fixtures'
$pins = Get-Content -LiteralPath (Join-Path $fixtures 'sources.json') -Raw -Encoding utf8 | ConvertFrom-Json -AsHashtable

function Confirm-Digest([byte[]] $Bytes, [string] $Digest, [string] $Name) {
    $actual = [Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($Bytes))
    if ($actual -ine $Digest) { throw "SHA-256 mismatch for $Name. Expected $Digest, found $actual." }
}

$pyro = $pins['get_status.py']
$archive = [IO.Compression.ZipFile]::OpenRead((Resolve-Path -LiteralPath (Join-Path $ArchiveDirectory $pyro.archive)).Path)
try {
    $entry = $archive.GetEntry($pyro.entry)
    if ($null -eq $entry -or $entry.Length -ne $pyro.source_bytes) {
        throw "Missing or incorrectly sized entry '$($pyro.entry)' in $($pyro.archive)."
    }
    $status = [byte[]]::new($pyro.source_bytes)
    $source = $entry.Open()
    try {
        $source.ReadExactly($status, 0, $status.Length)
        if ($source.ReadByte() -ne -1) { throw "Unexpected trailing bytes in $($pyro.entry)." }
    } finally {
        $source.Dispose()
    }
} finally {
    $archive.Dispose()
}

$files = [ordered]@{
    'get_status.py' = $status
    'hyperlink.py' = [IO.File]::ReadAllBytes((Join-Path $fixtures 'hyperlink.py'))
    'LICENSE-hyperlink.txt' = [IO.File]::ReadAllBytes((Join-Path $fixtures 'LICENSE-hyperlink.txt'))
}
$directory = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Destination)
$missing = @()
foreach ($name in $files.Keys) {
    $digest = if ($name -eq 'LICENSE-hyperlink.txt') { $pins['hyperlink.py'].license_sha256 } else { $pins[$name].source_sha256 }
    Confirm-Digest $files[$name] $digest $name
    $path = Join-Path $directory $name
    if ([IO.File]::Exists($path)) {
        Confirm-Digest ([IO.File]::ReadAllBytes($path)) $digest $path
    } else {
        $missing += $name
    }
}

[void] [IO.Directory]::CreateDirectory($directory)
foreach ($name in $missing) {
    $path = Join-Path $directory $name
    $staged = Join-Path $directory ('.' + [guid]::NewGuid().ToString('N') + '.tmp')
    try {
        [IO.File]::WriteAllBytes($staged, $files[$name])
        [IO.File]::Move($staged, $path)
    } finally {
        [IO.File]::Delete($staged)
    }
}
Write-Host "Verified get_status.py and hyperlink.py in $directory"
