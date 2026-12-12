#Requires -Version 7.0
param(
    [Parameter(Mandatory)][string] $OutputDirectory,
    [switch] $CaptureSidebarDrags
)

$ErrorActionPreference = 'Stop'
if (!$IsWindows -or $env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_ENVIRONMENT -ne 'github-hosted' -or !$env:RUNNER_TEMP) {
    throw 'Windows desktop captures require a disposable GitHub-hosted Windows runner.'
}
if (![Environment]::UserInteractive -or [Diagnostics.Process]::GetCurrentProcess().SessionId -eq 0) {
    throw 'The hosted runner has no interactive Windows desktop for GPUI capture.'
}

Add-Type -AssemblyName System.Drawing.Common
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
    private const uint GetClientAreaAnimation = 0x1042;
    private const uint SetClientAreaAnimation = 0x1043;

    [DllImport("user32.dll", EntryPoint = "SystemParametersInfoW", SetLastError = true)]
    private static extern bool ReadSystemParameter(uint action, uint parameter, out int value, uint flags);

    [DllImport("user32.dll", EntryPoint = "SystemParametersInfoW", SetLastError = true)]
    private static extern bool WriteSystemParameter(uint action, uint parameter, IntPtr value, uint flags);

    public static bool ReadClientAnimations() {
        int value;
        if (!ReadSystemParameter(GetClientAreaAnimation, 0, out value, 0)) {
            throw new System.ComponentModel.Win32Exception();
        }
        return value != 0;
    }

    public static void SetClientAnimations(bool enabled) {
        if (!WriteSystemParameter(SetClientAreaAnimation, 0, enabled ? new IntPtr(1) : IntPtr.Zero, 0)) {
            throw new System.ComponentModel.Win32Exception();
        }
    }

    [DllImport("user32.dll")] public static extern void mouse_event(uint flags, uint x, uint y, uint data, UIntPtr extraInfo);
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
    # The 560px dialog is centered in the 900px client area.
    $title = Measure-Ink $Bitmap ([Drawing.Rectangle]::new((186 * $Scale), (58 * $Scale), (145 * $Scale), (72 * $Scale))) $Dark
    $fields = Measure-Ink $Bitmap ([Drawing.Rectangle]::new((190 * $Scale), (130 * $Scale), (520 * $Scale), (320 * $Scale))) $Dark
    if ($title.pixels -lt 35 -or $fields.pixels -lt 100) { return }
    return @{ title = $title; fields = $fields }
}

function Measure-Workspace([Drawing.Bitmap] $Bitmap, [double] $Scale, [bool] $Dark) {
    $tabStripHeight = 42 # PROJECT_TAB_STRIP_HEIGHT in the native window
    # The project name moved from the removed header button into the
    # focused tab in the tab strip (the title row).
    $title = Measure-Ink $Bitmap ([Drawing.Rectangle]::new((84 * $Scale), (8 * $Scale), (200 * $Scale), (28 * $Scale))) $Dark
    # The editor starts 42px higher without the header row; the sidebar
    # keeps its vertical offsets below its own header bar.
    $source = Measure-Ink $Bitmap ([Drawing.Rectangle]::new((230 * $Scale), (140 * $Scale), (520 * $Scale), (144 * $Scale))) $Dark
    if ($title.pixels -lt 35 -or $source.pixels -lt 100) { return }
    $thumbnailPixels = 0
    for ($y = [int] (($tabStripHeight + 218) * $Scale); $y -lt [int] (($tabStripHeight + 383) * $Scale); $y++) {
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
    # Focused-tab indicator uses Palette.focus: 0x79a8ff dark, 0x1b4ed8 light.
    $focusColor = if ($Dark) { @(121, 168, 255) } else { @(27, 78, 216) }
    $focusRingPixels = 0
    $focusFillPixels = 0
    for ($y = [int] (2 * $Scale); $y -lt [int] (($tabStripHeight - 2) * $Scale); $y++) {
        # Include both edges of the 28px title at y=8..35. A solid focus
        # shadow behind the transparent title would also fill its center.
        $interior = $y -ge 12 * $Scale -and $y -lt 32 * $Scale
        for ($x = [int] (84 * $Scale); $x -lt [int] (284 * $Scale); $x++) {
            $color = $Bitmap.GetPixel($x, $y)
            if ([Math]::Abs($color.R - $focusColor[0]) -le 5 -and
                [Math]::Abs($color.G - $focusColor[1]) -le 5 -and
                [Math]::Abs($color.B - $focusColor[2]) -le 5) {
                if ($interior) { $focusFillPixels++ } else { $focusRingPixels++ }
            }
        }
    }
    if ($focusRingPixels -lt 250 * $Scale * $Scale -or $focusFillPixels -gt 250 * $Scale * $Scale) { return }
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

function Find-CaptureControl([IntPtr] $Window, [string] $Label) {
    $filter = [Windows.Automation.PropertyCondition]::new(
        [Windows.Automation.AutomationElement]::NameProperty, $Label)
    $root = [Windows.Automation.AutomationElement]::FromHandle($Window)
    $deadline = [Diagnostics.Stopwatch]::StartNew()
    do {
        $element = $root.FindFirst([Windows.Automation.TreeScope]::Descendants, $filter)
        if ($element -and !$element.Current.BoundingRectangle.IsEmpty) {
            return $element.Current.BoundingRectangle
        }
        Start-Sleep -Milliseconds 100
    } while ($deadline.Elapsed.TotalSeconds -lt 5)
    throw "Could not find the file tree control '$Label'."
}

function Save-SidebarDrag(
    [IntPtr] $Window, [Drawing.Rectangle] $Client, [double] $Scale,
    [string] $Clip, [string] $Source, [string] $Destination,
    [switch] $Before, [switch] $Cancel, [switch] $Outside
) {
    $sourceRow = Find-CaptureControl $Window $Source
    $targetRow = if ($Outside) { $sourceRow } else { Find-CaptureControl $Window $Destination }
    $x = $sourceRow.Left + 55 * $Scale
    $y = $sourceRow.Top + $sourceRow.Height / 2
    $targetX = if ($Outside) { $sourceRow.Right + 75 * $Scale } else { $targetRow.Left + 55 * $Scale }
    $targetY = $targetRow.Top + $(if ($Before) { 3 * $Scale } else { $targetRow.Height / 2 })
    [RefractCaptureWindow]::SetCursorPos([int] $x, [int] $y) | Out-Null
    if (!(Test-ClientVisible $Window $Client)) { throw 'The capture window is obstructed.' }
    $ffmpeg = (Get-Command ffmpeg.exe -ErrorAction Stop).Source
    $width = [int] [Math]::Min($Client.Width, 540 * $Scale)
    $width -= $width % 2
    $height = $Client.Height - ($Client.Height % 2)
    $video = Join-Path $OutputDirectory "$Clip.mp4"
    $record = Start-Process $ffmpeg -PassThru -WindowStyle Hidden -ArgumentList @(
        '-y', '-loglevel', 'error', '-f', 'gdigrab', '-framerate', '30',
        '-offset_x', $Client.X, '-offset_y', $Client.Y, '-video_size', "${width}x${height}",
        '-i', 'desktop', '-t', '3', '-threads', '2', '-pix_fmt', 'yuv420p',
        '-preset', 'ultrafast', '-movflags', '+faststart', ('"' + $video + '"')
    )
    Start-Sleep -Milliseconds 500
    [RefractCaptureWindow]::mouse_event(2, 0, 0, 0, [UIntPtr]::Zero)
    try {
        for ($step = 1; $step -le 24; $step++) {
            $progress = $step / 24.0
            [RefractCaptureWindow]::SetCursorPos(
                [int] ($x + ($targetX - $x) * $progress),
                [int] ($y + ($targetY - $y) * $progress)) | Out-Null
            Start-Sleep -Milliseconds 18
        }
        Start-Sleep -Milliseconds 350
        if ($Cancel) {
            [RefractCaptureWindow]::keybd_event(0x1b, 0, 0, [UIntPtr]::Zero)
            [RefractCaptureWindow]::keybd_event(0x1b, 0, 2, [UIntPtr]::Zero)
            Start-Sleep -Milliseconds 200
        }
    } finally {
        [RefractCaptureWindow]::mouse_event(4, 0, 0, 0, [UIntPtr]::Zero)
    }
    if (!$record.WaitForExit(12000) -or $record.ExitCode -ne 0 -or !(Test-Path -LiteralPath $video)) {
        throw "Recording failed for $Clip."
    }
    $record.Dispose()
    & $ffmpeg -y -loglevel error -i $video -filter_complex_threads 2 -filter_complex `
        'fps=24,scale=540:-2:flags=lanczos,split[a][b];[a]palettegen[p];[b][p]paletteuse' `
        -loop 0 (Join-Path $OutputDirectory "$Clip.gif")
    if ($LASTEXITCODE -ne 0) { throw "GIF encoding failed for $Clip." }
}

function Toggle-CaptureFolder([IntPtr] $Window, [double] $Scale, [string] $Label) {
    $row = Find-CaptureControl $Window $Label
    [RefractCaptureWindow]::SetCursorPos([int] ($row.Left + 55 * $Scale), [int] ($row.Top + $row.Height / 2)) | Out-Null
    [RefractCaptureWindow]::mouse_event(2, 0, 0, 0, [UIntPtr]::Zero)
    [RefractCaptureWindow]::mouse_event(4, 0, 0, 0, [UIntPtr]::Zero)
    Start-Sleep -Milliseconds 350
}

function Save-SidebarDrags([IntPtr] $Window, [Drawing.Rectangle] $Client, [double] $Scale, [string] $Project) {
    Add-Type -AssemblyName UIAutomationClient
    Add-Type -AssemblyName UIAutomationTypes
    Toggle-CaptureFolder $Window $Scale 'archive'
    Save-SidebarDrag $Window $Client $Scale 'sidebar-file-into-closed-folder' 'Open sections/diagram.svg' 'archive'
    if (!(Test-Path -LiteralPath (Join-Path $Project 'archive/diagram.svg'))) { throw 'The file did not move into the closed folder.' }
    Save-SidebarDrag $Window $Client $Scale 'sidebar-file-to-root' 'Open archive/diagram.svg' 'File list background'
    if (!(Test-Path -LiteralPath (Join-Path $Project 'diagram.svg'))) { throw 'The file did not move to the project root.' }
    Toggle-CaptureFolder $Window $Scale 'archive'
    Save-SidebarDrag $Window $Client $Scale 'sidebar-folder-over-closed-folder' 'sections' 'archive'
    if (!(Test-Path -LiteralPath (Join-Path $Project 'sections/intro.tex'))) { throw 'A collapsed folder accepted a folder drop.' }
    Toggle-CaptureFolder $Window $Scale 'archive'
    Save-SidebarDrag $Window $Client $Scale 'sidebar-folder-into-folder' 'sections' 'archive'
    if (!(Test-Path -LiteralPath (Join-Path $Project 'archive/sections/intro.tex'))) { throw 'The folder and its contents did not move.' }
    Save-SidebarDrag $Window $Client $Scale 'sidebar-folder-to-root' 'sections' 'File list background'
    if (!(Test-Path -LiteralPath (Join-Path $Project 'sections/intro.tex'))) { throw 'The folder did not return to the project root.' }
    Save-SidebarDrag $Window $Client $Scale 'sidebar-reorder-siblings' 'sections' 'archive' -Before
    if ((Find-CaptureControl $Window 'sections').Top -ge (Find-CaptureControl $Window 'archive').Top) { throw 'The folder did not reorder.' }
    Save-SidebarDrag $Window $Client $Scale 'sidebar-cancel-drag' 'sections' 'archive' -Cancel
    if (!(Test-Path -LiteralPath (Join-Path $Project 'sections/intro.tex'))) { throw 'Canceling the drag moved the folder.' }
    Save-SidebarDrag $Window $Client $Scale 'sidebar-return-from-invalid-drop' 'sections' '' -Outside
    if (!(Test-Path -LiteralPath (Join-Path $Project 'sections/intro.tex'))) { throw 'Dropping outside the file list moved the folder.' }
}

function Save-DesktopCaptures([string] $Executable, [string] $FixtureProfile, [string] $Theme) {
    $start = [Diagnostics.ProcessStartInfo]::new($Executable)
    $start.WorkingDirectory = $workspace
    $start.UseShellExecute = $false
    $start.CreateNoWindow = $true
    $start.Environment['REFRACT_DATA_DIR'] = $FixtureProfile
    $start.Environment['REFRACT_TEX_BIN'] = $FixtureProfile
    $app = [Diagnostics.Process]::Start($start)
    try {
        $deadline = [Diagnostics.Stopwatch]::StartNew()
        while ($deadline.Elapsed.TotalSeconds -lt 30) {
            $app.Refresh()
            if ($app.HasExited) { throw "Refract exited with code $($app.ExitCode) before showing its library." }
            $window = $app.MainWindowHandle
            if ($window -ne [IntPtr]::Zero -and $app.MainWindowTitle -eq 'Refract' -and [RefractCaptureWindow]::IsWindowVisible($window)) { break }
            Start-Sleep -Milliseconds 200
        }
        if ($window -eq [IntPtr]::Zero -or $app.MainWindowTitle -ne 'Refract') { throw "Refract did not show a window on the hosted desktop." }
        $scale = [RefractCaptureWindow]::GetDpiForWindow($window) / 96.0
        if ($scale -le 0) { throw 'Could not determine the Refract display DPI.' }
        $client = Set-ClientSize $window ([int] (900 * $scale)) ([int] (650 * $scale))
        $dark = $Theme -eq 'dark'
        $name = "native-$Theme"
        Save-ClientCapture $app $window $client $scale "$name-library" $dark ${function:Measure-Library}

        Invoke-DesktopAction $window settings "$name-settings-automation.json"
        Save-ClientCapture $app $window $client $scale "$name-settings" $dark ${function:Measure-Settings}
        if ([RefractCaptureWindow]::GetForegroundWindow() -ne $window) {
            throw "The $name window lost focus before the Settings keyboard test."
        }
        [RefractCaptureWindow]::keybd_event(0x1b, 0, 0, [UIntPtr]::Zero)
        [RefractCaptureWindow]::keybd_event(0x1b, 0, 2, [UIntPtr]::Zero)

        Invoke-DesktopAction $window workspace "$name-workspace-automation.json"
        Save-ClientCapture $app $window $client $scale "$name-workspace" $dark ${function:Measure-Workspace}
        if ($Theme -eq 'light') {
            if ($CaptureSidebarDrags) {
                Save-SidebarDrags $window $client $scale (Join-Path $FixtureProfile 'projects/2b98e215-1a9f-4f24-972b-000000000000')
            }
            Invoke-DesktopAction $window create 'native-library-accessibility.json'
        }
    } finally {
        if (!$app.HasExited) {
            $app.Kill($true)
            $app.WaitForExit(5000) | Out-Null
        }
        $app.Dispose()
    }
}

$workspace = Split-Path -Parent $PSScriptRoot
$names = @('Spectral methods for fluid dynamics', 'Conference paper - autumn notes', 'A short introduction to graph theory', 'Older project for scrollbar coverage')
$scratch = Join-Path $env:RUNNER_TEMP ('refract-visual-' + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $OutputDirectory, $scratch -Force | Out-Null
$key = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize'
$original = Get-ItemPropertyValue -LiteralPath $key -Name AppsUseLightTheme -ErrorAction SilentlyContinue
if (!(Test-Path -LiteralPath $key)) { New-Item -Path $key -Force | Out-Null }
# Read Win32 client geometry in physical pixels even when the display DPI is not 96.
$oldDpi = [RefractCaptureWindow]::SetThreadDpiAwarenessContext([IntPtr] -4)
$originalClientAnimations = $null
try {
    if ($CaptureSidebarDrags) {
        $originalClientAnimations = [RefractCaptureWindow]::ReadClientAnimations()
        Write-Host "Client-area animations before recording: $originalClientAnimations"
        if (!$originalClientAnimations) {
            [RefractCaptureWindow]::SetClientAnimations($true)
        }
        if (![RefractCaptureWindow]::ReadClientAnimations()) {
            throw 'Sidebar recordings require client-area animations on the hosted runner.'
        }
    }
    foreach ($theme in @('light', 'dark')) {
        New-ItemProperty -LiteralPath $key -Name AppsUseLightTheme -Value ([int] ($theme -eq 'light')) -PropertyType DWord -Force | Out-Null
        $fixtureProfile = Join-Path $scratch $theme
        for ($index = 0; $index -lt $names.Count; $index++) {
            $id = '2b98e215-1a9f-4f24-972b-{0:D12}' -f $index
            $project = Join-Path $fixtureProfile "projects/$id"
            New-Item -ItemType Directory -Path $project | Out-Null
            $created = if ($index -eq 3) { '2025-12-31T12:00:00.000Z' } else { '2026-01-01T12:00:00.000Z' }
            @{ id = $id; name = $names[$index]; created = $created; rootFile = 'main.tex' } |
                ConvertTo-Json -Compress | Set-Content -LiteralPath (Join-Path $project '.refract.json') -Encoding utf8NoBOM
            Copy-Item -LiteralPath (Join-Path $workspace 'test/fixtures/parity-document.tex') -Destination (Join-Path $project 'main.tex')
            $sections = Join-Path $project 'sections'
            New-Item -ItemType Directory -Path $sections | Out-Null
            Copy-Item -LiteralPath (Join-Path $workspace 'test/fixtures/parity-document.svg') -Destination (Join-Path $sections 'diagram.svg')
            if ($CaptureSidebarDrags) {
                New-Item -ItemType Directory -Path (Join-Path $project 'archive') | Out-Null
                Set-Content -LiteralPath (Join-Path $sections 'intro.tex') -Value 'Introduction' -Encoding utf8NoBOM
            }
        }
        Save-DesktopCaptures (Join-Path $workspace 'native/target/debug/refract-native.exe') $fixtureProfile $theme
    }
} finally {
    if ($originalClientAnimations -eq $false) { [RefractCaptureWindow]::SetClientAnimations($false) }
    if ($null -eq $original) { Remove-ItemProperty -LiteralPath $key -Name AppsUseLightTheme -ErrorAction SilentlyContinue }
    else { Set-ItemProperty -LiteralPath $key -Name AppsUseLightTheme -Value $original }
    if ($oldDpi -ne [IntPtr]::Zero) { [RefractCaptureWindow]::SetThreadDpiAwarenessContext($oldDpi) | Out-Null }
}
