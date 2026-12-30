$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

if ((Get-Volume -DriveLetter ($env:ProgramData.Substring(0, 1))).FileSystem -ne 'NTFS') {
    throw 'Expected NTFS for the disposable shared temporary directory'
}

$suffix = [guid]::NewGuid().ToString('N').Substring(0, 8)
$root = Join-Path $env:ProgramData "oxmcp-54-$suffix"
$users = [Collections.Generic.List[string]]::new()
$accounts = @{}
$usersGroup = [Security.Principal.SecurityIdentifier]::new('S-1-5-32-545')
$administratorGroup = [Security.Principal.SecurityIdentifier]::new('S-1-5-32-544')
$childPath = Join-Path $root 'run-check.ps1'

try {
    New-Item -ItemType Directory -Path $root | Out-Null
    New-Item -ItemType Directory -Path (Join-Path $root 'data') | Out-Null
    Copy-Item target/debug/examples/verify_spill_acl.exe (Join-Path $root 'verify_spill_acl.exe')
    @'
param([string]$Mode, [string]$ExpectedSid, [string]$ProbeRoot)

$ErrorActionPreference = 'Stop'
try {
    Set-Location -LiteralPath $ProbeRoot
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    if ($identity.User.Value -ne $ExpectedSid) {
        throw 'The process identity does not match the assigned local account'
    }
    if ($identity.Groups.Value -contains 'S-1-5-32-544') {
        throw 'The process belongs to Administrators'
    }
    $env:TMP = Join-Path $ProbeRoot 'data'
    $env:TEMP = $env:TMP
    & (Join-Path $ProbeRoot 'verify_spill_acl.exe') $Mode *> (Join-Path $env:TEMP "$Mode.log")
    exit $LASTEXITCODE
} catch {
    $_.ToString() | Set-Content -LiteralPath (Join-Path $ProbeRoot "data/$Mode.log")
    exit 1
}
'@ | Set-Content -LiteralPath $childPath

    foreach ($role in 'write', 'read') {
        $name = "ox54-$role-$suffix"
        $password = ConvertTo-SecureString ("Aa9!" + [guid]::NewGuid().ToString('N')) -AsPlainText -Force
        $account = New-LocalUser -Name $name -Password $password
        $users.Add($name)
        $alreadyMember = Get-LocalGroupMember -SID $usersGroup | Where-Object SID -EQ $account.SID
        if (!$alreadyMember) {
            Add-LocalGroupMember -SID $usersGroup -Member $account
        }
        if (Get-LocalGroupMember -SID $administratorGroup | Where-Object SID -EQ $account.SID) {
            throw 'A disposable account is a member of Administrators'
        }
        $sid = $account.SID.Value
        & icacls.exe $root /grant "*${sid}:(OI)(CI)(RX)"
        if ($LASTEXITCODE -ne 0) {
            throw 'Unable to grant access to the test client'
        }
        & icacls.exe (Join-Path $root 'data') /grant "*${sid}:(OI)(CI)(M)"
        if ($LASTEXITCODE -ne 0) {
            throw 'Unable to grant inherited access to the shared temporary directory'
        }
        $accounts[$role] = @{
            Sid = $sid
            Credential = [pscredential]::new("$env:COMPUTERNAME\$name", $password)
        }
    }

    if ($accounts.write.Sid -eq $accounts.read.Sid) {
        throw 'The writer and reader must be distinct accounts'
    }
    foreach ($role in 'write', 'read') {
        $account = $accounts[$role]
        $log = Join-Path $root "data/$role.log"
        $child = Start-Process -FilePath (Join-Path $PSHOME 'pwsh.exe') `
            -ArgumentList "-NoLogo -NoProfile -NonInteractive -File `"$childPath`" $role $($account.Sid) `"$root`"" `
            -Credential $account.Credential -WorkingDirectory $root -Wait -PassThru
        if ($child.ExitCode -ne 0) {
            if (Test-Path -LiteralPath $log) {
                Get-Content -LiteralPath $log
            }
            throw "The $role process failed with exit code $($child.ExitCode)"
        }
    }
    if ((Get-Content -LiteralPath (Join-Path $root 'data/reader-ok.txt') -Raw) -ne 'ERROR_ACCESS_DENIED') {
        throw 'Missing access-denied receipt from the reader'
    }
    Write-Output 'The owner read the spill. A second standard account read the control and received ERROR_ACCESS_DENIED on the spill.'
} finally {
    foreach ($name in $users) {
        Remove-LocalUser -Name $name
    }
    # The protected spill has no access entry for the runner account.
    # GitHub destroys the isolated runner VM after this job.
}
