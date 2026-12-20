# smoke241 - #241 HEIC phase-1 still decode smoke & memory check:
# Launches a staged riviv.exe with -renderer warp -dump-viewport over the
# phase-1 public HEIC/HEIF acceptance samples, verifies display adoption,
# aspect-ratio orientation (single rotation on iPhone/HMD), C044/corrupt
# user-level rejection (blank dump, exit 0, no dialog), stdin: pipe decode,
# and records per-sample PeakWorkingSet64 / PeakPagedMemorySize64.
#
# ASCII-only source (PS 5.1 safe). Requires external public samples directory
# passed via -SamplesDir (third-party samples are not committed to the repo).
#
# Usage:
#   pwsh -NoProfile -File smoke\smoke241-heic.ps1 -SamplesDir <dir> [-Exe <path>]

param(
    [string]$Exe = '',
    [string]$SamplesDir = ''
)

$ErrorActionPreference = 'Stop'
if ([string]::IsNullOrWhiteSpace($Exe)) {
    $repoRoot = Split-Path -Parent $PSScriptRoot
    $Exe = Join-Path $repoRoot 'target\release\riviv.exe'
}
Add-Type -AssemblyName System.Drawing
Add-Type -TypeDefinition (@'
using System;
using System.Runtime.InteropServices;
public class S241 {
    [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern IntPtr FindWindowExW(IntPtr parent, IntPtr after, string cls, string title);
    [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr hwnd, uint msg, IntPtr wp, IntPtr lp);
    [DllImport("kernel32.dll")] public static extern bool GetExitCodeProcess(IntPtr h, out int code);
    public static int[] ScanBBox(byte[] b, int w, int h) {
        int l = w, t = h, r = -1, bm = -1, nonBg = 0;
        for (int y = 0; y < h; y++) {
            for (int x = 0; x < w; x++) {
                int i = (y * w + x) * 4;
                if (Math.Abs(b[i] - 8) > 4 || Math.Abs(b[i + 1] - 8) > 4 || Math.Abs(b[i + 2] - 8) > 4) {
                    nonBg++;
                    if (x < l) l = x;
                    if (x > r) r = x;
                    if (y < t) t = y;
                    if (y > bm) bm = y;
                }
            }
        }
        if (nonBg == 0) return new int[] { 0, 0, 0, w, h };
        return new int[] { nonBg, r - l + 1, bm - t + 1, w, h };
    }
}
'@)

function Get-NonLetterboxBBox([string]$Path) {
    $bmp = [System.Drawing.Bitmap]::new($Path)
    try {
        $w = $bmp.Width
        $h = $bmp.Height
        $rect = [System.Drawing.Rectangle]::new(0, 0, $w, $h)
        $data = $bmp.LockBits($rect, [System.Drawing.Imaging.ImageLockMode]::ReadOnly, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
        try {
            $buf = New-Object byte[] ($w * $h * 4)
            [System.Runtime.InteropServices.Marshal]::Copy($data.Scan0, $buf, 0, $buf.Length)
            return [S241]::ScanBBox($buf, $w, $h)
        } finally {
            $bmp.UnlockBits($data)
        }
    } finally {
        $bmp.Dispose()
    }
}

[S241]::SetProcessDPIAware() | Out-Null

if (-not (Test-Path -LiteralPath $Exe)) {
    Write-Output "MISSING EXE: $Exe"
    exit 2
}
if ([string]::IsNullOrWhiteSpace($SamplesDir) -or -not (Test-Path -LiteralPath $SamplesDir)) {
    Write-Output "MISSING SAMPLES: pass -SamplesDir <dir containing phase-1 HEIC samples>"
    exit 2
}

# S0 gate: abort if any riviv process is already running (single-instance safety; never kill existing processes).
$existing = @(Get-Process -Name riviv -ErrorAction SilentlyContinue)
if ($existing.Count -gt 0) {
    $desc = ($existing | ForEach-Object {
        $p = try { $_.Path } catch { '<unknown>' }
        if ([string]::IsNullOrEmpty($p)) { $p = '<unknown>' }
        "pid=$($_.Id) path=$p"
    }) -join '; '
    Write-Output "FATAL existing riviv running: $desc"
    exit 3
}

# Create a unique per-run staging directory strictly inside %TEMP%.
$tempRoot = [System.IO.Path]::GetFullPath($env:TEMP).TrimEnd('\', '/')
$tempPrefix = $tempRoot + [System.IO.Path]::DirectorySeparatorChar
$runTag = "riviv-241-smoke-$PID-" + ([System.Guid]::NewGuid().ToString('N').Substring(0, 8))
$stage = [System.IO.Path]::GetFullPath((Join-Path $tempRoot $runTag))
if (-not $stage.StartsWith($tempPrefix, [System.StringComparison]::OrdinalIgnoreCase)) {
    Write-Output "FATAL invalid stage path outside TEMP: $stage"
    exit 4
}
New-Item -ItemType Directory -Path $stage -ErrorAction Stop | Out-Null
$stageExe = Join-Path $stage 'riviv.exe'
$iniPath = Join-Path $stage 'riviv.ini'
Copy-Item -LiteralPath $Exe -Destination $stageExe

# Isolate config to stage dir (appdata=0), disable update check, pin 900x600 window, bg=(8,8,8), icm=1, warp.
$ini = @"
[riviv]
appdata=0
x=120
y=120
wide=900
high=600
maximized=0
windowed_background_color_r=8
windowed_background_color_g=8
windowed_background_color_b=8
icm=1
renderer=warp
check_for_updates_on_startup=0
preload_next=0
cache_last=0
"@
[System.IO.File]::WriteAllText($iniPath, $ini)

$script:Pass = 0
$script:Fail = 0
function Check([string]$Name, [bool]$Cond, [string]$Detail) {
    if ($Cond) {
        $script:Pass++
        Write-Output "PASS  $Name  ($Detail)"
    } else {
        $script:Fail++
        Write-Output "FAIL  $Name  ($Detail)"
    }
}

function Run-One([string]$Label, [string]$ArgPath, [int]$WaitMs, [bool]$StdinPipe = $false) {
    [System.IO.File]::WriteAllText($iniPath, $ini)
    $dumpPath = Join-Path $stage ($Label + '.png')
    $errPath = Join-Path $stage ($Label + '.err')
    if (Test-Path -LiteralPath $dumpPath) { Remove-Item -LiteralPath $dumpPath }
    if (Test-Path -LiteralPath $errPath) { Remove-Item -LiteralPath $errPath }

    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $stageExe
    if ($StdinPipe) {
        $psi.Arguments = "-renderer warp -dump-viewport `"$dumpPath`" stdin:"
        $psi.RedirectStandardInput = $true
    } else {
        $psi.Arguments = "-renderer warp -dump-viewport `"$dumpPath`" `"$ArgPath`""
    }
    $psi.RedirectStandardError = $true
    $psi.UseShellExecute = $false
    $psi.WorkingDirectory = $stage

    $proc = New-Object System.Diagnostics.Process
    $proc.StartInfo = $psi
    [void]$proc.Start()

    $errTask = $proc.StandardError.ReadToEndAsync()
    if ($StdinPipe) {
        $bytes = [System.IO.File]::ReadAllBytes($ArgPath)
        $proc.StandardInput.BaseStream.Write($bytes, 0, $bytes.Length)
        $proc.StandardInput.BaseStream.Close()
    }

    # Wait for main window and let decode settle, sampling peak memory.
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $hwnd = [IntPtr]::Zero
    $peakWs = [int64]0
    $peakPm = [int64]0
    while ($sw.ElapsedMilliseconds -lt $WaitMs) {
        if (-not $proc.HasExited) {
            $proc.Refresh()
            if ($proc.PeakWorkingSet64 -gt $peakWs) { $peakWs = $proc.PeakWorkingSet64 }
            if ($proc.PeakPagedMemorySize64 -gt $peakPm) { $peakPm = $proc.PeakPagedMemorySize64 }
            if ($hwnd -eq [IntPtr]::Zero -and $proc.MainWindowHandle -ne [IntPtr]::Zero) {
                $hwnd = $proc.MainWindowHandle
            }
        }
        Start-Sleep -Milliseconds 100
    }
    if (-not $proc.HasExited -and $hwnd -eq [IntPtr]::Zero) {
        $proc.Refresh()
        $hwnd = $proc.MainWindowHandle
    }

    if ($hwnd -ne [IntPtr]::Zero) {
        [S241]::PostMessage($hwnd, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero) | Out-Null # WM_CLOSE
    }
    if (-not $proc.WaitForExit(10000)) {
        $proc.Kill()
        $exitCode = -1
    } else {
        $exitCode = $proc.ExitCode
    }
    $errText = $errTask.GetAwaiter().GetResult()
    [System.IO.File]::WriteAllText($errPath, $errText)

    return @{
        ExitCode = $exitCode
        DumpExists = (Test-Path -LiteralPath $dumpPath)
        DumpPath = $dumpPath
        PeakWsMB = [Math]::Round($peakWs / 1MB, 1)
        PeakPmMB = [Math]::Round($peakPm / 1MB, 1)
        Stderr = $errText
    }
}

$validSamples = @(
    @{ Name = 'iphone_13_pro_max.HEIC'; Orient = 'portrait';  WaitMs = 2500 },
    @{ Name = 'HMD_Nokia_8.3_5G.heif';  Orient = 'portrait';  WaitMs = 2500 },
    @{ Name = 'IMG_5195.HEIC';          Orient = 'portrait';  WaitMs = 2500 },
    @{ Name = '3B_HEIC_SDR.heic';       Orient = 'landscape'; WaitMs = 4000 },
    @{ Name = 'C001.heic';              Orient = 'landscape'; WaitMs = 1500 },
    @{ Name = 'C043.heic';              Orient = 'landscape'; WaitMs = 1500 },
    @{ Name = 'MIAF001.heic';           Orient = 'landscape'; WaitMs = 1500 }
)

foreach ($s in $validSamples) {
    $p = Join-Path $SamplesDir $s.Name
    if (-not (Test-Path -LiteralPath $p)) {
        Check ("display:" + $s.Name) $false "file missing in $SamplesDir"
        continue
    }
    $res = Run-One $s.Name $p $s.WaitMs $false
    $ok = ($res.ExitCode -eq 0) -and $res.DumpExists
    $detail = "rc=$($res.ExitCode) peakWS=$($res.PeakWsMB)MB peakCommit=$($res.PeakPmMB)MB"
    if ($ok) {
        $bb = Get-NonLetterboxBBox $res.DumpPath
        $nonBg = $bb[0]; $bw = $bb[1]; $bh = $bb[2]
        $orientOk = if ($s.Orient -eq 'portrait') { $bh -gt $bw } else { $bw -gt $bh }
        $ok = ($nonBg -gt 1000) -and $orientOk
        $detail += " bbox=${bw}x${bh} nonBg=$nonBg orient=$($s.Orient)"
    }
    Check ("display:" + $s.Name) $ok $detail
}

# C044 must be rejected user-level: exit 0, blank dump, no crash.
$c044 = Join-Path $SamplesDir 'C044.heic'
if (-not (Test-Path -LiteralPath $c044)) {
    Check 'reject:C044.heic' $false "file missing in $SamplesDir"
} else {
    $res = Run-One 'C044.heic' $c044 1200 $false
    $bb = if ($res.DumpExists) { Get-NonLetterboxBBox $res.DumpPath } else { @(0,0,0,0,0) }
    $ok = ($res.ExitCode -eq 0) -and $res.DumpExists -and ($bb[0] -eq 0)
    Check 'reject:C044.heic' $ok "rc=$($res.ExitCode) nonBg=$($bb[0])"
}

# Corrupt/truncated HEIC must be rejected user-level: exit 0, blank dump.
$badHeic = Join-Path $stage 'corrupt.heic'
[System.IO.File]::WriteAllBytes($badHeic, [byte[]]@(0,0,0,0x18,0x66,0x74,0x79,0x70,0x68,0x65,0x69,0x63,0,0,0,0,0x6d,0x69,0x66,0x31,0x68,0x65,0x69,0x63,0xFF,0xFF))
$res = Run-One 'corrupt.heic' $badHeic 1200 $false
$bb = if ($res.DumpExists) { Get-NonLetterboxBBox $res.DumpPath } else { @(0,0,0,0,0) }
Check 'reject:corrupt.heic' (($res.ExitCode -eq 0) -and $res.DumpExists -and ($bb[0] -eq 0)) "rc=$($res.ExitCode) nonBg=$($bb[0])"

# stdin: pipe decode on C001.heic
$c001 = Join-Path $SamplesDir 'C001.heic'
if (-not (Test-Path -LiteralPath $c001)) {
    Check 'stdin:C001.heic' $false "file missing in $SamplesDir"
} else {
    $res = Run-One 'stdin-C001' $c001 1500 $true
    $bb = if ($res.DumpExists) { Get-NonLetterboxBBox $res.DumpPath } else { @(0,0,0,0,0) }
    Check 'stdin:C001.heic' (($res.ExitCode -eq 0) -and $res.DumpExists -and ($bb[0] -gt 1000) -and ($bb[1] -gt $bb[2])) "rc=$($res.ExitCode) bbox=$($bb[1])x$($bb[2]) nonBg=$($bb[0])"
}

$expectedTotal = 10
Write-Output "SUMMARY: pass=$script:Pass fail=$script:Fail expected=$expectedTotal"
if (($script:Fail -eq 0) -and ($script:Pass -eq $expectedTotal)) {
    if ((Test-Path -LiteralPath $stage) -and $stage.StartsWith($tempPrefix, [System.StringComparison]::OrdinalIgnoreCase)) {
        Remove-Item -LiteralPath $stage -Recurse -Force -ErrorAction SilentlyContinue
    }
    exit 0
} else {
    Write-Output "Artifacts kept at $stage"
    exit 1
}
