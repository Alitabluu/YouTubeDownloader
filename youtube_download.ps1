#requires -Version 5.1
$ErrorActionPreference = 'Stop'

# Install everything next to this script and make sure yt-dlp can find it.
$InstallDir = if ($PSScriptRoot) { $PSScriptRoot } else { (Get-Location).Path }
if ($env:Path -notlike "*$InstallDir*") { $env:Path = "$InstallDir;$env:Path" }

# ---------------------------------------------------------------------------
# Bootstrap helpers: download yt-dlp + its dependencies if they are missing.
#   - yt-dlp.exe is the standalone Windows build. It already bundles Python
#     and the optional Python libs (mutagen, pycryptodomex, certifi, brotli,
#     websockets, requests, ...), so those never need separate installs.
#   - ffmpeg/ffprobe are required for --remux-video / --embed-thumbnail /
#     --extract-audio / --audio-quality post-processing used below.
#   - A JavaScript runtime (Deno) is recommended for full YouTube support;
#     yt-dlp auto-fetches its EJS bundle at runtime once a runtime is on PATH.
# See https://github.com/yt-dlp/yt-dlp#dependencies
# ---------------------------------------------------------------------------

function Get-DependencyPath {
   # Returns the resolved path if found in the install dir or on PATH, else $null.
   param([string]$Exe)
   $local = Join-Path $InstallDir $Exe
   if (Test-Path $local) { return $local }
   $cmd = Get-Command $Exe -ErrorAction SilentlyContinue
   if ($cmd) { return $cmd.Source }
   return $null
}

function Save-File {
   param([string]$Url, [string]$OutFile)
   Write-Host "  Downloading $Url" -ForegroundColor DarkGray
   $oldProgress = $ProgressPreference
   $ProgressPreference = 'SilentlyContinue' # huge speedup for Invoke-WebRequest
   try {
      Invoke-WebRequest -Uri $Url -OutFile $OutFile -UseBasicParsing
   } finally {
      $ProgressPreference = $oldProgress
   }
}

function Install-YtDlp {
   Write-Host "yt-dlp.exe not found - downloading latest release..." -ForegroundColor Yellow
   Save-File -Url 'https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe' `
             -OutFile (Join-Path $InstallDir 'yt-dlp.exe')
   Write-Host "  yt-dlp.exe installed." -ForegroundColor Green
}

function Install-FFmpeg {
   # Pull the two binaries yt-dlp needs from the project's own ffmpeg builds.
   Write-Host "ffmpeg/ffprobe not found - downloading yt-dlp's recommended build..." -ForegroundColor Yellow
   $zip = Join-Path $env:TEMP 'ffmpeg-ytdlp.zip'
   $tmp = Join-Path $env:TEMP ('ffmpeg-ytdlp-' + [guid]::NewGuid().ToString('N'))
   try {
      Save-File -Url 'https://github.com/yt-dlp/FFmpeg-Builds/releases/download/latest/ffmpeg-master-latest-win64-gpl.zip' `
                -OutFile $zip
      Write-Host "  Extracting..." -ForegroundColor DarkGray
      Expand-Archive -Path $zip -DestinationPath $tmp -Force
      foreach ($exe in 'ffmpeg.exe', 'ffprobe.exe') {
         $found = Get-ChildItem -Path $tmp -Recurse -Filter $exe | Select-Object -First 1
         if (-not $found) { throw "Could not find $exe inside the downloaded ffmpeg archive." }
         Copy-Item -Path $found.FullName -Destination (Join-Path $InstallDir $exe) -Force
      }
      Write-Host "  ffmpeg.exe and ffprobe.exe installed." -ForegroundColor Green
   } finally {
      Remove-Item $zip -ErrorAction SilentlyContinue
      Remove-Item $tmp -Recurse -Force -ErrorAction SilentlyContinue
   }
}

function Install-Deno {
   # JS runtime for full YouTube support (recommended, not strictly required).
   Write-Host "JavaScript runtime not found - downloading Deno (recommended for full YouTube support)..." -ForegroundColor Yellow
   $zip = Join-Path $env:TEMP 'deno-ytdlp.zip'
   $tmp = Join-Path $env:TEMP ('deno-ytdlp-' + [guid]::NewGuid().ToString('N'))
   try {
      Save-File -Url 'https://github.com/denoland/deno/releases/latest/download/deno-x86_64-pc-windows-msvc.zip' `
                -OutFile $zip
      Write-Host "  Extracting..." -ForegroundColor DarkGray
      Expand-Archive -Path $zip -DestinationPath $tmp -Force
      $found = Get-ChildItem -Path $tmp -Recurse -Filter 'deno.exe' | Select-Object -First 1
      if (-not $found) { throw "Could not find deno.exe inside the downloaded archive." }
      Copy-Item -Path $found.FullName -Destination (Join-Path $InstallDir 'deno.exe') -Force
      Write-Host "  deno.exe installed." -ForegroundColor Green
   } finally {
      Remove-Item $zip -ErrorAction SilentlyContinue
      Remove-Item $tmp -Recurse -Force -ErrorAction SilentlyContinue
   }
}

function Show-Mode {
   param([bool]$IsAudio)
   if ($IsAudio) {
      Write-Host "Mode: Audio only (lossless FLAC when available, otherwise MP3)" -ForegroundColor Cyan
   } else {
      Write-Host "Mode: Video (MP4)" -ForegroundColor Cyan
   }
}

# Resolve / install each dependency.
if (-not (Get-DependencyPath 'yt-dlp.exe')) { Install-YtDlp }
$YtDlp = Get-DependencyPath 'yt-dlp.exe'

if (-not (Get-DependencyPath 'ffmpeg.exe') -or -not (Get-DependencyPath 'ffprobe.exe')) { Install-FFmpeg }

# A JS runtime is any of deno/node/bun; install Deno only if none is present.
if (-not (Get-DependencyPath 'deno.exe') -and
   -not (Get-DependencyPath 'node.exe') -and
   -not (Get-DependencyPath 'bun.exe')) {
   try { Install-Deno }
   catch { Write-Host "  Skipping Deno (full YouTube support may be limited): $($_.Exception.Message)" -ForegroundColor DarkYellow }
}

# ---------------------------------------------------------------------------
# Main loop
# ---------------------------------------------------------------------------
& $YtDlp -U

$isAudioMode = $false
Show-Mode -IsAudio $isAudioMode
Write-Host "Type -a for Audio mode or -v for Video mode." -ForegroundColor DarkGray

while ($true) {
   Write-Host "`n~~~~~~~~~~~~~~~~~"
   Write-Host "Enter Link: " -ForegroundColor Green -NoNewline
   $userInput = Read-Host
   if ([string]::IsNullOrWhiteSpace($userInput)) { continue }
   $userInput = $userInput.Trim()

   if ($userInput -eq '-a') {
      if ($isAudioMode) {
         Write-Host "Already in Audio mode." -ForegroundColor DarkGray
      } else {
         $isAudioMode = $true
         Show-Mode -IsAudio $isAudioMode
      }
      continue
   }

   if ($userInput -eq '-v') {
      if (-not $isAudioMode) {
         Write-Host "Already in Video mode." -ForegroundColor DarkGray
      } else {
         $isAudioMode = $false
         Show-Mode -IsAudio $isAudioMode
      }
      continue
   }

   $videoTitle = & $YtDlp --get-title $userInput
   Write-Host "Title: $videoTitle`n" -ForegroundColor Green

   if ($isAudioMode) {
      & $YtDlp -x `
               --audio-format 'flac>flac/wav>flac/alac>flac/aiff>flac/mp3' `
               --audio-quality 0 `
               --embed-thumbnail `
               --embed-metadata `
               $userInput
   } else {
      & $YtDlp --audio-quality 0 `
               --remux-video mp4 `
               --embed-thumbnail `
               $userInput
   }
}
