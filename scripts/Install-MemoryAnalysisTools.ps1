param([string]$ToolsRoot)
$ErrorActionPreference = 'Stop'
if (!$ToolsRoot) {
    $repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
    $ToolsRoot = Join-Path (Split-Path $repoRoot -Parent) 'analysis-tools'
}
New-Item -ItemType Directory -Force $ToolsRoot | Out-Null
$packages = @(
    @{
        Name='ghidra'; Directory='ghidra_12.2_PUBLIC';
        Url='https://github.com/NationalSecurityAgency/ghidra/releases/download/Ghidra_12.2_build/ghidra_12.2_PUBLIC_20261016.zip';
        Sha256='2c2cd776db3c1f6a097ba418922378ac3649cadd5e844a6f5f088ae628a7be67'
    },
    @{
        Name='jdk'; Directory='jdk-25.0.5.1+2';
        Url='https://github.com/adoptium/temurin25-binaries/releases/download/jdk-25.0.5.1%2B2/OpenJDK25U-jdk_x64_windows_hotspot_25.0.5.1_2.zip';
        Sha256='849d380ab0a64d9098e7d3a2de28beb73841c3b255c8284f019ccd8748c5eb5b'
    }
)
foreach ($package in $packages) {
    $archive = Join-Path $ToolsRoot ($package.Name + '.zip')
    if (!(Test-Path $archive)) {
        Invoke-WebRequest -Uri $package.Url -OutFile $archive
    }
    $actual = (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash
    if ($actual -ne $package.Sha256) { throw ('Checksum mismatch: ' + $archive) }
    if (!(Test-Path (Join-Path $ToolsRoot $package.Directory))) {
        Expand-Archive -LiteralPath $archive -DestinationPath $ToolsRoot
    }
    Write-Output ($package.Name + ': verified ' + (Join-Path $ToolsRoot $package.Directory))
}
