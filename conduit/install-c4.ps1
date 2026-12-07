#Requires -Version 5.1

[CmdletBinding()]
param(
    [string]$BinDir = "",
    [string]$Version = "",
    [string]$Target = "",
    [switch]$PrintTarget,
    [Alias("h")]
    [switch]$Help
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest
$ProgressPreference = "SilentlyContinue"
if ($PSVersionTable.PSVersion.Major -lt 6) {
    [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
}

$Repo = "world-in-progress/c-two"

if ($Help) {
    Get-Help -Name $PSCommandPath -Full
    exit 0
}

# A Windows PE cannot execute on Unix hosts, so the downloaded binary is only
# run as a smoke check where the installed exe can actually run.
$isUnixHost = $PSVersionTable.ContainsKey("Platform") -and $PSVersionTable["Platform"] -eq "Unix"

function Fail([string]$Message) {
    [Console]::Error.WriteLine("c4 installer: $Message")
    exit 1
}

if (-not $Version) { $Version = if ($env:C4_VERSION) { $env:C4_VERSION } else { "latest" } }
if (-not $Target) { $Target = if ($env:C4_TARGET) { $env:C4_TARGET } else { "" } }
if (-not $BinDir) { $BinDir = if ($env:C4_INSTALL_DIR) { $env:C4_INSTALL_DIR } else { "" } }

function Get-DetectedTarget {
    $os = if ($env:C4_INSTALLER_OS) { $env:C4_INSTALLER_OS.ToLowerInvariant() } else { "windows" }
    $arch = if ($env:C4_INSTALLER_ARCH) { $env:C4_INSTALLER_ARCH.ToLowerInvariant() } elseif ($isUnixHost) {
        [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString().ToLowerInvariant()
    } else {
        # Older .NET reports the emulated CPU even through OSArchitecture.
        if (-not ("C4Installer.NativeSystem" -as [type])) {
            Add-Type -Namespace C4Installer -Name NativeSystem -MemberDefinition @'
[System.Runtime.InteropServices.DllImport("kernel32.dll", SetLastError = true)]
public static extern bool IsWow64Process2(System.IntPtr process, out ushort processMachine, out ushort nativeMachine);
'@
        }
        [System.UInt16]$processMachine = 0
        [System.UInt16]$nativeMachine = 0
        if (-not [C4Installer.NativeSystem]::IsWow64Process2([IntPtr](-1), [ref]$processMachine, [ref]$nativeMachine)) {
            Fail "cannot determine native CPU architecture: Win32 error $([System.Runtime.InteropServices.Marshal]::GetLastWin32Error())"
        }
        switch ($nativeMachine) {
            0x8664 { "x86_64" }
            0xAA64 { "aarch64" }
            default { Fail "unsupported CPU architecture: $nativeMachine" }
        }
    }
    switch ($arch) {
        "x64" { $arch = "x86_64" }
        "amd64" { $arch = "x86_64" }
        "x86_64" { $arch = "x86_64" }
        "arm64" { $arch = "aarch64" }
        "aarch64" { $arch = "aarch64" }
        default { Fail "unsupported CPU architecture: $arch" }
    }
    switch ($os) {
        "windows" { return "$arch-pc-windows-msvc" }
        default { Fail "unsupported operating system: $os" }
    }
}

if (-not $Target) { $Target = Get-DetectedTarget }
if ($PrintTarget) {
    Write-Output $Target
    exit 0
}

function Test-GitHubApiOrigin([string]$Url) {
    try {
        $uri = [Uri]$Url
        return $uri.Scheme -ceq "https" -and $uri.Host -ceq "api.github.com" -and $uri.IsDefaultPort
    } catch {
        return $false
    }
}

function Get-NextLinkUrl($Headers) {
    if ($null -eq $Headers) { return $null }
    $raw = $Headers['Link']
    if ($null -eq $raw) { return $null }
    $combined = (@($raw) -join ",")
    foreach ($segment in $combined.Split(",")) {
        if ($segment -match ';\s*rel="?next"?(?:\s*;|$)' -and $segment -match '<([^>]+)>') {
            return $Matches[1]
        }
    }
    return $null
}

function Resolve-ReleaseTarget {
    if ($env:C4_RELEASE_BASE_URL) {
        return [pscustomobject]@{
            BaseUrl = $env:C4_RELEASE_BASE_URL.TrimEnd("/")
            ExpectedVersion = ""
        }
    }
    if ($Version -ceq "latest") {
        $pageUrl = if ($env:C4_RELEASES_API_URL) {
            $env:C4_RELEASES_API_URL
        } else {
            "https://api.github.com/repos/$Repo/releases?per_page=100"
        }
        $seenUrls = [Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
        $stable = [Collections.Generic.List[object]]::new()
        while ($pageUrl -and $seenUrls.Add($pageUrl)) {
            $headers = @{ Accept = "application/vnd.github+json" }
            if ($env:GITHUB_TOKEN -and (Test-GitHubApiOrigin $pageUrl)) {
                $headers.Authorization = "Bearer $env:GITHUB_TOKEN"
            }
            try {
                $response = Invoke-WebRequest -Uri $pageUrl -Headers $headers -UserAgent "c4-installer" -UseBasicParsing
                # Windows PowerShell can return raw bytes for application/*+json.
                $content = if ($response.Content -is [byte[]]) {
                    [Text.Encoding]::UTF8.GetString($response.Content)
                } else {
                    $response.Content
                }
                if (-not $content.TrimStart().StartsWith("[", [StringComparison]::Ordinal)) {
                    Fail "failed to list c4 releases: expected a JSON array"
                }
                $decoded = ConvertFrom-Json -InputObject $content
                $releases = @($decoded)
            } catch {
                Fail "failed to list c4 releases: $($_.Exception.Message)"
            }
            foreach ($release in $releases) {
                if ($null -eq $release) { continue }
                $fields = $release.PSObject.Properties
                if ($null -eq $fields['draft'] -or $null -eq $fields['prerelease'] -or $null -eq $fields['tag_name']) {
                    continue
                }
                if ($release.draft -is [bool] -and -not $release.draft -and
                    $release.prerelease -is [bool] -and -not $release.prerelease -and
                    $release.tag_name -is [string] -and
                    $release.tag_name -cmatch '\Ac4-v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\z') {
                    $stable.Add([pscustomobject]@{
                        Tag = $release.tag_name
                        Major = [System.Numerics.BigInteger]::Parse($Matches[1])
                        Minor = [System.Numerics.BigInteger]::Parse($Matches[2])
                        Patch = [System.Numerics.BigInteger]::Parse($Matches[3])
                    })
                }
            }
            $pageUrl = Get-NextLinkUrl $response.Headers
        }
        $newest = $stable | Sort-Object -Property Major, Minor, Patch -Descending | Select-Object -First 1
        if ($null -eq $newest) { Fail "no stable c4 release found; pass -Version <version>" }
        $tag = $newest.Tag
    } else {
        $tag = if ($Version.StartsWith("c4-v", [StringComparison]::Ordinal)) { $Version } else { "c4-v$Version" }
    }
    $downloadBase = if ($env:C4_RELEASE_DOWNLOAD_BASE_URL) {
        $env:C4_RELEASE_DOWNLOAD_BASE_URL.TrimEnd("/")
    } else {
        "https://github.com/$Repo/releases/download"
    }
    return [pscustomobject]@{
        BaseUrl = "$downloadBase/$tag"
        ExpectedVersion = $tag.Substring(4)
    }
}

if (-not $BinDir) {
    if (-not $env:LOCALAPPDATA) {
        Fail "LOCALAPPDATA is not set; pass -BinDir"
    }
    $BinDir = Join-Path $env:LOCALAPPDATA "Programs\c4"
}

$resolved = Resolve-ReleaseTarget
$baseUrl = $resolved.BaseUrl
$expectedVersion = $resolved.ExpectedVersion
if ($Target -cnotmatch '\A[a-zA-Z0-9_-]+\z') { Fail "invalid release target: $Target" }
$name = "c4-$Target.exe"
$tempDir = Join-Path ([System.IO.Path]::GetTempPath()) ("c4-install-" + [guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $tempDir | Out-Null

$stagedPath = $null
try {
    $assetPath = Join-Path $tempDir $name
    $sidecarPath = Join-Path $tempDir "$name.sha256"
    try {
        Invoke-WebRequest -Uri "$baseUrl/$name" -OutFile $assetPath -UseBasicParsing
    } catch {
        Fail "failed to download $baseUrl/$name : $($_.Exception.Message)"
    }
    try {
        Invoke-WebRequest -Uri "$baseUrl/$name.sha256" -OutFile $sidecarPath -UseBasicParsing
    } catch {
        Fail "failed to download checksum sidecar $baseUrl/$name.sha256 : $($_.Exception.Message)"
    }

    $digestText = Get-Content -LiteralPath $sidecarPath -Raw
    if ("$digestText" -notmatch "(?m)^\s*([0-9a-fA-F]{64})(\s|$)") {
        Fail "checksum sidecar $name.sha256 does not contain a sha256 digest"
    }
    $expected = $Matches[1].ToLowerInvariant()
    # Compute SHA-256 directly through .NET rather than the Get-FileHash script
    # function, which fails under Windows PowerShell 5.1 when a parent pwsh 7
    # session places its Modules directory ahead on PSModulePath.
    $sha = [System.Security.Cryptography.SHA256]::Create()
    try {
        $stream = [System.IO.File]::OpenRead($assetPath)
        try {
            $hashBytes = $sha.ComputeHash($stream)
        } finally {
            $stream.Dispose()
        }
    } finally {
        $sha.Dispose()
    }
    $actual = ([System.BitConverter]::ToString($hashBytes)).Replace("-", "").ToLowerInvariant()
    if ($expected -ne $actual) {
        Fail "checksum mismatch for ${name}: expected $expected, got $actual"
    }

    if (-not $isUnixHost) {
        try {
            $installedVersion = & $assetPath --version
        } catch {
            Fail "downloaded c4 binary failed to run on this host; check -Target"
        }
        if ($LASTEXITCODE -ne 0) {
            Fail "downloaded c4 binary failed to run on this host; check -Target"
        }
        $versionLine = ($installedVersion -join "`n").Trim()
        if ($expectedVersion) {
            if ($versionLine -cne "c4 $expectedVersion") {
                Fail "downloaded binary reported '$versionLine', expected 'c4 $expectedVersion'"
            }
        } elseif ($versionLine -cnotmatch '\Ac4 ') {
            Fail "downloaded binary did not report a c4 version"
        }
    }

    New-Item -ItemType Directory -Force -Path $BinDir | Out-Null
    $BinDir = (Get-Item -LiteralPath $BinDir).FullName
    $installPath = Join-Path $BinDir "c4.exe"
    $stagedPath = Join-Path $BinDir (".c4-" + [guid]::NewGuid().ToString("N") + ".tmp")
    Copy-Item -LiteralPath $assetPath -Destination $stagedPath
    if ([IO.File]::Exists($installPath)) {
        [IO.File]::Replace($stagedPath, $installPath, [NullString]::Value)
    } else {
        [IO.File]::Move($stagedPath, $installPath)
    }
    $stagedPath = $null

    Write-Output "Installed c4 to $installPath"
    if (-not $isUnixHost) {
        Write-Output $installedVersion
    }
} finally {
    if ($stagedPath) {
        Remove-Item -LiteralPath $stagedPath -Force -ErrorAction SilentlyContinue
    }
    Remove-Item -LiteralPath $tempDir -Recurse -Force -ErrorAction SilentlyContinue
}

<#
.SYNOPSIS
Install the c4 conduit from GitHub Releases (Windows).

.DESCRIPTION
Windows counterpart of conduit/install-c4.sh. It resolves the release target,
downloads the c4-<target>.exe asset plus its exact .exe.sha256 sidecar from
the world-in-progress/c-two c4-v<Version> release, verifies the SHA256
digest before placing anything, and only then copies c4.exe into the
requested install directory.

.PARAMETER BinDir
Install c4.exe into this directory. Defaults to the per-user directory
"$env:LOCALAPPDATA\Programs\c4", which does not require elevation.

.PARAMETER Version
Install c4-v<Version> instead of the newest stable c4 release. A value that already
starts with "c4-v" is used as-is.

.PARAMETER Target
Download a specific release target asset, for example
"x86_64-pc-windows-msvc". Defaults to the detected Windows target.

.PARAMETER PrintTarget
Print the detected release target and exit without installing.

.PARAMETER Help
Print this help and exit.

.EXAMPLE
.\install-c4.ps1

Install the newest stable c4 release into the per-user directory.

.EXAMPLE
.\install-c4.ps1 -Version 0.2.0 -BinDir "$HOME\bin"

Install c4-v0.2.0 into the given directory.

.NOTES
Environment variables (mirroring conduit/install-c4.sh):

  C4_VERSION            Default version when -Version is not passed.
  C4_TARGET             Default target when -Target is not passed.
  C4_INSTALL_DIR        Default install directory when -BinDir is not passed.
  C4_RELEASE_BASE_URL   Override release asset base URL for mirrors or tests.
  C4_RELEASE_DOWNLOAD_BASE_URL
                        Override the download URL prefix before the release tag.
  C4_RELEASES_API_URL   Override the releases list URL used for latest.
  C4_INSTALLER_OS       Override the detected OS name for target selection.
  C4_INSTALLER_ARCH     Override the detected CPU architecture.
  GITHUB_TOKEN          Optional bearer token for the releases list request.
#>
