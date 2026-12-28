#Requires -RunAsAdministrator
<#
.SYNOPSIS
    Install hermod-client.exe, which lies beside this script, and start it when you sign in.

.DESCRIPTION
    The program goes to Program Files, where only an administrator can replace it. Run this again to update.
    Not from a command that the client itself runs: this stops it.

.PARAMETER Core
    HOST:PORT of the core. Not needed for an update.

.PARAMETER Fingerprint
    What "hermod-core fingerprint" prints.

.PARAMETER Admin
    Run the client as administrator. Windows asks at each sign-in, and the client does not run if you say no. Its
    settings are then kept where only an administrator can change them, for they decide what runs with those rights.

.PARAMETER Remove
    Take the program and its shortcut away. The settings stay.
#>
param([string]$Core, [string]$Fingerprint, [switch]$Admin, [switch]$Remove)
$ErrorActionPreference = 'Stop'
$folder = "$env:ProgramFiles\Hermod"
$exe = "$folder\hermod-client.exe"
$settings = if ($Admin) { "$folder\settings" } else { "$HOME\.hermod\client" }
$shortcut = "$([Environment]::GetFolderPath('Startup'))\Hermod.lnk"

Get-Process hermod-client -ErrorAction SilentlyContinue | Where-Object Path -eq $exe | Stop-Process -Force -PassThru | Wait-Process
if ($Remove) {
    Remove-Item $shortcut, $exe -ErrorAction SilentlyContinue
    return "removed; settings may be left in $HOME\.hermod\client and $folder\settings"
}
New-Item -ItemType Directory -Force $folder, $settings | Out-Null
if ($Admin) {
    # By number: the names differ between languages. Administrators and the system, nobody else.
    icacls $settings /inheritance:r /grant '*S-1-5-32-544:(OI)(CI)F' '*S-1-5-18:(OI)(CI)F' | Out-Null
    if ($LASTEXITCODE) { throw "cannot protect $settings" }
}
Copy-Item "$PSScriptRoot\hermod-client.exe" $exe -Force
if ($Core) {
    $mine = & $exe --home $settings join $Core $Fingerprint
    if ($LASTEXITCODE) { throw 'join failed' }
    "where the core runs:  hermod-core trust node $($env:COMPUTERNAME.ToLower()) $mine"
} elseif (-not (Test-Path "$settings\client.yaml")) { throw 'the first time, -Core and -Fingerprint are needed' }

$link = (New-Object -ComObject WScript.Shell).CreateShortcut($shortcut)
$link.TargetPath = $exe
$link.Arguments = "--home `"$settings`" tray$(if ($Admin) { ' --admin' })"
$link.WindowStyle = 7  # minimised: on older Windows a console window shows for a moment
$link.Save()
"starts when you sign in; to start it now, open $shortcut"
"settings: $settings\client.yaml"
