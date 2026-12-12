# Tests for install.ps1, Windows PowerShell 5.1 compatible, no modules needed. Run from the
# repository root:
#   powershell -NoProfile -ExecutionPolicy Bypass -File tests\install.tests.ps1
# Nothing real is touched: install.ps1 is dot-sourced (its main part does not run), the user
# PATH is only ever a string here, the registry writers are replaced by stubs that fail the test,
# and every folder is a fresh temporary one.

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2.0

$here = Split-Path -Parent $MyInvocation.MyCommand.Path
$installScript = Join-Path (Split-Path -Parent $here) 'install.ps1'

# install.ps1 must parse without errors (PowerShell 7 only syntax fails here in 5.1).
$tokens = $null
$parseErrors = $null
[void][System.Management.Automation.Language.Parser]::ParseFile($installScript, [ref]$tokens, [ref]$parseErrors)

. $installScript

# Safety net: nothing below may write the real PATH.
function Set-AmtuiUserPath { throw 'a test tried to write the user PATH' }
function Get-AmtuiUserPath { throw 'a test tried to read the user PATH' }
function Send-AmtuiEnvironmentChange { throw 'a test tried to broadcast an environment change' }

$script:Passed = 0
$script:Failed = 0

function Assert-Equal {
    param($Expected, $Actual, [string]$Name)
    if ([string]$Expected -ceq [string]$Actual) { $script:Passed++ }
    else {
        $script:Failed++
        Write-Host "FAIL: $Name" -ForegroundColor Red
        Write-Host "  expected: $Expected"
        Write-Host "  actual:   $Actual"
    }
}

function Assert-True {
    param([bool]$Condition, [string]$Name)
    if ($Condition) { $script:Passed++ }
    else {
        $script:Failed++
        Write-Host "FAIL: $Name" -ForegroundColor Red
    }
}

function Assert-Throws {
    param([scriptblock]$Block, [string]$Like, [string]$Name)
    try {
        & $Block
        $script:Failed++
        Write-Host "FAIL: $Name (nothing was thrown)" -ForegroundColor Red
    }
    catch {
        if ($_.Exception.Message -like $Like) { $script:Passed++ }
        else {
            $script:Failed++
            Write-Host "FAIL: $Name (threw: $($_.Exception.Message))" -ForegroundColor Red
        }
    }
}

function New-TestFolder {
    param([string]$Name)
    $dir = Join-Path $script:TempRoot $Name
    New-Item -ItemType Directory -Force -Path $dir | Out-Null
    return $dir
}

function New-FakePrograms {
    param([string]$Dir, [string]$Content)
    foreach ($name in @('am.exe', 'am-engine.exe', 'am-mcp.exe')) {
        [IO.File]::WriteAllText((Join-Path $Dir $name), "$Content $name")
    }
}

$script:TempRoot = Join-Path ([IO.Path]::GetTempPath()) ('amtui-install-tests-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $script:TempRoot | Out-Null

try {
    # -- the script itself ------------------------------------------------------------------
    Assert-True ($parseErrors.Count -eq 0) "install.ps1 parses in PowerShell $($PSVersionTable.PSVersion) ($($parseErrors | ForEach-Object { $_.Message }))"
    Assert-True (-not (Test-Path variable:script:AmtuiMainRan)) 'dot-sourcing install.ps1 does not run its main part'
    Assert-Equal 'C:\Users\x\AppData\Local\Programs\amtui' $(
        $saved = $env:LOCALAPPDATA
        try { $env:LOCALAPPDATA = 'C:\Users\x\AppData\Local'; Get-AmtuiDefaultInstallDir } finally { $env:LOCALAPPDATA = $saved }
    ) 'the default install folder is under LOCALAPPDATA\Programs'
    $text = [IO.File]::ReadAllText($installScript)
    Assert-True (-not $text.Contains([string][char]0x2014)) 'install.ps1 has no em dash'
    Assert-True (-not $text.Contains('Machine')) 'install.ps1 never touches the machine environment'

    # -- PATH strings -----------------------------------------------------------------------
    $dir = 'C:\Users\Jane Doe\AppData\Local\Programs\amtui'
    Assert-True (Test-AmtuiPathEntry "C:\a;$dir;C:\b" $dir) 'an entry is found'
    Assert-True (Test-AmtuiPathEntry 'C:\a;C:\USERS\JANE DOE\APPDATA\LOCAL\PROGRAMS\AMTUI\' $dir) 'case and a trailing backslash do not matter'
    Assert-True (Test-AmtuiPathEntry "`"$dir`";C:\a" $dir) 'quotes do not matter'
    Assert-True (-not (Test-AmtuiPathEntry 'C:\a;C:\Users\Jane Doe\AppData\Local\Programs\amtui2' $dir)) 'a longer folder name is another folder'
    Assert-True (-not (Test-AmtuiPathEntry '' $dir)) 'an empty PATH holds nothing'

    Assert-Equal $dir (Get-AmtuiPathWithEntry '' $dir) 'an empty PATH becomes the entry'
    Assert-Equal "C:\a;%USERPROFILE%\bin;$dir" (Get-AmtuiPathWithEntry 'C:\a;%USERPROFILE%\bin' $dir) 'the entry goes at the end, variables stay unexpanded'
    Assert-Equal "C:\a;$dir" (Get-AmtuiPathWithEntry 'C:\a;' $dir) 'no doubled separator'
    $already = "C:\a;$($dir.ToUpper())\;C:\b"
    Assert-Equal $already (Get-AmtuiPathWithEntry $already $dir) 'a PATH that has it is unchanged'

    Assert-Equal 'C:\a;C:\b' (Get-AmtuiPathWithoutEntry "C:\a;$dir;C:\b;$dir\" $dir) 'every copy is removed'
    Assert-Equal 'C:\a;;%X%\y' (Get-AmtuiPathWithoutEntry "C:\a;;$dir;%X%\y" $dir) 'everything else stays as it was'
    Assert-Equal 'C:\a' (Get-AmtuiPathWithoutEntry 'C:\a' $dir) 'a PATH without it is unchanged'
    Assert-Equal '' (Get-AmtuiPathWithoutEntry $dir $dir) 'the only entry leaves an empty PATH'
    Assert-Equal '' (Get-AmtuiPathWithoutEntry '' $dir) 'an empty PATH stays empty'
    $original = 'C:\Windows;%LOCALAPPDATA%\Microsoft\WindowsApps;D:\tools'
    Assert-Equal $original (Get-AmtuiPathWithoutEntry (Get-AmtuiPathWithEntry $original $dir) $dir) 'adding then removing gives the original back'

    # Largest plausible PATH: 2,000 entries (about 100 KB, three times the 32,767-character limit
    # of an environment variable). Adding and removing must stay well under a second.
    $entries = New-Object System.Collections.Generic.List[string]
    for ($i = 0; $i -lt 2000; $i++) { $entries.Add("C:\Program Files\Vendor $i\Some Tool\bin") }
    $big = [string]::Join(';', $entries.ToArray())
    $watch = [Diagnostics.Stopwatch]::StartNew()
    $withIt = Get-AmtuiPathWithEntry $big $dir
    $withoutIt = Get-AmtuiPathWithoutEntry $withIt $dir
    $again = Get-AmtuiPathWithEntry $withIt $dir
    $watch.Stop()
    Assert-Equal "$big;$dir" $withIt 'a 2,000-entry PATH gains the entry'
    Assert-Equal $big $withoutIt 'a 2,000-entry PATH loses it again'
    Assert-Equal $withIt $again 'a 2,000-entry PATH is not changed twice'
    Assert-True ($watch.ElapsedMilliseconds -lt 1000) "2,000-entry PATH edits took $($watch.ElapsedMilliseconds) ms (budget 1000 ms)"

    # -- next steps -----------------------------------------------------------------------
    # `powershell -File .\install.ps1` runs in a child process, so the window it was typed in
    # keeps its old PATH: the steps say to open a new terminal, and give am.exe's full path.
    $steps = (Get-AmtuiNextSteps -TokenOk $false -TargetDir $dir) -join "`n"
    Assert-True ($steps.Contains('Open a new terminal window first')) 'the next steps start in a new terminal'
    Assert-True ($steps.Contains("& `"$dir\am.exe`" setup")) 'the next steps give the full path for this window'
    Assert-True ($steps.Contains('  am setup ')) 'without a working token, the next steps start with am setup'
    Assert-True (-not $steps.Contains('If another terminal')) 'no hint that this window already finds am'
    $steps = (Get-AmtuiNextSteps -TokenOk $true -TargetDir $dir) -join "`n"
    Assert-True (-not $steps.Contains('  am setup ')) 'with a working token, am setup is not a step'
    Assert-True ($steps.Contains("& `"$dir\am.exe`"")) 'the full path starts the player'
    Assert-True (-not $steps.Contains("am.exe`" setup")) 'and does not run setup'

    # -- where the programs come from -----------------------------------------------------
    $checkout = New-TestFolder 'checkout'
    [IO.File]::WriteAllText((Join-Path $checkout 'Cargo.toml'), '[workspace]')
    [IO.File]::WriteAllText((Join-Path $checkout 'build.ps1'), '')
    $download = New-TestFolder 'download'
    Assert-Equal (Join-Path $checkout 'target\release') (Get-AmtuiSourceDir $checkout) 'a source checkout installs target\release'
    Assert-Equal $download (Get-AmtuiSourceDir $download) 'a download installs the programs next to the script'

    # -- copying the programs -------------------------------------------------------------
    $source = New-TestFolder 'source'
    $target = Join-Path $script:TempRoot 'Programs\amtui'
    New-FakePrograms $source 'v1'
    Install-AmtuiFiles -SourceDir $source -TargetDir $target
    foreach ($name in @('am.exe', 'am-engine.exe', 'am-mcp.exe')) {
        Assert-Equal "v1 $name" ([IO.File]::ReadAllText((Join-Path $target $name))) "$name is installed"
    }
    New-FakePrograms $source 'v2'
    [IO.File]::WriteAllText((Join-Path $target 'am.exe.old-20260101000000000'), 'leftover')
    Install-AmtuiFiles -SourceDir $source -TargetDir $target
    Assert-Equal 'v2 am.exe' ([IO.File]::ReadAllText((Join-Path $target 'am.exe'))) 'a reinstall replaces the programs'
    Assert-Equal 3 @(Get-ChildItem -LiteralPath $target).Count 'leftovers of an earlier install are cleaned up'

    $incomplete = New-TestFolder 'incomplete'
    [IO.File]::WriteAllText((Join-Path $incomplete 'am.exe'), 'x')
    $nowhere = Join-Path $script:TempRoot 'never-created'
    Assert-Throws { Install-AmtuiFiles -SourceDir $incomplete -TargetDir $nowhere } '*am-engine.exe is missing*' 'a missing program stops the install'
    Assert-True (-not (Test-Path -LiteralPath $nowhere)) 'a stopped install creates nothing'

    # A running program cannot be deleted but is renamed out of the way. A copy of PING.EXE
    # stands in for a running am.exe.
    $running = Join-Path $script:TempRoot 'Running\amtui'
    New-Item -ItemType Directory -Force -Path $running | Out-Null
    Copy-Item -LiteralPath (Join-Path $env:SystemRoot 'System32\PING.EXE') -Destination (Join-Path $running 'am.exe')
    $ping = Start-Process -FilePath (Join-Path $running 'am.exe') -ArgumentList '-n', '30', '127.0.0.1' -WindowStyle Hidden -PassThru
    try {
        Start-Sleep -Milliseconds 300
        Install-AmtuiFiles -SourceDir $source -TargetDir $running
        Assert-Equal 'v2 am.exe' ([IO.File]::ReadAllText((Join-Path $running 'am.exe'))) 'a running am.exe is replaced'
        Assert-Equal 1 @(Get-ChildItem -LiteralPath $running -Filter 'am.exe.old-*').Count 'the running one was renamed out of the way'
    }
    finally {
        Stop-Process -Id $ping.Id -Force -ErrorAction SilentlyContinue
        $ping.WaitForExit(5000) | Out-Null
    }

    # -- uninstalling ---------------------------------------------------------------------
    [IO.File]::WriteAllText((Join-Path $target 'notes.txt'), 'the user put this here')
    Assert-True (-not (Uninstall-AmtuiFiles -TargetDir $target)) 'a folder holding other files stays'
    Assert-True (Test-Path -LiteralPath (Join-Path $target 'notes.txt')) 'files amtui did not put there are kept'
    Assert-True (-not (Test-Path -LiteralPath (Join-Path $target 'am.exe'))) 'the programs are removed'
    Remove-Item -LiteralPath (Join-Path $target 'notes.txt')
    Assert-True (Uninstall-AmtuiFiles -TargetDir $target) 'an emptied folder is removed'
    Assert-True (-not (Test-Path -LiteralPath $target)) 'the install folder is gone'
    Assert-True (Uninstall-AmtuiFiles -TargetDir $target) 'uninstalling twice is fine'
    Assert-True (Uninstall-AmtuiFiles -TargetDir $running) 'leftovers of a running program are removed too'

    # -- user data ------------------------------------------------------------------------
    $roaming = New-TestFolder 'Roaming\amtui'
    $local = New-TestFolder 'Local\amtui'
    [IO.File]::WriteAllText((Join-Path $roaming 'user-token.txt'), 'not a real token')
    [IO.File]::WriteAllText((Join-Path $local 'library.db'), 'x')
    $other = New-TestFolder 'Roaming\Important'
    Assert-Throws { Remove-AmtuiData -Folders @($other) } '*not an amtui folder*' 'only folders named amtui are deleted'
    Assert-True (Test-Path -LiteralPath $other) 'the other folder is untouched'
    Remove-AmtuiData -Folders @($roaming, $local, (Join-Path $script:TempRoot 'Missing\amtui'))
    Assert-True (-not (Test-Path -LiteralPath $roaming) -and -not (Test-Path -LiteralPath $local)) '-RemoveData deletes both data folders'
}
finally {
    Remove-Item -LiteralPath $script:TempRoot -Recurse -Force -ErrorAction SilentlyContinue
}

Write-Host "$($script:Passed) passed, $($script:Failed) failed"
if ($script:Failed -gt 0) { exit 1 }
exit 0
