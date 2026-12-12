<#
.SYNOPSIS
    Installs prestissimo for the current user (no admin rights needed).

.DESCRIPTION
    From a source checkout this builds prestissimo first (.\build.ps1 build --release; Rust must be
    installed). It then copies prestissimo.exe, prestissimo-engine.exe, prestissimo-mcp.exe and prestissimo-relay.exe to
    %LOCALAPPDATA%\Programs\prestissimo, with the claude.ai relay Worker's source (relay, without its
    installed packages or any local secrets file) next to them, adds that folder to your user
    PATH (the machine PATH is never touched) and checks your Apple Music token with
    `prestissimo setup --check`.

    -Uninstall stops prestissimo-relay, removes its sign-in entry, the programs, the relay folder and the
    PATH entry. Your token, settings and library (%APPDATA%\prestissimo and %LOCALAPPDATA%\prestissimo) stay
    unless you add -RemoveData.

.PARAMETER Uninstall
    Remove prestissimo instead of installing it.

.PARAMETER RemoveData
    With -Uninstall: also delete your token, settings, library and logs.

.PARAMETER NoBuild
    Install what is already built in target\release instead of building first.

.PARAMETER InstallDir
    Where the programs go. Default: %LOCALAPPDATA%\Programs\prestissimo.

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File .\install.ps1

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File .\install.ps1 -Uninstall
#>
[CmdletBinding()]
param(
    [switch]$Uninstall,
    [switch]$RemoveData,
    [switch]$NoBuild,
    [string]$InstallDir = ''
)

# Works in Windows PowerShell 5.1 and PowerShell 7. The functions below are pure where they can
# be (tests/install.tests.ps1 dot-sources this file and runs them against temporary folders);
# only Invoke-PrestissimoInstall and Invoke-PrestissimoUninstall touch the real PATH and folders.

$script:PrestissimoRoot = $PSScriptRoot
# Where the one-line install (`irm .../install.ps1 | iex`) gets the programs: the latest release.
# PRESTISSIMO_RELEASE_BASE points it elsewhere (a test server, a fork).
$script:PrestissimoReleaseBase = if ($env:PRESTISSIMO_RELEASE_BASE) { $env:PRESTISSIMO_RELEASE_BASE } else { 'https://github.com/addievo/prestissimo/releases/latest/download' }
$script:PrestissimoPackage = 'prestissimo-windows-x64.zip'
# Set when run as `irm ... | iex`: the install then also serves the window it runs in.
$script:PrestissimoSameWindow = $false
$script:PrestissimoPrograms = @('prestissimo.exe', 'prestissimo-engine.exe', 'prestissimo-mcp.exe', 'prestissimo-relay.exe')
# The claude.ai relay Worker's folder in the install folder (`prestissimo connect claude-web` deploys it).
$script:PrestissimoRelayFolder = 'relay'
# The HKCU Run value `prestissimo connect claude-web` adds so prestissimo-relay starts at sign-in.
$script:PrestissimoRunKey = 'Software\Microsoft\Windows\CurrentVersion\Run'
$script:PrestissimoRunValue = 'prestissimo-relay'

function Get-PrestissimoDefaultInstallDir {
    return (Join-Path $env:LOCALAPPDATA 'Programs\prestissimo')
}

# One PATH entry in the form entries are compared in: no quotes or surrounding blanks, no
# trailing backslash, lower case (Windows paths ignore case).
function ConvertTo-PrestissimoPathKey {
    param([string]$Entry)
    if ($null -eq $Entry) { return '' }
    $e = $Entry.Trim().Trim('"').Trim()
    if ($e.Length -gt 3) { $e = $e.TrimEnd('\') }
    return $e.ToLowerInvariant()
}

# Whether a PATH value (entries separated by ;) holds the folder.
function Test-PrestissimoPathEntry {
    param([string]$PathValue, [string]$Entry)
    $key = ConvertTo-PrestissimoPathKey $Entry
    if ($key -eq '' -or [string]::IsNullOrEmpty($PathValue)) { return $false }
    foreach ($part in $PathValue.Split(';')) {
        if ((ConvertTo-PrestissimoPathKey $part) -eq $key) { return $true }
    }
    return $false
}

# The PATH value with the folder added at the end; unchanged when it is there already.
function Get-PrestissimoPathWithEntry {
    param([string]$PathValue, [string]$Entry)
    if (Test-PrestissimoPathEntry $PathValue $Entry) { return $PathValue }
    if ([string]::IsNullOrEmpty($PathValue)) { return $Entry }
    if ($PathValue.EndsWith(';')) { return $PathValue + $Entry }
    return $PathValue + ';' + $Entry
}

# The PATH value without the folder (every copy of it); everything else stays as it was.
function Get-PrestissimoPathWithoutEntry {
    param([string]$PathValue, [string]$Entry)
    if ([string]::IsNullOrEmpty($PathValue)) { return '' }
    $key = ConvertTo-PrestissimoPathKey $Entry
    $kept = New-Object System.Collections.Generic.List[string]
    foreach ($part in $PathValue.Split(';')) {
        if ($key -ne '' -and (ConvertTo-PrestissimoPathKey $part) -eq $key) { continue }
        $kept.Add($part)
    }
    return [string]::Join(';', $kept.ToArray())
}

# The user PATH exactly as stored, %VARIABLES% unexpanded, with its registry type.
function Get-PrestissimoUserPath {
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $false)
    $kind = [Microsoft.Win32.RegistryValueKind]::ExpandString
    if ($null -eq $key) { return @{ Value = ''; Kind = $kind } }
    try {
        if ($key.GetValueNames() -notcontains 'Path') { return @{ Value = ''; Kind = $kind } }
        $value = [string]$key.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
        $stored = $key.GetValueKind('Path')
        if ($stored -eq [Microsoft.Win32.RegistryValueKind]::String) { $kind = $stored }
        return @{ Value = $value; Kind = $kind }
    }
    finally {
        $key.Close()
    }
}

# Writes the user PATH (same registry type as before) and tells Windows it changed, so new
# terminals see it. An empty value removes it.
function Set-PrestissimoUserPath {
    param([string]$Value, [Microsoft.Win32.RegistryValueKind]$Kind)
    $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment')
    try {
        if ([string]::IsNullOrEmpty($Value)) {
            if ($key.GetValueNames() -contains 'Path') { $key.DeleteValue('Path') }
        }
        else {
            $key.SetValue('Path', $Value, $Kind)
        }
    }
    finally {
        $key.Close()
    }
    Send-PrestissimoEnvironmentChange
}

# Broadcasts WM_SETTINGCHANGE "Environment" (what the System settings dialog does).
function Send-PrestissimoEnvironmentChange {
    try {
        if (-not ('PrestissimoInstall.Native' -as [type])) {
            Add-Type -Namespace PrestissimoInstall -Name Native -MemberDefinition @'
[DllImport("user32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
public static extern IntPtr SendMessageTimeout(IntPtr hWnd, uint Msg, UIntPtr wParam, string lParam, uint fuFlags, uint uTimeout, out UIntPtr lpdwResult);
'@
        }
        $result = [UIntPtr]::Zero
        # HWND_BROADCAST, WM_SETTINGCHANGE, SMTO_ABORTIFHUNG, 5 s.
        [void][PrestissimoInstall.Native]::SendMessageTimeout([IntPtr]0xffff, 0x1A, [UIntPtr]::Zero, 'Environment', 2, 5000, [ref]$result)
    }
    catch {
        # Not fatal: terminals opened after the next sign-in see the new PATH anyway.
    }
}

# The folder holding the built programs: target\release in a source checkout, else the folder
# this script is in (a release download).
# How this install gets its programs: 'source' (a checkout: build them), 'folder' (they sit next to
# this script), or 'web' (run as `irm .../install.ps1 | iex`, or none here: download the release).
function Get-PrestissimoInstallMode {
    param([string]$Root)
    if ([string]::IsNullOrEmpty($Root)) { return 'web' }
    if (Test-PrestissimoSourceCheckout $Root) { return 'source' }
    $missing = @($script:PrestissimoPrograms | Where-Object { -not (Test-Path -LiteralPath (Join-Path $Root $_) -PathType Leaf) })
    if ($missing.Count -eq 0) { return 'folder' }
    return 'web'
}

# The SHA-256 in a .sha256 file (`<hash>  <name>`, or the hash alone), upper case; '' if none.
function Get-PrestissimoExpectedHash {
    param([string]$Text)
    if ([string]::IsNullOrWhiteSpace($Text)) { return '' }
    $first = ($Text.Trim().TrimStart([char]0xFEFF) -split '\s+')[0]
    if ($first -match '^[0-9a-fA-F]{64}$') { return $first.ToUpperInvariant() }
    return ''
}

# Downloads the release package and its checksum, checks it, unpacks it into a fresh temporary
# folder and returns that folder (the four programs, the relay folder and the notices).
function Get-PrestissimoRelease {
    param([string]$Base = $script:PrestissimoReleaseBase)
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
    $dir = Join-Path ([IO.Path]::GetTempPath()) ('prestissimo-' + [guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Force -Path $dir | Out-Null
    $zip = Join-Path $dir $script:PrestissimoPackage
    $oldProgress = $ProgressPreference
    $ProgressPreference = 'SilentlyContinue'   # Windows PowerShell's progress bar makes downloads crawl
    try {
        Write-Host 'Downloading Prestissimo...'
        Invoke-WebRequest -UseBasicParsing -Uri "$Base/$($script:PrestissimoPackage)" -OutFile $zip
        $sum = Invoke-WebRequest -UseBasicParsing -Uri "$Base/$($script:PrestissimoPackage).sha256"
        $text = if ($sum.Content -is [byte[]]) { [Text.Encoding]::ASCII.GetString($sum.Content) } else { [string]$sum.Content }
    }
    finally { $ProgressPreference = $oldProgress }
    $expected = Get-PrestissimoExpectedHash $text
    $actual = (Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash
    if ($expected -eq '' -or $expected -ne $actual) {
        throw 'The download does not match its published checksum; nothing was installed. Try again in a minute.'
    }
    $out = Join-Path $dir 'files'
    Expand-Archive -LiteralPath $zip -DestinationPath $out -Force
    return $out
}

function Get-PrestissimoSourceDir {
    param([string]$Root)
    if (Test-PrestissimoSourceCheckout $Root) { return (Join-Path $Root 'target\release') }
    return $Root
}

function Test-PrestissimoSourceCheckout {
    param([string]$Root)
    return ((Test-Path -LiteralPath (Join-Path $Root 'Cargo.toml') -PathType Leaf) -and
        (Test-Path -LiteralPath (Join-Path $Root 'build.ps1') -PathType Leaf))
}

# Throws unless all four programs (prestissimo, prestissimo-engine, prestissimo-mcp, prestissimo-relay) are in the folder.
function Assert-PrestissimoProgramsPresent {
    param([string]$SourceDir)
    foreach ($name in $script:PrestissimoPrograms) {
        if (-not (Test-Path -LiteralPath (Join-Path $SourceDir $name) -PathType Leaf)) {
            throw "$name is missing in $SourceDir. Build prestissimo first: .\build.ps1 build --release"
        }
    }
}

# Copies the four programs (prestissimo, prestissimo-engine, prestissimo-mcp, prestissimo-relay) into the install folder. A program
# that is running cannot be replaced, but it can be renamed out of the way; such leftovers
# (*.old-*) are deleted by the next install.
function Install-PrestissimoFiles {
    param([string]$SourceDir, [string]$TargetDir)
    Assert-PrestissimoProgramsPresent -SourceDir $SourceDir
    New-Item -ItemType Directory -Force -Path $TargetDir | Out-Null
    foreach ($old in @(Get-ChildItem -LiteralPath $TargetDir -File -ErrorAction SilentlyContinue)) {
        if ($old.Name -like '*.old-*') { Remove-Item -LiteralPath $old.FullName -Force -ErrorAction SilentlyContinue }
    }
    foreach ($name in $script:PrestissimoPrograms) {
        $target = Join-Path $TargetDir $name
        if (Test-Path -LiteralPath $target) {
            try {
                Remove-Item -LiteralPath $target -Force -ErrorAction Stop
            }
            catch {
                $stamp = (Get-Date).ToString('yyyyMMddHHmmssfff')
                Move-Item -LiteralPath $target -Destination "$target.old-$stamp" -Force -ErrorAction Stop
            }
        }
        Copy-Item -LiteralPath (Join-Path $SourceDir $name) -Destination $target -Force -ErrorAction Stop
    }
    Install-PrestissimoShortName -TargetDir $TargetDir
}

# `prs`, the short name: a hard link to prestissimo.exe (the same file under a second name, so it
# takes no space and is always the same version), or a copy where a hard link cannot be made.
# Not a .cmd wrapper: Ctrl+C in a full-screen app would then ask "Terminate batch job?".
function Install-PrestissimoShortName {
    param([string]$TargetDir)
    $full = Join-Path $TargetDir 'prestissimo.exe'
    $short = Join-Path $TargetDir 'prs.exe'
    if (Test-Path -LiteralPath $short) {
        try { Remove-Item -LiteralPath $short -Force -ErrorAction Stop }
        catch {
            $stamp = (Get-Date).ToString('yyyyMMddHHmmssfff')
            Move-Item -LiteralPath $short -Destination "$short.old-$stamp" -Force -ErrorAction Stop
        }
    }
    try { New-Item -ItemType HardLink -Path $short -Target $full -ErrorAction Stop | Out-Null }
    catch { Copy-Item -LiteralPath $full -Destination $short -Force -ErrorAction Stop }
}

# Whether a name in the relay source is never installed: its installed packages, Wrangler's local
# state, build output, and local secrets files (.dev.vars, .env and their variants; the
# .example templates hold no values and are kept). The same list as relay\.gitignore.
function Test-PrestissimoRelaySkipped {
    param([string]$Name)
    if (@('node_modules', '.wrangler', 'dist') -contains $Name) { return $true }
    if ($Name -like '*.example') { return $false }
    return (($Name -eq '.dev.vars') -or ($Name -like '.dev.vars.*') -or ($Name -eq '.env') -or ($Name -like '.env.*'))
}

# The relay Worker's source next to this script (a source checkout or a release download), or
# $null when there is none.
function Get-PrestissimoRelaySource {
    param([string]$Root)
    $dir = Join-Path $Root $script:PrestissimoRelayFolder
    if (Test-Path -LiteralPath (Join-Path $dir 'package.json') -PathType Leaf) { return $dir }
    return $null
}

# Copies a folder tree, leaving out what Test-PrestissimoRelaySkipped names (at any depth) and links
# (a junction could point anywhere). File times are kept, so `prestissimo connect claude-web` can tell
# whether the packages it installed are older than the lock file.
function Copy-PrestissimoRelayTree {
    param([string]$From, [string]$To)
    New-Item -ItemType Directory -Force -Path $To | Out-Null
    foreach ($item in @(Get-ChildItem -LiteralPath $From -Force)) {
        if (Test-PrestissimoRelaySkipped $item.Name) { continue }
        if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) { continue }
        $dest = Join-Path $To $item.Name
        if ($item.PSIsContainer) { Copy-PrestissimoRelayTree -From $item.FullName -To $dest }
        else { Copy-Item -LiteralPath $item.FullName -Destination $dest -Force -ErrorAction Stop }
    }
}

# Installs the relay Worker's source as <install folder>\relay. What an earlier install put there
# is replaced, except the packages `prestissimo connect claude-web` installed (node_modules), which it
# reinstalls by itself when the lock file changed.
function Install-PrestissimoRelay {
    param([string]$SourceDir, [string]$TargetDir)
    $target = Join-Path $TargetDir $script:PrestissimoRelayFolder
    if (Test-Path -LiteralPath $target -PathType Container) {
        foreach ($old in @(Get-ChildItem -LiteralPath $target -Force)) {
            if ($old.Name -eq 'node_modules') { continue }
            Remove-Item -LiteralPath $old.FullName -Recurse -Force -ErrorAction Stop
        }
    }
    Copy-PrestissimoRelayTree -From $SourceDir -To $target
}

# Whether a Run value starts prestissimo-relay.exe from the install folder (so it is ours to remove).
function Test-PrestissimoRunValueOurs {
    param([string]$Value, [string]$TargetDir)
    if ([string]::IsNullOrEmpty($Value) -or [string]::IsNullOrEmpty($TargetDir)) { return $false }
    $v = $Value.Trim()
    if ($v.StartsWith('"')) {
        $end = $v.IndexOf('"', 1)
        if ($end -lt 0) { return $false }
        $program = $v.Substring(1, $end - 1)
    }
    else {
        $program = ($v -split '\s+')[0]
    }
    $expected = Join-Path $TargetDir 'prestissimo-relay.exe'
    return ((ConvertTo-PrestissimoPathKey $program) -eq (ConvertTo-PrestissimoPathKey $expected))
}

# The Run value that starts prestissimo-relay at sign-in, or $null.
function Get-PrestissimoRunValue {
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($script:PrestissimoRunKey, $false)
    if ($null -eq $key) { return $null }
    try { return $key.GetValue($script:PrestissimoRunValue, $null) }
    finally { $key.Close() }
}

function Remove-PrestissimoRunValue {
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($script:PrestissimoRunKey, $true)
    if ($null -eq $key) { return }
    try { $key.DeleteValue($script:PrestissimoRunValue, $false) }
    finally { $key.Close() }
}

# Stops the prestissimo-relay that runs from the install folder (a reinstall replaces it; an uninstall
# removes it). Returns $true when one was running.
function Stop-PrestissimoRelay {
    param([string]$TargetDir)
    $expected = ConvertTo-PrestissimoPathKey (Join-Path $TargetDir 'prestissimo-relay.exe')
    $stopped = $false
    foreach ($p in @(Get-Process -Name 'prestissimo-relay' -ErrorAction SilentlyContinue)) {
        $path = $null
        try { $path = $p.Path } catch { }
        if ($path -and ((ConvertTo-PrestissimoPathKey $path) -eq $expected)) {
            Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue
            $p.WaitForExit(5000) | Out-Null
            $stopped = $true
        }
    }
    return $stopped
}

# Starts prestissimo-relay (it has no window) after a reinstall replaced a running one.
function Start-PrestissimoRelay {
    param([string]$TargetDir)
    Start-Process -FilePath (Join-Path $TargetDir 'prestissimo-relay.exe') -WorkingDirectory $TargetDir | Out-Null
}

# Puts the programs and the relay Worker's source ($RelaySource, or none) in the install folder.
# The source is checked before anything is stopped. A running prestissimo-relay is stopped so its program
# can be replaced, and started again afterwards even when the copy fails part way, so a failed
# update never leaves claude.ai unlinked until the next sign-in.
function Update-PrestissimoInstallFolder {
    param([string]$SourceDir, [string]$TargetDir, [string]$RelaySource)
    Assert-PrestissimoProgramsPresent -SourceDir $SourceDir
    $relayWasRunning = Stop-PrestissimoRelay -TargetDir $TargetDir
    try {
        Install-PrestissimoFiles -SourceDir $SourceDir -TargetDir $TargetDir
        Write-Host "Copied $($script:PrestissimoPrograms -join ', ') to $TargetDir"
        if (-not [string]::IsNullOrEmpty($RelaySource)) {
            Install-PrestissimoRelay -SourceDir $RelaySource -TargetDir $TargetDir
            Write-Host "Copied the claude.ai relay Worker to $(Join-Path $TargetDir $script:PrestissimoRelayFolder)"
        }
        else {
            Write-Host 'The claude.ai relay Worker (a relay folder) is not here, so `prestissimo connect claude-web` will not work.'
        }
    }
    finally {
        if ($relayWasRunning -and (Test-Path -LiteralPath (Join-Path $TargetDir 'prestissimo-relay.exe') -PathType Leaf)) {
            try { Start-PrestissimoRelay -TargetDir $TargetDir }
            catch { Write-Host "prestissimo-relay could not be started again ($($_.Exception.Message)); it starts when you next sign in." }
        }
    }
}

# Removes the programs (and leftovers) and the relay folder from the install folder, then the
# folder if nothing else is in it. Files prestissimo did not put there are never deleted. Returns $true
# when the folder is gone.
function Uninstall-PrestissimoFiles {
    param([string]$TargetDir)
    if (-not (Test-Path -LiteralPath $TargetDir -PathType Container)) { return $true }
    foreach ($file in @(Get-ChildItem -LiteralPath $TargetDir -File -Force)) {
        $ours = ($script:PrestissimoPrograms -contains $file.Name) -or ($file.Name -eq 'prs.exe') -or ($file.Name -like '*.old-*')
        if ($ours) { Remove-Item -LiteralPath $file.FullName -Force -ErrorAction Stop }
    }
    $relay = Join-Path $TargetDir $script:PrestissimoRelayFolder
    if (Test-Path -LiteralPath $relay -PathType Container) {
        Remove-Item -LiteralPath $relay -Recurse -Force -ErrorAction Stop
    }
    if (@(Get-ChildItem -LiteralPath $TargetDir -Force).Count -eq 0) {
        Remove-Item -LiteralPath $TargetDir -Force -ErrorAction Stop
        return $true
    }
    return $false
}

# Deletes prestissimo's data folders (token, settings, library, logs). Only folders named prestissimo.
function Remove-PrestissimoData {
    param([string[]]$Folders)
    foreach ($folder in $Folders) {
        if ([string]::IsNullOrEmpty($folder)) { continue }
        if ((Split-Path -Leaf $folder) -ne 'prestissimo') { throw "Refusing to delete $folder (not a prestissimo folder)." }
        if (Test-Path -LiteralPath $folder) {
            Remove-Item -LiteralPath $folder -Recurse -Force -ErrorAction Stop
            Write-Host "Deleted $folder"
        }
    }
}

# The lines printed at the end of an install. Only terminals opened from now on surely see the
# new PATH: the documented `powershell -File .\install.ps1` runs in a child process, so the
# window it was typed in keeps its old PATH. The steps therefore start in a new terminal, and the
# full path of prestissimo.exe is given for use right here.
function Get-PrestissimoNextSteps {
    param([bool]$TokenOk, [string]$TargetDir)
    $am = Join-Path $TargetDir 'prestissimo.exe'
    $lines = New-Object System.Collections.Generic.List[string]
    $lines.Add('')
    $lines.Add("prestissimo is installed in $TargetDir.")
    if ($script:PrestissimoSameWindow) {
        $lines.Add('`prs` works in this window now, and in every new one.')
    }
    else {
        $lines.Add('Open a new terminal window first: windows opened before the install, this one too, may not find `prestissimo` yet.')
    }
    $lines.Add('Then:')
    if (-not $TokenOk) {
        $lines.Add(('  {0,-35}{1}' -f 'prestissimo setup', 'sign in to Apple Music'))
    }
    $lines.Add(('  {0,-35}{1}' -f 'prestissimo  (or prs)', 'start the player (its first start syncs your library)'))
    $lines.Add(('  {0,-35}{1}' -f 'prestissimo connect claude-code', 'let Claude Code control it (also: codex, claude-desktop)'))
    $lines.Add(('  {0,-35}{1}' -f 'prestissimo connect claude-web', 'use it from claude.ai, web and mobile (experimental)'))
    $lines.Add(('  {0,-35}{1}' -f 'prestissimo connect --list', 'see which AI clients are connected'))
    if (-not $script:PrestissimoSameWindow) {
        $lines.Add('')
        $lines.Add('Or, in this window, use the full path:')
        if ($TokenOk) { $lines.Add("  & `"$am`"") }
        else { $lines.Add("  & `"$am`" setup") }
    }
    return $lines.ToArray()
}

function Write-PrestissimoNextSteps {
    param([bool]$TokenOk, [string]$TargetDir)
    foreach ($line in (Get-PrestissimoNextSteps -TokenOk $TokenOk -TargetDir $TargetDir)) { Write-Host $line }
}

function Invoke-PrestissimoInstall {
    param([string]$TargetDir, [switch]$SkipBuild)
    $ErrorActionPreference = 'Stop'
    $root = $script:PrestissimoRoot
    $mode = Get-PrestissimoInstallMode $root
    if ($mode -eq 'web') {
        $root = Get-PrestissimoRelease
    }
    if ($mode -eq 'source' -and -not $SkipBuild) {
        $cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
        $cargo = Join-Path $cargoHome 'bin\cargo.exe'
        if (-not (Test-Path -LiteralPath $cargo) -and -not (Get-Command cargo -ErrorAction SilentlyContinue)) {
            throw 'Rust is not installed. Install it from https://rustup.rs (the default MSVC toolchain), then run this again.'
        }
        Write-Host 'Building prestissimo (release). The first build takes a few minutes...'
        & (Join-Path $root 'build.ps1') build --release
        if ($LASTEXITCODE -ne 0) { throw "The build failed (exit code $LASTEXITCODE)." }
    }
    $source = Get-PrestissimoSourceDir $root
    Update-PrestissimoInstallFolder -SourceDir $source -TargetDir $TargetDir -RelaySource (Get-PrestissimoRelaySource $root)
    try {
        Install-PrestissimoShortcut -TargetDir $TargetDir
        Write-Host 'Added Prestissimo to the Start menu.'
    }
    catch {
        Write-Host "Could not add a Start menu entry ($($_.Exception.Message)); prs and prestissimo still work."
    }

    $userPath = Get-PrestissimoUserPath
    $newPath = Get-PrestissimoPathWithEntry $userPath.Value $TargetDir
    if ($newPath -ne $userPath.Value) {
        Set-PrestissimoUserPath -Value $newPath -Kind $userPath.Kind
        Write-Host "Added $TargetDir to your user PATH."
    }
    # This process too. That reaches the user's window only when the script runs inside it
    # (`.\install.ps1` typed in PowerShell); `powershell -File .\install.ps1` runs a child
    # process whose PATH ends with it. Hence the next steps start with a new terminal.
    $env:Path = Get-PrestissimoPathWithEntry $env:Path $TargetDir

    Write-Host ''
    Write-Host 'Checking your Apple Music sign-in:'
    $tokenOk = $false
    try {
        & (Join-Path $TargetDir 'prestissimo.exe') setup --check
        $tokenOk = ($LASTEXITCODE -eq 0)
        if (-not $tokenOk) {
            # Not signed in yet (or Apple refused the saved sign-in): Apple's own sign-in window.
            & (Join-Path $TargetDir 'prestissimo.exe') setup
            $tokenOk = ($LASTEXITCODE -eq 0)
        }
    }
    catch {
        Write-Host $_.Exception.Message
    }
    Write-PrestissimoNextSteps -TokenOk $tokenOk -TargetDir $TargetDir
}

# The Start menu entry: Prestissimo in a new Windows Terminal window (no console window flashes
# first), or prestissimo.exe itself where Windows Terminal is not installed.
function Get-PrestissimoShortcutSpec {
    param([string]$TargetDir, [string]$WindowsTerminal)
    $exe = Join-Path $TargetDir 'prestissimo.exe'
    if ($WindowsTerminal) {
        return @{ Target = $WindowsTerminal; Arguments = "-w new --title Prestissimo `"$exe`""; Icon = $exe }
    }
    return @{ Target = $exe; Arguments = ''; Icon = $exe }
}

function Get-PrestissimoWindowsTerminal {
    $wt = Join-Path $env:LOCALAPPDATA 'Microsoft\WindowsApps\wt.exe'
    if (Test-Path -LiteralPath $wt) { return $wt }
    $cmd = Get-Command wt.exe -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    return ''
}

function Get-PrestissimoShortcutPath {
    return (Join-Path ([Environment]::GetFolderPath('Programs')) 'Prestissimo.lnk')
}

function Install-PrestissimoShortcut {
    param([string]$TargetDir, [string]$ShortcutPath = (Get-PrestissimoShortcutPath), [string]$WindowsTerminal = (Get-PrestissimoWindowsTerminal))
    $spec = Get-PrestissimoShortcutSpec -TargetDir $TargetDir -WindowsTerminal $WindowsTerminal
    $shell = New-Object -ComObject WScript.Shell
    $link = $shell.CreateShortcut($ShortcutPath)
    $link.TargetPath = $spec.Target
    $link.Arguments = $spec.Arguments
    $link.WorkingDirectory = $env:USERPROFILE
    $link.IconLocation = "$($spec.Icon),0"
    $link.Description = 'Prestissimo: the fastest way to play Apple Music'
    $link.Save()
}

function Remove-PrestissimoShortcut {
    param([string]$ShortcutPath = (Get-PrestissimoShortcutPath))
    if (Test-Path -LiteralPath $ShortcutPath) { Remove-Item -LiteralPath $ShortcutPath -Force }
}

function Invoke-PrestissimoUninstall {
    param([string]$TargetDir, [switch]$WithData)
    $ErrorActionPreference = 'Stop'
    if (Stop-PrestissimoRelay -TargetDir $TargetDir) { Write-Host 'Stopped prestissimo-relay.' }
    if (Test-PrestissimoRunValueOurs (Get-PrestissimoRunValue) $TargetDir) {
        Remove-PrestissimoRunValue
        Write-Host 'prestissimo-relay no longer starts when you sign in.'
    }
    try {
        $gone = Uninstall-PrestissimoFiles -TargetDir $TargetDir
    }
    catch {
        throw "Could not remove prestissimo from $TargetDir ($($_.Exception.Message)). Close prestissimo and any AI client using it, then run this again."
    }
    Remove-PrestissimoShortcut
    if ($gone) { Write-Host "Removed $TargetDir" }
    else { Write-Host "Removed prestissimo's programs; $TargetDir holds other files, so it stays." }

    $userPath = Get-PrestissimoUserPath
    $newPath = Get-PrestissimoPathWithoutEntry $userPath.Value $TargetDir
    if ($newPath -ne $userPath.Value) {
        Set-PrestissimoUserPath -Value $newPath -Kind $userPath.Kind
        Write-Host "Removed $TargetDir from your user PATH."
    }
    $env:Path = Get-PrestissimoPathWithoutEntry $env:Path $TargetDir

    if ($WithData) {
        Remove-PrestissimoData -Folders @((Join-Path $env:APPDATA 'prestissimo'), (Join-Path $env:LOCALAPPDATA 'prestissimo'))
    }
    else {
        Write-Host "Your token, settings and library stay in $env:APPDATA\prestissimo and $env:LOCALAPPDATA\prestissimo (add -RemoveData to delete them)."
    }
    Write-Host 'If you connected AI clients, remove prestissimo there too: claude mcp remove prestissimo --scope user; the [mcp_servers.prestissimo] table in ~\.codex\config.toml; the "prestissimo" entry in Claude Desktop''s config.'
    Write-Host 'If you connected claude.ai: remove the prestissimo connector there. The relay Worker stays in your Cloudflare account until you delete it (Workers & Pages in the Cloudflare dashboard).'
}

# Run only when executed, not when dot-sourced (the tests dot-source this file).
if ($MyInvocation.InvocationName -ne '.') {
    $script:PrestissimoMainRan = $true
    # Run as `irm ... | iex` (no script file): this window's PATH is the user's own, so `prs`
    # works in it straight after the install.
    $script:PrestissimoSameWindow = -not $PSCommandPath
    if ([string]::IsNullOrEmpty($InstallDir)) { $InstallDir = Get-PrestissimoDefaultInstallDir }
    try {
        if ($Uninstall) { Invoke-PrestissimoUninstall -TargetDir $InstallDir -WithData:$RemoveData }
        else {
            if ($RemoveData) { throw '-RemoveData goes with -Uninstall.' }
            Invoke-PrestissimoInstall -TargetDir $InstallDir -SkipBuild:$NoBuild
        }
    }
    catch {
        Write-Host "prestissimo install: $($_.Exception.Message)" -ForegroundColor Red
        # Run as a file: a failing exit code. Run as `irm ... | iex`: exiting would close the
        # user's PowerShell window, so the error above is all.
        if ($PSCommandPath) { exit 1 }
    }
}
