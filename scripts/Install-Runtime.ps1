# Optional runtime installation into this copy of Whiplash. Downloads the
# official vendor archive and keeps the accompanying vendor license files.
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [ValidateSet('D3D12', 'NVIDIA')]
    [string]$Runtime,
    [switch]$Plan
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$root = Split-Path -Parent $PSScriptRoot
$nvidia = $Runtime -eq 'NVIDIA'

if ($nvidia) {
    $version = '2.14.16'
    $description = 'NVIDIA Streamline with DLSS and DLSS Frame Generation'
    $uri = 'https://github.com/NVIDIA-RTX/Streamline/releases/download/v2.14.16/streamline-sdk-v2.14.16.zip'
    $archiveHash = '32041E51DB0CAB709A271B72A352281B690C2ABBD669A827809401A5DD23956B'
    $downloadSize = '263 MB'
    $publisher = 'NVIDIA Corporation'
    $licenseDir = Join-Path $root 'nvidia-sdk\Streamline'
    $bin = Join-Path $licenseDir 'bin\x64'
    $dlls = @('sl.interposer.dll', 'sl.common.dll', 'sl.dlss.dll', 'sl.dlss_g.dll',
        'sl.reflex.dll', 'sl.pcl.dll', 'nvngx_dlss.dll', 'nvngx_dlssg.dll')
} else {
    $version = '1.618.3'
    $description = 'Microsoft Direct3D 12 Agility SDK'
    $uri = 'https://api.nuget.org/v3-flatcontainer/microsoft.direct3d.d3d12/1.618.3/microsoft.direct3d.d3d12.1.618.3.nupkg'
    $archiveHash = '799981B3569EAE3A08468891FD4A0B027907B262A75A5CC3F48D621EE68A21DB'
    $downloadSize = 'about 33 MiB'
    $publisher = 'Microsoft Corporation'
    $bin = Join-Path $root 'bin\D3D12'
    $licenseDir = $bin
    $dlls = @('D3D12Core.dll')
}

Write-Host "$description $version ($downloadSize)"
Write-Host "Source $uri"
Write-Host "Install location $bin"
if ($Plan) { return }

function Export-Entry($Archive, [string]$EntryName, [string]$Destination) {
    $entry = $Archive.GetEntry($EntryName)
    if ($null -eq $entry) { throw "The archive is missing $EntryName." }
    [IO.Compression.ZipFileExtensions]::ExtractToFile($entry, $Destination, $false)
}

Add-Type -AssemblyName System.IO.Compression.FileSystem
[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
$work = Join-Path ([IO.Path]::GetTempPath()) ('Whiplash-Runtime-' + [guid]::NewGuid().ToString('N'))
[void][IO.Directory]::CreateDirectory($work)
try {
    $download = Join-Path $work 'vendor.zip'
    if (Get-Command curl.exe -CommandType Application -ErrorAction SilentlyContinue) {
        & curl.exe --location --fail --silent --show-error --progress-bar --output $download $uri
        if ($LASTEXITCODE -ne 0) { throw 'The download failed. Please run the setup again.' }
    } else {
        Invoke-WebRequest -Uri $uri -OutFile $download -UseBasicParsing
    }
    if ((Get-FileHash -LiteralPath $download -Algorithm SHA256).Hash -ne $archiveHash) {
        throw 'The downloaded archive failed its SHA-256 check.'
    }

    $archive = [IO.Compression.ZipFile]::OpenRead($download)
    $notices = @()
    try {
        $entryFolder = 'build/native/bin/x64/'
        $licenseEntry = 'LICENSE.txt'
        if ($nvidia) {
            $interposer = $archive.Entries | Where-Object { $_.FullName -match '(^|/)bin/x64/sl\.interposer\.dll$' } | Select-Object -First 1
            if ($null -eq $interposer) { throw 'The release archive is missing the x64 Streamline binaries.' }
            $entryFolder = $interposer.FullName.Substring(0, $interposer.FullName.LastIndexOf('/') + 1)
            $licenseEntry = $entryFolder.Substring(0, $entryFolder.Length - 'bin/x64/'.Length) + 'license.txt'
            foreach ($entry in $archive.Entries) {
                if ($entry.FullName -eq "$entryFolder$($entry.Name)" -and $entry.Name -match '^[A-Za-z0-9_.-]+\.license\.txt$') {
                    Export-Entry $archive $entry.FullName (Join-Path $work $entry.Name)
                    $notices += $entry.Name
                }
            }
            if ('nvngx_dlss.license.txt' -notin $notices) { throw 'The release archive is missing the DLSS license.' }
        }
        Export-Entry $archive $licenseEntry (Join-Path $work 'license.txt')
        foreach ($name in $dlls) {
            $file = Join-Path $work $name
            Export-Entry $archive "$entryFolder$name" $file
            $sig = Get-AuthenticodeSignature -LiteralPath $file
            if ($sig.Status -ne 'Valid' -or $sig.SignerCertificate.Subject -notlike "CN=$publisher,*") {
                throw "$name did not pass the signature check for $publisher."
            }
        }
    } finally {
        $archive.Dispose()
    }

    [void][IO.Directory]::CreateDirectory($bin)
    [IO.File]::WriteAllBytes((Join-Path $licenseDir 'license.txt'), [IO.File]::ReadAllBytes((Join-Path $work 'license.txt')))
    foreach ($name in ($notices + $dlls)) {
        [IO.File]::WriteAllBytes((Join-Path $bin $name), [IO.File]::ReadAllBytes((Join-Path $work $name)))
    }
    Write-Host 'Installed. Start Whiplash again to use the runtime.'
} finally {
    Get-ChildItem -LiteralPath $work -File | Remove-Item -Force -ErrorAction SilentlyContinue
    Remove-Item -LiteralPath $work -Force -ErrorAction SilentlyContinue
}
