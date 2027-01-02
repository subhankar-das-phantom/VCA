param(
    [string]$OutDir = "dist\VCA-0.1.0-win64",
    [string[]]$SpeechModels = @("tinyasr-en")
)

$ErrorActionPreference = "Stop"
$RepoRoot = Split-Path -Parent $PSScriptRoot
Set-Location $RepoRoot

$ReleaseVca = Join-Path $RepoRoot "target\release\vca.exe"
$ReleaseSetup = Join-Path $RepoRoot "target\release\vca_setup.exe"

if (-not (Test-Path $ReleaseVca)) { throw "Missing $ReleaseVca. Run cargo build --release first." }
if (-not (Test-Path $ReleaseSetup)) { throw "Missing $ReleaseSetup. Run cargo build --release first." }

if (Test-Path $OutDir) { Remove-Item -Recurse -Force $OutDir }
New-Item -ItemType Directory -Path $OutDir | Out-Null
New-Item -ItemType Directory -Path "$OutDir\config" | Out-Null
New-Item -ItemType Directory -Path "$OutDir\extension" | Out-Null
New-Item -ItemType Directory -Path "$OutDir\docs" | Out-Null

Copy-Item $ReleaseVca "$OutDir\vca.exe"
Copy-Item $ReleaseSetup "$OutDir\vca_setup.exe"
Copy-Item "config\default.toml" "$OutDir\config\default.toml"
Copy-Item "config\applications.example.toml" "$OutDir\config\applications.example.toml"
Copy-Item "extension\manifest.json" "$OutDir\extension\manifest.json"
Copy-Item "extension\background.js" "$OutDir\extension\background.js"
Copy-Item "extension\popup.html" "$OutDir\extension\popup.html"
Copy-Item "extension\popup.js" "$OutDir\extension\popup.js"
Copy-Item "extension\README.md" "$OutDir\extension\README.md"
Copy-Item "README.md" "$OutDir\README.md"
Copy-Item "docs\LICENSES.md" "$OutDir\docs\LICENSES.md"

# Include selected local speech weights & matching VAD/runtime (defaults to lean pure-Rust tinyasr-en; never bundles large LLMs)
if (Test-Path "models") {
    New-Item -ItemType Directory -Path "$OutDir\models" | Out-Null
    $includeTinyAsr = $SpeechModels -contains "tinyasr-en"
    $includeOnnxStt = ($SpeechModels | Where-Object { $_ -ne "tinyasr-en" }).Count -gt 0

    $rootFiles = @("README.md")
    if ($includeTinyAsr) { $rootFiles += "silero_vad_v5.onnx" }
    if ($includeOnnxStt) { $rootFiles += @("onnxruntime.dll", "silero_vad_v4.onnx") }

    foreach ($f in $rootFiles) {
        $src = Join-Path "models" $f
        if (Test-Path $src) { Copy-Item $src "$OutDir\models\$f" }
    }
    foreach ($variant in $SpeechModels) {
        $srcDir = Join-Path "models" $variant
        if (Test-Path $srcDir) {
            Copy-Item -Recurse -Force $srcDir "$OutDir\models\$variant"
        }
    }
}

$ZipPath = "$OutDir.zip"
if (Test-Path $ZipPath) { Remove-Item -Force $ZipPath }
Compress-Archive -Path "$OutDir\*" -DestinationPath $ZipPath

Write-Output "Built VCA Windows installer package:"
Write-Output "  Staging dir   : $OutDir"
Write-Output "  Archive       : $ZipPath"
Write-Output "  Installer     : $OutDir\vca_setup.exe"
Write-Output "  Speech models : $($SpeechModels -join ', ')"
