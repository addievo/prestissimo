# Builds with the rustup MSVC toolchain (Git Bash and PATH may find a Chocolatey GNU rustc first)
# at below-normal priority, so a build never competes with a game or saturates the CPU.
param([Parameter(ValueFromRemainingArguments = $true)][string[]]$CargoArgs = @('build', '--release'))
$env:RUSTC = "$env:USERPROFILE\.cargo\bin\rustc.exe"
$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"
$p = Start-Process -FilePath "$env:USERPROFILE\.cargo\bin\cargo.exe" -ArgumentList $CargoArgs -NoNewWindow -PassThru -WorkingDirectory $PSScriptRoot
$null = $p.Handle   # keeps ExitCode readable after exit
try { $p.PriorityClass = "BelowNormal" } catch {}
$p.WaitForExit()
exit $p.ExitCode
