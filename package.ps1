# Builds the release program and puts it, ready to share, in dist\
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot

cargo build --release --locked
if ($LASTEXITCODE -ne 0) { throw 'Build failed' }

$version = (Get-Item target\release\personal_discord.exe).VersionInfo.ProductVersion
New-Item -ItemType Directory -Force dist | Out-Null
Copy-Item target\release\personal_discord.exe 'dist\Voice Chat.exe' -Force
Compress-Archive -Path 'dist\Voice Chat.exe', LICENSE -DestinationPath "dist\VoiceChat-$version-windows-x64.zip" -Force
Get-ChildItem dist | Select-Object Name, Length
