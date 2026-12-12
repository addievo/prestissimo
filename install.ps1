<#
.SYNOPSIS
    Installs amtui for the current user (no admin rights needed).

.DESCRIPTION
    From a source checkout this builds amtui first (.\build.ps1 build --release; Rust must be
    installed). It then copies am.exe, am-engine.exe and am-mcp.exe to
    %LOCALAPPDATA%\Programs\amtui, adds that folder to your user PATH (the machine PATH is never
    touched) and checks your Apple Music token with `am setup --check`.

    -Uninstall removes the programs and the PATH entry. Your token, settings and library
    (%APPDATA%\amtui and %LOCALAPPDATA%\amtui) stay unless you add -RemoveData.

.PARAMETER Uninstall
    Remove amtui instead of installing it.

.PARAMETER RemoveData
    With -Uninstall: also delete your token, settings, library and logs.

.PARAMETER NoBuild
    Install what is already built in target\release instead of building first.

.PARAMETER InstallDir
    Where the programs go. Default: %LOCALAPPDATA%\Programs\amtui.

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
# only Invoke-AmtuiInstall and Invoke-AmtuiUninstall touch the real PATH and folders.

$script:AmtuiRoot = $PSScriptRoot
$script:AmtuiPrograms = @('am.exe', 'am-engine.exe', 'am-mcp.exe')

function Get-AmtuiDefaultInstallDir {
    return (Join-Path $env:LOCALAPPDATA 'Programs\amtui')
}

# One PATH entry in the form entries are compared in: no quotes or surrounding blanks, no
# trailing backslash, lower case (Windows paths ignore case).
function ConvertTo-AmtuiPathKey {
    param([string]$Entry)
    if ($null -eq $Entry) { return '' }
    $e = $Entry.Trim().Trim('"').Trim()
    if ($e.Length -gt 3) { $e = $e.TrimEnd('\') }
    return $e.ToLowerInvariant()
}

# Whether a PATH value (entries separated by ;) holds the folder.
function Test-AmtuiPathEntry {
    param([string]$PathValue, [string]$Entry)
    $key = ConvertTo-AmtuiPathKey $Entry
    if ($key -eq '' -or [string]::IsNullOrEmpty($PathValue)) { return $false }
    foreach ($part in $PathValue.Split(';')) {
        if ((ConvertTo-AmtuiPathKey $part) -eq $key) { return $true }
    }
    return $false
}

# The PATH value with the folder added at the end; unchanged when it is there already.
function Get-AmtuiPathWithEntry {
    param([string]$PathValue, [string]$Entry)
    if (Test-AmtuiPathEntry $PathValue $Entry) { return $PathValue }
    if ([string]::IsNullOrEmpty($PathValue)) { return $Entry }
    if ($PathValue.EndsWith(';')) { return $PathValue + $Entry }
    return $PathValue + ';' + $Entry
}

# The PATH value without the folder (every copy of it); everything else stays as it was.
function Get-AmtuiPathWithoutEntry {
    param([string]$PathValue, [string]$Entry)
    if ([string]::IsNullOrEmpty($PathValue)) { return '' }
    $key = ConvertTo-AmtuiPathKey $Entry
    $kept = New-Object System.Collections.Generic.List[string]
    foreach ($part in $PathValue.Split(';')) {
        if ($key -ne '' -and (ConvertTo-AmtuiPathKey $part) -eq $key) { continue }
        $kept.Add($part)
    }
    return [string]::Join(';', $kept.ToArray())
}

# The user PATH exactly as stored, %VARIABLES% unexpanded, with its registry type.
function Get-AmtuiUserPath {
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
function Set-AmtuiUserPath {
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
    Send-AmtuiEnvironmentChange
}

# Broadcasts WM_SETTINGCHANGE "Environment" (what the System settings dialog does).
function Send-AmtuiEnvironmentChange {
    try {
        if (-not ('AmtuiInstall.Native' -as [type])) {
            Add-Type -Namespace AmtuiInstall -Name Native -MemberDefinition @'
[DllImport("user32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
public static extern IntPtr SendMessageTimeout(IntPtr hWnd, uint Msg, UIntPtr wParam, string lParam, uint fuFlags, uint uTimeout, out UIntPtr lpdwResult);
'@
        }
        $result = [UIntPtr]::Zero
        # HWND_BROADCAST, WM_SETTINGCHANGE, SMTO_ABORTIFHUNG, 5 s.
        [void][AmtuiInstall.Native]::SendMessageTimeout([IntPtr]0xffff, 0x1A, [UIntPtr]::Zero, 'Environment', 2, 5000, [ref]$result)
    }
    catch {
        # Not fatal: terminals opened after the next sign-in see the new PATH anyway.
    }
}

# The folder holding the built programs: target\release in a source checkout, else the folder
# this script is in (a release download).
function Get-AmtuiSourceDir {
    param([string]$Root)
    if (Test-AmtuiSourceCheckout $Root) { return (Join-Path $Root 'target\release') }
    return $Root
}

function Test-AmtuiSourceCheckout {
    param([string]$Root)
    return ((Test-Path -LiteralPath (Join-Path $Root 'Cargo.toml') -PathType Leaf) -and
        (Test-Path -LiteralPath (Join-Path $Root 'build.ps1') -PathType Leaf))
}

# Copies the three programs into the install folder. A program that is running cannot be
# replaced, but it can be renamed out of the way; such leftovers (*.old-*) are deleted by the
# next install.
function Install-AmtuiFiles {
    param([string]$SourceDir, [string]$TargetDir)
    foreach ($name in $script:AmtuiPrograms) {
        if (-not (Test-Path -LiteralPath (Join-Path $SourceDir $name) -PathType Leaf)) {
            throw "$name is missing in $SourceDir. Build amtui first: .\build.ps1 build --release"
        }
    }
    New-Item -ItemType Directory -Force -Path $TargetDir | Out-Null
    foreach ($old in @(Get-ChildItem -LiteralPath $TargetDir -File -ErrorAction SilentlyContinue)) {
        if ($old.Name -like '*.old-*') { Remove-Item -LiteralPath $old.FullName -Force -ErrorAction SilentlyContinue }
    }
    foreach ($name in $script:AmtuiPrograms) {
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
}

# Removes the programs (and leftovers) from the install folder, then the folder if nothing else
# is in it. Files amtui did not put there are never deleted. Returns $true when the folder is gone.
function Uninstall-AmtuiFiles {
    param([string]$TargetDir)
    if (-not (Test-Path -LiteralPath $TargetDir -PathType Container)) { return $true }
    foreach ($file in @(Get-ChildItem -LiteralPath $TargetDir -File -Force)) {
        $ours = ($script:AmtuiPrograms -contains $file.Name) -or ($file.Name -like '*.old-*')
        if ($ours) { Remove-Item -LiteralPath $file.FullName -Force -ErrorAction Stop }
    }
    if (@(Get-ChildItem -LiteralPath $TargetDir -Force).Count -eq 0) {
        Remove-Item -LiteralPath $TargetDir -Force -ErrorAction Stop
        return $true
    }
    return $false
}

# Deletes amtui's data folders (token, settings, library, logs). Only folders named amtui.
function Remove-AmtuiData {
    param([string[]]$Folders)
    foreach ($folder in $Folders) {
        if ([string]::IsNullOrEmpty($folder)) { continue }
        if ((Split-Path -Leaf $folder) -ne 'amtui') { throw "Refusing to delete $folder (not an amtui folder)." }
        if (Test-Path -LiteralPath $folder) {
            Remove-Item -LiteralPath $folder -Recurse -Force -ErrorAction Stop
            Write-Host "Deleted $folder"
        }
    }
}

# The lines printed at the end of an install. Only terminals opened from now on surely see the
# new PATH: the documented `powershell -File .\install.ps1` runs in a child process, so the
# window it was typed in keeps its old PATH. The steps therefore start in a new terminal, and the
# full path of am.exe is given for use right here.
function Get-AmtuiNextSteps {
    param([bool]$TokenOk, [string]$TargetDir)
    $am = Join-Path $TargetDir 'am.exe'
    $lines = New-Object System.Collections.Generic.List[string]
    $lines.Add('')
    $lines.Add("amtui is installed in $TargetDir.")
    $lines.Add('Open a new terminal window first: windows opened before the install, this one too, may not find `am` yet.')
    $lines.Add('Then:')
    if (-not $TokenOk) {
        $lines.Add('  am setup                  add your Apple Music token (it asks for it and checks it)')
    }
    $lines.Add('  am                        start the player (its first start syncs your library)')
    $lines.Add('  am connect claude-code    let Claude Code control it (also: codex, claude-desktop)')
    $lines.Add('  am connect --list         see which AI clients are connected')
    $lines.Add('')
    $lines.Add('Or, in this window, use the full path:')
    if ($TokenOk) { $lines.Add("  & `"$am`"") }
    else { $lines.Add("  & `"$am`" setup") }
    return $lines.ToArray()
}

function Write-AmtuiNextSteps {
    param([bool]$TokenOk, [string]$TargetDir)
    foreach ($line in (Get-AmtuiNextSteps -TokenOk $TokenOk -TargetDir $TargetDir)) { Write-Host $line }
}

function Invoke-AmtuiInstall {
    param([string]$TargetDir, [switch]$SkipBuild)
    $ErrorActionPreference = 'Stop'
    $root = $script:AmtuiRoot
    if ((Test-AmtuiSourceCheckout $root) -and -not $SkipBuild) {
        $cargo = Join-Path $env:USERPROFILE '.cargo\bin\cargo.exe'
        if (-not (Test-Path -LiteralPath $cargo)) {
            throw 'Rust is not installed. Install it from https://rustup.rs (the default MSVC toolchain), then run this again.'
        }
        Write-Host 'Building amtui (release). The first build takes a few minutes...'
        & (Join-Path $root 'build.ps1') build --release
        if ($LASTEXITCODE -ne 0) { throw "The build failed (exit code $LASTEXITCODE)." }
    }
    $source = Get-AmtuiSourceDir $root
    Install-AmtuiFiles -SourceDir $source -TargetDir $TargetDir
    Write-Host "Copied $($script:AmtuiPrograms -join ', ') to $TargetDir"

    $userPath = Get-AmtuiUserPath
    $newPath = Get-AmtuiPathWithEntry $userPath.Value $TargetDir
    if ($newPath -ne $userPath.Value) {
        Set-AmtuiUserPath -Value $newPath -Kind $userPath.Kind
        Write-Host "Added $TargetDir to your user PATH."
    }
    # This process too. That reaches the user's window only when the script runs inside it
    # (`.\install.ps1` typed in PowerShell); `powershell -File .\install.ps1` runs a child
    # process whose PATH ends with it. Hence the next steps start with a new terminal.
    $env:Path = Get-AmtuiPathWithEntry $env:Path $TargetDir

    Write-Host ''
    Write-Host 'Checking your Apple Music token (am setup --check):'
    $tokenOk = $false
    try {
        & (Join-Path $TargetDir 'am.exe') setup --check
        $tokenOk = ($LASTEXITCODE -eq 0)
    }
    catch {
        Write-Host $_.Exception.Message
    }
    Write-AmtuiNextSteps -TokenOk $tokenOk -TargetDir $TargetDir
}

function Invoke-AmtuiUninstall {
    param([string]$TargetDir, [switch]$WithData)
    $ErrorActionPreference = 'Stop'
    try {
        $gone = Uninstall-AmtuiFiles -TargetDir $TargetDir
    }
    catch {
        throw "Could not remove amtui from $TargetDir ($($_.Exception.Message)). Close amtui and any AI client using it, then run this again."
    }
    if ($gone) { Write-Host "Removed $TargetDir" }
    else { Write-Host "Removed amtui's programs; $TargetDir holds other files, so it stays." }

    $userPath = Get-AmtuiUserPath
    $newPath = Get-AmtuiPathWithoutEntry $userPath.Value $TargetDir
    if ($newPath -ne $userPath.Value) {
        Set-AmtuiUserPath -Value $newPath -Kind $userPath.Kind
        Write-Host "Removed $TargetDir from your user PATH."
    }
    $env:Path = Get-AmtuiPathWithoutEntry $env:Path $TargetDir

    if ($WithData) {
        Remove-AmtuiData -Folders @((Join-Path $env:APPDATA 'amtui'), (Join-Path $env:LOCALAPPDATA 'amtui'))
    }
    else {
        Write-Host "Your token, settings and library stay in $env:APPDATA\amtui and $env:LOCALAPPDATA\amtui (add -RemoveData to delete them)."
    }
    Write-Host 'If you connected AI clients, remove amtui there too: claude mcp remove amtui --scope user; the [mcp_servers.amtui] table in ~\.codex\config.toml; the "amtui" entry in Claude Desktop''s config.'
}

# Run only when executed, not when dot-sourced (the tests dot-source this file).
if ($MyInvocation.InvocationName -ne '.') {
    $script:AmtuiMainRan = $true
    if ([string]::IsNullOrEmpty($InstallDir)) { $InstallDir = Get-AmtuiDefaultInstallDir }
    try {
        if ($Uninstall) { Invoke-AmtuiUninstall -TargetDir $InstallDir -WithData:$RemoveData }
        else {
            if ($RemoveData) { throw '-RemoveData goes with -Uninstall.' }
            Invoke-AmtuiInstall -TargetDir $InstallDir -SkipBuild:$NoBuild
        }
    }
    catch {
        Write-Host "amtui install: $($_.Exception.Message)" -ForegroundColor Red
        exit 1
    }
}
