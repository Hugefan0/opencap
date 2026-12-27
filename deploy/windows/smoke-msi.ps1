<#
.SYNOPSIS
  Installs the MSI the way a user would and checks it end to end (RT-03, RT-05, RT-08; #34, #57).
  Any failed assertion throws, so the job fails. Needs an elevated session (the CI runner is one).
.EXAMPLE
  pwsh deploy/windows/smoke-msi.ps1 -Msi out\opentag-engine-0.1.0-windows-x86_64.msi `
       -UpgradeMsi up\opentag-engine-0.1.1-windows-x86_64.msi -PortableZip out\opentag-engine-0.1.0-windows-x86_64.zip
#>
param(
    [Parameter(Mandatory)] [string] $Msi,
    [Parameter(Mandatory)] [string] $UpgradeMsi,
    [Parameter(Mandatory)] [string] $PortableZip,
    [string] $LogDir = (Join-Path ([IO.Path]::GetTempPath()) 'opentag-smoke-logs')
)
$ErrorActionPreference = 'Stop'
$svc = 'opentag-engine'
$data = Join-Path $env:ProgramData 'opentag'
$url = 'http://127.0.0.1:8080'
New-Item -ItemType Directory -Force $LogDir | Out-Null
$step = 0

function Say($m) { Write-Host "[msi-smoke] $m" }
function Assert($cond, $m) { if (-not $cond) { throw "ASSERT FAILED: $m" } ; Say "ok: $m" }
function Wait-Until($what, $secs, [scriptblock] $probe) {
    $end = (Get-Date).AddSeconds($secs)
    while ((Get-Date) -lt $end) { if (& $probe) { return } ; Start-Sleep -Milliseconds 500 }
    throw "timed out after $secs s waiting for $what"
}
function Msiexec($verb, $msi, [string[]] $props = @()) {
    $script:step++
    $log = Join-Path $LogDir ("{0:00}-{1}.log" -f $script:step, $verb)
    $a = @("/$verb", "`"$msi`"", '/qn', '/l*v', "`"$log`"") + $props
    Say "msiexec $($a -join ' ')"
    $p = Start-Process msiexec -ArgumentList $a -Wait -PassThru
    if ($p.ExitCode -ne 0 -and $p.ExitCode -ne 3010) {
        Get-Content $log -Tail 80 | ForEach-Object { Write-Host $_ }
        throw "msiexec /$verb exited $($p.ExitCode) (log $log)"
    }
}
function Get-Health { try { (Invoke-RestMethod -Uri "$url/health" -TimeoutSec 3) } catch { $null } }
function Wait-Healthy { Wait-Until 'GET /health = ok' 90 { (Get-Health).status -eq 'ok' } }
function Svc { Get-Service $svc -ErrorAction SilentlyContinue }
function Svc-Info { Get-CimInstance Win32_Service -Filter "Name='$svc'" }
function Arp($version) {
    Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*' -ErrorAction SilentlyContinue |
        Where-Object { $_.DisplayName -eq 'opentag engine' -and ($null -eq $version -or $_.DisplayVersion -eq $version) }
}
function Firewall-Rules { @(Get-NetFirewallRule -DisplayName 'opentag *' -ErrorAction SilentlyContinue) }
function Engine-Pid { (Svc-Info).ProcessId }

# a clean machine: nothing from an earlier run
Assert (-not (Svc)) 'no opentag-engine service before the test'
Assert (-not (Test-Path $data)) "no $data before the test"

# ---- 1. silent install ----------------------------------------------------------------------------
Msiexec 'i' $Msi
Wait-Until 'the service to run' 60 { (Svc).Status -eq 'Running' }
Assert ((Svc).Status -eq 'Running') 'service installed and running after a silent install'
Assert ((Svc).StartType -eq 'Automatic') 'start type is automatic'
$info = Svc-Info
Assert ($info.StartName -eq 'NT AUTHORITY\LocalService') "runs as LocalService (is $($info.StartName))"
Assert ($info.PathName -match 'service run --config') "command line: $($info.PathName)"
$qf = (sc.exe qfailure $svc | Out-String)
Assert (([regex]::Matches($qf, 'RESTART')).Count -ge 3) "recovery actions restart the service:`n$qf"
Assert ($qf -match '5000') 'restart delay is 5 s'
$exe = Join-Path $env:ProgramFiles 'OpenTag\opentag-engine.exe'
Assert (Test-Path $exe) "engine installed at $exe"
Wait-Healthy
$h = Get-Health
Assert ($h.status -eq 'ok') "API /health answers ok: $($h | ConvertTo-Json -Compress)"
Assert ((Test-Path (Join-Path $env:ProgramData 'Microsoft\Windows\Start Menu\Programs\OpenTag\OpenTag Web UI.url'))) 'Start menu entry for the web UI'
Assert (Test-Path "$data\config\opentag.db") 'starter config in ProgramData\opentag\config'
Assert ((Test-Path "$data\data") -and (Test-Path "$data\logs")) 'data and logs folders exist'
Assert (Test-Path "$data\logs\opentag-engine.log") 'the service writes its log file'
Assert ((Firewall-Rules).Count -eq 0) 'no firewall rule unless the feature is selected'
Assert (Test-Path 'HKLM:\SYSTEM\CurrentControlSet\Services\EventLog\Application\opentag-engine') 'event log source registered'
Assert ((& $exe --version) -match 'opentag') 'engine --version runs'

# ACLs (RT-05): no inheritance from ProgramData, nobody but Administrators, SYSTEM and LocalService
foreach ($d in @($data, "$data\config", "$data\data", "$data\logs")) {
    $acl = (icacls $d | Out-String)
    Say "icacls $d`n$acl"
    Assert ($acl -notmatch 'BUILTIN\\Users|Everyone|Authenticated Users') "$d grants nothing to Users, Everyone or Authenticated Users"
    Assert (($acl -match 'BUILTIN\\Administrators:\(OI\)\(CI\)\(F\)') -and ($acl -match 'NT AUTHORITY\\SYSTEM:\(OI\)\(CI\)\(F\)')) "${d}: Administrators and SYSTEM have full control"
}
Assert ((icacls "$data\config" | Out-String) -match 'NT AUTHORITY\\LOCAL SERVICE:\(OI\)\(CI\)\(M\)') 'config: LocalService may modify'
Assert ((icacls $data | Out-String) -match 'NT AUTHORITY\\LOCAL SERVICE:\(OI\)\(CI\)\(RX\)') 'root: LocalService may only read (opentag.env is out of its reach)'

# the Application event log has the service's own "started" event
Wait-Until 'the started event' 30 {
    @(Get-WinEvent -FilterHashtable @{ LogName = 'Application'; ProviderName = $svc } -MaxEvents 10 -ErrorAction SilentlyContinue |
        Where-Object { $_.Message -like '*started*' }).Count -gt 0
}
Say 'ok: event log has the started event'

# ---- 2. stop and start -----------------------------------------------------------------------------
Stop-Service $svc
Wait-Until 'STOPPED' 60 { (Svc).Status -eq 'Stopped' }
Assert ((Svc-Info).ExitCode -eq 0) 'a stop ends with exit code 0'
Assert ($null -eq (Get-Health)) 'the API is down while stopped'
$log = Get-Content "$data\logs\opentag-engine.log" -Raw
Assert ($log -match 'poller_stopped') 'clean stop: poller_stopped in the log'
& $exe service status; Assert ($LASTEXITCODE -eq 3) '`service status` exits 3 while stopped'
Start-Service $svc
Wait-Healthy
& $exe service status; Assert ($LASTEXITCODE -eq 0) '`service status` exits 0 while running'
& $exe service stop; Assert ($LASTEXITCODE -eq 0) '`service stop` works'
& $exe service start; Assert ($LASTEXITCODE -eq 0) '`service start` works'
Wait-Healthy

# ---- 3. crash recovery: kill the process, the service control manager restarts it ------------------------
$old = Engine-Pid
Assert ($old -gt 0) "service process id $old"
Stop-Process -Id $old -Force
Wait-Until 'a restarted service process' 60 { ((Svc).Status -eq 'Running') -and ((Engine-Pid) -gt 0) -and ((Engine-Pid) -ne $old) }
Wait-Healthy
Say "ok: killed process $old, restarted as $(Engine-Pid)"

# ---- 4. upgrade over the install, with the firewall feature -----------------------------------------------
Set-Content "$data\data\keep.txt" 'project data must survive an upgrade and an uninstall'
& $exe config set log_level DEBUG --config "$data\config"
Assert ($LASTEXITCODE -eq 0) 'an administrator changes a setting'
function Kept { ((& $exe config get log_level --config "$data\config") -join '').Trim() -eq 'DEBUG' }
Msiexec 'i' $UpgradeMsi @('ADDLOCAL=ALL')
Wait-Until 'the service to run again' 60 { (Svc).Status -eq 'Running' }
Wait-Healthy
$upVersion = (Get-Item $UpgradeMsi).BaseName -replace '^opentag-engine-([0-9.]+).*$', '$1'
Assert ((Arp $upVersion)) "Add/Remove Programs shows $upVersion"
Assert (@(Arp $null).Count -eq 1) 'exactly one opentag engine product after the upgrade'
Assert (Test-Path "$data\data\keep.txt") 'project data kept by the upgrade'
Assert (Kept) 'config kept by the upgrade (not overwritten)'
Assert ((Svc-Info).StartName -eq 'NT AUTHORITY\LocalService') 'still LocalService after the upgrade'
$rules = Firewall-Rules
Assert ($rules.Count -eq 2) "two firewall rules with the firewall feature: $(($rules | ForEach-Object DisplayName) -join ', ')"
Assert ((Get-NetFirewallPortFilter -AssociatedNetFirewallRule $rules[0]).Protocol -eq 'TCP') 'the rules are TCP'

# ---- 5. uninstall: the service goes, the data stays ---------------------------------------------------------
Msiexec 'x' $UpgradeMsi
Assert (-not (Svc)) 'service removed'
Assert (-not (Test-Path (Join-Path $env:ProgramFiles 'OpenTag\opentag-engine.exe'))) 'engine removed'
Assert (-not (Test-Path (Join-Path $env:ProgramData 'Microsoft\Windows\Start Menu\Programs\OpenTag'))) 'Start menu entry removed'
Assert ((Firewall-Rules).Count -eq 0) 'firewall rules removed'
Assert (-not (Test-Path 'HKLM:\SYSTEM\CurrentControlSet\Services\EventLog\Application\opentag-engine')) 'event log source removed'
Assert (-not (Arp $null)) 'removed from Add/Remove Programs'
Assert ((Test-Path "$data\data\keep.txt") -and (Test-Path "$data\config\opentag.db") -and (Test-Path "$data\logs")) 'project data, config and logs kept'

# ---- 6. reinstall over the kept data, then uninstall with REMOVEDATA=1 -----------------------------------------
Msiexec 'i' $Msi
Wait-Healthy
Assert (Kept) 'a reinstall keeps the existing config'
Msiexec 'x' $Msi @('REMOVEDATA=1')
Assert (-not (Svc)) 'service removed'
Assert (-not (Test-Path $data)) 'REMOVEDATA=1 deleted the data folder'

# ---- 7. the portable zip -------------------------------------------------------------------------------------
$dest = Join-Path $env:RUNNER_TEMP 'opentag-portable'
if (Test-Path $dest) { Remove-Item -Recurse -Force $dest }
Expand-Archive $PortableZip $dest
$p = Get-ChildItem $dest -Directory | Select-Object -First 1
foreach ($f in 'opentag-engine.exe', 'LICENSE', 'NOTICE', 'README.txt', 'install-service.cmd', 'uninstall-service.cmd', 'example-config\node.yaml') {
    Assert (Test-Path (Join-Path $p.FullName $f)) "portable zip contains $f"
}
$pe = Join-Path $p.FullName 'opentag-engine.exe'
& cmd /c "`"$(Join-Path $p.FullName 'install-service.cmd')`""
Assert ($LASTEXITCODE -eq 0) 'portable install-service.cmd installs and starts the service'
Wait-Healthy
Assert ((Svc-Info).StartName -eq 'NT AUTHORITY\LocalService') 'portable install runs as LocalService too'
& $pe service stop; Assert ($LASTEXITCODE -eq 0) 'portable stop'
& $pe service status; Assert ($LASTEXITCODE -eq 3) 'portable status: stopped'
& cmd /c "`"$(Join-Path $p.FullName 'uninstall-service.cmd')`""
Assert (-not (Svc)) 'portable uninstall removes the service'
Remove-Item -Recurse -Force $data -ErrorAction SilentlyContinue
Say 'ALL OK'
