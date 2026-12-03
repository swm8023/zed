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
$runtime = Join-Path $build 'windows'
$code = Join-Path $runtime 'Code.exe'

foreach ($component in $web, $runtime) {
    $componentSource = Get-Content -LiteralPath (Join-Path $component 'source-commit.txt') -Raw
    if ($componentSource.Trim() -cne $SourceCommit) { throw "Zed build output at $component has a different source commit." }
}

$grammarFiles = foreach ($grammar in (Import-PowerShellDataFile -LiteralPath (Join-Path $PSScriptRoot 'grammars.psd1')).Grammars) {
    Join-Path $web "grammars/$($grammar.Name).wasm"
    Join-Path $web "grammars/$($grammar.Name).wasm.br"
}

foreach ($path in (@(
    $code
    (Join-Path $runtime 'bin/zed.exe')
    (Join-Path $runtime 'amd_ags_x64.dll')
    (Join-Path $runtime 'conpty.dll')
    (Join-Path $runtime 'x64/OpenConsole.exe')
    (Join-Path $web 'index.html')
    (Join-Path $web 'wheelmaker.html')
    (Join-Path $web 'workspace_state.js')
    (Join-Path $web 'zed_web_workspace.js')
    (Join-Path $web 'zed_web_workspace_bg.wasm')
    (Join-Path $web 'zed_web_workspace_bg.wasm.br')
    (Join-Path $web 'bundle.version')
    (Join-Path $web 'profile.version')
    (Join-Path $web 'appearance-licenses.txt')
) + $grammarFiles)) {
    $file = Get-Item -LiteralPath $path
    if ($file.PSIsContainer -or $file.Length -eq 0) { throw "Expected a nonempty build output at $path." }
}

function Invoke-ZedServer([string[]]$Arguments) {
    $start = [Diagnostics.ProcessStartInfo]::new($code)
    $start.WorkingDirectory = $runtime
    $start.UseShellExecute = $false
    $start.CreateNoWindow = $true
    $start.RedirectStandardInput = $true
    $start.RedirectStandardOutput = $true
    $start.RedirectStandardError = $true
    $start.Environment['ZED_REMOTE_SERVER_DATA_DIR'] = Join-Path $build 'smoke-data'
    $start.ArgumentList.Add('--server')
    foreach ($argument in $Arguments) { $start.ArgumentList.Add($argument) }
    $process = [Diagnostics.Process]::Start($start)
    try {
        $output = $process.StandardOutput.ReadToEndAsync()
        $diagnostics = $process.StandardError.ReadToEndAsync()
        $process.StandardInput.Close()
        if (-not $process.WaitForExit(45000)) {
            $process.Kill($true)
            throw 'The Zed server smoke check timed out.'
        }
        if ($process.ExitCode -ne 0) { throw "The Zed server smoke check failed ($($process.ExitCode))." }
        $diagnostics.GetAwaiter().GetResult() | Out-Null
        return $output.GetAwaiter().GetResult()
    } finally {
        $process.Dispose()
    }
}

if ((Invoke-ZedServer @('web', '--help')) -notmatch '--workspace-root') {
    throw 'Code.exe is missing the managed Web workspace command.'
}
if ((ConvertFrom-Json -InputObject (Invoke-ZedServer @('web-profile')) -AsHashtable) -isnot [System.Collections.IDictionary]) {
    throw 'Code.exe did not return a Web appearance profile.'
}

$release = (New-Item -ItemType Directory -Path (Join-Path $build 'release')).FullName
$webArchive = Join-Path $release 'zed-web.zip'
$windowsArchive = Join-Path $release 'zed-windows-x64.zip'
function Write-ZedArchive($Directory, $Destination, [switch]$Web) {
    $archive = [IO.Compression.ZipFile]::Open($Destination, [IO.Compression.ZipArchiveMode]::Create)
    try {
        foreach ($file in Get-ChildItem -LiteralPath $Directory -File -Recurse) {
            $entry = [IO.Path]::GetRelativePath($Directory, $file.FullName).Replace('\', '/')
            if ($entry -eq 'source-commit.txt' -or ($Web -and $entry.StartsWith('builtin-themes/'))) { continue }
            [IO.Compression.ZipFileExtensions]::CreateEntryFromFile($archive, $file.FullName, $entry) | Out-Null
        }
    } finally {
        $archive.Dispose()
    }
}
Write-ZedArchive $web $webArchive -Web
Write-ZedArchive $runtime $windowsArchive

$artifacts = foreach ($path in $webArchive, $windowsArchive) {
    $file = Get-Item -LiteralPath $path
    [ordered]@{
        name = $file.Name
        size = $file.Length
        sha256 = (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash.ToLowerInvariant()
    }
}

[ordered]@{
    schemaVersion = 2
    sourceCommit = $SourceCommit
    artifacts = @($artifacts)
} | ConvertTo-Json -Depth 3 | Set-Content -LiteralPath (Join-Path $release 'manifest.json') -Encoding utf8NoBOM
