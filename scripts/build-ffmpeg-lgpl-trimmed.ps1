<#
.SYNOPSIS
Builds a decode-only LGPL shared FFmpeg n9.1 SDK for Frameline on Windows x64
and generates MSVC short-import .lib files for /DELAYLOAD linking.
#>
[CmdletBinding()]
param(
    [string]$FfmpegTag = "n9.1",
    [string]$SourceDir = "C:\dev\ffmpeg-src-n9.1",
    [string]$OutputDir = "C:\dev\ffmpeg-lgpl-trimmed",
    [string]$MsysRoot = "C:\msys64",
    [int]$Jobs = [Environment]::ProcessorCount
)

$ErrorActionPreference = "Stop"

$bash = Join-Path $MsysRoot "usr\bin\bash.exe"
if (-not (Test-Path $bash)) {
    throw "MSYS2 bash not found at '$bash'."
}

$vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
if (-not (Test-Path $vswhere)) {
    throw "vswhere.exe not found at '$vswhere'. Visual Studio 2022+ is required for lib.exe."
}
$libExe = & $vswhere -latest -find "VC\Tools\MSVC\**\bin\Hostx64\x64\lib.exe" | Select-Object -First 1
if (-not $libExe -or -not (Test-Path $libExe)) {
    throw "Could not locate MSVC x64 lib.exe via vswhere."
}

Write-Host "Using MSYS2 bash: $bash"
Write-Host "Using MSVC lib.exe: $libExe"
Write-Host "FFmpeg tag: $FfmpegTag"
Write-Host "Source dir: $SourceDir"
Write-Host "Output dir: $OutputDir"

New-Item -ItemType Directory -Path (Split-Path $SourceDir -Parent) -Force | Out-Null
New-Item -ItemType Directory -Path $OutputDir -Force | Out-Null

if (-not (Test-Path (Join-Path $SourceDir "configure"))) {
    Write-Host "Cloning FFmpeg $FfmpegTag (shallow)..."
    & git clone --depth 1 --branch $FfmpegTag https://github.com/FFmpeg/FFmpeg.git $SourceDir
    if ($LASTEXITCODE -ne 0) {
        throw "git clone failed with exit code $LASTEXITCODE"
    }
}

function Convert-ToMsysPath([string]$WinPath) {
    $full = [System.IO.Path]::GetFullPath($WinPath)
    $drive = $full.Substring(0, 1).ToLowerInvariant()
    $rest = $full.Substring(2).Replace('\', '/')
    return "/$drive$rest"
}

$msysSrc = Convert-ToMsysPath $SourceDir
$msysOut = Convert-ToMsysPath $OutputDir

$demuxers = @(
    "mov", "matroska", "avi", "mpegts", "mpegps", "flv", "ogg",
    "wav", "aiff", "mp3", "aac", "flac", "m4v", "h264", "hevc",
    "image2", "rawvideo"
) -join ","

$decoders = @(
    # Video codecs
    "h264", "hevc", "av1", "libdav1d", "vp8", "vp9", "mpeg4", "mpeg2video", "mpeg1video",
    "msmpeg4v3", "wmv3", "vc1", "prores", "dnxhd", "mjpeg", "ffv1",
    "png", "rawvideo", "huffyuv", "utvideo", "hap", "cinepak",
    # Audio codecs
    "aac", "aac_latm", "mp3", "mp3float", "mp2", "mp2float",
    "ac3", "eac3", "flac", "alac", "opus", "vorbis", "wmav2",
    "pcm_s16le", "pcm_s16be", "pcm_s24le", "pcm_s24be",
    "pcm_s32le", "pcm_s32be", "pcm_f32le", "pcm_f32be", "pcm_f64le",
    "pcm_u8", "pcm_alaw", "pcm_mulaw"
) -join ","

$parsers = @(
    "h264", "hevc", "av1", "vp8", "vp9", "mpeg4video", "mpegvideo", "mjpeg",
    "aac", "aac_latm", "mpegaudio", "ac3", "flac", "opus", "vorbis"
) -join ","

$bsfs = @(
    "h264_mp4toannexb", "hevc_mp4toannexb", "extract_extradata",
    "av1_frame_split", "av1_metadata", "vp9_superframe"
) -join ","

$hwaccels = @(
    "h264_d3d11va", "h264_d3d11va2",
    "hevc_d3d11va", "hevc_d3d11va2",
    "vp9_d3d11va", "vp9_d3d11va2",
    "av1_d3d11va", "av1_d3d11va2",
    "mpeg2_d3d11va", "mpeg2_d3d11va2",
    "vc1_d3d11va", "vc1_d3d11va2",
    "wmv3_d3d11va", "wmv3_d3d11va2"
) -join ","

$buildScript = @"
set -euo pipefail
mkdir -p "$msysSrc/.build-win64-lgpl-trimmed"
cd "$msysSrc/.build-win64-lgpl-trimmed"
rm -rf "$msysOut"
mkdir -p "$msysOut"

# Force pkg-config to resolve static libdav1d.a (BSD-2-Clause) so zero extra DLLs are needed.
STATIC_PC_DIR="$msysSrc/.build-win64-lgpl-trimmed/static-pkgconfig"
mkdir -p "`$STATIC_PC_DIR"
DAV1D_VER=`$(pkg-config --modversion dav1d)
cat > "`$STATIC_PC_DIR/dav1d.pc" <<EOF
prefix=/mingw64
includedir=/mingw64/include
libdir=/mingw64/lib

Name: libdav1d
Description: AV1 decoding library (static)
Version: `$DAV1D_VER
Libs: -L/mingw64/lib -Wl,-Bstatic -l:libdav1d.a -Wl,-Bdynamic
Cflags: -I/mingw64/include
EOF
export PKG_CONFIG_PATH="`$STATIC_PC_DIR:`${PKG_CONFIG_PATH:-}"

../configure \
  --prefix="$msysOut" \
  --arch=x86_64 \
  --target-os=mingw32 \
  --enable-shared \
  --disable-static \
  --disable-gpl \
  --disable-nonfree \
  --disable-debug \
  --disable-programs \
  --disable-doc \
  --disable-avdevice \
  --disable-avfilter \
  --disable-network \
  --disable-autodetect \
  --enable-w32threads \
  --disable-pthreads \
  --enable-d3d11va \
  --enable-libdav1d \
  --disable-everything \
  --enable-protocol=file \
  --enable-demuxer="$demuxers" \
  --enable-decoder="$decoders" \
  --enable-parser="$parsers" \
  --enable-bsf="$bsfs" \
  --enable-hwaccel="$hwaccels" \
  --extra-ldflags="-static-libgcc" \
  --extra-libs="-Wl,-Bstatic -l:libwinpthread.a -Wl,-Bdynamic"

make -j$Jobs
make install

cp -f "$msysSrc/COPYING.LGPLv2.1" "$msysOut/LICENSE.txt"
for d in "$msysOut"/bin/*.dll; do
  strip --strip-unneeded "`$d"
done
"@

$prevMsystem = $env:MSYSTEM
try {
    $env:MSYSTEM = "MINGW64"
    $normalizedScript = $buildScript -replace "`r`n", "`n"
    $normalizedScript | & $bash -l -s
    if ($LASTEXITCODE -ne 0) {
        throw "FFmpeg MSYS2 build failed with exit code $LASTEXITCODE"
    }
} finally {
    $env:MSYSTEM = $prevMsystem
}

$binDir = Join-Path $OutputDir "bin"
$libDir = Join-Path $OutputDir "lib"
$x64LibDir = Join-Path $libDir "x64"
New-Item -ItemType Directory -Path $x64LibDir -Force | Out-Null

# FFmpeg installs MinGW *.def files next to the DLLs in bin/ or in lib/. Normalize into lib/ and build MSVC /DELAYLOAD import libs.
$defFiles = Get-ChildItem -Path $binDir, $libDir -Filter "*.def" -ErrorAction SilentlyContinue
if (-not $defFiles) {
    throw "No .def files produced by FFmpeg build in '$binDir' or '$libDir'."
}

$prefixes = @("avutil", "swresample", "swscale", "avcodec", "avformat")
foreach ($prefix in $prefixes) {
    $def = $defFiles | Where-Object { $_.Name -match "^$prefix-\d+\.def$" } | Select-Object -First 1
    if (-not $def) {
        throw "Missing '$prefix-*.def' in trimmed FFmpeg output."
    }
    $defDst = Join-Path $libDir $def.Name
    if ($def.FullName -ne $defDst) {
        Copy-Item -Force $def.FullName $defDst
    }
    $outLib = Join-Path $x64LibDir "$prefix.lib"
    & $libExe /NOLOGO /MACHINE:X64 /DEF:"$defDst" /OUT:"$outLib"
    if ($LASTEXITCODE -ne 0) {
        throw "lib.exe failed generating '$outLib'"
    }
}

# Audit DLL imports to guarantee zero MinGW runtime DLLs (libwinpthread/libgcc) and zero GPL libs.
$env:MSYSTEM = "MINGW64"
$dllCheckCmd = @'
set -euo pipefail
for d in "$MSYS_OUT"/bin/*.dll; do
  echo "=== $(basename "$d") ==="
  deps=$(objdump -p "$d" | grep -i "DLL Name:" || true)
  echo "$deps"
  if echo "$deps" | grep -Eiq "libwinpthread|libgcc|libstdc\+\+|libssp|zlib1|iconv|libdav1d|x264|x265|xvid"; then
    echo "ERROR: unexpected non-system/GPL DLL dependency in $d" >&2
    exit 1
  fi
done
'@ -replace "`r`n", "`n"
$env:MSYS_OUT = $msysOut
$dllCheckCmd | & $bash -l -s
if ($LASTEXITCODE -ne 0) {
    throw "DLL dependency audit failed!"
}

$dlls = Get-ChildItem (Join-Path $OutputDir "bin\*.dll")
$totalBytes = ($dlls | Measure-Object Length -Sum).Sum
Write-Host ""
Write-Host "Trimmed LGPL FFmpeg SDK ready at '$OutputDir':"
$dlls | Select-Object Name, @{Name = "SizeMB"; Expression = { [math]::Round($_.Length / 1MB, 2) } } | Format-Table -AutoSize
Write-Host ("Total FFmpeg DLLs size: {0:N2} MB" -f ($totalBytes / 1MB))
