# The hosted Windows runner is elevated. Exercise deployment updates under an
# ordinary local account, with the same private interpreter and packaged binaries.
$ErrorActionPreference = 'Stop'
$root = (Resolve-Path -LiteralPath $env:RUSTMAID_PRIVATE_QA).Path
if ((Split-Path $root -Parent) -ne "$($env:SystemDrive)\" -or
    (Split-Path $root -Leaf) -notmatch '^rm-qa-[0-9a-f]{8}$') {
    throw 'Expected the private release-test directory created by this job'
}
$test = Join-Path $root 'acceptance.exe'
if (-not (Test-Path -LiteralPath $test -PathType Leaf)) { throw 'Missing compiled update test' }

# Give the Cargo test copy an explicit execution level before the ordinary user starts it.
$manifest = Join-Path $root 'acceptance.manifest'
@'
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity type="win32" name="RustMaid.Acceptance" version="1.0.0.0" processorArchitecture="*"/>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="asInvoker" uiAccess="false"/>
      </requestedPrivileges>
    </security>
  </trustInfo>
</assembly>
'@ | Set-Content -LiteralPath $manifest -Encoding ascii
& mt.exe -nologo -manifest $manifest "-outputresource:$test;#1"
if ($LASTEXITCODE -ne 0) { throw "Embedding the acceptance test manifest failed (exit $LASTEXITCODE)" }

$runtime = @{
    PYTHONHOME = (Join-Path $root 'py')
    VIRTUAL_ENV = (Join-Path $root 'venv')
    TEMP = (Join-Path $root 'tmp')
    TMP = (Join-Path $root 'tmp')
    RUSTMAID_TEST_RELEASE_BIN = (Join-Path $root 'release/bin')
    RUSTMAID_TEST_RELEASE_WHEELS = (Join-Path $root 'release/legacy/wheels')
    PATH = "$(Join-Path $root 'py');$env:SystemRoot\System32;$env:SystemRoot"
    PYTHONDONTWRITEBYTECODE = '1'
    PYTHONNOUSERSITE = '1'
}
$argsForTest = @('tests::real_packaged_legacy_release', '--exact', '--ignored', '--nocapture')
$stdout = Join-Path $root 'update-test.stdout'
$stderr = Join-Path $root 'update-test.stderr'
$launch = @{
    FilePath = $test
    ArgumentList = $argsForTest
    WorkingDirectory = $root
    Environment = $runtime
    RedirectStandardOutput = $stdout
    RedirectStandardError = $stderr
    Wait = $true
    PassThru = $true
}
$principal = [Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())
$user = $null
try {
    if ($principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        $name = 'rmqa' + [guid]::NewGuid().ToString('N').Substring(0, 10)
        $secret = ConvertTo-SecureString ([guid]::NewGuid().ToString('N') + '!Aa9') -AsPlainText -Force
        $user = New-LocalUser -Name $name -Password $secret -AccountNeverExpires
        $admin = [Security.Principal.SecurityIdentifier]::new('S-1-5-32-544')
        $acl = Get-Acl -LiteralPath $root
        $acl.SetOwner($admin)
        $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new(
            $user.SID, 'FullControl', 'ContainerInherit,ObjectInherit', 'None', 'Allow'))
        Set-Acl -LiteralPath $root -AclObject $acl
        # The build tools created the extracted files under the runner's token.
        & icacls.exe "$root\*" /reset /T /L /Q | Out-Null
        if ($LASTEXITCODE) { throw 'Could not apply the private installation permissions' }
        & icacls.exe $root /setowner '*S-1-5-32-544' /T /L /Q | Out-Null
        if ($LASTEXITCODE) { throw 'Could not set the private installation owner' }
        $launch.Credential = [PSCredential]::new("$env:COMPUTERNAME\$name", $secret)
        $launch.LoadUserProfile = $true
    }
    $run = Start-Process @launch
    Get-Content -LiteralPath $stdout
    Get-Content -LiteralPath $stderr
    if ($run.ExitCode -ne 0 -or -not (Select-String -LiteralPath $stdout -Pattern '^test result: ok\. 1 passed; 0 failed; 0 ignored;' -Quiet)) {
        throw "Packaged upgrade test failed (exit $($run.ExitCode))"
    }
} finally {
    if ($user) { Remove-LocalUser -SID $user.SID }
}
