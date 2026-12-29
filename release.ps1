# Builds, tests and signs a release into dist\release. With -Publish it also puts it
# on GitHub, where every user's app will offer it as an update.
#   powershell -ExecutionPolicy Bypass -File release.ps1 -Version 0.3.0 -NotesFile notes.txt [-Publish]
param(
    [Parameter(Mandatory)][ValidatePattern('^\d+\.\d+\.\d+$')][string]$Version,
    [Parameter(Mandatory)][string]$NotesFile,
    [switch]$Publish
)
$ErrorActionPreference = 'Stop'
$NotesFile = (Resolve-Path -LiteralPath $NotesFile).Path
Set-Location -LiteralPath $PSScriptRoot
$repo = 'Slop-Jamz/HQscreenshare'
$key = Join-Path $env:USERPROFILE 'HQ ScreenShare signing key\signing-key.txt'
$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:ProgramFiles\GitHub CLI;$env:PATH"
function Assert-Ok($what) { if ($LASTEXITCODE -ne 0) { throw "$what failed" } }

if (-not (Test-Path -LiteralPath $key)) { throw "Signing key not found at $key. Restore it from the backup; a new key would cut off existing users." }
if ($Publish) {
    if (git status --porcelain) { throw 'Commit the changes first, so the release matches the source.' }
    if (-not (Get-Command gh -ErrorAction SilentlyContinue)) { throw 'GitHub CLI (gh) is not installed.' }
    gh auth status; Assert-Ok 'GitHub sign-in check'
}

$toml = [IO.File]::ReadAllText("$PSScriptRoot\Cargo.toml")
$m = [regex]::Match($toml, '(?m)^version = "([\d.]+)"')
if ([version]$Version -lt [version]$m.Groups[1].Value) { throw "Version $Version is older than $($m.Groups[1].Value)." }
$toml = $toml.Remove($m.Index, $m.Length).Insert($m.Index, "version = `"$Version`"")
[IO.File]::WriteAllText("$PSScriptRoot\Cargo.toml", $toml)

# Keep this PC's folder and user names out of the published exe.
$paths = "$PSScriptRoot\target\release-paths.toml"
New-Item -ItemType Directory -Force "$PSScriptRoot\target" | Out-Null
[IO.File]::WriteAllText($paths, @"
[target.x86_64-pc-windows-msvc]
rustflags = [
    "--remap-path-prefix", '$env:USERPROFILE\.cargo=cargo',
    "--remap-path-prefix", '$env:USERPROFILE\.rustup=rustup',
    "--remap-path-prefix", '$PSScriptRoot=app',
]
"@)
$env:CXXFLAGS = "/d1trimfile:$env:USERPROFILE\.cargo\" # file names in C++ assertions

cargo --config $paths build --release; Assert-Ok 'Build'
cargo --config $paths build --release --example sign; Assert-Ok 'Signing tool build'
cargo --config $paths test --release; Assert-Ok 'Unit tests'

$out = "$PSScriptRoot\dist\release"
New-Item -ItemType Directory -Force $out | Out-Null
$exe = "$out\HQ-ScreenShare.exe"
Copy-Item "$PSScriptRoot\target\release\hq-screenshare.exe" $exe -Force
$text = [Text.Encoding]::GetEncoding('iso-8859-1').GetString([IO.File]::ReadAllBytes($exe))
foreach ($name in $env:USERNAME, ($env:USERNAME.ToCharArray() -join "`0")) { # plain and UTF-16
    if ($text.IndexOf($name, [StringComparison]::OrdinalIgnoreCase) -ge 0) {
        throw "The exe contains this PC's user name."
    }
}
$env:HQSS_CODEC = 'gpu/H264'
$t = Start-Process $exe -ArgumentList '--selftest' -Wait -PassThru
Get-Content "$out\selftest.txt"
if ($t.ExitCode -ne 0) { throw 'Self-test failed, nothing was released.' }

& "$PSScriptRoot\target\release\examples\sign.exe" release $key $Version $exe $NotesFile "$out\update.json"; Assert-Ok 'Signing'
Copy-Item $exe "$PSScriptRoot\dist\HQ ScreenShare.exe" -Force
Write-Output "Release $Version is ready in dist\release"

if ($Publish) {
    if (git status --porcelain) {
        git commit -m "Release $Version" -- Cargo.toml Cargo.lock; Assert-Ok 'Commit'
    }
    & "$PSScriptRoot\publish-source.ps1" -Message "Source of version $Version" -Publish
    gh release create "v$Version" $exe "$out\update.json" --repo $repo --title "HQ ScreenShare $Version" --notes-file $NotesFile --latest; Assert-Ok 'Publishing'
}
