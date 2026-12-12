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

# Safety net: nothing below may write the real PATH, touch the Run key or a running prestissimo-relay.
function Set-PrestissimoUserPath { throw 'a test tried to write the user PATH' }
function Get-PrestissimoUserPath { throw 'a test tried to read the user PATH' }
function Send-PrestissimoEnvironmentChange { throw 'a test tried to broadcast an environment change' }
function Get-PrestissimoRunValue { throw 'a test tried to read the Run key' }
function Remove-PrestissimoRunValue { throw 'a test tried to change the Run key' }
function Stop-PrestissimoRelay { throw 'a test tried to stop prestissimo-relay' }
function Start-PrestissimoRelay { throw 'a test tried to start prestissimo-relay' }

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
    foreach ($name in @('prestissimo.exe', 'prestissimo-engine.exe', 'prestissimo-mcp.exe', 'prestissimo-relay.exe')) {
        [IO.File]::WriteAllText((Join-Path $Dir $name), "$Content $name")
    }
}

$script:TempRoot = Join-Path ([IO.Path]::GetTempPath()) ('prestissimo-install-tests-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $script:TempRoot | Out-Null

try {
    # -- the script itself ------------------------------------------------------------------
    Assert-True ($parseErrors.Count -eq 0) "install.ps1 parses in PowerShell $($PSVersionTable.PSVersion) ($($parseErrors | ForEach-Object { $_.Message }))"
    Assert-True (-not (Test-Path variable:script:PrestissimoMainRan)) 'dot-sourcing install.ps1 does not run its main part'
    Assert-Equal 'C:\Users\x\AppData\Local\Programs\prestissimo' $(
        $saved = $env:LOCALAPPDATA
        try { $env:LOCALAPPDATA = 'C:\Users\x\AppData\Local'; Get-PrestissimoDefaultInstallDir } finally { $env:LOCALAPPDATA = $saved }
    ) 'the default install folder is under LOCALAPPDATA\Programs'
    $text = [IO.File]::ReadAllText($installScript)
    Assert-True (-not $text.Contains([string][char]0x2014)) 'install.ps1 has no em dash'
    Assert-True (-not $text.Contains('Machine')) 'install.ps1 never touches the machine environment'

    # -- PATH strings -----------------------------------------------------------------------
    $dir = 'C:\Users\Jane Doe\AppData\Local\Programs\prestissimo'
    Assert-True (Test-PrestissimoPathEntry "C:\a;$dir;C:\b" $dir) 'an entry is found'
    Assert-True (Test-PrestissimoPathEntry 'C:\a;C:\USERS\JANE DOE\APPDATA\LOCAL\PROGRAMS\PRESTISSIMO\' $dir) 'case and a trailing backslash do not matter'
    Assert-True (Test-PrestissimoPathEntry "`"$dir`";C:\a" $dir) 'quotes do not matter'
    Assert-True (-not (Test-PrestissimoPathEntry 'C:\a;C:\Users\Jane Doe\AppData\Local\Programs\prestissimo2' $dir)) 'a longer folder name is another folder'
    Assert-True (-not (Test-PrestissimoPathEntry '' $dir)) 'an empty PATH holds nothing'

    Assert-Equal $dir (Get-PrestissimoPathWithEntry '' $dir) 'an empty PATH becomes the entry'
    Assert-Equal "C:\a;%USERPROFILE%\bin;$dir" (Get-PrestissimoPathWithEntry 'C:\a;%USERPROFILE%\bin' $dir) 'the entry goes at the end, variables stay unexpanded'
    Assert-Equal "C:\a;$dir" (Get-PrestissimoPathWithEntry 'C:\a;' $dir) 'no doubled separator'
    $already = "C:\a;$($dir.ToUpper())\;C:\b"
    Assert-Equal $already (Get-PrestissimoPathWithEntry $already $dir) 'a PATH that has it is unchanged'

    Assert-Equal 'C:\a;C:\b' (Get-PrestissimoPathWithoutEntry "C:\a;$dir;C:\b;$dir\" $dir) 'every copy is removed'
    Assert-Equal 'C:\a;;%X%\y' (Get-PrestissimoPathWithoutEntry "C:\a;;$dir;%X%\y" $dir) 'everything else stays as it was'
    Assert-Equal 'C:\a' (Get-PrestissimoPathWithoutEntry 'C:\a' $dir) 'a PATH without it is unchanged'
    Assert-Equal '' (Get-PrestissimoPathWithoutEntry $dir $dir) 'the only entry leaves an empty PATH'
    Assert-Equal '' (Get-PrestissimoPathWithoutEntry '' $dir) 'an empty PATH stays empty'
    $original = 'C:\Windows;%LOCALAPPDATA%\Microsoft\WindowsApps;D:\tools'
    Assert-Equal $original (Get-PrestissimoPathWithoutEntry (Get-PrestissimoPathWithEntry $original $dir) $dir) 'adding then removing gives the original back'

    # Largest plausible PATH: 2,000 entries (about 100 KB, three times the 32,767-character limit
    # of an environment variable). Adding and removing must stay well under a second.
    $entries = New-Object System.Collections.Generic.List[string]
    for ($i = 0; $i -lt 2000; $i++) { $entries.Add("C:\Program Files\Vendor $i\Some Tool\bin") }
    $big = [string]::Join(';', $entries.ToArray())
    $watch = [Diagnostics.Stopwatch]::StartNew()
    $withIt = Get-PrestissimoPathWithEntry $big $dir
    $withoutIt = Get-PrestissimoPathWithoutEntry $withIt $dir
    $again = Get-PrestissimoPathWithEntry $withIt $dir
    $watch.Stop()
    Assert-Equal "$big;$dir" $withIt 'a 2,000-entry PATH gains the entry'
    Assert-Equal $big $withoutIt 'a 2,000-entry PATH loses it again'
    Assert-Equal $withIt $again 'a 2,000-entry PATH is not changed twice'
    Assert-True ($watch.ElapsedMilliseconds -lt 1000) "2,000-entry PATH edits took $($watch.ElapsedMilliseconds) ms (budget 1000 ms)"

    # -- next steps -----------------------------------------------------------------------
    # `powershell -File .\install.ps1` runs in a child process, so the window it was typed in
    # keeps its old PATH: the steps say to open a new terminal, and give prestissimo.exe's full path.
    $steps = (Get-PrestissimoNextSteps -TokenOk $false -TargetDir $dir) -join "`n"
    Assert-True ($steps.Contains('Open a new terminal window first')) 'the next steps start in a new terminal'
    Assert-True ($steps.Contains("& `"$dir\prestissimo.exe`" setup")) 'the next steps give the full path for this window'
    Assert-True ($steps.Contains('  prestissimo setup ')) 'without a working token, the next steps start with prestissimo setup'
    Assert-True (-not $steps.Contains('If another terminal')) 'no hint that this window already finds am'
    $steps = (Get-PrestissimoNextSteps -TokenOk $true -TargetDir $dir) -join "`n"
    Assert-True (-not $steps.Contains('  prestissimo setup ')) 'with a working token, prestissimo setup is not a step'
    Assert-True ($steps.Contains("& `"$dir\prestissimo.exe`"")) 'the full path starts the player'
    Assert-True (-not $steps.Contains("prestissimo.exe`" setup")) 'and does not run setup'

    # -- where the programs come from -----------------------------------------------------
    $checkout = New-TestFolder 'checkout'
    [IO.File]::WriteAllText((Join-Path $checkout 'Cargo.toml'), '[workspace]')
    [IO.File]::WriteAllText((Join-Path $checkout 'build.ps1'), '')
    $download = New-TestFolder 'download'
    Assert-Equal (Join-Path $checkout 'target\release') (Get-PrestissimoSourceDir $checkout) 'a source checkout installs target\release'
    Assert-Equal $download (Get-PrestissimoSourceDir $download) 'a download installs the programs next to the script'

    # -- copying the programs -------------------------------------------------------------
    $source = New-TestFolder 'source'
    $target = Join-Path $script:TempRoot 'Programs\prestissimo'
    New-FakePrograms $source 'v1'
    Install-PrestissimoFiles -SourceDir $source -TargetDir $target
    foreach ($name in @('prestissimo.exe', 'prestissimo-engine.exe', 'prestissimo-mcp.exe', 'prestissimo-relay.exe')) {
        Assert-Equal "v1 $name" ([IO.File]::ReadAllText((Join-Path $target $name))) "$name is installed"
    }
    New-FakePrograms $source 'v2'
    [IO.File]::WriteAllText((Join-Path $target 'prestissimo.exe.old-20260101000000000'), 'leftover')
    Install-PrestissimoFiles -SourceDir $source -TargetDir $target
    Assert-Equal 'v2 prestissimo.exe' ([IO.File]::ReadAllText((Join-Path $target 'prestissimo.exe'))) 'a reinstall replaces the programs'
    Assert-Equal 'v2 prestissimo.exe' ([IO.File]::ReadAllText((Join-Path $target 'prs.exe'))) 'prs is the same program as prestissimo, also after a reinstall'
    Assert-Equal 5 @(Get-ChildItem -LiteralPath $target).Count 'leftovers of an earlier install are cleaned up (four programs and prs)'

    $incomplete = New-TestFolder 'incomplete'
    [IO.File]::WriteAllText((Join-Path $incomplete 'prestissimo.exe'), 'x')
    $nowhere = Join-Path $script:TempRoot 'never-created'
    Assert-Throws { Install-PrestissimoFiles -SourceDir $incomplete -TargetDir $nowhere } '*prestissimo-engine.exe is missing*' 'a missing program stops the install'
    Assert-True (-not (Test-Path -LiteralPath $nowhere)) 'a stopped install creates nothing'

    # A running program cannot be deleted but is renamed out of the way. A copy of PING.EXE
    # stands in for a running prestissimo.exe.
    $running = Join-Path $script:TempRoot 'Running\prestissimo'
    New-Item -ItemType Directory -Force -Path $running | Out-Null
    Copy-Item -LiteralPath (Join-Path $env:SystemRoot 'System32\PING.EXE') -Destination (Join-Path $running 'prestissimo.exe')
    $ping = Start-Process -FilePath (Join-Path $running 'prestissimo.exe') -ArgumentList '-n', '30', '127.0.0.1' -WindowStyle Hidden -PassThru
    try {
        Start-Sleep -Milliseconds 300
        Install-PrestissimoFiles -SourceDir $source -TargetDir $running
        Assert-Equal 'v2 prestissimo.exe' ([IO.File]::ReadAllText((Join-Path $running 'prestissimo.exe'))) 'a running prestissimo.exe is replaced'
        Assert-Equal 1 @(Get-ChildItem -LiteralPath $running -Filter 'prestissimo.exe.old-*').Count 'the running one was renamed out of the way'
    }
    finally {
        Stop-Process -Id $ping.Id -Force -ErrorAction SilentlyContinue
        $ping.WaitForExit(5000) | Out-Null
    }

    # -- the claude.ai relay Worker's source --------------------------------------------------
    $relayRoot = New-TestFolder 'relay-checkout'
    Assert-True ($null -eq (Get-PrestissimoRelaySource $relayRoot)) 'no relay folder, no relay source'
    $relaySource = Join-Path $relayRoot 'relay'
    foreach ($dir in @('src', 'test', 'node_modules\wrangler', 'node_modules\.bin', '.wrangler\state', 'dist', 'src\node_modules\x')) {
        New-Item -ItemType Directory -Force -Path (Join-Path $relaySource $dir) | Out-Null
    }
    $relayFiles = @{
        'package.json' = '{}'; 'package-lock.json' = '{}'; 'wrangler.jsonc' = '{}'; 'README.md' = 'relay';
        'src\index.ts' = 'export default {}'; 'test\link.test.ts' = 'test'; '.gitignore' = 'node_modules/';
        '.dev.vars.example' = 'RELAY_SECRET='; '.dev.vars' = 'RELAY_SECRET=a-real-local-secret';
        '.dev.vars.production' = 'RELAY_SECRET=another'; '.env' = 'X=1'; '.env.local' = 'Y=2';
        'node_modules\wrangler\package.json' = '{}'; '.wrangler\state\kv.sqlite' = 'state'; 'dist\index.js' = 'built';
        'src\node_modules\x\y.js' = 'nested'
    }
    foreach ($name in $relayFiles.Keys) { [IO.File]::WriteAllText((Join-Path $relaySource $name), $relayFiles[$name]) }
    $old = (Get-Date).AddDays(-30)
    (Get-Item -LiteralPath (Join-Path $relaySource 'package-lock.json')).LastWriteTime = $old
    Assert-Equal $relaySource (Get-PrestissimoRelaySource $relayRoot) 'the relay source is found'

    $installed = Join-Path $script:TempRoot 'Programs\relay-target'
    New-Item -ItemType Directory -Force -Path (Join-Path $installed 'relay\node_modules\wrangler') | Out-Null
    [IO.File]::WriteAllText((Join-Path $installed 'relay\node_modules\wrangler\package.json'), 'installed by prestissimo connect')
    [IO.File]::WriteAllText((Join-Path $installed 'relay\stale.ts'), 'from an older prestissimo')
    Install-PrestissimoRelay -SourceDir $relaySource -TargetDir $installed
    $r = Join-Path $installed 'relay'
    foreach ($kept in @('package.json', 'package-lock.json', 'wrangler.jsonc', 'README.md', 'src\index.ts', 'test\link.test.ts', '.gitignore', '.dev.vars.example')) {
        Assert-True (Test-Path -LiteralPath (Join-Path $r $kept) -PathType Leaf) "the relay's $kept is installed"
    }
    foreach ($skipped in @('.dev.vars', '.dev.vars.production', '.env', '.env.local', '.wrangler', 'dist', 'src\node_modules')) {
        Assert-True (-not (Test-Path -LiteralPath (Join-Path $r $skipped))) "the relay's $skipped is not installed"
    }
    Assert-Equal 'installed by prestissimo connect' ([IO.File]::ReadAllText((Join-Path $r 'node_modules\wrangler\package.json'))) 'the packages prestissimo connect installed are kept'
    Assert-Equal 1 @(Get-ChildItem -LiteralPath (Join-Path $r 'node_modules') -Recurse -File).Count 'nothing of the source node_modules is copied'
    Assert-True (-not (Test-Path -LiteralPath (Join-Path $r 'stale.ts'))) 'files of an older install are replaced'
    Assert-True ([Math]::Abs(((Get-Item -LiteralPath (Join-Path $r 'package-lock.json')).LastWriteTime - $old).TotalSeconds) -lt 2) 'file times are kept (prestissimo connect compares them)'
    $text = ''
    foreach ($f in @(Get-ChildItem -LiteralPath $r -Recurse -File -Force)) { $text += [IO.File]::ReadAllText($f.FullName) }
    Assert-True (-not $text.Contains('a-real-local-secret')) 'no local secret reaches the install folder'

    Assert-True (Test-PrestissimoRelaySkipped 'node_modules') 'node_modules is skipped'
    Assert-True (Test-PrestissimoRelaySkipped '.env.production') '.env variants are skipped'
    Assert-True (-not (Test-PrestissimoRelaySkipped '.env.example')) 'templates are kept'
    Assert-True (-not (Test-PrestissimoRelaySkipped 'environment.ts')) 'names that only start like .env are kept'

    # Largest plausible source: a fully installed relay (5,000 package files) beside 300 source
    # files. The packages are never walked into, so the copy stays well under a few seconds.
    $bigRoot = New-TestFolder 'relay-big'
    $big = Join-Path $bigRoot 'relay'
    for ($d = 0; $d -lt 50; $d++) {
        $pkg = Join-Path $big "node_modules\pkg$d"
        New-Item -ItemType Directory -Force -Path $pkg | Out-Null
        for ($i = 0; $i -lt 100; $i++) { [IO.File]::WriteAllText((Join-Path $pkg "f$i.js"), 'x') }
    }
    for ($d = 0; $d -lt 10; $d++) {
        $src = Join-Path $big "src\area$d"
        New-Item -ItemType Directory -Force -Path $src | Out-Null
        for ($i = 0; $i -lt 30; $i++) { [IO.File]::WriteAllText((Join-Path $src "m$i.ts"), 'export {}') }
    }
    [IO.File]::WriteAllText((Join-Path $big 'package.json'), '{}')
    $bigTarget = Join-Path $script:TempRoot 'Programs\relay-big-target'
    $watch = [Diagnostics.Stopwatch]::StartNew()
    Install-PrestissimoRelay -SourceDir $big -TargetDir $bigTarget
    $watch.Stop()
    Assert-Equal 301 @(Get-ChildItem -LiteralPath (Join-Path $bigTarget 'relay') -Recurse -File).Count 'every source file and no package file is installed'
    Assert-True ($watch.ElapsedMilliseconds -lt 10000) "installing the relay beside 5,000 package files took $($watch.ElapsedMilliseconds) ms (budget 10000 ms)"

    # -- the Run value prestissimo connect claude-web adds ------------------------------------------
    $dir = 'C:\Users\Jane Doe\AppData\Local\Programs\prestissimo'
    Assert-True (Test-PrestissimoRunValueOurs "`"$dir\prestissimo-relay.exe`"" $dir) 'the quoted prestissimo-relay.exe of this install is ours'
    Assert-True (Test-PrestissimoRunValueOurs "`"$($dir.ToUpper())\PRESTISSIMO-RELAY.EXE`"" $dir) 'case does not matter'
    Assert-True (Test-PrestissimoRunValueOurs 'C:\prestissimo\prestissimo-relay.exe --flag' 'C:\prestissimo') 'an unquoted path with arguments'
    Assert-True (-not (Test-PrestissimoRunValueOurs "`"D:\other\prestissimo-relay.exe`"" $dir)) 'another install is not ours'
    Assert-True (-not (Test-PrestissimoRunValueOurs "`"$dir\prestissimo.exe`"" $dir)) 'another program is not ours'
    Assert-True (-not (Test-PrestissimoRunValueOurs '' $dir)) 'no value is not ours'
    Assert-True (-not (Test-PrestissimoRunValueOurs "`"$dir\prestissimo-relay.exe" $dir)) 'a broken quote is not ours'

    # -- an update while prestissimo-relay runs ----------------------------------------------------
    # Stop-PrestissimoRelay and Start-PrestissimoRelay are replaced, inside each block only, by stubs that
    # record what happened (no real prestissimo-relay is stopped or started).
    $update = New-TestFolder 'update-source'
    New-FakePrograms $update 'v3'
    $updateTarget = Join-Path $script:TempRoot 'Programs\update-target'
    $events = New-Object System.Collections.Generic.List[string]
    & {
        function Stop-PrestissimoRelay { param([string]$TargetDir) $events.Add('stop'); return $true }
        function Start-PrestissimoRelay { param([string]$TargetDir) $events.Add('start') }
        Update-PrestissimoInstallFolder -SourceDir $update -TargetDir $updateTarget -RelaySource $relaySource | Out-Null
    }
    Assert-Equal 'stop,start' ($events -join ',') 'a running prestissimo-relay is stopped for the copy and started again after'
    Assert-Equal 'v3 prestissimo-relay.exe' ([IO.File]::ReadAllText((Join-Path $updateTarget 'prestissimo-relay.exe'))) 'the new prestissimo-relay is in place'
    Assert-True (Test-Path -LiteralPath (Join-Path $updateTarget 'relay\package.json') -PathType Leaf) 'and the relay Worker'

    $events.Clear()
    & {
        function Stop-PrestissimoRelay { param([string]$TargetDir) $events.Add('stop'); return $true }
        function Start-PrestissimoRelay { param([string]$TargetDir) $events.Add('start') }
        function Install-PrestissimoRelay { param([string]$SourceDir, [string]$TargetDir) throw 'the relay copy failed' }
        try { Update-PrestissimoInstallFolder -SourceDir $update -TargetDir $updateTarget -RelaySource $relaySource | Out-Null }
        catch { $events.Add("threw: $($_.Exception.Message)") }
    }
    Assert-Equal 'stop,start,threw: the relay copy failed' ($events -join ',') 'a copy that fails part way still starts prestissimo-relay again, then reports the failure'

    $events.Clear()
    & {
        function Stop-PrestissimoRelay { param([string]$TargetDir) $events.Add('stop'); return $true }
        function Start-PrestissimoRelay { param([string]$TargetDir) $events.Add('start') }
        try { Update-PrestissimoInstallFolder -SourceDir $incomplete -TargetDir $updateTarget -RelaySource $relaySource | Out-Null }
        catch { $events.Add("threw: $($_.Exception.Message)") }
    }
    Assert-True (($events -join ',') -like 'threw: prestissimo-engine.exe is missing*') "a missing program stops the update before prestissimo-relay is touched ($($events -join ','))"

    $events.Clear()
    & {
        function Stop-PrestissimoRelay { param([string]$TargetDir) $events.Add('stop'); return $false }
        function Start-PrestissimoRelay { param([string]$TargetDir) $events.Add('start') }
        Update-PrestissimoInstallFolder -SourceDir $update -TargetDir $updateTarget -RelaySource '' | Out-Null
    }
    Assert-Equal 'stop' ($events -join ',') 'a prestissimo-relay that was not running is not started'

    # -- uninstalling ---------------------------------------------------------------------
    Install-PrestissimoRelay -SourceDir $relaySource -TargetDir $target
    New-Item -ItemType Directory -Force -Path (Join-Path $target 'relay\node_modules\wrangler') | Out-Null
    [IO.File]::WriteAllText((Join-Path $target 'relay\node_modules\wrangler\package.json'), '{}')
    [IO.File]::WriteAllText((Join-Path $target 'notes.txt'), 'the user put this here')
    Assert-True (-not (Uninstall-PrestissimoFiles -TargetDir $target)) 'a folder holding other files stays'
    Assert-True (Test-Path -LiteralPath (Join-Path $target 'notes.txt')) 'files prestissimo did not put there are kept'
    Assert-True (-not (Test-Path -LiteralPath (Join-Path $target 'prestissimo.exe'))) 'the programs are removed'
    Assert-True (-not (Test-Path -LiteralPath (Join-Path $target 'prestissimo-relay.exe'))) 'prestissimo-relay is removed'
    Assert-True (-not (Test-Path -LiteralPath (Join-Path $target 'relay'))) 'the relay folder (its packages too) is removed'
    Remove-Item -LiteralPath (Join-Path $target 'notes.txt')
    Assert-True (Uninstall-PrestissimoFiles -TargetDir $target) 'an emptied folder is removed'
    Assert-True (-not (Test-Path -LiteralPath $target)) 'the install folder is gone'
    Assert-True (Uninstall-PrestissimoFiles -TargetDir $target) 'uninstalling twice is fine'
    Assert-True (Uninstall-PrestissimoFiles -TargetDir $running) 'leftovers of a running program are removed too'

    # -- user data ------------------------------------------------------------------------
    $roaming = New-TestFolder 'Roaming\prestissimo'
    $local = New-TestFolder 'Local\prestissimo'
    [IO.File]::WriteAllText((Join-Path $roaming 'user-token.txt'), 'not a real token')
    [IO.File]::WriteAllText((Join-Path $local 'library.db'), 'x')
    $other = New-TestFolder 'Roaming\Important'
    Assert-Throws { Remove-PrestissimoData -Folders @($other) } '*not a prestissimo folder*' 'only folders named prestissimo are deleted'
    Assert-True (Test-Path -LiteralPath $other) 'the other folder is untouched'
    Remove-PrestissimoData -Folders @($roaming, $local, (Join-Path $script:TempRoot 'Missing\prestissimo'))
    Assert-True (-not (Test-Path -LiteralPath $roaming) -and -not (Test-Path -LiteralPath $local)) '-RemoveData deletes both data folders'

    # -- the one-line install (irm ... | iex) ------------------------------------------------------
    Assert-Equal 'web' (Get-PrestissimoInstallMode '') 'run through iex (no script folder): download the release'
    $checkout = New-TestFolder 'checkout'
    [IO.File]::WriteAllText((Join-Path $checkout 'Cargo.toml'), '[workspace]')
    [IO.File]::WriteAllText((Join-Path $checkout 'build.ps1'), '')
    Assert-Equal 'source' (Get-PrestissimoInstallMode $checkout) 'a source checkout builds'
    $unpacked = New-TestFolder 'unpacked'
    New-FakePrograms $unpacked 'v1'
    Assert-Equal 'folder' (Get-PrestissimoInstallMode $unpacked) 'the programs beside the script are installed as they are'
    $lonely = New-TestFolder 'lonely'
    Assert-Equal 'web' (Get-PrestissimoInstallMode $lonely) 'install.ps1 alone downloads the release'
    $hash = 'a' * 64
    Assert-Equal $hash.ToUpperInvariant() (Get-PrestissimoExpectedHash "$hash  prestissimo-windows-x64.zip`n") 'the hash of a sha256sum line'
    Assert-Equal $hash.ToUpperInvariant() (Get-PrestissimoExpectedHash ([string][char]0xFEFF + $hash)) 'a byte order mark and a bare hash'
    Assert-Equal '' (Get-PrestissimoExpectedHash '<html>Not Found</html>') 'a page that is no checksum gives none (the install stops)'
    Assert-Equal '' (Get-PrestissimoExpectedHash '') 'nothing gives none'

    # -- the Start menu entry ------------------------------------------------------------------
    $dir = 'C:\Users\Jane Doe\AppData\Local\Programs\prestissimo'
    $wt = 'C:\Users\Jane Doe\AppData\Local\Microsoft\WindowsApps\wt.exe'
    $spec = Get-PrestissimoShortcutSpec -TargetDir $dir -WindowsTerminal $wt
    Assert-Equal $wt $spec.Target 'with Windows Terminal the entry starts it'
    Assert-Equal "-w new --title Prestissimo `"$dir\prestissimo.exe`"" $spec.Arguments 'in a new window running prestissimo (quoted path)'
    $spec = Get-PrestissimoShortcutSpec -TargetDir $dir -WindowsTerminal ''
    Assert-Equal "$dir\prestissimo.exe" $spec.Target 'without Windows Terminal it starts prestissimo itself'
    Assert-Equal '' $spec.Arguments 'with no arguments'
    $lnkDir = New-TestFolder 'StartMenu'
    $lnk = Join-Path $lnkDir 'Prestissimo.lnk'
    Install-PrestissimoShortcut -TargetDir $dir -ShortcutPath $lnk -WindowsTerminal $wt
    $read = (New-Object -ComObject WScript.Shell).CreateShortcut($lnk)
    Assert-Equal $wt $read.TargetPath 'the saved entry points at Windows Terminal'
    Assert-Equal "-w new --title Prestissimo `"$dir\prestissimo.exe`"" $read.Arguments 'with the arguments that open prestissimo'
    Remove-PrestissimoShortcut -ShortcutPath $lnk
    Assert-True (-not (Test-Path -LiteralPath $lnk)) 'uninstalling removes the entry'
    Remove-PrestissimoShortcut -ShortcutPath $lnk
    Assert-True $true 'removing it twice is fine'
}
finally {
    Remove-Item -LiteralPath $script:TempRoot -Recurse -Force -ErrorAction SilentlyContinue
}

Write-Host "$($script:Passed) passed, $($script:Failed) failed"
if ($script:Failed -gt 0) { exit 1 }
exit 0
