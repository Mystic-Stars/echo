param([string]$Compiler = "ISCC.exe", [string]$TargetRoot = $env:TEMP)
$ErrorActionPreference = "Stop"
$id = "EchoDesktop-" + [guid]::NewGuid().ToString("N")
$root = (New-Item -ItemType Directory -Path (Join-Path $env:TEMP $id)).FullName
Write-Host "Fixture logs in $root"
& $Compiler /Q "/O$root" "$PSScriptRoot\test-desktop.iss"
if ($LASTEXITCODE) { throw "Fixture compilation failed" }
$shell = New-Object -ComObject WScript.Shell

function Invoke-FixtureStep($step, $task, $expected) {
    $exe = if ($step -eq "uninstall") { "$dir\app\unins000.exe" } else { "$dir\fixture.exe" }
    $params = "/VERYSILENT /NORESTART /SUPPRESSMSGBOXES /LOG=`"$dir\$step.log`" $task"
    $process = Start-Process $exe -WindowStyle Hidden -ArgumentList $params -PassThru -Wait
    if ($process.ExitCode -ne 0 -or (Test-Path -LiteralPath $link) -ne $expected) {
        throw "Failed $dir\$step"
    }
    if ($expected) {
        $shortcut = $shell.CreateShortcut($link)
        if ($shortcut.TargetPath -ne "$dir\app\Echo.exe" -or $shortcut.WorkingDirectory -ne "$dir\app") {
            throw "Incorrect shortcut in $step"
        }
    }
    if (-not (Test-Path -LiteralPath "$target\keep.txt")) { throw "Lost unrelated file" }
    Write-Host "$case $step OK"
}

foreach ($case in "normal", "junction") {
    $dir = (New-Item -ItemType Directory -Path "$root\$case").FullName
    Copy-Item "$root\fixture.exe" $dir
    $target = "$dir\Desktop"
    if ($case -eq "junction") {
        $target = Join-Path $TargetRoot "$id-桌面 Test"
    }
    New-Item -ItemType Directory -Path $target | Out-Null
    if ($case -eq "junction") {
        New-Item -ItemType Junction -Path "$dir\Desktop" -Target $target | Out-Null
    }
    New-Item -ItemType File -Path "$target\keep.txt" | Out-Null
    $link = "$target\Echo.lnk"
    Invoke-FixtureStep default "" $false
    Invoke-FixtureStep enable "/TASKS=desktopicon" $true
    Invoke-FixtureStep upgrade "/TASKS=desktopicon" $true
    Invoke-FixtureStep disable "/TASKS=!desktopicon" $false
    Invoke-FixtureStep reenable "/TASKS=desktopicon" $true
    Invoke-FixtureStep uninstall "" $false
    if (Test-Path -LiteralPath "$dir\app\Echo.exe") { throw "Failed to uninstall" }
}
