# Installs acermiracast-client on this Windows PC: the PC then shows the presentation like the
# projector (README, "Client"). Run as administrator in the folder with acermiracast-client.exe:
#   .\install.ps1 -Server 10.21.0.232 [-Name "TV Wohnzimmer"] [-Fullscreen]
#   .\install.ps1 -Remove
#Requires -RunAsAdministrator
param([string]$Server, [string]$Name, [switch]$Fullscreen, [switch]$Remove)
$ErrorActionPreference = 'Stop'
$dir = Join-Path $env:ProgramFiles 'AcerMiracast Client'
$exe = Join-Path $dir 'acermiracast-client.exe'
$link = Join-Path ([Environment]::GetFolderPath('CommonStartup')) 'AcerMiracast Client.lnk'
$rule = 'AcerMiracast Client'

Get-Process acermiracast-client -ErrorAction SilentlyContinue | Stop-Process -Force
Get-NetFirewallRule -DisplayName $rule -ErrorAction SilentlyContinue | Remove-NetFirewallRule
if ($Remove) {
    Remove-Item -Force $link -ErrorAction SilentlyContinue
    Remove-Item -Recurse -Force $dir -ErrorAction SilentlyContinue
    Write-Host 'AcerMiracast Client entfernt'
    return
}
if (-not $Server) { throw 'Bitte -Server <Adresse des AcerMiracast-Servers> angeben, z. B. -Server 10.21.0.232' }
$serverHost = ($Server -split ':')[0]
$serverIp = [Net.Dns]::GetHostAddresses($serverHost) | Where-Object AddressFamily -eq 'InterNetwork' | Select-Object -First 1
if (-not $serverIp) { throw "Server $serverHost nicht gefunden" }

New-Item -ItemType Directory -Force $dir | Out-Null
Copy-Item (Join-Path $PSScriptRoot 'acermiracast-client.exe') $exe -Force

# ffplay (part of ffmpeg) shows the picture; a link next to the client is found without PATH
$local = Join-Path $dir 'ffplay.exe'
if (-not (Get-Command ffplay -ErrorAction SilentlyContinue)) {
    Write-Host '== ffplay fehlt, installiere ffmpeg mit winget'
    winget install --exact --id Gyan.FFmpeg --scope machine
    $env:Path = [Environment]::GetEnvironmentVariable('Path', 'Machine') + ';' + [Environment]::GetEnvironmentVariable('Path', 'User')
}
$ffplay = Get-Command ffplay -ErrorAction SilentlyContinue
if ($ffplay -and $ffplay.Source -ne $local) {
    Remove-Item -Force $local -ErrorAction SilentlyContinue
    New-Item -ItemType SymbolicLink -Path $local -Target $ffplay.Source | Out-Null
}
if (-not $ffplay) { Write-Warning 'ffplay nicht gefunden: ohne ffplay kommt das Bild an, wird aber nicht gezeigt' }

# only the server may connect (control channel TCP 63630, picture TCP and UDP 2425)
New-NetFirewallRule -DisplayName $rule -Direction Inbound -Program $exe -RemoteAddress $serverIp.IPAddressToString `
    -Action Allow | Out-Null

$arguments = "--server $Server"
if ($Name) { $arguments += " --name `"$($Name -replace '"', '')`"" }
if ($Fullscreen) { $arguments += ' --fullscreen' }
$shortcut = (New-Object -ComObject WScript.Shell).CreateShortcut($link)
$shortcut.TargetPath = $exe
$shortcut.Arguments = $arguments
$shortcut.WorkingDirectory = $dir
$shortcut.WindowStyle = 7   # console window minimized
$shortcut.Save()

# start it now as the signed-in user (not as administrator), like at every sign-in
Start-Process explorer.exe -ArgumentList "`"$link`""
Write-Host "AcerMiracast Client installiert: $exe $arguments"
Write-Host 'Startet bei jeder Anmeldung. Im Panel unter "Verwaltung", "Ziele" erscheint er nach ein paar Sekunden: dort einmal "Zulassen" druecken.'
