import assert = require('node:assert/strict');
import childProcess = require('node:child_process');

const handle = Number(process.argv[2]);
assert.ok(Number.isSafeInteger(handle) && handle > 0, 'Expected the hosted Refract window handle');
const action = process.argv[3] ?? 'create';
assert.ok(action === 'create' || action === 'settings' || action === 'workspace', 'Expected a supported desktop action');

const output = childProcess.execFileSync('powershell.exe', ['-NoProfile', '-NonInteractive', '-Command', `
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
        $root = [System.Windows.Automation.AutomationElement]::FromHandle([IntPtr] ${handle})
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
$roles = switch ('${action}') {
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
        $projectName = Wait-ForControl 'Spectral methods for fluid dynamics' $button
        @{
            editor = $editor.Current.ControlType.ProgrammaticName
            projectName = $projectName.Current.ControlType.ProgrammaticName
            projectNameFocused = $projectName.Current.HasKeyboardFocus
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
$roles | ConvertTo-Json -Compress
`], { encoding: 'utf8', timeout: 45_000, windowsHide: true });

const roles: unknown = JSON.parse(output);
const expected = {
    create: { search: 'ControlType.Edit', create: 'ControlType.Button', editor: 'ControlType.Edit' },
    settings: { connection: 'ControlType.ComboBox', track: 'ControlType.ComboBox' },
    workspace: { editor: 'ControlType.Edit', projectName: 'ControlType.Button', projectNameFocused: true }
} satisfies Record<typeof action, Record<string, string | boolean>>;
assert.deepEqual(roles, expected[action]);
console.log(JSON.stringify(roles, null, 2));
