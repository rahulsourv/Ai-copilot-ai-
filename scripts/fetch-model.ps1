# Downloads a whisper.cpp GGML model into models/.
#
#   npm run fetch:model              # base.en, ~148 MB, the default
#   npm run fetch:model -- small.en  # ~488 MB, noticeably better on accents
#
# base.en is a reasonable default for live use: it keeps up comfortably on CPU
# while a video call is running. small.en transcribes better but roughly triples
# the compute per chunk, which matters when the machine is already encoding video.

param([string]$Model = "base.en")

$ErrorActionPreference = "Stop"

$repo = Split-Path $PSScriptRoot -Parent
$dir = Join-Path $repo "models"
$file = "ggml-$Model.bin"
$dest = Join-Path $dir $file
$url = "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/$file"

if (Test-Path $dest) {
  $mb = [math]::Round((Get-Item $dest).Length / 1MB, 1)
  Write-Output "  $file already present ($mb MB) -- skipping"
  exit 0
}

New-Item -ItemType Directory -Force -Path $dir | Out-Null
Write-Output "  downloading $file from huggingface.co ..."

# Invoke-WebRequest is very slow for large files with the progress bar on.
$prev = $ProgressPreference
$ProgressPreference = "SilentlyContinue"
try {
  Invoke-WebRequest -Uri $url -OutFile $dest -UseBasicParsing
} finally {
  $ProgressPreference = $prev
}

$mb = [math]::Round((Get-Item $dest).Length / 1MB, 1)
Write-Output "  saved $dest ($mb MB)"
