param(
    [Parameter(Mandatory=$true)][string]$Targets,
    [string]$ToolsRoot,
    [string]$WorkRoot
)
$ErrorActionPreference = 'Stop'
$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$parentRoot = Split-Path $repoRoot -Parent
if (!$ToolsRoot) { $ToolsRoot = Join-Path $parentRoot 'analysis-tools' }
if (!$WorkRoot) { $WorkRoot = Join-Path $parentRoot 'analysis-work' }
$ghidraRoot = Join-Path $ToolsRoot 'ghidra_12.2_PUBLIC'
$jdkRoot = Join-Path $ToolsRoot 'jdk-25.0.5.1+2'
if (!(Test-Path (Join-Path $jdkRoot 'bin/java.exe'))) { throw 'Run Install-MemoryAnalysisTools.ps1 first' }
New-Item -ItemType Directory -Force $WorkRoot | Out-Null
$workPath = (Resolve-Path $WorkRoot).Path
if ($workPath -eq $repoRoot -or $workPath.StartsWith($repoRoot + [IO.Path]::DirectorySeparatorChar,[StringComparison]::OrdinalIgnoreCase)) {
    throw 'Derived data must stay outside the repository'
}
$projects = Join-Path $workPath 'projects'
$reports = Join-Path $workPath 'reports'
New-Item -ItemType Directory -Force $projects,$reports | Out-Null
$targetPath = (Resolve-Path $Targets).Path
$logPath = Join-Path $workPath ('decompile-' + [Guid]::NewGuid().ToString('N') + '.log')
$savedJava = $env:JAVA_HOME
$savedPath = $env:PATH
try {
    $env:JAVA_HOME = $jdkRoot
    $env:PATH = (Join-Path $jdkRoot 'bin') + ';' + $savedPath
    & (Join-Path $ghidraRoot 'support/analyzeHeadless.bat') $projects rage-memory `
        -process game_scarlett_master.exe -noanalysis -scriptPath $PSScriptRoot `
        -postScript DecompileMemory.java $targetPath $reports $repoRoot -log $logPath
    if ($LASTEXITCODE -ne 0) { throw "Ghidra failed: $logPath" }
    if (!(Test-Path $logPath) -or (Select-String -Path $logPath -Pattern 'ERROR|FAILED:|DecompileMemory.java>.*: (?!OK)' -Quiet)) {
        throw "Review the Ghidra log: $logPath"
    }
    Write-Output "Reports: $reports"
} finally {
    $env:JAVA_HOME = $savedJava
    $env:PATH = $savedPath
}
