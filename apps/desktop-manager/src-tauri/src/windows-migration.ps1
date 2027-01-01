$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)

function Require-PrivateEndpoint($file) {
  $item = Get-Item -LiteralPath $file
  if ($item.PSIsContainer -or ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -or $item.Length -gt 65536) { throw 'endpoint' }
  $acl = [IO.File]::GetAccessControl($file)
  $sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
  if (!$acl.AreAccessRulesProtected -or $acl.GetOwner([Security.Principal.SecurityIdentifier]).Value -ne $sid) { throw 'endpoint owner' }
  foreach ($rule in $acl.GetAccessRules($true,$true,[Security.Principal.SecurityIdentifier])) {
    if ($rule.IsInherited -or $rule.AccessControlType -ne 'Allow' -or $rule.IdentityReference.Value -notin @($sid,'S-1-5-18','S-1-5-32-544')) { throw 'endpoint access' }
  }
}

function Read-LegacyService {
  $serviceNames = @('CodeRoamBridge','CodexMobileBridge')
  $found = @($serviceNames | Where-Object {Test-Path -LiteralPath ("HKLM:\SYSTEM\CurrentControlSet\Services\" + $_)})
  if ($found.Count -eq 0) { return $null }
  if ($found.Count -ne 1) { throw 'multiple services' }
  $name = $found[0]
  $registration = Get-ItemProperty -LiteralPath ("HKLM:\SYSTEM\CurrentControlSet\Services\" + $name)
  $image = [IO.Path]::GetFullPath(([string]$registration.ImagePath).Trim('"'))
  $programData = [Environment]::GetFolderPath('CommonApplicationData')
  if (!$image.StartsWith($programData + '\',[StringComparison]::OrdinalIgnoreCase) -or
    [IO.Path]::GetFileName($image) -notin @('CodeRoamBridge.exe','CodexMobileBridge.exe')) { throw 'service path' }
  $directory = Split-Path -Parent $image
  $manifest = Join-Path $directory 'service.json'
  $trusted = @('S-1-5-18','S-1-5-32-544')
  $write = [Security.AccessControl.FileSystemRights]'Write,Delete,DeleteSubdirectoriesAndFiles,ChangePermissions,TakeOwnership'
  foreach ($file in @($directory,$image,$manifest)) {
    $attributes = [IO.File]::GetAttributes($file)
    if ($attributes -band [IO.FileAttributes]::ReparsePoint) { throw 'service link' }
    $acl = if ($attributes -band [IO.FileAttributes]::Directory) { ([IO.DirectoryInfo]$file).GetAccessControl() } else { ([IO.FileInfo]$file).GetAccessControl() }
    if ($acl.GetOwner([Security.Principal.SecurityIdentifier]).Value -notin $trusted) { throw 'service owner' }
    foreach ($rule in $acl.GetAccessRules($true,$true,[Security.Principal.SecurityIdentifier])) {
      if ($rule.AccessControlType -eq 'Allow' -and $rule.IdentityReference.Value -notin $trusted -and ($rule.FileSystemRights -band $write)) { throw 'service access' }
    }
  }
  if ((Get-Item -LiteralPath $manifest).Length -gt 65536) { throw 'service manifest' }
  $configuration = Get-Content -Raw -Encoding UTF8 -LiteralPath $manifest | ConvertFrom-Json
  $sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
  if ($configuration.UserSid -ne $sid) { return $null }
  if (![IO.Path]::IsPathRooted($configuration.WorkerConfig)) { throw 'service configuration' }
  $mode = switch ([int]$registration.Start) {2 {'Auto'} 3 {'Manual'} 4 {'Disabled'} default {throw 'service startup type'} }
  try {
    $service = Get-CimInstance Win32_Service -Filter ("Name='" + $name + "'")
    if (!$service -or $service.StartMode -ne $mode) { throw 'service changed' }
    $state = $service.State
    $servicePid = [int]$service.ProcessId
  } catch {
    if ($mode -ne 'Disabled' -or (Get-Process -Name ([IO.Path]::GetFileNameWithoutExtension($image)) -ErrorAction SilentlyContinue)) { throw }
    $state = 'Stopped'
    $servicePid = 0
  }
  return [pscustomobject]@{name=$name; worker=$configuration.WorkerConfig; image=$image; sid=$sid; mode=$mode; state=$state; pid=$servicePid}
}

function Disable-LegacyService {
  $old = $request.service
  $current = Read-LegacyService
  if (!$current -or $current.name -ne $old.name -or $current.worker -ne $old.worker -or $current.image -ne $old.image -or
      $current.sid -ne $old.sid -or $current.mode -ne $old.mode -or $current.state -ne $old.state -or $current.pid -ne $old.pid) { throw 'service identity changed' }
  if ($current.state -eq 'Running') {
    $owner = Get-CimInstance Win32_Process -Filter ('ProcessId=' + [int]$request.supervisor)
    if (!$owner -or $owner.ParentProcessId -ne $current.pid) { throw 'service child changed' }
  } elseif ($current.state -ne 'Stopped') { throw 'service transition' }
  $startChanged = $false
  try {
    if ($current.mode -ne 'Disabled') {
      Set-Service -Name $current.name -StartupType Disabled
      $startChanged = $true
    }
    if ($current.state -ne 'Stopped') {
      Stop-Service -Name $current.name
      (Get-Service -Name $current.name).WaitForStatus('Stopped',[TimeSpan]::FromSeconds(15))
    }
    $verified = Read-LegacyService
    if (!$verified -or $verified.name -ne $current.name -or $verified.worker -ne $current.worker -or
        $verified.mode -ne 'Disabled' -or $verified.state -ne 'Stopped') { throw 'service verification' }
  } catch {
    if ($startChanged) {
      $restore = if ($current.mode -eq 'Auto') {'Automatic'} else {'Manual'}
      Set-Service -Name $current.name -StartupType $restore
    }
    throw
  }
}

function Read-LoginItem {
  $registration = Get-ItemProperty -LiteralPath $run -Name $loginName -ErrorAction SilentlyContinue
  $command = [string]$registration.$loginName
  if (!$command) { return [pscustomobject]@{kind='none';enabled=$false;command=''} }
  if ($command -notmatch '^"([^"]+)" --tray$') { throw 'unrecognized login item' }
  $exe = $Matches[1]
  if ($exe -eq $request.executable) { $kind='current' }
  elseif ([IO.Path]::GetFileName($exe) -eq 'CodeRoam Manager.exe' -and [IO.Path]::IsPathRooted($exe) -and [IO.File]::Exists($exe)) { $kind='legacy' }
  else { throw 'unrecognized login item' }
  $approval = Get-ItemProperty -LiteralPath $approved -Name $loginName -ErrorAction SilentlyContinue
  $value = $approval.$loginName
  if ($null -ne $value -and ($value -isnot [byte[]] -or $value.Count -ne 12)) { throw 'invalid login approval' }
  if ($null -ne $value -and $value[0] -notin @(2,3,6,7)) { throw 'unknown login approval' }
  return [pscustomobject]@{kind=$kind;enabled=($null -eq $value -or $value[0] -in @(2,6));command=$command}
}

function Set-LoginItem {
  $before = Read-LoginItem
  if ($request.adopt -and $before.kind -eq 'current') { return $before }
  if ($request.adopt -and $before.kind -eq 'none' -and !$request.enabled) { return $before }
  $enabled = if ($request.adopt -and $before.kind -eq 'legacy') {$before.enabled} else {[bool]$request.enabled}
  $priorApproval = (Get-ItemProperty -LiteralPath $approved -Name $loginName -ErrorAction SilentlyContinue).$loginName
  try {
    if ($enabled -or ($request.adopt -and $before.kind -eq 'legacy')) {
      if (![IO.File]::Exists($request.executable)) { throw 'missing desktop executable' }
      if (!(Test-Path -LiteralPath $run)) { New-Item -Path $run -Force | Out-Null }
      $command = '"' + $request.executable + '" --tray'
      New-ItemProperty -LiteralPath $run -Name $loginName -PropertyType String -Value $command -Force | Out-Null
      if ($enabled -and !$request.adopt) {
        if (!(Test-Path -LiteralPath $approved)) { New-Item -Path $approved -Force | Out-Null }
        New-ItemProperty -LiteralPath $approved -Name $loginName -PropertyType Binary -Value ([byte[]]@(2,0,0,0,0,0,0,0,0,0,0,0)) -Force | Out-Null
      }
    } else { Remove-ItemProperty -LiteralPath $run -Name $loginName -ErrorAction SilentlyContinue }
    $after=Read-LoginItem
    if ($after.enabled -ne $enabled -or $after.kind -eq 'legacy') { throw 'login item not verified' }
    return $after
  } catch {
    if ($before.command) { New-ItemProperty -LiteralPath $run -Name $loginName -PropertyType String -Value $before.command -Force | Out-Null }
    else { Remove-ItemProperty -LiteralPath $run -Name $loginName -ErrorAction SilentlyContinue }
    if ($priorApproval) { New-ItemProperty -LiteralPath $approved -Name $loginName -PropertyType Binary -Value $priorApproval -Force | Out-Null }
    else { Remove-ItemProperty -LiteralPath $approved -Name $loginName -ErrorAction SilentlyContinue }
    throw
  }
}

$run = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$approved = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run'
$loginName = 'CodeRoamManager'
switch ($request.action) {
  'probe' {
    $service=Read-LegacyService
    if ($service) { $service | ConvertTo-Json -Compress } else { 'null' }
  }
  'endpoint' { Require-PrivateEndpoint $request.file; 'true' }
  'owner' {
    $owner = Get-CimInstance Win32_Process -Filter ('ProcessId=' + [int]$request.supervisor)
    if (!$owner -or $owner.ParentProcessId -ne [int]$request.parent) { throw 'service child changed' }
    'true'
  }
  'tray-owner' {
    $worker = Get-CimInstance Win32_Process -Filter ('ProcessId=' + [int]$request.supervisor)
    $tray = if ($worker) { Get-CimInstance Win32_Process -Filter ('ProcessId=' + [int]$worker.ParentProcessId) }
    if (!$tray -or !$tray.ExecutablePath -or $tray.Name -ne 'CodeRoam Manager.exe') { 'null'; break }
    $root = Split-Path -Parent $tray.ExecutablePath
    $runtime = Join-Path $root 'resources\bridge-runtime'
    if ($worker.ExecutablePath -ne (Join-Path $runtime 'node.exe') -or
        $worker.CommandLine -notmatch 'service-supervisor\.mjs"? --desktop-owned --config ' -or
        ![IO.File]::Exists((Join-Path $root 'resources\app.asar')) -or
        ((Get-Item -LiteralPath $tray.ExecutablePath).Attributes -band [IO.FileAttributes]::ReparsePoint)) { throw 'legacy tray owner' }
    @{executable=$tray.ExecutablePath;pid=[int]$tray.ProcessId} | ConvertTo-Json -Compress
  }
  'retire' { Disable-LegacyService }
  'login-read' { Read-LoginItem | Select-Object kind,enabled | ConvertTo-Json -Compress }
  'login-set' { Set-LoginItem | Select-Object kind,enabled | ConvertTo-Json -Compress }
  'choose' {
    Add-Type -AssemblyName System.Windows.Forms
    $dialog = [System.Windows.Forms.OpenFileDialog]::new()
    try {
      $dialog.Title = '选择现有电脑服务的 worker.json'
      $dialog.Filter = '托管配置 (*.json)|*.json'
      if ($dialog.ShowDialog() -eq [Windows.Forms.DialogResult]::OK) { ConvertTo-Json -Compress -InputObject $dialog.FileName } else { 'null' }
    } finally { $dialog.Dispose() }
  }
  'confirm' {
    Add-Type -AssemblyName System.Windows.Forms
    $answer = [Windows.Forms.MessageBox]::Show('手机操作尚未完成。仍然退出 CodeRoam？','退出连接服务','YesNo','Warning','Button2')
    if ($answer -eq [Windows.Forms.DialogResult]::Yes) { 'true' } else { 'false' }
  }
  default { throw 'invalid migration action' }
}
