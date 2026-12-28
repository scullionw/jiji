# Exercise Setup on a fresh Windows runner, including the user's real Start menu and PATH.
$ErrorActionPreference = "Stop"
$PSNativeCommandUseErrorActionPreference = $true
$name = "Jiji_alpha_windows_x86_64"
$setup = (Resolve-Path "target/alpha/$name-setup.exe").Path
$zip = "target/alpha/$name.zip"
$folder = "$env:LOCALAPPDATA\Programs\Jiji"
$desktop = "$folder\jiji-desktop.exe"
$shortcut = Join-Path ([Environment]::GetFolderPath("Programs")) "Jiji.lnk"
$desktopShortcut = Join-Path ([Environment]::GetFolderPath("DesktopDirectory")) "Jiji.lnk"
$uninstall = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\com.lauf.jiji_is1"
$profileDir = "$env:LOCALAPPDATA\com.lauf.jiji"
if (!$env:RUNNER_TEMP -or (Test-Path $folder) -or (Test-Path $uninstall) -or
    (Test-Path $shortcut) -or (Test-Path $desktopShortcut) -or (Test-Path $profileDir)) {
    throw "Run this test on a clean Windows runner"
}

foreach ($file in $setup, $zip) {
    if ((Get-FileHash $file).Hash -ne (Get-Content "$file.sha256").Split(" ")[0]) {
        throw "Checksum failed for $file"
    }
}
Expand-Archive $zip "$env:RUNNER_TEMP\portable"
$portable = "$env:RUNNER_TEMP\portable\$name"
$version = (Get-Content "$portable\VERSION").Split(" ")[1]
# Inno Setup fills a fixed-width ProductVersion field with trailing spaces.
$setupVersion = (Get-Item $setup).VersionInfo.ProductVersion.TrimEnd(' ')
if ($setupVersion -cne $version) {
    throw "Expected Setup product version '$version', got '$setupVersion'"
}

function Invoke-JijiSetup($program, $options = "") {
    $flags = "/VERYSILENT /SUPPRESSMSGBOXES /NORESTART $options"
    $result = Start-Process -FilePath $program -ArgumentList $flags -PassThru -Wait
    if ($result.ExitCode -ne 0) { throw "$program exited with $($result.ExitCode)" }
}

$originalPath = [string][Environment]::GetEnvironmentVariable("Path", "User")
New-Item -ItemType Directory -Path $profileDir | Out-Null
Set-Content "$profileDir\keep.txt" "profile"

# Installing twice must refresh both files in place without duplicating PATH.
Invoke-JijiSetup $setup
if (!(Test-Path $desktop)) { throw "Missing installed desktop" }
if (Test-Path $desktopShortcut) { throw "Unexpected desktop shortcut" }
# Simulate an older alpha with the same numeric file version. The installer
# must replace it even when Windows considers the two versions identical.
Copy-Item "$folder\jiji.exe" $desktop -Force
Invoke-JijiSetup $setup "/MERGETASKS=desktopicon"
$registration = Get-ItemProperty $uninstall
if ($registration.DisplayVersion -ne $version -or $registration.DisplayName -ne "Jiji") {
    throw "Incorrect Installed apps entry"
}
$shell = New-Object -ComObject WScript.Shell
foreach ($link in $shortcut, $desktopShortcut) {
    if (!(Test-Path $link) -or $shell.CreateShortcut($link).TargetPath -ne $desktop) {
        throw "Incorrect shortcut at $link"
    }
}
$userPath = [Environment]::GetEnvironmentVariable("Path", "User")
if (@($userPath.Split(";") | Where-Object { $_ -eq $folder }).Count -ne 1) {
    throw "Expected exactly one Jiji PATH entry"
}
foreach ($exe in "jiji.exe", "jiji-desktop.exe") {
    if ((Get-FileHash "$folder\$exe").Hash -ne (Get-FileHash "$portable\$exe").Hash) {
        throw "Installed $exe differs from the portable build"
    }
    $info = (Get-Item "$folder\$exe").VersionInfo
    if ($info.ProductVersion -ne $version -or $info.OriginalFilename -ne $exe) {
        throw "Incorrect Windows version information for $exe"
    }
    $imports = llvm-readobj --coff-imports "$folder\$exe"
    if ($imports -match 'Name: (vcruntime|msvcp|concrt)\d+.*\.dll') {
        throw "$exe requires a separate Visual C++ runtime"
    }
}

python scripts/test-control.py $desktop --windowed
python scripts/test-windows.py $desktop --windowed
# A nested checkout and jj's long operation IDs exceed MAX_PATH.
$env:TEMP = "$env:RUNNER_TEMP\a Windows profile with spaces and a long temporary path"
$env:TMP = $env:TEMP
New-Item -ItemType Directory -Path $env:TEMP | Out-Null
$env:Path = "$env:Path;$userPath"
if ((Get-Command jiji.exe).Source -ne "$folder\jiji.exe") { throw "Wrong jiji on PATH" }
jiji.exe demo

Invoke-JijiSetup ($registration.UninstallString.Trim('"'))
foreach ($item in $desktop, "$folder\jiji.exe", $shortcut, $desktopShortcut, $uninstall) {
    if (Test-Path $item) { throw "Uninstall left $item" }
}
if ([string][Environment]::GetEnvironmentVariable("Path", "User") -cne $originalPath) {
    throw "Uninstall changed the original user PATH"
}
if ((Get-Content "$profileDir\keep.txt") -ne "profile") { throw "Uninstall changed the profile" }
