<#
.SYNOPSIS
  Fetches, verifies and starts the local whisper.cpp dictation sidecar by
  hand, the read-first equivalent of `omnix setup dictation --engine
  whisper_server --download` (`crates/omnix/src/dictation/sidecar.rs`).

.DESCRIPTION
  A plain script you download and read, not something piped into a shell:
  Omnix ships no `curl | sh` or `irm | iex` install, because a pipe runs
  code nobody looked at first. Save it, read it, then run it:

    .\scripts\dictation-sidecar.ps1

  It downloads the pinned whisper.cpp Windows x64 build (ggml-org/whisper.cpp
  release b5130; the CPU build, whisper-bin-x64.zip, unless -Gpu is passed)
  and a model (ggml-tiny.en.bin unless -Model names another), checks each
  one's sha256 against the same constants `sidecar.rs` pins, unpacks the zip
  with `tar` (built into Windows since 1803, no extra tool to install), and
  prints the exact command that starts the server. It never starts the
  server itself unless `-Serve` is passed, and it never sends anything to
  this machine's speakers or microphone. A file already on disk that
  matches its pinned size and sha256 is not downloaded again.

.PARAMETER OmnixHome
  Where the sidecar lands. Defaults to `~/.omnix`, the same home
  `OMNIX_HOME` points `omnix` itself at.

.PARAMETER Gpu
  Fetch the CUDA build of the same release instead of the CPU build
  (`whisper-cublas-12.4.0-bin-x64.zip`; its own CUDA 12.4 runtime DLLs are
  bundled in by that release's own build, so nothing else to install).

.PARAMETER Model
  Which model to fetch: `tiny.en` (the default, the smallest and fastest),
  `base.en` or `small.en`.

.PARAMETER Serve
  After a successful install, also start `whisper-server.exe` in the
  foreground (Ctrl+C to stop). Omit it to only fetch and verify.
#>
param(
    [string]$OmnixHome = (Join-Path $HOME ".omnix"),
    [switch]$Gpu,
    [ValidateSet("tiny.en", "base.en", "small.en")]
    [string]$Model = "tiny.en",
    [switch]$Serve
)

$ErrorActionPreference = "Stop"

# Pinned in code, not resolved at run time: a later
# run of this exact script fetches the exact bytes it fetched before, or
# refuses. Kept in the same order and under the same names
# `crates/omnix/src/dictation/sidecar.rs` pins its own constants under, so
# the two never drift apart unnoticed.
$WhisperTag = "b5130"
if ($Gpu) {
    $WhisperAsset = "whisper-cublas-12.4.0-bin-x64.zip"
    $WhisperSha256 = "af520ddd034d985b55dfeea3e465ed93653ba2aee1a55e865033edc548c272a7"
    $WhisperSize = 674539285
} else {
    $WhisperAsset = "whisper-bin-x64.zip"
    $WhisperSha256 = "f9ec6c52a2e949b62ab51fa21d0d497958f9e41c3010c157c4e42932d5316f3c"
    $WhisperSize = 8573270
}
$WhisperUrl = "https://github.com/ggml-org/whisper.cpp/releases/download/$WhisperTag/$WhisperAsset"

switch ($Model) {
    "tiny.en" {
        $ModelUrl = "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-tiny.en.bin"
        $ModelName = "ggml-tiny.en.bin"
        $ModelSha256 = "921e4cf8686fdd993dcd081a5da5b6c365bfde1162e72b08d75ac75289920b1f"
        $ModelSize = 77704715
    }
    "small.en" {
        $ModelUrl = "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-small.en.bin"
        $ModelName = "ggml-small.en.bin"
        $ModelSha256 = "c6138d6d58ecc8322097e0f987c32f1be8bb0a18532a3f88f734d1bbf9c41e5d"
        $ModelSize = 487614201
    }
    default {
        $ModelUrl = "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-base.en.bin"
        $ModelName = "ggml-base.en.bin"
        $ModelSha256 = "a03779c86df3323075f5e796cb2ce5029f00ec8869eee3fdfb897afe36c6d002"
        $ModelSize = 147964211
    }
}

$Port = 8178
$BindHost = "127.0.0.1"

$root = Join-Path $OmnixHome "dictation\whisper"
New-Item -ItemType Directory -Force -Path $root | Out-Null

function Get-VerifiedFile {
    param([string]$Url, [string]$OutFile, [string]$ExpectedSha256, [long]$ExpectedSize)
    if ((Test-Path $OutFile) -and (Get-Item $OutFile).Length -eq $ExpectedSize -and
        (Get-FileHash -Path $OutFile -Algorithm SHA256).Hash.ToLowerInvariant() -eq $ExpectedSha256) {
        Write-Host "Already verified $OutFile"
        return
    }
    Write-Host "Downloading $Url ..."
    Invoke-WebRequest -Uri $Url -OutFile $OutFile
    $actualSize = (Get-Item $OutFile).Length
    if ($actualSize -ne $ExpectedSize) {
        Remove-Item $OutFile -ErrorAction SilentlyContinue
        throw "$Url downloaded $actualSize bytes, expected $ExpectedSize; refusing to use it"
    }
    $actualSha256 = (Get-FileHash -Path $OutFile -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($actualSha256 -ne $ExpectedSha256) {
        Remove-Item $OutFile -ErrorAction SilentlyContinue
        throw "$Url sha256 $actualSha256 does not match the pinned $ExpectedSha256; refusing to use it"
    }
    Write-Host "Verified $OutFile ($actualSha256)"
}

$zipPath = Join-Path $root $WhisperAsset
Get-VerifiedFile -Url $WhisperUrl -OutFile $zipPath -ExpectedSha256 $WhisperSha256 -ExpectedSize $WhisperSize

Write-Host "Unpacking $WhisperAsset ..."
# `tar` reads zip as well as tar on Windows 10 1803+; no extra tool needed.
& tar -xf $zipPath -C $root
$serverExe = Join-Path $root "Release\whisper-server.exe"
if (-not (Test-Path $serverExe)) {
    throw "$WhisperAsset did not contain whisper-server.exe at $serverExe"
}

$modelPath = Join-Path $root $ModelName
Get-VerifiedFile -Url $ModelUrl -OutFile $modelPath -ExpectedSha256 $ModelSha256 -ExpectedSize $ModelSize

$startCommand = "$serverExe -m $modelPath --port $Port --host $BindHost"
Write-Host ""
Write-Host "Installed under $root"
Write-Host "Start it with:"
Write-Host "  $startCommand"

if ($Serve) {
    Write-Host ""
    Write-Host "Starting whisper-server (Ctrl+C to stop) ..."
    & $serverExe -m $modelPath --port $Port --host $BindHost
}
