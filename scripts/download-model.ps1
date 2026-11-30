# Semantic search model download script
# Usage: .\scripts\download-model.ps1

$ErrorActionPreference = "Stop"

# === KoSimCSE-roberta-multitask embedding model (INT8 quantized) ===
$EMBED_MODEL_DIR = Join-Path $PSScriptRoot "..\src-tauri\models\kosimcse-roberta-multitask"
$EMBED_MODEL_URL = "https://huggingface.co/chrisryugj/kosimcse-roberta-multitask-onnx/resolve/main/model_int8.onnx"
$EMBED_MODEL_SHA256 = "877e43d3f3a2ee09a58c08a0d1720f99b3496962e92569c5846299f862ac0f33"
$EMBED_TOKENIZER_URL = "https://huggingface.co/chrisryugj/kosimcse-roberta-multitask-onnx/resolve/main/tokenizer.json"

# === ONNX Runtime ===
# github.com/microsoft/onnxruntime is 404 since 2026-11-17 (release assets included).
# Same 1.23.0 build from the official NuGet package; the nupkg is a zip and its
# runtimes/win-x64/native/onnxruntime.dll is byte-identical to the GitHub release DLL.
$ONNX_RUNTIME_URL = "https://api.nuget.org/v3-flatcontainer/microsoft.ml.onnxruntime/1.23.0/microsoft.ml.onnxruntime.1.23.0.nupkg"
$ONNX_RUNTIME_SHA256 = "cadbf21358de4b6002eddce08329465071271d52bb1483779f6f09670af281fc"
$ONNX_RUNTIME_DLL_SHA256 = "b4b7f9aed3cf6b04000f595bddcbdf12e87214bc401d1b81beadae3dbf28d2bd"

# Create models directory
if (-not (Test-Path $EMBED_MODEL_DIR)) {
    New-Item -ItemType Directory -Path $EMBED_MODEL_DIR | Out-Null
}

Write-Host "=== DocuFinder Semantic Search Model Download ===" -ForegroundColor Cyan
Write-Host ""

# 1. Download ONNX Runtime
$onnxDll = Join-Path $EMBED_MODEL_DIR "onnxruntime.dll"
if (-not (Test-Path $onnxDll)) {
    Write-Host "[1/3] Downloading ONNX Runtime..." -ForegroundColor Yellow
    $zipPath = Join-Path $env:TEMP "onnxruntime.zip"  # nupkg saved as .zip so Expand-Archive accepts it
    Invoke-WebRequest -Uri $ONNX_RUNTIME_URL -OutFile $zipPath

    # SHA-256 verification (if hash is configured)
    if ($ONNX_RUNTIME_SHA256 -ne "") {
        $hash = (Get-FileHash -Path $zipPath -Algorithm SHA256).Hash.ToLower()
        if ($hash -ne $ONNX_RUNTIME_SHA256) {
            Remove-Item $zipPath -Force
            throw "ONNX Runtime ZIP SHA-256 verification failed! Expected: $ONNX_RUNTIME_SHA256, Actual: $hash"
        }
        Write-Host "  -> SHA-256 verification passed" -ForegroundColor Green
    } else {
        $hash = (Get-FileHash -Path $zipPath -Algorithm SHA256).Hash.ToLower()
        Write-Host "  -> SHA-256 hash (recommend adding to script): $hash" -ForegroundColor Yellow
    }

    $extractPath = Join-Path $env:TEMP "onnxruntime"
    Expand-Archive -Path $zipPath -DestinationPath $extractPath -Force

    # win-x86 / win-arm64 DLLs share the file name; take the x64 one by path
    $dllSource = Join-Path $extractPath "runtimes\win-x64\native\onnxruntime.dll"
    $dllHash = (Get-FileHash -Path $dllSource -Algorithm SHA256).Hash.ToLower()
    if ($dllHash -ne $ONNX_RUNTIME_DLL_SHA256) {
        throw "onnxruntime.dll SHA-256 verification failed! Expected: $ONNX_RUNTIME_DLL_SHA256, Actual: $dllHash"
    }
    Copy-Item $dllSource -Destination $onnxDll

    Remove-Item $zipPath -Force
    Remove-Item $extractPath -Recurse -Force

    Write-Host "  -> onnxruntime.dll installed" -ForegroundColor Green
} else {
    Write-Host "[1/3] ONNX Runtime already exists" -ForegroundColor Gray
}

# 2. Download embedding model (INT8 quantized, ~106MB)
$modelInt8Path = Join-Path $EMBED_MODEL_DIR "model_int8.onnx"
$modelF32Path = Join-Path $EMBED_MODEL_DIR "model.onnx"
if (-not (Test-Path $modelInt8Path) -and -not (Test-Path $modelF32Path)) {
    Write-Host "[2/3] Downloading KoSimCSE INT8 model (~106MB)..." -ForegroundColor Yellow
    $tempPath = Join-Path $EMBED_MODEL_DIR "model_int8.onnx.tmp"
    Invoke-WebRequest -Uri $EMBED_MODEL_URL -OutFile $tempPath
    $hash = (Get-FileHash -Path $tempPath -Algorithm SHA256).Hash.ToLower()
    if ($hash -ne $EMBED_MODEL_SHA256) {
        Remove-Item $tempPath -Force
        throw "Embedding model SHA-256 verification failed! Expected: $EMBED_MODEL_SHA256, Actual: $hash"
    }
    Move-Item $tempPath $modelInt8Path -Force
    Write-Host "  -> model_int8.onnx downloaded + SHA-256 verified" -ForegroundColor Green
} elseif (Test-Path $modelInt8Path) {
    Write-Host "[2/3] model_int8.onnx already exists" -ForegroundColor Gray
} else {
    Write-Host "[2/3] model.onnx (F32 original) already exists - skipping INT8 download" -ForegroundColor Gray
}

# 3. Check Tokenizer
$tokenizerPath = Join-Path $EMBED_MODEL_DIR "tokenizer.json"
if (-not (Test-Path $tokenizerPath)) {
    Write-Host "[3/3] Downloading Tokenizer..." -ForegroundColor Yellow
    Invoke-WebRequest -Uri $EMBED_TOKENIZER_URL -OutFile $tokenizerPath
    Write-Host "  -> tokenizer.json downloaded" -ForegroundColor Green
} else {
    Write-Host "[3/3] tokenizer.json already exists" -ForegroundColor Gray
}

Write-Host ""
Write-Host "=== Download Complete ===" -ForegroundColor Cyan

Write-Host ""
Write-Host "Embedding model path: $EMBED_MODEL_DIR" -ForegroundColor White
Get-ChildItem $EMBED_MODEL_DIR | ForEach-Object {
    $size = [math]::Round($_.Length / 1MB, 2)
    Write-Host "  - $($_.Name) ($size MB)" -ForegroundColor Gray
}
