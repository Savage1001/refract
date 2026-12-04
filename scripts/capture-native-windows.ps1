#Requires -Version 5.1
param([Parameter(Mandatory)][string] $OutputDirectory)

$ErrorActionPreference = 'Stop'
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_ENVIRONMENT -ne 'github-hosted' -or !$env:RUNNER_TEMP) {
    throw 'Windows desktop captures require a disposable GitHub-hosted Windows runner.'
}
if (![Environment]::UserInteractive -or [Diagnostics.Process]::GetCurrentProcess().SessionId -eq 0) {
    throw 'The hosted runner has no interactive Windows desktop for GPUI capture.'
}

Add-Type -AssemblyName System.Drawing
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;

public static class RefractCaptureWindow {
    [StructLayout(LayoutKind.Sequential)]
    public struct Point {
        public int X, Y;
        public Point(int x, int y) { X = x; Y = y; }
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct Rect { public int Left, Top, Right, Bottom; }

    [StructLayout(LayoutKind.Sequential)]
    public struct MonitorInfo { public int Size; public Rect Bounds, WorkArea; public int Flags; }

    private const uint GetClientAreaAnimation = 0x1042;
    private const uint SetClientAreaAnimation = 0x1043;

    [DllImport("user32.dll", EntryPoint = "SystemParametersInfoW")]
    private static extern bool GetSystemParameter(uint action, uint value, out int result, uint flags);

    [DllImport("user32.dll", EntryPoint = "SystemParametersInfoW")]
    private static extern bool SetSystemParameter(uint action, uint value, IntPtr parameter, uint flags);

    public static bool ClientAnimationsEnabled() {
        int enabled;
        if (!GetSystemParameter(GetClientAreaAnimation, 0, out enabled, 0)) {
            throw new InvalidOperationException("Could not query Windows client-area animations.");
        }
        return enabled != 0;
    }

    public static void EnableClientAnimations() {
        if (!SetSystemParameter(SetClientAreaAnimation, 0, new IntPtr(1), 0) ||
            !ClientAnimationsEnabled()) {
            throw new InvalidOperationException("Could not enable Windows client-area animations.");
        }
    }

    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr window);
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr window);
    [DllImport("user32.dll")] public static extern IntPtr WindowFromPoint(Point point);
    [DllImport("user32.dll")] public static extern IntPtr GetAncestor(IntPtr window, uint flags);
    [DllImport("user32.dll")] public static extern IntPtr SetThreadDpiAwarenessContext(IntPtr context);
    [DllImport("user32.dll")] public static extern uint GetDpiForWindow(IntPtr window);
    [DllImport("user32.dll")] public static extern bool GetClientRect(IntPtr window, out Rect rect);
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr window, out Rect rect);
    [DllImport("user32.dll")] public static extern bool ClientToScreen(IntPtr window, ref Point point);
    [DllImport("user32.dll")] public static extern IntPtr MonitorFromWindow(IntPtr window, uint flags);
    [DllImport("user32.dll", EntryPoint = "GetMonitorInfoW")] public static extern bool GetMonitorInfo(IntPtr monitor, ref MonitorInfo info);
    [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr window, IntPtr order, int x, int y, int width, int height, uint flags);
    [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
    [DllImport("user32.dll")] public static extern void mouse_event(uint flags, uint x, uint y, uint data, UIntPtr extra);
    [DllImport("user32.dll")] public static extern void keybd_event(byte key, byte scan, uint flags, UIntPtr extraInfo);
}
'@

function Get-ClientRegion([IntPtr] $Window) {
    $rect = [RefractCaptureWindow+Rect]::new()
    $origin = [RefractCaptureWindow+Point]::new(0, 0)
    if (![RefractCaptureWindow]::GetClientRect($Window, [ref] $rect) -or
        ![RefractCaptureWindow]::ClientToScreen($Window, [ref] $origin)) {
        throw 'Could not find the Refract client region.'
    }
    return [Drawing.Rectangle]::new($origin.X, $origin.Y, $rect.Right, $rect.Bottom)
}

function Set-ClientSize([IntPtr] $Window, [int] $Width, [int] $Height) {
    $outer = [RefractCaptureWindow+Rect]::new()
    $monitor = [RefractCaptureWindow]::MonitorFromWindow($Window, 2)
    $info = [RefractCaptureWindow+MonitorInfo]::new()
    $info.Size = [Runtime.InteropServices.Marshal]::SizeOf([type] [RefractCaptureWindow+MonitorInfo])
    if (![RefractCaptureWindow]::GetMonitorInfo($monitor, [ref] $info)) {
        throw 'Could not find the Refract monitor.'
    }
    $work = $info.WorkArea
    for ($attempt = 0; $attempt -lt 3; $attempt++) {
        if (![RefractCaptureWindow]::GetWindowRect($Window, [ref] $outer)) {
            throw 'Could not find the Refract window bounds.'
        }
        $client = Get-ClientRegion $Window
        $frameWidth = $outer.Right - $outer.Left - $client.Width
        $frameHeight = $outer.Bottom - $outer.Top - $client.Height
        if ($Width + $frameWidth + 16 -gt $work.Right - $work.Left -or
            $Height + $frameHeight + 16 -gt $work.Bottom - $work.Top) {
            throw "The hosted desktop cannot fit an unobstructed ${Width}x${Height} Refract client area."
        }
        # Position both applications away from the taskbar and make only their fixture window topmost.
        if (![RefractCaptureWindow]::SetWindowPos($Window, [IntPtr] -1, ($work.Left + 8), ($work.Top + 8),
            ($Width + $frameWidth), ($Height + $frameHeight), 0x40)) {
            throw 'Could not position the Refract fixture window.'
        }
        $client = Get-ClientRegion $Window
        if ($client.Width -eq $Width -and $client.Height -eq $Height) {
            # Leave hover tooltips and caption button highlights out of the base frame.
            [RefractCaptureWindow]::SetForegroundWindow($Window) | Out-Null
            [RefractCaptureWindow]::SetCursorPos(($work.Right - 1), ($work.Bottom - 1)) | Out-Null
            return $client
        }
    }
    throw "Refract could not resize its client area to ${Width}x${Height}."
}

function Test-ClientVisible([IntPtr] $Window, [Drawing.Rectangle] $Client) {
    if ([RefractCaptureWindow]::GetForegroundWindow() -ne $Window) { return $false }
    # Measure inside the edges to account for rounded native frame corners.
    foreach ($fractionX in @(0.025, 0.25, 0.5, 0.75, 0.975)) {
        foreach ($fractionY in @(0.025, 0.5, 0.975)) {
            $point = [RefractCaptureWindow+Point]::new(($Client.Left + $Client.Width * $fractionX), ($Client.Top + $Client.Height * $fractionY))
            $hit = [RefractCaptureWindow]::WindowFromPoint($point)
            if ([RefractCaptureWindow]::GetAncestor($hit, 2) -ne $Window) { return $false }
        }
    }
    return $true
}

function Measure-Ink([Drawing.Bitmap] $Bitmap, [Drawing.Rectangle] $Region, [bool] $Dark) {
    $count = 0
    $left = $Region.Right
    $right = $Region.Left
    $top = $Region.Bottom
    $bottom = $Region.Top
    for ($y = $Region.Top; $y -lt $Region.Bottom; $y++) {
        for ($x = $Region.Left; $x -lt $Region.Right; $x++) {
            $color = $Bitmap.GetPixel($x, $y)
            $luma = (54 * $color.R + 183 * $color.G + 19 * $color.B) / 256
            if (($Dark -and $luma -gt 125) -or (!$Dark -and $luma -lt 135)) {
                $count++
                $left = [Math]::Min($left, $x)
                $right = [Math]::Max($right, $x)
                $top = [Math]::Min($top, $y)
                $bottom = [Math]::Max($bottom, $y)
            }
        }
    }
    return @{ pixels = $count; left = $left; top = $top; width = $right - $left + 1; height = $bottom - $top + 1 }
}

function Measure-Scrollbar([Drawing.Bitmap] $Bitmap, [double] $Scale, [bool] $Dark, [int] $Top, [int] $Bottom) {
    $expected = if ($Dark) { 'ff1e1e1e' } else { 'ffd4d4d8' }
    $pixels = 0
    for ($y = [int] ($Top * $Scale); $y -lt [int] ($Bottom * $Scale); $y++) {
        for ($x = $Bitmap.Width - [int] (16 * $Scale); $x -lt $Bitmap.Width; $x++) {
            if ($Bitmap.GetPixel($x, $y).Name -eq $expected) { $pixels++ }
        }
    }
    return $pixels
}

function Measure-Library([Drawing.Bitmap] $Bitmap, [double] $Scale, [bool] $Dark) {
    $background = $Bitmap.GetPixel([int] (10 * $Scale), [int] (160 * $Scale))
    if (($Dark -and $background.R -gt 30) -or (!$Dark -and $background.R -lt 230)) { return }
    $result = @{}
    foreach ($symbol in @(@{ name = 'minimize'; offset = 114 }, @{ name = 'maximize'; offset = 69 }, @{ name = 'close'; offset = 23 })) {
        $region = [Drawing.Rectangle]::new(($Bitmap.Width - ($symbol.offset + 12) * $Scale), (8 * $Scale), (24 * $Scale), (27 * $Scale))
        $ink = Measure-Ink $Bitmap $region $Dark
        if ($ink.pixels -lt 5 -or $ink.width -lt 4 * $Scale -or $ink.width -gt 18 * $Scale -or $ink.height -gt 18 * $Scale) { return }
        $result[$symbol.name] = $ink
    }

    # Take the complete glyph bounds in the 900x650 CSS-pixel library fixture.
    $contentLeft = 28 * $Scale
    $logoPixels = 0
    for ($y = [int] (72 * $Scale); $y -lt [int] (119 * $Scale); $y++) {
        for ($x = [int] $contentLeft; $x -lt [int] ($contentLeft + 50 * $Scale); $x++) {
            $color = $Bitmap.GetPixel($x, $y)
            if (([int] $color.B - [int] $color.R) -ge 40) { $logoPixels++ }
        }
    }
    if ($logoPixels -lt 20 * $Scale * $Scale) { return }
    $result.logoPixels = $logoPixels
    foreach ($text in @(@{ name = 'brand'; x = 70; y = 76; width = 200; height = 45 },
        @{ name = 'heading'; x = 0; y = 141; width = 220; height = 43 },
        @{ name = 'firstProject'; x = 64; y = 365; width = 285; height = 39 })) {
        $region = [Drawing.Rectangle]::new(($contentLeft + $text.x * $Scale), ($text.y * $Scale), ($text.width * $Scale), ($text.height * $Scale))
        $ink = Measure-Ink $Bitmap $region $Dark
        if ($ink.pixels -lt 35) { return }
        $result[$text.name] = $ink
    }
    $result.scrollbarPixels = Measure-Scrollbar $Bitmap $Scale $Dark 70 590
    if ($result.scrollbarPixels -lt 250 * $Scale * $Scale) { return }
    return $result
}

function Measure-Settings([Drawing.Bitmap] $Bitmap, [double] $Scale, [bool] $Dark) {
    # The 440px dialog is centered in the 900px client area.
    $title = Measure-Ink $Bitmap ([Drawing.Rectangle]::new((255 * $Scale), (70 * $Scale), (145 * $Scale), (51 * $Scale))) $Dark
    $fields = Measure-Ink $Bitmap ([Drawing.Rectangle]::new((256 * $Scale), (122 * $Scale), (350 * $Scale), (325 * $Scale))) $Dark
    if ($title.pixels -lt 35 -or $fields.pixels -lt 100) { return }
    return @{ title = $title; fields = $fields }
}

function Measure-Workspace([Drawing.Bitmap] $Bitmap, [double] $Scale, [bool] $Dark) {
    $title = Measure-Ink $Bitmap ([Drawing.Rectangle]::new((220 * $Scale), (8 * $Scale), (300 * $Scale), (29 * $Scale))) $Dark
    $source = Measure-Ink $Bitmap ([Drawing.Rectangle]::new((230 * $Scale), (140 * $Scale), (520 * $Scale), (144 * $Scale))) $Dark
    if ($title.pixels -lt 35 -or $source.pixels -lt 100) { return }
    $thumbnailPixels = 0
    for ($y = [int] (218 * $Scale); $y -lt [int] (383 * $Scale); $y++) {
        for ($x = [int] (10 * $Scale); $x -lt [int] (70 * $Scale); $x++) {
            $color = $Bitmap.GetPixel($x, $y)
            if ([Math]::Abs($color.R - 210) -le 5 -and
                [Math]::Abs($color.G - 49) -le 5 -and
                [Math]::Abs($color.B - 103) -le 5) {
                $thumbnailPixels++
            }
        }
    }
    if ($thumbnailPixels -lt 180 * $Scale * $Scale) { return }
    $focusRingPixels = 0
    for ($y = [int] (2 * $Scale); $y -lt [int] (41 * $Scale); $y++) {
        if ($y -ge 12 * $Scale -and $y -lt 31 * $Scale) { continue }
        for ($x = [int] (218 * $Scale); $x -lt [int] (520 * $Scale); $x++) {
            $color = $Bitmap.GetPixel($x, $y)
            if (([int] $color.B - [int] $color.R) -ge 80 -and
                ([int] $color.B - [int] $color.G) -ge 45) { $focusRingPixels++ }
        }
    }
    if ($focusRingPixels -lt 500 * $Scale * $Scale) { return }
    $scrollbarPixels = Measure-Scrollbar $Bitmap $Scale $Dark 138 380
    return @{ title = $title; source = $source; thumbnailPixels = $thumbnailPixels; scrollbarPixels = $scrollbarPixels; focusRingPixels = $focusRingPixels }
}

function Save-ClientCapture(
    [Diagnostics.Process] $App, [IntPtr] $Window, [Drawing.Rectangle] $Client, [double] $Scale,
    [string] $Name, [bool] $Dark, [scriptblock] $Measure
) {
    $bitmap = [Drawing.Bitmap]::new($Client.Width, $Client.Height, [Drawing.Imaging.PixelFormat]::Format32bppRgb)
    $graphics = [Drawing.Graphics]::FromImage($bitmap)
    try {
        $unobstructed = $false
        $path = Join-Path $OutputDirectory $Name
        $deadline = [Diagnostics.Stopwatch]::StartNew()
        while ($deadline.Elapsed.TotalSeconds -lt 20 -and !$App.HasExited) {
            Start-Sleep -Milliseconds 250
            if (!(Test-ClientVisible $Window $Client)) { continue }
            $unobstructed = $false
            $graphics.CopyFromScreen($Client.Location, [Drawing.Point]::Empty, $Client.Size)
            if (!(Test-ClientVisible $Window $Client)) { continue }
            $unobstructed = $true
            $sample = & $Measure $bitmap $Scale $Dark
            if (!$sample) { continue }
            $bitmap.Save("$path.png", [Drawing.Imaging.ImageFormat]::Png)
            @{ width = $Client.Width; height = $Client.Height; dpi = $Scale * 96; ink = $sample } |
                ConvertTo-Json -Depth 4 | Set-Content -LiteralPath "$path.json" -Encoding utf8NoBOM
            return
        }
        if ($unobstructed) { $bitmap.Save("$path-unverified.png", [Drawing.Imaging.ImageFormat]::Png) }
        throw "No unobstructed $Name frame showed the expected text."
    } finally {
        $graphics.Dispose()
        $bitmap.Dispose()
    }
}

function Invoke-DesktopAction([IntPtr] $Window, [string] $Action, [string] $Report) {
    $verify = Join-Path $PSScriptRoot 'verify-windows-accessibility.ps1'
    $automation = & powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File $verify -Window ($Window.ToInt64()) -Action $Action
    if ($LASTEXITCODE -ne 0) { throw "Windows UI Automation could not verify the $Action action." }
    $automation | Set-Content -LiteralPath (Join-Path $OutputDirectory $Report) -Encoding utf8NoBOM
}


Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
$workspace = (Get-Location).Path
$fixture = Join-Path $env:RUNNER_TEMP 'refract-drag-fixture'
$projectId = '2b98e215-1a9f-4f24-972b-000000000001'
$project = Join-Path $fixture "projects/$projectId"
New-Item -ItemType Directory -Path $project,$OutputDirectory -Force | Out-Null
@{ id=$projectId; name='Sample manuscript'; rootFile='main.tex' } | ConvertTo-Json | Set-Content "$project/.refract.json" -Encoding Ascii
Copy-Item 'test/fixtures/parity-document.tex' "$project/main.tex"
$folderFile = Join-Path $fixture '.refract-native-project-folders.json'
@{ names=@{ alpha='Research'; beta='Archive'; child='Drafts'; notes='Notes' }; parents=@{ child='alpha'; notes='beta' }; members=@{ $projectId='alpha' }; order=@('alpha','beta','child','notes') } |
    ConvertTo-Json | Set-Content $folderFile -Encoding Ascii
function Find-Control($label) {
    $filter = [Windows.Automation.PropertyCondition]::new([Windows.Automation.AutomationElement]::NameProperty, $label)
    for ($attempt=0; $attempt -lt 30; $attempt++) {
        $root = [Windows.Automation.AutomationElement]::FromHandle($window)
        $found = $root.FindFirst([Windows.Automation.TreeScope]::Descendants, $filter)
        if ($found -and !$found.Current.BoundingRectangle.IsEmpty) { return $found.Current.BoundingRectangle }
        Start-Sleep -Milliseconds 100
    }
    throw "Missing control $label"
}
function Set-Pointer([double] $x, [double] $y) {
    [RefractCaptureWindow]::SetCursorPos([int]$x,[int]$y) | Out-Null
}
function Click-Control($label) {
    $rect = Find-Control $label
    Set-Pointer ($rect.Left + 28 * $scale) ($rect.Top + $rect.Height / 2)
    [RefractCaptureWindow]::mouse_event(2,0,0,0,[UIntPtr]::Zero)
    [RefractCaptureWindow]::mouse_event(4,0,0,0,[UIntPtr]::Zero)
    Start-Sleep -Milliseconds 400
}
function Save-Drag($name,$label,$target) {
    $source = Find-Control $label
    $x = $source.Left + 48 * $scale
    $y = $source.Top + $source.Height / 2
    Set-Pointer $x $y
    $video = Join-Path $OutputDirectory "$name.mp4"
    if (!(Get-Command ffmpeg.exe -ErrorAction SilentlyContinue)) {
        throw 'FFmpeg is unavailable on the runner.'
    }
    if (!(Test-ClientVisible $window $client)) { throw 'The capture window is obstructed.' }
    $ffmpeg = (Get-Command ffmpeg.exe).Source
    $width = $client.Width - ($client.Width % 2)
    $height = $client.Height - ($client.Height % 2)
    $record = Start-Process $ffmpeg -PassThru -WindowStyle Hidden -ArgumentList @('-y','-loglevel','error','-f','gdigrab','-framerate','60','-offset_x',$client.X,'-offset_y',$client.Y,'-video_size',"${width}x${height}",'-i','desktop','-t','4','-threads','2','-pix_fmt','yuv420p','-preset','ultrafast','-movflags','+faststart',"`"$video`"")
    Start-Sleep -Milliseconds 750
    [RefractCaptureWindow]::mouse_event(2,0,0,0,[UIntPtr]::Zero)
    try {
        if ($name -like '01-*') {
            # Cross the folder rows in one event so their temporary previews
            # do not cover the blank library area being targeted.
            Set-Pointer ($x+18*$scale) $y
            Start-Sleep -Milliseconds 180
            Set-Pointer $target[0] $target[1]
        } else {
            for ($i=1; $i -le 24; $i++) {
                $t = $i/24.0
                Set-Pointer ($x + ($target[0]-$x)*$t) ($y + ($target[1]-$y)*$t)
                Start-Sleep -Milliseconds 17
            }
        }
        # Release the project while its collapsed destination is still opening.
        $hold = if ($name -like '02-*') { 65 } else { 350 }
        Start-Sleep -Milliseconds $hold
    } finally {
        [RefractCaptureWindow]::mouse_event(4,0,0,0,[UIntPtr]::Zero)
    }
    if (!$record.WaitForExit(12000) -or $record.ExitCode -ne 0 -or !(Test-Path $video)) { throw "Recording failed for $name" }
}
function Center-Of($label) {
    $rect=Find-Control $label
    return @(($rect.Left + 55 * $scale), ($rect.Top + $rect.Height / 2))
}
$start = [Diagnostics.ProcessStartInfo]::new((Join-Path $workspace 'native/target/debug/refract-native.exe'))
$start.UseShellExecute = $false
$start.CreateNoWindow = $true
$start.EnvironmentVariables['REFRACT_DATA_DIR'] = $fixture
$start.EnvironmentVariables['REFRACT_TEX_BIN'] = $fixture
$oldDpi = [RefractCaptureWindow]::SetThreadDpiAwarenessContext([IntPtr] -4)
# Refract reads this preference at startup. Only the disposable runner is changed.
Write-Host "Client-area animations before capture setup: $([RefractCaptureWindow]::ClientAnimationsEnabled())"
[RefractCaptureWindow]::EnableClientAnimations()
$app = [Diagnostics.Process]::Start($start)
try {
    for ($i=0; $i -lt 150; $i++) {
        $app.Refresh()
        $window = $app.MainWindowHandle
        if ($window -ne [IntPtr]::Zero -and [RefractCaptureWindow]::IsWindowVisible($window)) { break }
        Start-Sleep -Milliseconds 200
    }
    $scale = [RefractCaptureWindow]::GetDpiForWindow($window) / 96.0
    $client = Set-ClientSize $window ([int](900*$scale)) ([int](650*$scale))
    Click-Control 'Expand Research'
    Save-Drag '01-project-out-of-folder' 'Open Sample manuscript' @(($client.Left+450*$scale),($client.Top+620*$scale))
    if ((Get-Content $folderFile -Raw | ConvertFrom-Json).members.$projectId) { throw 'Project did not move to library.' }
    Save-Drag '02-project-into-collapsed-folder' 'Open Sample manuscript' (Center-Of 'Expand Archive')
    if ((Get-Content $folderFile -Raw | ConvertFrom-Json).members.$projectId -ne 'beta') { throw 'Project did not move to Archive.' }
    Click-Control 'Collapse Archive'
    $research = Find-Control 'Collapse Research'
    Save-Drag '07-reorder-root-folders' 'Expand Archive' @(($research.Left+35*$scale),($research.Top-4*$scale))
    $order = (Get-Content $folderFile -Raw | ConvertFrom-Json).order
    if ([array]::IndexOf($order, 'beta') -gt [array]::IndexOf($order, 'alpha')) { throw 'Root folders did not reorder.' }
    Save-Drag '03-expanded-folder-into-collapsed-folder' 'Collapse Research' (Center-Of 'Expand Archive')
    $saved = Get-Content $folderFile -Raw | ConvertFrom-Json
    if ($saved.parents.alpha -ne 'beta' -or $saved.parents.child -ne 'alpha') { throw 'Folder subtree did not move.' }
    Save-Drag '04-folder-into-expanded-folder' 'Expand Drafts' (Center-Of 'Collapse Archive')
    if ((Get-Content $folderFile -Raw | ConvertFrom-Json).parents.child -ne 'beta') { throw 'Drafts did not move to Archive.' }
    Save-Drag '05-cancel-folder-drop' 'Collapse Research' @(($client.Left+450*$scale),($client.Top+30*$scale))
    if ((Get-Content $folderFile -Raw | ConvertFrom-Json).parents.alpha -ne 'beta') { throw 'Canceled drop changed folders.' }
    Save-Drag '06-reject-folder-cycle' 'Collapse Archive' (Center-Of 'Collapse Research')
    if ((Get-Content $folderFile -Raw | ConvertFrom-Json).parents.beta) { throw 'Cycle drop changed folders.' }
} finally {
    if (!$app.HasExited) { $app.Kill(); $app.WaitForExit() }
    [RefractCaptureWindow]::SetThreadDpiAwarenessContext($oldDpi) | Out-Null
}
