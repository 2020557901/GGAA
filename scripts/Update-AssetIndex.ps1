param(
    [string]$Python,
    [switch]$Help
)

$ErrorActionPreference = 'Stop'
if ($Help) {
    Write-Output 'Rebuilds the shader archive index for this PC. Uses data/game-exe.txt and data/cache/pipelines/known-shaders.bin.'
    Write-Output 'Play once to record a local pipeline book, then close the game. Run this script with Python 3.8 or later installed.'
    Write-Output 'Pass -Python with the full path to python.exe to select an interpreter.'
    exit 0
}

$package = Split-Path -Parent $PSScriptRoot
$data = Join-Path $package 'data'
$titleRecord = Join-Path $data 'game-exe.txt'
if (!(Test-Path -LiteralPath $titleRecord -PathType Leaf)) {
    throw 'No saved game location. Select your game executable in the launcher first.'
}
$title = [Environment]::ExpandEnvironmentVariables(
    [IO.File]::ReadAllText($titleRecord).Trim().Trim('"')
)
if (!$title) {
    throw 'The saved game location is empty. Select your game executable in the launcher again.'
}
if (![IO.Path]::IsPathRooted($title)) {
    $title = Join-Path $package $title
}
if (!(Test-Path -LiteralPath $title -PathType Leaf)) {
    throw "The saved game executable was not found at $title"
}

$archive = Join-Path (Split-Path -Parent $title) 'shaders.rpf'
if (!(Test-Path -LiteralPath $archive -PathType Leaf)) {
    throw "No shaders.rpf beside the selected game executable at $title"
}
$book = Join-Path $data 'cache\pipelines\known-shaders.bin'
if (!(Test-Path -LiteralPath $book -PathType Leaf) -or (Get-Item -LiteralPath $book).Length -eq 0) {
    throw 'The local shader book is empty. Play with this package once and close the game before indexing.'
}

$pythonArgs = @()
if ($Python) {
    $pythonExe = (Get-Command -Name $Python -CommandType Application).Source
} else {
    $pythonLauncher = Get-Command -Name 'py.exe' -CommandType Application -ErrorAction SilentlyContinue
    if ($pythonLauncher) {
        $pythonExe = $pythonLauncher.Source
        $pythonArgs = @('-3')
    } else {
        $installedPython = Get-Command -Name 'python.exe' -CommandType Application -ErrorAction SilentlyContinue
        if (!$installedPython -or $installedPython.Source -like '*\Microsoft\WindowsApps\python.exe') {
            throw 'Python 3.8 or later is required. Install Python or use -Python with its executable path.'
        }
        $pythonExe = $installedPython.Source
    }
}

$generator = Join-Path $PSScriptRoot 'index_shader_archive.py'
$index = Join-Path $data 'shader-archive.ranges'
& $pythonExe @pythonArgs '-c' 'import sys; raise SystemExit(int(sys.version_info < (3, 8)))'
if ($LASTEXITCODE -ne 0) {
    throw 'Python 3.8 or later could not start. Check the installation or use -Python with its executable path.'
}
& $pythonExe @pythonArgs $generator $archive $book $index
if ($LASTEXITCODE -ne 0) {
    throw 'Index creation failed. The launcher can still run with the local pipeline book.'
}
Write-Output "Updated the local archive index at $index"
