<#
.SYNOPSIS
Installs, upgrades and uninstalls goz's MSI on this machine and checks what
each step leaves.

.DESCRIPTION
For a machine to throw away, elevated: it installs and removes the goz
service, changes the PATH and starts goz-gui. .github/workflows/installer.yml
runs it on a GitHub runner.

It starts where someone coming from 0.8.0 is: goz-gui's per-user MSI
installed, set to start with Windows and running, and the service set up by
`gozd.exe install`. Then it
1. installs the MSI, and checks the files, the service, the PATH and the
   Start menu,
2. starts the installed goz-gui, and checks that the per-user one is gone and
   that Windows starts the new one,
3. upgrades to -NextMsi with the service and goz-gui running,
4. uninstalls, and checks that nothing is left,
5. installs and uninstalls once more, now on a machine without goz.

.EXAMPLE
./installer/test-msi.ps1 -Msi dist/goz-v0.9.0-x64.msi -NextMsi dist/goz-v99.0.0-x64.msi `
    -OldGuiMsi old/goz-gui-v0.8.0-x64.msi -OldGozd old/gozd.exe -ThisMachineIsDisposable
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)] [string] $Msi,
    # The same package with a higher version.
    [Parameter(Mandatory)] [string] $NextMsi,
    # goz-gui's per-user package, 0.8.0 or older.
    [Parameter(Mandatory)] [string] $OldGuiMsi,
    # A gozd.exe from goz's zip.
    [Parameter(Mandatory)] [string] $OldGozd,
    # Where Windows Installer's logs go.
    [string] $LogDir = (Join-Path ([IO.Path]::GetTempPath()) 'goz-msi-logs'),
    # Says that the changes above are fine here.
    [Parameter(Mandatory)] [switch] $ThisMachineIsDisposable
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

if (-not $ThisMachineIsDisposable) { throw 'This installs and removes goz: pass -ThisMachineIsDisposable' }
$identity = [Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()
if (-not $identity.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'Run this in an elevated terminal'
}

New-Item -ItemType Directory -Force -Path $LogDir | Out-Null
$LogDir = (Resolve-Path $LogDir).Path
$folder = Join-Path $env:ProgramFiles 'goz'
$gui = Join-Path $folder 'goz-gui.exe'
$oldFolder = Join-Path $env:LOCALAPPDATA 'Programs\goz-gui'
$oldGui = Join-Path $oldFolder 'goz-gui.exe'
$runKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$menuLink = Join-Path ([Environment]::GetFolderPath('CommonPrograms')) 'goz-gui.lnk'
$oldMenuLink = Join-Path ([Environment]::GetFolderPath('Programs')) 'goz-gui.lnk'
$script:failed = 0

function Test-That([string] $What, [bool] $Ok, $Detail = '') {
    if ($Ok) {
        Write-Host "  ok      $What"
    } else {
        Write-Host "  FAILED  $What $Detail"
        $script:failed++
    }
}

# Runs msiexec to its end. Windows Installer's exit code 3010 is a success
# that needs a restart: a failure here, as nothing should be left in use.
function Invoke-Msi([string] $Step, [string] $Verb, [string] $Package) {
    $log = Join-Path $LogDir "$Step.log"
    $line = "$Verb `"$Package`" /qn /norestart /l*v `"$log`""
    $p = Start-Process msiexec.exe -ArgumentList $line -Wait -PassThru
    Test-That "$Step ends with 0" ($p.ExitCode -eq 0) "(exit code $($p.ExitCode), see $log)"
}

function Wait-Until([scriptblock] $Condition, [int] $Seconds = 60) {
    $end = (Get-Date).AddSeconds($Seconds)
    while (-not (& $Condition)) {
        if ((Get-Date) -gt $end) { return $false }
        Start-Sleep -Milliseconds 500
    }
    $true
}

function Get-GuiFrom([string] $Exe) {
    @(Get-Process goz-gui -ErrorAction SilentlyContinue | Where-Object { $_.Path -eq $Exe })
}

# What Settings > Apps lists under a name.
function Get-Installed([string] $Name) {
    $keys = 'HKLM:\Software\Microsoft\Windows\CurrentVersion\Uninstall\*',
        'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\*'
    @(Get-ItemProperty $keys -ErrorAction SilentlyContinue |
            Where-Object { $_.PSObject.Properties['DisplayName'] -and $_.DisplayName -eq $Name })
}

function Get-MachinePath {
    @([Environment]::GetEnvironmentVariable('Path', 'Machine') -split ';' |
            Where-Object { $_.TrimEnd('\') -eq $folder })
}

function Test-Installed([string] $Version) {
    foreach ($name in 'gozd.exe', 'goz.exe', 'goz-gui.exe', 'LICENSE.txt') {
        Test-That "$name is there" (Test-Path (Join-Path $folder $name))
    }
    $service = Get-CimInstance Win32_Service -Filter "Name='goz'"
    Test-That 'the service is there' ($null -ne $service)
    if ($service) {
        $expected = "`"$folder\gozd.exe`" run --service"
        Test-That 'it runs the installed gozd.exe' ($service.PathName -eq $expected) $service.PathName
        Test-That 'it is running' ($service.State -eq 'Running') $service.State
        Test-That 'it starts with Windows' ($service.StartMode -eq 'Auto') $service.StartMode
        Test-That 'it runs as SYSTEM' ($service.StartName -eq 'LocalSystem') $service.StartName
        Test-That 'it has its description' ($service.Description -like 'Indexes NTFS volumes*')
        # gozd sets this itself once it runs.
        Test-That 'it restarts after a crash' (Wait-Until {
                ((sc.exe qfailure goz) -join "`n") -match 'RESTART' })
    }
    Test-That 'the folder is on the PATH once' (@(Get-MachinePath).Count -eq 1)
    Test-That "goz-gui is in every user's Start menu" (Test-Path $menuLink)
    $apps = @(Get-Installed 'goz')
    Test-That "Settings lists goz $Version alone" (
        $apps.Count -eq 1 -and $apps[0].DisplayVersion -eq $Version) (($apps | ForEach-Object { $_.DisplayVersion }) -join ', ')
    $answer = Wait-Until {
        & (Join-Path $folder 'goz.exe') -n 1 gozd.exe *> $null
        $LASTEXITCODE -eq 0
    }
    Test-That 'goz.exe gets an answer from the service' $answer
}

function Test-Uninstalled {
    Test-That 'the service is gone' ($null -eq (Get-Service goz -ErrorAction SilentlyContinue))
    $left = @(Get-ChildItem $folder -Force -ErrorAction SilentlyContinue | ForEach-Object { $_.Name })
    Test-That 'the folder is gone' (-not (Test-Path $folder)) "(in it: $($left -join ', '))"
    Test-That 'the PATH entry is gone' (@(Get-MachinePath).Count -eq 0)
    Test-That 'the Start menu shortcut is gone' (-not (Test-Path $menuLink))
    Test-That 'Settings no longer lists goz' (@(Get-Installed 'goz').Count -eq 0)
}

function Get-MsiVersion([string] $Path) {
    [regex]::Match([IO.Path]::GetFileName($Path), '\d+\.\d+\.\d+').Value
}

$Msi = (Resolve-Path $Msi).Path
$NextMsi = (Resolve-Path $NextMsi).Path
$OldGuiMsi = (Resolve-Path $OldGuiMsi).Path
$OldGozd = (Resolve-Path $OldGozd).Path

Write-Host 'Before: the per-user goz-gui, and the service from the zip'
Invoke-Msi 'old-install' '/i' $OldGuiMsi
& $OldGozd install
Test-That 'gozd.exe install worked' ($LASTEXITCODE -eq 0)
if (-not (Test-Path $runKey)) { New-Item -Path $runKey | Out-Null }
Set-ItemProperty $runKey 'goz-gui' "`"$oldGui`" -startup"
Start-Process $oldGui
Test-That 'the old goz-gui runs' (Wait-Until { @(Get-GuiFrom $oldGui).Count -gt 0 })
Start-Sleep -Seconds 3

Write-Host 'Install'
Invoke-Msi 'install' '/i' $Msi
Test-Installed (Get-MsiVersion $Msi)

Write-Host 'The first start of the installed goz-gui'
Start-Process $gui
Test-That 'the old goz-gui ended' (Wait-Until { @(Get-GuiFrom $oldGui).Count -eq 0 })
Test-That 'the old goz-gui is uninstalled' (Wait-Until {
        @(Get-Installed 'goz-gui').Count -eq 0 -and -not (Test-Path $oldFolder) })
Test-That 'its Start menu shortcut is gone' (-not (Test-Path $oldMenuLink))
$run = (Get-ItemProperty $runKey).'goz-gui'
Test-That 'Windows starts the installed one' ($run -eq "`"$gui`" -startup") $run
Test-That 'the installed goz-gui runs' (@(Get-GuiFrom $gui).Count -gt 0)

Write-Host 'Upgrade, with goz-gui running'
Invoke-Msi 'upgrade' '/i' $NextMsi
Test-Installed (Get-MsiVersion $NextMsi)

Write-Host 'Uninstall'
Get-Process goz-gui -ErrorAction SilentlyContinue | Stop-Process -Force
Invoke-Msi 'uninstall' '/x' $NextMsi
Test-Uninstalled
Remove-ItemProperty $runKey 'goz-gui' -ErrorAction SilentlyContinue

Write-Host 'Install and uninstall without an older goz'
Invoke-Msi 'fresh-install' '/i' $Msi
Test-Installed (Get-MsiVersion $Msi)
Invoke-Msi 'fresh-uninstall' '/x' $Msi
Test-Uninstalled

if ($script:failed) { throw "$($script:failed) checks failed; Windows Installer's logs are in $LogDir" }
Write-Host 'All checks passed'
