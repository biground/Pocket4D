<#
.SYNOPSIS
    Sync main branch, release tag, and release binary assets to the GitCode mirror repository.

.DESCRIPTION
    Windows PowerShell 5.1 compatible dual-release automation script for Pocket4D.
    Reads GITCODE_TOKEN from process or Windows User environment variables at runtime,
    never prints plaintext credentials, never mutates .git/config, enforces strict UTF-8
    JSON payloads for GitCode API v5, uploads assets via Huawei Cloud OBS presigned URLs,
    and verifies anonymous public download availability.

.EXAMPLE
    ./scripts/sync-gitcode-release.ps1 -Tag v0.2.3 -AssetsDir dist
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$Tag,

    [Parameter(Mandatory = $true)]
    [string]$AssetsDir,

    [string]$NotesFile = '',
    [string]$Notes = '',
    [string]$RemoteName = 'gitcode',
    [string]$RepoSlug = 'biground/Pocket4D',
    [switch]$SkipGitPush,
    [switch]$SkipVerify
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

# Ensure TLS 1.2 on Windows PowerShell 5.1
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12

$repoRoot = Split-Path -Parent $PSScriptRoot

function Resolve-InputPath {
    param([Parameter(Mandatory = $true)][string]$PathValue)
    if ([System.IO.Path]::IsPathRooted($PathValue)) {
        return $PathValue
    }
    $fromCwd = Join-Path (Get-Location).Path $PathValue
    if (Test-Path -LiteralPath $fromCwd) {
        return (Resolve-Path -LiteralPath $fromCwd).Path
    }
    $fromRepo = Join-Path $repoRoot $PathValue
    if (Test-Path -LiteralPath $fromRepo) {
        return (Resolve-Path -LiteralPath $fromRepo).Path
    }
    return $fromCwd
}

function Get-GitCodeToken {
    $token = $env:GITCODE_TOKEN
    if ([string]::IsNullOrWhiteSpace($token)) {
        $token = [Environment]::GetEnvironmentVariable('GITCODE_TOKEN', 'User')
    }
    if ([string]::IsNullOrWhiteSpace($token)) {
        throw 'GITCODE_TOKEN is not configured in process or Windows User environment variables.'
    }
    return $token.Trim()
}

function Get-Utf8ProcessStdout {
    param(
        [Parameter(Mandatory = $true)][string]$FileName,
        [Parameter(Mandatory = $true)][string]$Arguments,
        [Parameter(Mandatory = $true)][string]$WorkingDirectory
    )
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $FileName
    $psi.Arguments = $Arguments
    $psi.WorkingDirectory = $WorkingDirectory
    $psi.UseShellExecute = $false
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.CreateNoWindow = $true
    $psi.StandardOutputEncoding = [System.Text.Encoding]::UTF8
    $psi.StandardErrorEncoding = [System.Text.Encoding]::UTF8

    $proc = New-Object System.Diagnostics.Process
    $proc.StartInfo = $psi
    try {
        [void]$proc.Start()
        $stdout = $proc.StandardOutput.ReadToEnd()
        $stderr = $proc.StandardError.ReadToEnd()
        $proc.WaitForExit()
        return @{
            ExitCode = $proc.ExitCode
            StdOut   = $stdout
            StdErr   = $stderr
        }
    } finally {
        $proc.Dispose()
    }
}

function Resolve-ReleaseNotes {
    param(
        [Parameter(Mandatory = $true)][string]$ReleaseTag,
        [string]$FilePath,
        [string]$InlineNotes
    )
    if (-not [string]::IsNullOrWhiteSpace($FilePath)) {
        $resolved = Resolve-InputPath -PathValue $FilePath
        if (-not (Test-Path -LiteralPath $resolved -PathType Leaf)) {
            throw "Release notes file not found: $resolved"
        }
        $content = [System.IO.File]::ReadAllText($resolved, [System.Text.Encoding]::UTF8)
        if (-not [string]::IsNullOrWhiteSpace($content)) {
            return $content.Trim()
        }
    }

    if (-not [string]::IsNullOrWhiteSpace($InlineNotes)) {
        return $InlineNotes.Trim()
    }

    $ghCmd = Get-Command gh -ErrorAction SilentlyContinue
    if ($null -ne $ghCmd) {
        try {
            $ghArgs = 'release view "{0}" --json body -q .body' -f $ReleaseTag
            $res = Get-Utf8ProcessStdout -FileName $ghCmd.Source -Arguments $ghArgs -WorkingDirectory $repoRoot
            if ($res.ExitCode -eq 0 -and -not [string]::IsNullOrWhiteSpace($res.StdOut)) {
                return $res.StdOut.Trim()
            }
        } catch {
            Write-Warning "Unable to query GitHub release notes via gh CLI; falling back to default release notes."
        }
    }

    return "Pocket4D $ReleaseTag"
}

function Invoke-GitCodeHttp {
    param(
        [Parameter(Mandatory = $true)][string]$Method,
        [Parameter(Mandatory = $true)][string]$Uri,
        [string]$Token = '',
        [string]$JsonBody = ''
    )
    $request = [System.Net.HttpWebRequest]::Create($Uri)
    $request.Method = $Method
    $request.Accept = 'application/json'
    $request.UserAgent = 'Pocket4D-ReleaseSync/1.0'
    $request.Timeout = 60000
    $request.ReadWriteTimeout = 60000
    if (-not [string]::IsNullOrEmpty($Token)) {
        $request.Headers.Add('PRIVATE-TOKEN', $Token)
    }

    if (-not [string]::IsNullOrEmpty($JsonBody)) {
        $utf8NoBom = New-Object System.Text.UTF8Encoding($false)
        $payloadBytes = $utf8NoBom.GetBytes($JsonBody)
        $request.ContentType = 'application/json; charset=utf-8'
        $request.ContentLength = $payloadBytes.Length
        $reqStream = $request.GetRequestStream()
        try {
            $reqStream.Write($payloadBytes, 0, $payloadBytes.Length)
            $reqStream.Flush()
        } finally {
            $reqStream.Dispose()
        }
    }

    try {
        $response = [System.Net.HttpWebResponse]$request.GetResponse()
        try {
            $statusCode = [int]$response.StatusCode
            $bodyText = ''
            $respStream = $response.GetResponseStream()
            if ($null -ne $respStream) {
                $reader = New-Object System.IO.StreamReader($respStream, [System.Text.Encoding]::UTF8)
                try {
                    $bodyText = $reader.ReadToEnd()
                } finally {
                    $reader.Dispose()
                }
            }
            return @{
                StatusCode = $statusCode
                Body       = $bodyText
            }
        } finally {
            $response.Dispose()
        }
    } catch [System.Net.WebException] {
        $webResp = $_.Exception.Response
        if ($null -eq $webResp) {
            throw
        }
        $httpResp = [System.Net.HttpWebResponse]$webResp
        try {
            $statusCode = [int]$httpResp.StatusCode
            $bodyText = ''
            $respStream = $httpResp.GetResponseStream()
            if ($null -ne $respStream) {
                $reader = New-Object System.IO.StreamReader($respStream, [System.Text.Encoding]::UTF8)
                try {
                    $bodyText = $reader.ReadToEnd()
                } finally {
                    $reader.Dispose()
                }
            }
            return @{
                StatusCode = $statusCode
                Body       = $bodyText
            }
        } finally {
            $httpResp.Dispose()
        }
    }
}

function Invoke-GitPushWithTransientAuth {
    param(
        [Parameter(Mandatory = $true)][string]$ReleaseTag,
        [Parameter(Mandatory = $true)][string]$Remote,
        [Parameter(Mandatory = $true)][string]$Slug,
        [Parameter(Mandatory = $true)][string]$Token
    )
    $pushTarget = "https://gitcode.com/$Slug.git"
    $remoteList = & git -C $repoRoot remote 2>$null
    if ($LASTEXITCODE -eq 0 -and ($remoteList -contains $Remote)) {
        $pushTarget = $Remote
    }

    $slugParts = $Slug -split '/'
    $gitUser = 'oauth2'
    if ($slugParts.Length -ge 1 -and -not [string]::IsNullOrWhiteSpace($slugParts[0])) {
        $gitUser = $slugParts[0]
    }
    $utf8NoBom = New-Object System.Text.UTF8Encoding($false)
    $basicB64 = [Convert]::ToBase64String($utf8NoBom.GetBytes(("{0}:{1}" -f $gitUser, $Token)))
    $extraHeader = "AUTHORIZATION: Basic $basicB64"

    $previousPrompt = $env:GIT_TERMINAL_PROMPT
    $env:GIT_TERMINAL_PROMPT = '0'
    try {
        Write-Host "Pushing main and tag $ReleaseTag to GitCode ($pushTarget)..."
        & git -C $repoRoot -c credential.helper= -c "http.https://gitcode.com/.extraheader=$extraHeader" push $pushTarget main $ReleaseTag
        if ($LASTEXITCODE -ne 0) {
            throw "git push to GitCode failed with exit code $LASTEXITCODE."
        }
    } finally {
        $extraHeader = $null
        $basicB64 = $null
        if ($null -eq $previousPrompt) {
            Remove-Item Env:\GIT_TERMINAL_PROMPT -ErrorAction SilentlyContinue
        } else {
            $env:GIT_TERMINAL_PROMPT = $previousPrompt
        }
    }
}

function Test-ReleaseAlreadyExistsResponse {
    param(
        [Parameter(Mandatory = $true)][int]$StatusCode,
        [string]$Body = ''
    )
    if ($StatusCode -eq 409) {
        return $true
    }
    if ($StatusCode -eq 400 -or $StatusCode -eq 422) {
        if (-not [string]::IsNullOrWhiteSpace($Body)) {
            if ($Body -match '(?i)already\s+exist|duplicate|已存在|重复') {
                return $true
            }
        }
    }
    return $false
}

# 1. Validate inputs
$Tag = $Tag.Trim()
if ([string]::IsNullOrWhiteSpace($Tag) -or $Tag -match '[\s/\\]' -or $Tag.Contains('..')) {
    throw "Invalid release tag: '$Tag'"
}

$RepoSlug = $RepoSlug.Trim().Trim('/')
if ($RepoSlug -notmatch '^[A-Za-z0-9._-]+/[A-Za-z0-9._-]+$') {
    throw "Invalid RepoSlug: '$RepoSlug' (expected owner/repo)"
}

$resolvedAssetsDir = Resolve-InputPath -PathValue $AssetsDir
if (-not (Test-Path -LiteralPath $resolvedAssetsDir -PathType Container)) {
    throw "AssetsDir not found: $resolvedAssetsDir"
}

$assetFiles = @(Get-ChildItem -LiteralPath $resolvedAssetsDir -File | Sort-Object Name)
if ($assetFiles.Count -eq 0) {
    throw "No release asset files found in: $resolvedAssetsDir"
}

$hasChecksums = $false
foreach ($f in $assetFiles) {
    if ($f.Name -ieq 'SHA256SUMS.txt') {
        $hasChecksums = $true
        break
    }
}
if (-not $hasChecksums) {
    throw "Required checksum manifest SHA256SUMS.txt not found in: $resolvedAssetsDir"
}

$curlCmd = Get-Command curl.exe -ErrorAction SilentlyContinue
if ($null -eq $curlCmd) {
    throw 'curl.exe is required for uploading release assets to GitCode OBS.'
}

$token = Get-GitCodeToken
$releaseBody = Resolve-ReleaseNotes -ReleaseTag $Tag -FilePath $NotesFile -InlineNotes $Notes
$encodedTag = [System.Uri]::EscapeDataString($Tag)
$apiBase = "https://api.gitcode.com/api/v5/repos/$RepoSlug"

# 2. Push main + tag via transient Basic auth header (never touches .git/config)
if (-not $SkipGitPush) {
    Invoke-GitPushWithTransientAuth -ReleaseTag $Tag -Remote $RemoteName -Slug $RepoSlug -Token $token
} else {
    Write-Host 'Skipping git push (-SkipGitPush).'
}

# 3. Create GitCode Release (UTF-8 JSON; gracefully handle 409 / already exists)
Write-Host "Ensuring GitCode release $Tag exists on $RepoSlug..."
$releasePayload = [ordered]@{
    tag_name         = $Tag
    name             = $Tag
    body             = $releaseBody
    target_commitish = 'main'
    prerelease       = $false
}
$releaseJson = ConvertTo-Json -InputObject $releasePayload -Depth 4 -Compress
$createResp = Invoke-GitCodeHttp -Method 'POST' -Uri "$apiBase/releases" -Token $token -JsonBody $releaseJson

if ($createResp.StatusCode -eq 200 -or $createResp.StatusCode -eq 201) {
    Write-Host "Created GitCode release $Tag."
} elseif (Test-ReleaseAlreadyExistsResponse -StatusCode $createResp.StatusCode -Body $createResp.Body) {
    Write-Host "GitCode release $Tag already exists (HTTP $($createResp.StatusCode)); continuing with asset uploads."
} else {
    throw "Failed to create GitCode release $Tag (HTTP $($createResp.StatusCode)): $($createResp.Body)"
}

# 4. Upload each asset via GitCode OBS presigned PUT URL
Write-Host ("Uploading {0} release assets from {1}..." -f $assetFiles.Count, $resolvedAssetsDir)
foreach ($file in $assetFiles) {
    $encodedFileName = [System.Uri]::EscapeDataString($file.Name)
    $uploadUrlEndpoint = "$apiBase/releases/$encodedTag/upload_url?file_name=$encodedFileName"
    $uploadUrlResp = Invoke-GitCodeHttp -Method 'GET' -Uri $uploadUrlEndpoint -Token $token
    if ($uploadUrlResp.StatusCode -ne 200) {
        throw "Failed to request upload_url for '$($file.Name)' (HTTP $($uploadUrlResp.StatusCode)): $($uploadUrlResp.Body)"
    }

    $uploadMeta = ConvertFrom-Json -InputObject $uploadUrlResp.Body
    if ($null -eq $uploadMeta -or [string]::IsNullOrWhiteSpace([string]$uploadMeta.url)) {
        throw "GitCode upload_url response for '$($file.Name)' did not contain a valid presigned url."
    }

    $curlArgs = New-Object 'System.Collections.Generic.List[string]'
    $curlArgs.Add('-sS')
    $curlArgs.Add('-o')
    $curlArgs.Add('NUL')
    $curlArgs.Add('-w')
    $curlArgs.Add('%{http_code}')
    $curlArgs.Add('-X')
    $curlArgs.Add('PUT')

    if ($null -ne $uploadMeta.headers) {
        foreach ($prop in $uploadMeta.headers.PSObject.Properties) {
            if (-not [string]::IsNullOrWhiteSpace($prop.Name)) {
                $curlArgs.Add('-H')
                $curlArgs.Add(('{0}: {1}' -f $prop.Name, [string]$prop.Value))
            }
        }
    }

    $curlArgs.Add('-T')
    $curlArgs.Add($file.FullName)
    $curlArgs.Add([string]$uploadMeta.url)

    $httpCodeRaw = & $curlCmd.Source @curlArgs
    $curlExit = $LASTEXITCODE
    $httpCode = ([string]$httpCodeRaw).Trim()
    if ($curlExit -ne 0 -or ($httpCode -ne '200' -and $httpCode -ne '201')) {
        throw "OBS upload failed for '$($file.Name)' (curl exit=$curlExit, HTTP=$httpCode)."
    }
    Write-Host ("  Uploaded {0} ({1} bytes, HTTP {2})" -f $file.Name, $file.Length, $httpCode)
}

# 5. Anonymous verification (no token)
if (-not $SkipVerify) {
    Write-Host "Verifying anonymous GitCode release API and SHA256SUMS.txt direct download..."
    $tagApiUrl = "$apiBase/releases/tags/$encodedTag"
    $verifyResp = Invoke-GitCodeHttp -Method 'GET' -Uri $tagApiUrl
    if ($verifyResp.StatusCode -ne 200) {
        throw "Anonymous release verification failed (HTTP $($verifyResp.StatusCode)) at $tagApiUrl"
    }

    $releaseObj = ConvertFrom-Json -InputObject $verifyResp.Body
    $publishedAssets = @()
    if ($null -ne $releaseObj -and $null -ne $releaseObj.assets) {
        foreach ($a in @($releaseObj.assets)) {
            $assetType = ''
            if ($null -ne $a.PSObject.Properties['type']) {
                $assetType = [string]$a.type
            }
            if ($assetType -ieq 'source') {
                continue
            }
            if (-not [string]::IsNullOrWhiteSpace([string]$a.name)) {
                $publishedAssets += $a
            }
        }
    }

    $missing = @()
    $sumsDownloadUrl = "https://gitcode.com/$RepoSlug/releases/download/$encodedTag/SHA256SUMS.txt"
    foreach ($file in $assetFiles) {
        $matched = $null
        foreach ($pa in $publishedAssets) {
            if ([string]$pa.name -eq $file.Name) {
                $matched = $pa
                break
            }
        }
        if ($null -eq $matched) {
            $missing += $file.Name
        } elseif ($file.Name -ieq 'SHA256SUMS.txt' -and -not [string]::IsNullOrWhiteSpace([string]$matched.browser_download_url)) {
            $sumsDownloadUrl = [string]$matched.browser_download_url
        }
    }

    if ($missing.Count -gt 0) {
        throw ("GitCode release {0} is missing uploaded assets in anonymous API: {1}" -f $Tag, ($missing -join ', '))
    }

    $headResp = Invoke-GitCodeHttp -Method 'HEAD' -Uri $sumsDownloadUrl
    if ($headResp.StatusCode -eq 405) {
        $headResp = Invoke-GitCodeHttp -Method 'GET' -Uri $sumsDownloadUrl
    }
    if ($headResp.StatusCode -ne 200) {
        throw "Anonymous SHA256SUMS.txt download check failed (HTTP $($headResp.StatusCode)) at $sumsDownloadUrl"
    }

    Write-Host ("Verified {0} assets and anonymous SHA256SUMS.txt (HTTP 200)." -f $assetFiles.Count)
} else {
    Write-Host 'Skipping anonymous verification (-SkipVerify).'
}

Write-Host "GitCode release mirror ready: https://gitcode.com/$RepoSlug/releases/tag/$Tag"
