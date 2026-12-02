param(
    [Parameter(Mandatory = $true)][string]$BindingsPath,
    [switch]$PCProfile
)

$arguments = @(
    '--set', 'VICTORY_MNK=1',
    '--set', ('"VICTORY_MNK_BINDINGS=' + [IO.Path]::GetFullPath($BindingsPath) + '"'),
    '--set', 'VICTORY_PROMPTS=keys',
    '--set', 'VICTORY_NATIVE_MOUSE=1'
)
if ($PCProfile) {
    $arguments += @(
        '--set', 'VICTORY_PC_INPUT=1',
        '--set', ('"VICTORY_KEY_PANEL=' + (Join-Path $PSScriptRoot 'KeyBindingsPanel.ps1') + '"'),
        '--set', 'VICTORY_MOUSE_SENS=0.0012'
    )
    $settings = Join-Path $PSScriptRoot 'victory-settings.txt'
    if (Test-Path -LiteralPath $settings -PathType Leaf) {
        foreach ($line in Get-Content -LiteralPath $settings) {
            if ($line -match '^(VICTORY_(?:IME_ENGLISH|MOUSE_CAPTURE))=([01]?)$') {
                $value = if ($Matches[2] -eq '1') { '1' } else { '0' }
                $arguments += @('--set', "$($Matches[1])=$value")
            }
        }
    }
}
$arguments
