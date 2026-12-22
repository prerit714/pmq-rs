# Install pmq-rs on Windows: clone (or update) the source, build it, put it on
# your user PATH.
#
#   powershell -ExecutionPolicy Bypass -File install.ps1
#   irm https://raw.githubusercontent.com/prerit714/pmq-rs/main/install.ps1 | iex
#
# Override any of these with environment variables:
#
#   PMQ_RS_REPO  git URL to clone       (default: https://github.com/prerit714/pmq-rs.git)
#   PMQ_RS_SRC   where the source goes  (default: %LOCALAPPDATA%\pmq-rs\src)
#   PMQ_RS_BIN   where the program goes (default: %LOCALAPPDATA%\pmq-rs\bin)
#
# On Linux and macOS use install.sh instead.

$ErrorActionPreference = 'Stop'

if (-not $env:LOCALAPPDATA) { throw 'install.ps1 is for Windows; on Linux and macOS run install.sh' }

$Repo = if ($env:PMQ_RS_REPO) { $env:PMQ_RS_REPO } else { 'https://github.com/prerit714/pmq-rs.git' }
$Src  = if ($env:PMQ_RS_SRC)  { $env:PMQ_RS_SRC }  else { Join-Path $env:LOCALAPPDATA 'pmq-rs\src' }
$Bin  = if ($env:PMQ_RS_BIN)  { $env:PMQ_RS_BIN }  else { Join-Path $env:LOCALAPPDATA 'pmq-rs\bin' }

# Nothing is taken for granted: every tool used below is looked for first.
$Hints = @{ git = 'https://git-scm.com/downloads'; cargo = 'cargo comes with Rust: https://rustup.rs' }
$Missing = @()
foreach ($tool in 'git', 'cargo') {
    if (-not (Get-Command $tool -ErrorAction SilentlyContinue)) { $Missing += $tool }
}
if ($Missing.Count -gt 0) {
    $lines = @("these tools are needed but were not found: $($Missing -join ', ')")
    foreach ($tool in $Missing) { $lines += "    ${tool}: $($Hints[$tool])" }
    throw ($lines -join "`n")
}

# Native programs do not throw on failure; check their exit code.
function Invoke-Native {
    param([string]$Exe, [string[]]$Arguments)
    & $Exe @Arguments
    if ($LASTEXITCODE -ne 0) { throw "$Exe $($Arguments -join ' ') failed with exit code $LASTEXITCODE" }
}

# cargo is there; is it new enough? 1.89 is the oldest that builds pmq-rs.
$Version = (& cargo --version) -join ' '
if ($Version -match '(\d+)\.(\d+)') {
    if ([int]$Matches[1] -lt 1 -or ([int]$Matches[1] -eq 1 -and [int]$Matches[2] -lt 89)) {
        throw "$Version is too old; pmq-rs needs Rust 1.89 or later (run 'rustup update')"
    }
} else {
    Write-Host "==> could not read the version in '$Version'; trying the build anyway"
}

# 1. Clone, or fast-forward an existing clone.
if (Test-Path (Join-Path $Src '.git')) {
    Write-Host "==> updating $Src"
    Invoke-Native git @('-C', $Src, 'pull', '--ff-only')
} elseif (Test-Path $Src) {
    throw "$Src exists but is not a git clone; remove it, or set PMQ_RS_SRC to another place"
} else {
    Write-Host "==> cloning $Repo into $Src"
    New-Item -ItemType Directory -Force -Path (Split-Path $Src -Parent) | Out-Null
    Invoke-Native git @('clone', $Repo, $Src)
}

# 2. Build the single program. --locked builds with the versions in Cargo.lock.
Write-Host '==> building (a few minutes the first time)'
Push-Location $Src
try { Invoke-Native cargo @('build', '--release', '--locked') } finally { Pop-Location }
$Built = Join-Path $Src 'target\release\pmq-rs.exe'
if (-not (Test-Path $Built)) { throw "the build left no program at $Built" }
New-Item -ItemType Directory -Force -Path $Bin | Out-Null
$Exe = Join-Path $Bin 'pmq-rs.exe'
try {
    Copy-Item -Force $Built $Exe
} catch {
    throw "could not write $Exe (is pmq-rs running? stop it and run this again): $_"
}
Write-Host "==> installed $Exe"

# 3. Put $Bin on the user's PATH (persisted in the registry), once.
$UserPath = [Environment]::GetEnvironmentVariable('Path', 'User')
$Entries = @($UserPath -split ';' | Where-Object { $_ })
if ($Entries -contains $Bin) {
    Write-Host "==> $Bin is already on your user PATH"
} else {
    [Environment]::SetEnvironmentVariable('Path', (($Entries + $Bin) -join ';'), 'User')
    Write-Host "==> added $Bin to your user PATH (new terminals will see it)"
}
# Make it usable in this session too.
if (($env:Path -split ';') -notcontains $Bin) { $env:Path = "$env:Path;$Bin" }

Write-Host '==> done. Try:  pmq-rs --help   |   pmq-rs docs'
