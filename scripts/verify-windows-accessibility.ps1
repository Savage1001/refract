param(
    [Parameter(Mandatory)][long] $Window,
    [Parameter(Mandatory)][ValidateSet('settings', 'workspace', 'create')][string] $Action
)

$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes

function Wait-ForControl([string] $Name, [System.Windows.Automation.ControlType] $Type) {
    $nameFilter = [System.Windows.Automation.PropertyCondition]::new(
        [System.Windows.Automation.AutomationElement]::NameProperty, $Name
    )
    $typeFilter = [System.Windows.Automation.PropertyCondition]::new(
        [System.Windows.Automation.AutomationElement]::ControlTypeProperty, $Type
    )
    $conditions = [System.Windows.Automation.Condition[]] @($nameFilter, $typeFilter)
    $filter = [System.Windows.Automation.AndCondition]::new($conditions)
    $deadline = [Diagnostics.Stopwatch]::StartNew()
    do {
        $root = [System.Windows.Automation.AutomationElement]::FromHandle([IntPtr] $Window)
        $control = $root.FindFirst([System.Windows.Automation.TreeScope]::Descendants, $filter)
        if ($null -ne $control) { return $control }
        Start-Sleep -Milliseconds 200
    } while ($deadline.Elapsed.TotalSeconds -lt 10)
    throw "Windows UI Automation could not find '$Name' ($($Type.ProgrammaticName))."
}

function Invoke-Control([System.Windows.Automation.AutomationElement] $Control) {
    $invoke = $Control.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern)
    $invoke.Invoke()
}

$button = [System.Windows.Automation.ControlType]::Button
$edit = [System.Windows.Automation.ControlType]::Edit
$roles = switch ($Action) {
    'settings' {
        Invoke-Control (Wait-ForControl 'Settings' $button)
        $comboBox = [System.Windows.Automation.ControlType]::ComboBox
        $connection = Wait-ForControl 'Codex connection' $comboBox
        $track = Wait-ForControl 'Update track' $comboBox
        @{
            connection = $connection.Current.ControlType.ProgrammaticName
            track = $track.Current.ControlType.ProgrammaticName
        }
    }
    'workspace' {
        $project = Wait-ForControl 'Open Spectral methods for fluid dynamics' $button
        Invoke-Control $project
        $editor = Wait-ForControl 'Editor content' $edit
        $projectTab = Wait-ForControl 'Spectral methods for fluid dynamics' `
            ([System.Windows.Automation.ControlType]::TabItem)
        $paneEditor = Wait-ForControl 'Hide editor' $button
        @{
            editor = $editor.Current.ControlType.ProgrammaticName
            projectTab = $projectTab.Current.ControlType.ProgrammaticName
            projectTabFocused = $projectTab.Current.HasKeyboardFocus
            paneEditor = $paneEditor.Current.ControlType.ProgrammaticName
        }
    }
    'create' {
        Invoke-Control (Wait-ForControl 'Your Projects' $button)
        $search = Wait-ForControl 'Search projects' $edit
        $create = Wait-ForControl 'New project' $button
        $searchRole = $search.Current.ControlType.ProgrammaticName
        $createRole = $create.Current.ControlType.ProgrammaticName
        Invoke-Control $create
        $editor = Wait-ForControl 'Editor content' $edit
        @{
            search = $searchRole
            create = $createRole
            editor = $editor.Current.ControlType.ProgrammaticName
        }
    }
}

if ($Action -eq 'workspace' -and !$roles.projectTabFocused) {
    throw 'The project tab did not retain keyboard focus.'
}
$roles | ConvertTo-Json
