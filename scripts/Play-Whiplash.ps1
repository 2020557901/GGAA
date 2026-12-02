[CmdletBinding()]
param(
    [string]$Title,
    [ValidateSet('1440', '4k')][string]$Resolution = '4k',
    [ValidateSet('auto', 'off', 'dlaa', 'quality', 'balanced', 'performance')][string]$Dlss = 'auto',
    [ValidateSet('auto', 'off', '0', '2', '3', '4', '5', '6')][string]$FrameGen = 'auto',
    [switch]$Check
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$data = Join-Path $root 'data'
$profile = Join-Path $data 'profile'
$cache = Join-Path $data 'cache'
$stateFile = Join-Path $data 'game-exe.txt'
$settingsFile = Join-Path $data 'victory-settings.txt'
$bindings = Join-Path $data 'pc-controls.ini'
$sampleBindings = Join-Path $root 'pc-controls.example.ini'
$program = Join-Path $root 'bin\whiplash-nvidia.exe'
$core = Join-Path $root 'bin\D3D12\D3D12Core.dll'
$sdk = Join-Path $root 'nvidia-sdk\Streamline\bin\x64'
$inputScript = Join-Path $PSScriptRoot 'Get-PCInputArguments.ps1'
$panelScript = Join-Path $PSScriptRoot 'KeyBindingsPanel.ps1'
$utf8 = New-Object System.Text.UTF8Encoding($false)

function Resolve-GameExecutable([string]$Value) {
    if ([string]::IsNullOrWhiteSpace($Value)) { return $null }
    $path = [Environment]::ExpandEnvironmentVariables($Value.Trim().Trim('"'))
    if (![IO.Path]::IsPathRooted($path)) { $path = Join-Path $root $path }
    if (Test-Path -LiteralPath $path -PathType Container) {
        $path = Join-Path $path 'game_scarlett_master.exe'
    }
    if (!(Test-Path -LiteralPath $path -PathType Leaf)) { return $null }
    if ([IO.Path]::GetFileName($path) -ine 'game_scarlett_master.exe') { return $null }
    return (Get-Item -LiteralPath $path).FullName
}

function Format-WindowsArguments([string[]]$Arguments) {
    # Start-Process expects a single raw command line in Windows PowerShell 5.1.
    # Preserve spaces, quotes and trailing backslashes by the Windows argv rules.
    $quoted = foreach ($value in $Arguments) {
        $escaped = [regex]::Replace($value, '(\\*)"', '$1$1\"')
        $escaped = [regex]::Replace($escaped, '(\\+)$', '$1$1')
        '"' + $escaped + '"'
    }
    return ($quoted -join ' ')
}

$saved = [ordered]@{}
$savedLines = @()
if (Test-Path -LiteralPath $settingsFile -PathType Leaf) {
    $savedLines = @([IO.File]::ReadAllLines($settingsFile, $utf8))
    foreach ($line in $savedLines) {
        if ($line -match '^\s*(VICTORY_MENU_(?:RES|DLSS|FRAMEGEN|FG_TYPE))\s*=\s*(.*?)\s*$') {
            $saved[$Matches[1]] = $Matches[2].ToLowerInvariant()
        }
    }
}

$choice = $Title
$namedTitle = $PSBoundParameters.ContainsKey('Title')
$titleSource = if ($namedTitle) { 'argument' } else { 'none' }
if (!$namedTitle -and ![string]::IsNullOrWhiteSpace($env:VICTORY_TITLE)) {
    $choice = $env:VICTORY_TITLE
    $namedTitle = $true
    $titleSource = 'environment'
}
if (!$namedTitle -and (Test-Path -LiteralPath $stateFile -PathType Leaf)) {
    $choice = [IO.File]::ReadAllText($stateFile, $utf8)
    $titleSource = 'saved'
}
$game = Resolve-GameExecutable $choice

$srFiles = @('sl.interposer.dll', 'sl.common.dll', 'sl.dlss.dll', 'nvngx_dlss.dll')
$fgFiles = @('sl.dlss_g.dll', 'sl.reflex.dll', 'sl.pcl.dll', 'nvngx_dlssg.dll')
$missingSR = @($srFiles | Where-Object { !(Test-Path -LiteralPath (Join-Path $sdk $_) -PathType Leaf) })
$missingFG = @($fgFiles | Where-Object { !(Test-Path -LiteralPath (Join-Path $sdk $_) -PathType Leaf) })
$menuOverrides = [ordered]@{}
$res = $Resolution
if (!$PSBoundParameters.ContainsKey('Resolution') -and $saved['VICTORY_MENU_RES'] -in @('1440','4k')) {
    $res = $saved['VICTORY_MENU_RES']
}
if ($PSBoundParameters.ContainsKey('Resolution')) { $menuOverrides['VICTORY_MENU_RES'] = $res }
$upscale = if ($Dlss -eq 'auto') { 'quality' } else { $Dlss }
if (!$PSBoundParameters.ContainsKey('Dlss') -and $saved['VICTORY_MENU_DLSS'] -in @('off','dlaa','quality','balanced','performance')) {
    $upscale = $saved['VICTORY_MENU_DLSS']
}
if ($missingSR.Count) { $upscale = 'off' }
if ($PSBoundParameters.ContainsKey('Dlss') -or ($missingSR.Count -and $saved.Contains('VICTORY_MENU_DLSS'))) {
    $menuOverrides['VICTORY_MENU_DLSS'] = $upscale
}
$frames = if ($FrameGen -eq 'auto') { '4' } elseif ($FrameGen -eq 'off') { '0' } else { $FrameGen }
if (!$PSBoundParameters.ContainsKey('FrameGen') -and $saved['VICTORY_MENU_FRAMEGEN'] -in @('0','1','2','3','4','5','6')) {
    $frames = $saved['VICTORY_MENU_FRAMEGEN']
    if ($frames -eq '1') { $frames = '2' }
}
if ($upscale -eq 'off' -or $missingFG.Count) { $frames = '0' }
if ($PSBoundParameters.ContainsKey('FrameGen') -or ($frames -eq '0' -and $saved.Contains('VICTORY_MENU_FRAMEGEN'))) {
    $menuOverrides['VICTORY_MENU_FRAMEGEN'] = $frames
}
if ($saved.Contains('VICTORY_MENU_FG_TYPE') -and $saved['VICTORY_MENU_FG_TYPE'] -ne 'dlss') {
    $menuOverrides['VICTORY_MENU_FG_TYPE'] = 'dlss'
}

$settings = [ordered]@{
    VICTORY_MOUSE_CAPTURE = '1'
    VICTORY_IME_ENGLISH = '1'
    VICTORY_SERIES_X_DLSS = '1'
    VICTORY_MFG_UNLOCKER = '0'
    VICTORY_VEHICLE_AUTO_CENTER = '1'
    VICTORY_PRECOMPILED_RASTER = '1'
    VICTORY_SMALL_UAV_EAGER = '1'
    VICTORY_MERGED_FIXES = '1'
    VICTORY_WATER_TILE_FIX = '1'
    VICTORY_TEXBACK_RENDER_XOR = '1'
    VICTORY_LDS_MESH_FREE = '1'
    VICTORY_LDS_BOUNDS_EXEMPT = '38a65783327c30b6,60c4f9d76c3aed89,3eed5349508763fb,25c0eac2493ca478,f8425d3c03df62a0,44679bc29abcf17a,d603b4c3b6505026,3931481a3e2ff49f,7031554d409c394f,e72489e94f2e167a,e52a6557e730c889,c41ee78453b1eed8,fcbb2e25040a325b,24a83bd1f400880f,6b1ec09dad51d662,95efe597345a9e17,e45172602f6280b6,0709e8356abd9082,e4576c6eca0f8ce3,6831220e1ed5878f,433e7b2c5496ceea,7de0f9db96ddd295,3d65925d7cd4a39a,7ae4af7c4309b836,e4a7e088c7780ce8'
    VICTORY_BVH_MISS = '1'
    VICTORY_DYNAMIC_SLOTS = '393216'
    VICTORY_REFLEX = 'boost'
    VICTORY_FIRST_TEXTURE_UPLOAD = '1'
    VICTORY_EVICT_UNMAPPED_TEXTURES = '1'
    VICTORY_WATER_RESOLVE_TWO_SIDED = '1'
    VICTORY_BICYCLE_CLASSIC = '1'
    VICTORY_PHONE_HUD = '1'
    VICTORY_PC_BOAT_AUTO_DRIVE = '1'
    VICTORY_TEXTURE_ROOM_PERCENT = '95'
    VICTORY_TEXTURE_IDLE_RECLAIM = '1'
    VICTORY_CARD_STEPS_LEARN = '0'
    VICTORY_SUBMIT_SPLIT = '0'
    VICTORY_GUARD_BATCH = '0'
    VICTORY_FLIGHT_JOIN_IN_PLACE = '0'
    VICTORY_PSO_WAKE_ONE = '1'
    VICTORY_TEXTURE_TILE_BUDGET_REUSE = '1'
    VICTORY_HEAP_WINDOWS_USED = '1'
    VICTORY_FRONT_FAST = '0'
    VICTORY_HEAP_RANGE_PARTITIONS = '1'
    VICTORY_JOURNAL_RANGE_FAST = '1'
    VICTORY_PIPELINE_BOOK = '1'
    VICTORY_PROMPT_KEYS_SAFE = '1'
    VICTORY_PHONE_WHEEL_CONTEXT = '1'
    VICTORY_PHONE_DIRECT_APP = '1'
    VICTORY_REFRESH_LIGHT_TIMING = '1'
    VICTORY_KEY_PANEL_DRIVING_HELP = '1'
    VICTORY_CONTEXT_TRIGGER_CAPS = '1'
    VICTORY_SCOPED_WRITES = '0'
    VICTORY_SEND_REUSE = '1'
    VICTORY_SEND_PARALLEL = '0'
    VICTORY_CARD_STEPS_LEARN_BYTES = '0'
    VICTORY_WARMUP_RESTART = '0'
    VICTORY_PAIRED_ONLY = '0a5ecfee6b79e13b,71883e40620a567a,55679a0547649d0b,89d08e561897d4e5,21f7ad7863620328,7c9a6a83826cdfac,5dc3b25986622949,6f225b641c5b0708,b22a16a178976e1b,11276d0c8bbe180a,7168dd781ca7efb9,d2b169b82f67ec5b,a10179ab7eda0dc3,049459e0c78e0d50,6871d6e4b3ac9a10'
    VICTORY_ASYNC_SUBMIT = '1'
    VICTORY_WC_NO_BACK = '1'
    VICTORY_NAN_GUARD = '0'
    VICTORY_AMBIENT = '0.8'
    VICTORY_AMBIENT_SPECULAR = '1'
    VICTORY_AMBIENT_AIR = '1.5'
    VICTORY_LEAVE_OUT = '02384a60fda6f2d0,731a39171b568298'
    VICTORY_FULLSCREEN = '1'
    VICTORY_ASSET_PIPELINES = '0'
}
$settings['VICTORY_LOG'] = 'warn,victory_hle::mousehook=info,victory_hle::modules::pc_gameinput=info,victory_gpu::host=info,victory_gpu::frame_times=info,victory_gpu::streamline=info,victory_hle::modules::fidelityfx=info'

$missing = @(
    foreach ($required in @($program, $panelScript, $inputScript)) {
        if (!(Test-Path -LiteralPath $required -PathType Leaf)) { $required }
    }
    if (!(Test-Path -LiteralPath $bindings -PathType Leaf) -and !(Test-Path -LiteralPath $sampleBindings -PathType Leaf)) {
        $sampleBindings
    }
)
if (!$Check) {
    if ($missing.Count) { throw "The package is incomplete: $($missing -join ', ')" }
    if (!$game -and $namedTitle) { throw 'Specify the game_scarlett_master.exe file or the folder containing it.' }
    if (!$game) {
        Add-Type -AssemblyName System.Windows.Forms
        $picker = New-Object System.Windows.Forms.OpenFileDialog
        try {
            $picker.Title = 'Select your game_scarlett_master.exe'
            $picker.Filter = 'Whiplash title executable (game_scarlett_master.exe)|game_scarlett_master.exe'
            $picker.CheckFileExists = $true
            if ($picker.ShowDialog() -ne [System.Windows.Forms.DialogResult]::OK) { return }
            $game = Resolve-GameExecutable $picker.FileName
            if (!$game) { throw 'Select the game_scarlett_master.exe file from your own title folder.' }
        } finally {
            $picker.Dispose()
        }
    }
}

$arguments = @('play')
if ($game) { $arguments += $game }
$arguments += @('--res', $res, '--dlss', $upscale, '--fg-type', 'dlss', '--fps', '1000')
if ($frames -eq '0') { $arguments += '--no-framegen-ready' } else { $arguments += @('--framegen', $frames) }
if (Test-Path -LiteralPath $inputScript -PathType Leaf) {
    $arguments += @(& $inputScript -BindingsPath $bindings -PCProfile | ForEach-Object { $_.Trim('"') })
}
foreach ($option in $settings.GetEnumerator()) { $arguments += @('--set', ('{0}={1}' -f $option.Key,$option.Value)) }

if ($Check) {
    [ordered]@{
        Ready = [bool]$game -and !$missing.Count
        Program = $program
        Title = $game
        TitleSource = $titleSource
        TitleIssue = $(if (!$game) { 'Supply the game_scarlett_master.exe file or the folder containing it.' })
        MissingRequired = $missing
        Data = $data
        Profile = $profile
        Cache = $cache
        D3D12CorePresent = (Test-Path -LiteralPath $core -PathType Leaf)
        Streamline = $sdk
        MissingDlss = $missingSR
        MissingFrameGeneration = $missingFG
        Resolution = $res
        Dlss = $upscale
        FrameGen = [int]$frames
        MfgUnlocker = $false
        KeyEditor = 'F9'
        PairedShaderCount = ($settings.VICTORY_PAIRED_ONLY -split ',').Count
        Arguments = $arguments
        CommandLine = Format-WindowsArguments $arguments
    } | ConvertTo-Json -Depth 4
    exit 0
}

$running = Get-Process -Name 'whiplash-nvidia', 'victory' -ErrorAction SilentlyContinue | Select-Object -First 1
if ($running) { throw "Close the existing Whiplash or VIctory process before starting this package (PID $($running.Id))." }
New-Item -ItemType Directory -Path $data -Force | Out-Null
if (!(Test-Path -LiteralPath $bindings -PathType Leaf)) {
    Copy-Item -LiteralPath $sampleBindings -Destination $bindings
}
if ($menuOverrides.Count) {
    $kept = @($savedLines | Where-Object {
        $_ -notmatch '^\s*(VICTORY_MENU_[A-Z0-9_]+)\s*=' -or !$menuOverrides.Contains($Matches[1])
    })
    $newLines = @($menuOverrides.GetEnumerator() | ForEach-Object { '{0}={1}' -f $_.Key,$_.Value })
    [IO.File]::WriteAllLines($settingsFile, [string[]]($kept + $newLines), $utf8)
}

$env:VICTORY_HOME = $data
$env:VICTORY_DATA_DIR = $profile
$env:VICTORY_CACHE_DIR = $cache
$env:VICTORY_GAME_DIR = Split-Path -Parent $game
$env:VICTORY_STREAMLINE_DIR = $sdk
$env:VICTORY_MFG_UNLOCKER_DLL = $null
$stamp = Get-Date -Format 'yyyyMMdd-HHmmss-fff'
$start = @{
    FilePath = $program
    ArgumentList = Format-WindowsArguments $arguments
    WorkingDirectory = $root
    WindowStyle = 'Hidden'
    PassThru = $true
    RedirectStandardOutput = (Join-Path $data "start-$stamp.log")
    RedirectStandardError = (Join-Path $data "start-$stamp-errors.log")
}
$process = Start-Process @start
[IO.File]::WriteAllText($stateFile, $game + [Environment]::NewLine, $utf8)
Write-Output "Whiplash started (PID $($process.Id)). Logs and profile are in $data"
