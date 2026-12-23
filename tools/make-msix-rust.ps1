#Requires -Version 7
<#
.SYNOPSIS
    Build + Trusted-Sign the hyprv MSIX bundle (x64 + ARM64) from the Rust app.

.DESCRIPTION
    Writes dist/rust/hyprv.msixbundle and dist/rust/hyprv.appinstaller:
      1. Builds hyprv.exe with cargo and hyprv-rdphost.exe through hyprv.slnx for each
         architecture. Both link the CRT statically, so the package depends on no
         framework package.
      2. Packs one .msix per architecture and bundles them.
      3. Signs the bundle with Azure Trusted Signing. That covers the packages inside.
      4. Writes the .appinstaller and prints the publish command. Publishes nothing.

    The version is [workspace.package] version in Cargo.toml (X.Y.Z, shipped as X.Y.Z.0).
    It feeds cargo, both EXEs' file properties, the package and the .appinstaller.

    PREREQS:
      * Visual Studio 2026 (v145 toolset) with the ARM64 build tools and the Windows SDK.
      * rustup target add aarch64-pc-windows-msvc
      * To sign: `az login` with the "Trusted Signing Certificate Profile Signer" role on
        the signing account. The signing client auto-downloads to dist/.tools.

.PARAMETER Tag
    Release tag the .appinstaller points at. Defaults to v<version>. Must match the tag
    given to `gh release create`.

.PARAMETER SkipSign
    Build + bundle only; the .msixbundle is UNSIGNED and does not install.

.EXAMPLE
    pwsh tools/make-msix-rust.ps1 -SkipSign
#>
[CmdletBinding()]
param(
    # The maintainer's non-secret identifiers. A fork overrides them or uses -SkipSign.
    [string] $Endpoint    = 'https://cus.codesigning.azure.net/',
    [string] $Account     = 'jxy-s',
    [string] $CertProfile = 'Individual',
    [string] $Tag,
    [switch] $SkipSign
)
$ErrorActionPreference = 'Stop'
$RepoRoot  = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$VsPath    = 'C:\Program Files\Microsoft Visual Studio\18\Community'
$Dist      = Join-Path $RepoRoot 'dist\rust'
$Packaging = Join-Path $RepoRoot 'packaging'
$Arches    = @(
    @{ Platform = 'x64';   Name = 'x64';   Triple = 'x86_64-pc-windows-msvc' }
    @{ Platform = 'ARM64'; Name = 'arm64'; Triple = 'aarch64-pc-windows-msvc' }
)

function Step($m) { Write-Host "==> $m" -ForegroundColor Cyan }
function Note($m) { Write-Host "    $m" -ForegroundColor DarkGray }
function Good($m) { Write-Host "    $m" -ForegroundColor Green }

# Runs a chatty tool and shows its output only when it fails.
function Invoke-Quiet([string] $what, [string] $exe, [string[]] $arguments) {
    $log = & $exe @arguments 2>&1
    if ($LASTEXITCODE -ne 0) {
        $log | ForEach-Object { Write-Host $_ }
        throw "$what failed (exit $LASTEXITCODE)"
    }
}

# UTF-8 without a BOM: App Installer rejects a BOM. Fails if a placeholder is left over.
function Write-Template([string] $name, [string] $destination, [hashtable] $values) {
    $text = Get-Content (Join-Path $Packaging $name) -Raw
    # The first comment explains the placeholders; it is not part of the output.
    $text = [regex]::new('<!--[\s\S]*?-->\s*').Replace($text, '', 1)
    foreach ($key in $values.Keys) { $text = $text.Replace("{$key}", $values[$key]) }
    $left = [regex]::Matches($text, '\{[A-Z]+\}').Value | Sort-Object -Unique
    if ($left) { throw "placeholders left in ${name}: $($left -join ', ')" }
    [System.IO.File]::WriteAllText($destination, $text)
}

$sdkBin = Get-ChildItem 'C:\Program Files (x86)\Windows Kits\10\bin' -Directory |
    Where-Object { $_.Name -like '10.*' -and (Test-Path (Join-Path $_.FullName 'x64\makeappx.exe')) } |
    Sort-Object { [version] $_.Name } -Descending | Select-Object -First 1
if (-not $sdkBin) { throw 'no Windows SDK with makeappx.exe found' }
$sdkBin = Join-Path $sdkBin.FullName 'x64'

# ---- Version ----
$cargoToml = Get-Content (Join-Path $RepoRoot 'Cargo.toml') -Raw
$m = [regex]::Match($cargoToml, '(?m)^\[workspace\.package\][^\[]*?^version\s*=\s*"(\d+\.\d+\.\d+)"')
if (-not $m.Success) { throw 'no X.Y.Z version in Cargo.toml [workspace.package]' }
$version = "$($m.Groups[1].Value).0"
$released = [regex]::Match((Get-Content (Join-Path $RepoRoot 'src\package\Package.appxmanifest') -Raw),
    '<Identity\b[^>]*?\bVersion="([\d.]+)"').Groups[1].Value
if ([version] $version -le [version] $released) {
    throw "version $version would not upgrade $released (src\package\Package.appxmanifest); raise it in Cargo.toml"
}
$manifest = [xml] (Get-Content (Join-Path $Packaging 'AppxManifest.xml') -Raw)
$publisher = $manifest.Package.Identity.Publisher
if (-not $Tag) { $Tag = "v$version" }

Set-Location $RepoRoot
Remove-Item $Dist -Recurse -Force -ErrorAction SilentlyContinue
$obj = New-Item -ItemType Directory -Force (Join-Path $Dist 'obj') | Select-Object -ExpandProperty FullName
$packages = New-Item -ItemType Directory -Force (Join-Path $obj 'packages') | Select-Object -ExpandProperty FullName

# ---- 1. Build ----
# Before the DevShell, whose x64 LIB and PATH would leak into the ARM64 link.
$target = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $RepoRoot 'target' }
foreach ($a in $Arches) {
    Step "Building hyprv.exe ($($a.Name)) ..."
    $flags = "CARGO_TARGET_$($a.Triple.ToUpper().Replace('-', '_'))_RUSTFLAGS"
    Set-Item "env:$flags" '-C target-feature=+crt-static'
    try {
        & cargo build --release -p hyprv --target $a.Triple
        if ($LASTEXITCODE -ne 0) { throw "cargo build failed for $($a.Name) (exit $LASTEXITCODE)" }
    } finally { Remove-Item "env:$flags" }
}

Step 'Entering VS 2026 DevShell ...'
# Its probe prints an error when vswhere is not on PATH.
$vsInstaller = 'C:\Program Files (x86)\Microsoft Visual Studio\Installer'
if ((Test-Path $vsInstaller) -and ($env:PATH -notlike "*$vsInstaller*")) { $env:PATH = "$vsInstaller;$env:PATH" }
Import-Module (Join-Path $VsPath 'Common7\Tools\Microsoft.VisualStudio.DevShell.dll')
Enter-VsDevShell -VsInstallPath $VsPath -SkipAutomaticLocation `
    -DevCmdArguments '-arch=x64 -host_arch=x64 -no_logo' *>$null
Set-Location $RepoRoot

$rc = Get-Content (Join-Path $RepoRoot 'src\rdphost\hyprv-rdphost.rc') -Raw
$rc = $rc -replace '((?:FILE|PRODUCT)VERSION\s+)[\d,]+', "`${1}$($version.Replace('.', ','))"
$rc = $rc -replace '(VALUE\s+"(?:File|Product)Version",\s*")[\d.]+', "`${1}$version"
$rdphostRc = Join-Path $obj 'hyprv-rdphost.rc'
[System.IO.File]::WriteAllText($rdphostRc, $rc)
foreach ($a in $Arches) {
    Step "Building hyprv-rdphost.exe ($($a.Name)) ..."
    Invoke-Quiet 'msbuild' 'msbuild' @(
        'hyprv.slnx', '-t:hyprv-rdphost', '-p:Configuration=Release', "-p:Platform=$($a.Platform)",
        "-p:OutDir=$obj\rdphost-$($a.Name)\", "-p:IntDir=$obj\rdphost-$($a.Name)\obj\",
        "-p:ForceImportAfterCppTargets=$Packaging\rdphost.targets", "-p:RdphostResource=$rdphostRc",
        '-v:minimal', '-nologo')
}

# ---- 2. Pack and bundle ----
foreach ($a in $Arches) {
    Step "Packing $($a.Name) ..."
    $stage = Join-Path $obj "stage-$($a.Name)"
    New-Item -ItemType Directory $stage | Out-Null
    Copy-Item (Join-Path $RepoRoot 'src\package\Assets') $stage -Recurse
    Write-Template 'AppxManifest.xml' "$stage\AppxManifest.xml" @{ VERSION = $version; ARCH = $a.Name }
    Invoke-Quiet 'makepri' "$sdkBin\makepri.exe" @(
        'new', '/pr', $stage, '/cf', "$Packaging\priconfig.xml", '/mn', "$stage\AppxManifest.xml",
        '/of', "$stage\resources.pri", '/o')
    Copy-Item "$target\$($a.Triple)\release\hyprv.exe", "$obj\rdphost-$($a.Name)\hyprv-rdphost.exe" $stage
    Invoke-Quiet 'makeappx pack' "$sdkBin\makeappx.exe" @(
        'pack', '/d', $stage, '/p', "$packages\hyprv-$($a.Name).msix", '/o')
}
Step 'Bundling ...'
$bundle = Join-Path $Dist 'hyprv.msixbundle'
Invoke-Quiet 'makeappx bundle' "$sdkBin\makeappx.exe" @('bundle', '/d', $packages, '/p', $bundle, '/bv', $version, '/o')

# ---- 3. Sign ----
if (-not $SkipSign) {
    Step 'Signing with Azure Trusted Signing ...'
    $tools = Join-Path $RepoRoot 'dist\.tools'
    $findDlib = {
        Get-ChildItem $tools -Recurse -Filter 'Azure.CodeSigning.Dlib.dll' -ErrorAction SilentlyContinue |
            Where-Object FullName -like '*x64*' | Select-Object -First 1 -ExpandProperty FullName
    }
    $dlib = & $findDlib
    if (-not $dlib) {
        Note 'fetching Trusted Signing client (Microsoft.Trusted.Signing.Client) ...'
        New-Item -ItemType Directory -Force $tools | Out-Null
        $ver = '1.0.95'
        $nupkg = Join-Path $tools "tsc.$ver.zip"
        Invoke-WebRequest "https://api.nuget.org/v3-flatcontainer/microsoft.trusted.signing.client/$ver/microsoft.trusted.signing.client.$ver.nupkg" -OutFile $nupkg
        Expand-Archive $nupkg (Join-Path $tools "tsc-$ver") -Force
        $dlib = & $findDlib
    }
    $meta = Join-Path $tools 'trusted-signing-metadata.json'
    @{ Endpoint = $Endpoint; CodeSigningAccountName = $Account; CertificateProfileName = $CertProfile } |
        ConvertTo-Json | Set-Content $meta -Encoding utf8
    # The signing client uses the `az login` session through az on PATH.
    $azDir = 'C:\Program Files\Microsoft SDKs\Azure\CLI2\wbin'
    if ((Test-Path $azDir) -and ($env:PATH -notlike "*$azDir*")) { $env:PATH += ";$azDir" }
    Invoke-Quiet "signing (is ``az login`` done, with the 'Trusted Signing Certificate Profile Signer' role on '$Account'?)" `
        "$sdkBin\signtool.exe" @(
            'sign', '/v', '/fd', 'SHA256', '/tr', 'http://timestamp.acs.microsoft.com', '/td', 'SHA256',
            '/dlib', $dlib, '/dmdf', $meta, $bundle)
}

# ---- 4. .appinstaller ----
Write-Template 'hyprv.appinstaller.template' (Join-Path $Dist 'hyprv.appinstaller') `
    @{ VERSION = $version; TAG = $Tag; PUBLISHER = $publisher }

Step "$(if ($SkipSign) { 'Built (UNSIGNED)' } else { 'Signed' }): $bundle (v$version)"
if (-not $SkipSign) {
    Step 'Publish both files under these exact names (--prerelease keeps a test build out of latest/download):'
    Note "gh release create $Tag `"dist\rust\hyprv.msixbundle`" `"dist\rust\hyprv.appinstaller`" ``"
    Note "  --repo jxy-s/hyprv --title `"hyprv $version`" --generate-notes"
    Good 'Users download hyprv.appinstaller and double-click it.'
}
