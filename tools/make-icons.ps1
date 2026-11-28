<#
.SYNOPSIS
    Draws the QuickPods icons and writes them as multi-size .ico files.

.DESCRIPTION
    assets\quickpods.ico      colored: app icon and tray icon while connected
    assets\quickpods-off.ico  grey:    tray icon while not connected
    Each size is drawn separately (16-256 px) so small sizes stay crisp.

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File tools\make-icons.ps1
#>
Add-Type -AssemblyName System.Drawing

$assets = Join-Path $PSScriptRoot '..\assets'
New-Item -ItemType Directory -Path $assets -Force | Out-Null
$sizes = 16, 20, 24, 32, 40, 48, 64, 128, 256

function New-RoundedRect([single]$x, [single]$y, [single]$w, [single]$h, [single]$r) {
    $p = New-Object System.Drawing.Drawing2D.GraphicsPath
    $d = 2 * $r
    $p.AddArc($x, $y, $d, $d, 180, 90)
    $p.AddArc($x + $w - $d, $y, $d, $d, 270, 90)
    $p.AddArc($x + $w - $d, $y + $h - $d, $d, $d, 0, 90)
    $p.AddArc($x, $y + $h - $d, $d, $d, 90, 90)
    $p.CloseFigure()
    return $p
}

# One earbud: round head with a stem hanging from its inner side.
function Add-Bud($g, $brush, [single]$s, [single]$cx, [int]$dir) {
    $headW = 0.27 * $s; $headH = 0.25 * $s
    $g.FillEllipse($brush, $cx - $headW / 2, 0.17 * $s, $headW, $headH)
    $stemW = 0.10 * $s
    $stemX = $cx + $dir * (0.07 * $s) - $stemW / 2
    $stem = New-RoundedRect $stemX (0.32 * $s) $stemW (0.50 * $s) ($stemW / 2)
    $g.FillPath($brush, $stem)
}

function New-IconPng([int]$s, [string]$from, [string]$to) {
    $bmp = New-Object System.Drawing.Bitmap $s, $s, ([System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.SmoothingMode = 'AntiAlias'
    $g.PixelOffsetMode = 'HighQuality'
    $g.Clear([System.Drawing.Color]::Transparent)
    $rect = New-Object System.Drawing.RectangleF 0, 0, $s, $s
    $bg = New-Object System.Drawing.Drawing2D.LinearGradientBrush $rect, ([System.Drawing.ColorTranslator]::FromHtml($from)), ([System.Drawing.ColorTranslator]::FromHtml($to)), 45.0
    $g.FillPath($bg, (New-RoundedRect 0 0 $s $s (0.24 * $s)))
    $white = New-Object System.Drawing.SolidBrush ([System.Drawing.Color]::White)
    Add-Bud $g $white $s (0.31 * $s) 1
    Add-Bud $g $white $s (0.69 * $s) -1
    $g.Dispose()
    $ms = New-Object System.IO.MemoryStream
    if ($s -ge 256) {
        $bmp.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png)
    } else {
        # Classic DIB entry: BITMAPINFOHEADER (height doubled for the mask),
        # bottom-up BGRA rows, then an all-zero 1-bpp AND mask (alpha is used).
        $w = New-Object System.IO.BinaryWriter $ms
        $w.Write([uint32]40); $w.Write([int32]$s); $w.Write([int32](2 * $s))
        $w.Write([uint16]1); $w.Write([uint16]32); $w.Write([uint32]0)
        $w.Write([uint32]0); $w.Write([int32]0); $w.Write([int32]0); $w.Write([uint32]0); $w.Write([uint32]0)
        for ($y = $s - 1; $y -ge 0; $y--) {
            for ($x = 0; $x -lt $s; $x++) {
                $c = $bmp.GetPixel($x, $y)
                $w.Write([byte]$c.B); $w.Write([byte]$c.G); $w.Write([byte]$c.R); $w.Write([byte]$c.A)
            }
        }
        $maskRow = [int]([math]::Ceiling($s / 32.0) * 4)
        $w.Write((New-Object byte[] ($maskRow * $s)))
        $w.Flush()
    }
    $bmp.Dispose()
    return , $ms.ToArray()
}

# ICO container: DIB entries up to 128 px, PNG for 256 px.
function Write-Ico([string]$path, [string]$from, [string]$to) {
    $images = foreach ($s in $sizes) { , (New-IconPng $s $from $to) }
    $out = New-Object System.IO.MemoryStream
    $w = New-Object System.IO.BinaryWriter $out
    $w.Write([uint16]0); $w.Write([uint16]1); $w.Write([uint16]$sizes.Count)
    $offset = 6 + 16 * $sizes.Count
    for ($i = 0; $i -lt $sizes.Count; $i++) {
        $s = $sizes[$i]; $len = $images[$i].Length
        $w.Write([byte]($s % 256)); $w.Write([byte]($s % 256))  # 256 is stored as 0
        $w.Write([byte]0); $w.Write([byte]0)
        $w.Write([uint16]1); $w.Write([uint16]32)
        $w.Write([uint32]$len); $w.Write([uint32]$offset)
        $offset += $len
    }
    foreach ($img in $images) { $w.Write($img) }
    $w.Flush()
    [System.IO.File]::WriteAllBytes($path, $out.ToArray())
    # Preview for reviewing the design.
    [System.IO.File]::WriteAllBytes(($path -replace '\.ico$', '-256.png'), $images[-1])
}

$sizes = $sizes | Sort-Object   # 256 last: Write-Ico takes the preview from the last entry
Write-Ico (Join-Path $assets 'quickpods.ico') '#2563EB' '#06B6D4'
Write-Ico (Join-Path $assets 'quickpods-off.ico') '#6B7280' '#9CA3AF'
Get-ChildItem $assets | Select-Object Name, Length
