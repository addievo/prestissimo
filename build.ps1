# Builds with rustup's MSVC toolchain at below-normal priority, using half the CPU threads, so a
# build never competes with a game or saturates the PC. Set CARGO_BUILD_JOBS to override.
# Usage: .\build.ps1 <cargo args...>   e.g. .\build.ps1 test --release -p prestissimo-library
# (Plain $args on purpose: a param() block would make PowerShell swallow -p as -PipelineVariable.)
$cargoArgs = if ($args.Count) { $args } else { @('build', '--release') }
$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
$bin = Join-Path $cargoHome 'bin'
if (Test-Path -LiteralPath (Join-Path $bin 'cargo.exe')) {
    # rustup's toolchain first: another rustc earlier on PATH (a GNU toolchain from a package
    # manager, say) cannot build this.
    $env:RUSTC = Join-Path $bin 'rustc.exe'
    $env:PATH = "$bin;$env:PATH"
    $cargo = Join-Path $bin 'cargo.exe'
} else {
    $cargo = (Get-Command cargo -ErrorAction SilentlyContinue).Source
    if (-not $cargo) { Write-Error 'Rust is not installed: get it from https://rustup.rs (the MSVC toolchain).'; exit 1 }
}
if (-not $env:CARGO_BUILD_JOBS) { $env:CARGO_BUILD_JOBS = [string][Math]::Max(1, [Math]::Floor([Environment]::ProcessorCount / 2)) }
$p = Start-Process -FilePath $cargo -ArgumentList $cargoArgs -NoNewWindow -PassThru -WorkingDirectory $PSScriptRoot
$null = $p.Handle   # keeps ExitCode readable after exit
try { $p.PriorityClass = 'BelowNormal' } catch {}
$p.WaitForExit()
exit $p.ExitCode
