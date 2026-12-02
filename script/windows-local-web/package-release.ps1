[CmdletBinding()]
param(
    [Parameter(Mandatory)]
    [string]$BuildDirectory,

    [Parameter(Mandatory)]
    [ValidatePattern('\A[0-9a-f]{40}\z')]
    [string]$SourceCommit
)

$ErrorActionPreference = 'Stop'
$build = (Resolve-Path -LiteralPath $BuildDirectory).Path
$web = Join-Path $build 'web'
$remoteServer = Join-Path $build 'cargo/release-fast/code-server.exe'

foreach ($path in @(
    $remoteServer
    (Join-Path $web 'index.html')
    (Join-Path $web 'wheelmaker.html')
    (Join-Path $web 'workspace_state.js')
    (Join-Path $web 'zed_web_workspace.js')
    (Join-Path $web 'zed_web_workspace_bg.wasm')
    (Join-Path $web 'zed_web_workspace_bg.wasm.br')
    (Join-Path $web 'bundle.version')
    (Join-Path $web 'profile.version')
    (Join-Path $web 'appearance-licenses.txt')
)) {
    $file = Get-Item -LiteralPath $path
    if ($file.PSIsContainer -or $file.Length -eq 0) { throw "Expected a nonempty build output at $path." }
}

$remoteHelp = & $remoteServer web --help
if ($LASTEXITCODE -or ($remoteHelp -join "`n") -notmatch '--workspace-root') {
    throw 'The Windows remote-server is missing the managed Web workspace command.'
}
$profileHelp = & $remoteServer web-profile --help
if ($LASTEXITCODE -or ($profileHelp -join "`n") -notmatch 'Usage:.*web-profile') {
    throw 'The Windows remote-server is missing the Web appearance exporter.'
}

$release = (New-Item -ItemType Directory -Path (Join-Path $build 'release')).FullName
$webArchive = Join-Path $release 'zed-web.zip'
# WheelMaker's release manifest identifies the server by this asset name.
$remoteExecutable = Join-Path $release 'remote-server.exe'
$archive = [IO.Compression.ZipFile]::Open($webArchive, [IO.Compression.ZipArchiveMode]::Create)
try {
    foreach ($file in Get-ChildItem -LiteralPath $web -File -Recurse) {
        $entry = [IO.Path]::GetRelativePath($web, $file.FullName).Replace('\', '/')
        if (-not $entry.StartsWith('builtin-themes/')) {
            [IO.Compression.ZipFileExtensions]::CreateEntryFromFile($archive, $file.FullName, $entry) | Out-Null
        }
    }
} finally {
    $archive.Dispose()
}
Copy-Item -LiteralPath $remoteServer -Destination $remoteExecutable

$artifacts = foreach ($path in $webArchive, $remoteExecutable) {
    $file = Get-Item -LiteralPath $path
    [ordered]@{
        name = $file.Name
        size = $file.Length
        sha256 = (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash.ToLowerInvariant()
    }
}

[ordered]@{
    schemaVersion = 1
    sourceCommit = $SourceCommit
    artifacts = @($artifacts)
} | ConvertTo-Json -Depth 3 | Set-Content -LiteralPath (Join-Path $release 'manifest.json') -Encoding utf8NoBOM
