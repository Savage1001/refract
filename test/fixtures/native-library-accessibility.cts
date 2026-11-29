import assert = require('node:assert/strict');
import childProcess = require('node:child_process');

const handle = Number(process.argv[2]);
assert.ok(Number.isSafeInteger(handle) && handle > 0, 'Expected the hosted native window handle');

const output = childProcess.execFileSync('powershell.exe', ['-NoProfile', '-NonInteractive', '-Command', `
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes

function Wait-ForControl([string] $Name) {
    $filter = [System.Windows.Automation.PropertyCondition]::new(
        [System.Windows.Automation.AutomationElement]::NameProperty, $Name
    )
    $deadline = [Diagnostics.Stopwatch]::StartNew()
    do {
        $root = [System.Windows.Automation.AutomationElement]::FromHandle([IntPtr] ${handle})
        $control = $root.FindFirst([System.Windows.Automation.TreeScope]::Descendants, $filter)
        if ($null -ne $control) { return $control }
        Start-Sleep -Milliseconds 200
    } while ($deadline.Elapsed.TotalSeconds -lt 10)
    throw "Windows UI Automation could not find '$Name'."
}

$search = Wait-ForControl 'Search projects'
$create = Wait-ForControl 'New project'
$searchRole = $search.Current.ControlType.ProgrammaticName
$createRole = $create.Current.ControlType.ProgrammaticName
$invoke = $create.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern)
$invoke.Invoke()
$editor = Wait-ForControl 'Editor content'

@{
    search = $searchRole
    create = $createRole
    editor = $editor.Current.ControlType.ProgrammaticName
} | ConvertTo-Json -Compress
`], { encoding: 'utf8', timeout: 45_000, windowsHide: true });

const roles: unknown = JSON.parse(output);
assert.deepEqual(roles, {
    search: 'ControlType.Edit',
    create: 'ControlType.Button',
    editor: 'ControlType.Edit'
});
console.log(JSON.stringify(roles, null, 2));
