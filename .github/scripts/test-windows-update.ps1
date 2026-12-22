# The hosted Windows runner is elevated. Exercise deployment updates under an
# ordinary local account, with the same private interpreter and packaged binaries.
$ErrorActionPreference = 'Stop'
$root = (Resolve-Path -LiteralPath $env:RUSTMAID_PRIVATE_QA).Path
if ((Split-Path $root -Parent) -ne "$($env:SystemDrive)\" -or
    (Split-Path $root -Leaf) -notmatch '^rm-qa-[0-9a-f]{8}$') {
    throw 'Expected the private release-test directory created by this job'
}
$tests = @(
    @{
        Name = 'app-update-tests'
        Arguments = @('application::update::tests', '--nocapture')
        Expected = '^test result: ok\. 4 passed; 0 failed; 0 ignored;'
    },
    @{
        Name = 'acceptance'
        Arguments = @('tests::real_packaged_legacy_release', '--exact', '--ignored', '--nocapture')
        Expected = '^test result: ok\. 1 passed; 0 failed; 0 ignored;'
    }
)

# Give the Cargo test copies an explicit execution level before the ordinary user starts them.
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
foreach ($suite in $tests) {
    $test = Join-Path $root "$($suite.Name).exe"
    if (-not (Test-Path -LiteralPath $test -PathType Leaf)) { throw "Missing test executable: $test" }
    & mt.exe -nologo -manifest $manifest "-outputresource:$test;#1"
    if ($LASTEXITCODE -ne 0) { throw "Embedding the test manifest failed for $test (exit $LASTEXITCODE)" }
}

$runtime = @{
    PYTHONHOME = (Join-Path $root 'py')
    VIRTUAL_ENV = (Join-Path $root 'venv')
    TEMP = (Join-Path $root 'tmp')
    TMP = (Join-Path $root 'tmp')
    RUSTMAID_TEST_UPDATE_FIXTURE_BIN = (Join-Path $root 'update-fixture.exe')
    RUSTMAID_TEST_RELEASE_BIN = (Join-Path $root 'release/bin')
    RUSTMAID_TEST_RELEASE_WHEELS = (Join-Path $root 'release/legacy/wheels')
    PATH = "$(Join-Path $root 'py');$env:SystemRoot\System32;$env:SystemRoot"
    PYTHONDONTWRITEBYTECODE = '1'
    PYTHONNOUSERSITE = '1'
}
$launch = @{
    WorkingDirectory = $root
    Environment = $runtime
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
    foreach ($suite in $tests) {
        $stdout = Join-Path $root "$($suite.Name).stdout"
        $stderr = Join-Path $root "$($suite.Name).stderr"
        $launch.FilePath = Join-Path $root "$($suite.Name).exe"
        $launch.ArgumentList = $suite.Arguments
        $launch.RedirectStandardOutput = $stdout
        $launch.RedirectStandardError = $stderr
        $run = Start-Process @launch
        Get-Content -LiteralPath $stdout
        Get-Content -LiteralPath $stderr
        if ($run.ExitCode -ne 0 -or -not (Select-String -LiteralPath $stdout -Pattern $suite.Expected -Quiet)) {
            throw "$($suite.Name) failed (exit $($run.ExitCode))"
        }
    }
} finally {
    if ($user) { Remove-LocalUser -SID $user.SID }
}
