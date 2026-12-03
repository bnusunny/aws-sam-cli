# sam-rs installer for Windows (Windows PowerShell 5.1 and PowerShell 7): downloads a prebuilt
# sam.exe from a sam-rs release, checks its SHA-256 and installs it to
# $env:SAM_RS_INSTALL_DIR or $env:LOCALAPPDATA\sam-rs\bin. No admin rights, no PATH edits (it
# prints the command to add the directory), no telemetry, no network calls other than the two
# downloads below.
#
#   irm https://github.com/bnusunny/aws-sam-cli/releases/latest/download/install.ps1 | iex
#
# Environment:
#   SAM_RS_VERSION       version to install, e.g. 0.1.2 (default: the latest release)
#   SAM_RS_INSTALL_DIR   install directory (default: $env:LOCALAPPDATA\sam-rs\bin)
#   SAM_RS_DIST_URL      base URL laid out like GitHub Releases (default: $DefaultDistUrl below)
#   SAM_RS_INSTALL_ALLOW_LOOPBACK_HTTP=1
#                        testing only: also accept a plain http://127.0.0.1:<port> base URL
#
# Asset URLs, as for install.sh: <base>/latest/download/<asset> or
# <base>/download/sam-rs-v<version>/<asset>; assets SHA256SUMS and sam-rs-<target>.zip
# (holding sam-rs-<target>\sam.exe). Downloads are HTTPS only, every redirect included.
#
# Everything runs from Install-SamRsCli on the last line, so a truncated download runs nothing.

function Install-SamRsCli {
    # Write-Host is the point: an installer run through `iex` must print, not return objects.
    [Diagnostics.CodeAnalysis.SuppressMessageAttribute('PSAvoidUsingWriteHost', '')]
    param()
    $ErrorActionPreference = 'Stop'
    Set-StrictMode -Version 2.0
    $DefaultDistUrl = 'https://github.com/bnusunny/aws-sam-cli/releases'

    function Say([string] $Message) {
        Write-Host "sam-rs-install: $Message"
    }

    function Fail([string] $Message) {
        throw "sam-rs-install: error: $Message"
    }

    function Get-Target {
        # OSArchitecture is missing on older .NET; the try/catch below falls back.
        [Diagnostics.CodeAnalysis.SuppressMessageAttribute('PSUseCompatibleTypes', '')]
        param()
        # PROCESSOR_ARCHITEW6432 is set for a 32-bit process on 64-bit Windows.
        $arch = $env:PROCESSOR_ARCHITEW6432
        if (-not $arch) { $arch = $env:PROCESSOR_ARCHITECTURE }
        if (-not $arch) {
            Fail ("PROCESSOR_ARCHITECTURE is not set, so this is not Windows; on Linux and macOS use: " +
                "curl -sSfL https://github.com/bnusunny/aws-sam-cli/releases/latest/download/install.sh | sh")
        }
        if ($arch -eq 'AMD64') {
            # An x64 PowerShell emulated on Arm64 Windows still says AMD64: ask the OS.
            try {
                $os = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture
                if ("$os" -eq 'Arm64') { $arch = 'ARM64' }
            } catch {
                Write-Verbose 'RuntimeInformation.OSArchitecture is unavailable; using PROCESSOR_ARCHITECTURE'
            }
        }
        switch ($arch) {
            'AMD64' { return 'x86_64-pc-windows-msvc' }
            'ARM64' { return 'aarch64-pc-windows-msvc' }
            default {
                Fail "unsupported architecture '$arch' (sam-rs builds exist for Windows on AMD64 and ARM64)"
            }
        }
    }

    # Returns $true for an allowed http://127.0.0.1:<port> URL, $false for https://; refuses the rest.
    function Test-DistUrl([string] $Url) {
        if ($Url -match '^https://.') { return $false }
        if ($env:SAM_RS_INSTALL_ALLOW_LOOPBACK_HTTP -eq '1' -and
            $Url -match '^http://127\.0\.0\.1:[0-9]+(/.*)?$') {
            return $true
        }
        Fail "refusing download URL '$Url': only https:// is allowed"
    }

    # Downloads $Url to $OutFile, following redirects by hand so that each hop must be https://
    # (the loopback test URL follows none).
    function Get-Asset {
        param($Client, [string] $Url, [string] $OutFile, [bool] $Loopback)
        for ($hop = 0; $hop -lt 10; $hop++) {
            $resp = $Client.GetAsync($Url, [System.Net.Http.HttpCompletionOption]::ResponseHeadersRead).GetAwaiter().GetResult()
            try {
                $code = [int] $resp.StatusCode
                if ($code -ge 300 -and $code -lt 400) {
                    $location = $resp.Headers.Location
                    if ($null -eq $location) { Fail "HTTP $code without a Location header for $Url" }
                    if (-not $location.IsAbsoluteUri) { $location = New-Object System.Uri ([System.Uri] $Url), $location }
                    $next = $location.AbsoluteUri
                    if ($Loopback) { Fail "unexpected redirect from $Url to $next" }
                    if ($next -notmatch '^https://') { Fail "download of $Url was redirected to $next; refusing it" }
                    $Url = $next
                    continue
                }
                if ($code -lt 200 -or $code -ge 300) { Fail "HTTP $code for $Url" }
                $file = [System.IO.File]::Create($OutFile)
                try {
                    $resp.Content.CopyToAsync($file).GetAwaiter().GetResult()
                } finally {
                    $file.Dispose()
                }
                return
            } finally {
                $resp.Dispose()
            }
        }
        Fail "too many redirects for $Url"
    }

    $base = $env:SAM_RS_DIST_URL
    if (-not $base) { $base = $DefaultDistUrl }
    $base = $base.TrimEnd('/')
    $loopback = Test-DistUrl $base
    $target = Get-Target

    $version = $env:SAM_RS_VERSION
    if ($version) {
        if ($version -notmatch '^[0-9][0-9A-Za-z.+_-]*$') { Fail "invalid SAM_RS_VERSION '$version'" }
        $release = "$base/download/sam-rs-v$version"
        $what = "sam-rs $version"
    } else {
        $release = "$base/latest/download"
        $what = 'the latest sam-rs'
    }

    $dir = $env:SAM_RS_INSTALL_DIR
    if (-not $dir) {
        if (-not $env:LOCALAPPDATA) { Fail 'LOCALAPPDATA is not set; set SAM_RS_INSTALL_DIR' }
        $dir = Join-Path (Join-Path $env:LOCALAPPDATA 'sam-rs') 'bin'
    }

    $name = "sam-rs-$target"
    $zip = "$name.zip"
    $tmp = Join-Path ([System.IO.Path]::GetTempPath()) ("sam-rs-install." + [System.Guid]::NewGuid().ToString('N'))
    $savedProtocol = $null
    $client = $null
    New-Item -ItemType Directory -Path $tmp | Out-Null
    try {
        if ($PSVersionTable.PSVersion.Major -lt 6) {
            # Windows PowerShell 5.1 (.NET Framework) may still default to TLS 1.0.
            $savedProtocol = [System.Net.ServicePointManager]::SecurityProtocol
            $protocol = [System.Net.SecurityProtocolType]::Tls12
            try {
                $protocol = $protocol -bor [System.Net.SecurityProtocolType]'Tls13'
            } catch {
                Write-Verbose 'this .NET Framework has no TLS 1.3; using TLS 1.2'
            }
            [System.Net.ServicePointManager]::SecurityProtocol = $protocol
        }
        Add-Type -AssemblyName System.Net.Http
        Add-Type -AssemblyName System.IO.Compression.FileSystem
        $handler = New-Object System.Net.Http.HttpClientHandler
        $handler.AllowAutoRedirect = $false
        $client = New-Object System.Net.Http.HttpClient $handler

        Say "installing $what ($target) from $release"
        $sums = Join-Path $tmp 'SHA256SUMS'
        $zipPath = Join-Path $tmp $zip
        Get-Asset -Client $client -Url "$release/SHA256SUMS" -OutFile $sums -Loopback $loopback
        Get-Asset -Client $client -Url "$release/$zip" -OutFile $zipPath -Loopback $loopback

        $expected = $null
        foreach ($line in [System.IO.File]::ReadAllLines($sums)) {
            $fields = -split $line
            if ($fields.Count -ge 2 -and ($fields[1] -ceq $zip -or $fields[1] -ceq "*$zip")) {
                $expected = $fields[0]
                break
            }
        }
        if (-not $expected) { Fail "SHA256SUMS has no entry for $zip; refusing to install" }
        if ($expected -notmatch '^[0-9A-Fa-f]{64}$') { Fail "SHA256SUMS entry for $zip is not a SHA-256; refusing to install" }
        $actual = (Get-FileHash -Algorithm SHA256 -LiteralPath $zipPath).Hash
        if ($actual -ne $expected) {
            Fail "checksum mismatch for $zip (expected $($expected.ToLower()), got $($actual.ToLower())); refusing to install"
        }

        $unpacked = Join-Path $tmp 'x'
        [System.IO.Compression.ZipFile]::ExtractToDirectory($zipPath, $unpacked)
        $exe = Join-Path (Join-Path $unpacked $name) 'sam.exe'
        if (-not (Test-Path -LiteralPath $exe -PathType Leaf)) { Fail "$zip does not contain $name\sam.exe" }
        $versionFile = Join-Path (Join-Path $unpacked $name) 'VERSION'
        $got = ''
        if (Test-Path -LiteralPath $versionFile -PathType Leaf) {
            $got = ([System.IO.File]::ReadAllText($versionFile)).Trim()
        }
        if ($version -and $got -ne $version) { Fail "$zip is version '$got', not $version; refusing to install" }

        New-Item -ItemType Directory -Force -Path $dir | Out-Null
        $dest = Join-Path $dir 'sam.exe'
        $new = Join-Path $dir '.sam.exe.new'
        $old = Join-Path $dir '.sam.exe.old'
        Copy-Item -LiteralPath $exe -Destination $new -Force
        # A running .exe cannot be overwritten but can be renamed: move it aside first.
        if (Test-Path -LiteralPath $old) { Remove-Item -LiteralPath $old -Force -ErrorAction SilentlyContinue }
        if (Test-Path -LiteralPath $dest) { Move-Item -LiteralPath $dest -Destination $old -Force }
        Move-Item -LiteralPath $new -Destination $dest -Force
        if (Test-Path -LiteralPath $old) { Remove-Item -LiteralPath $old -Force -ErrorAction SilentlyContinue }
        if (-not $got) { $got = '(unknown version)' }
        Say "installed sam-rs $got to $dest"

        # Any other `sam` on PATH (such as the Python AWS SAM CLI's sam.cmd): PATH order, and the
        # PATHEXT order within one directory, decide which one `sam` runs. Warn, naming both.
        $sep = [System.IO.Path]::PathSeparator
        $pathExt = $env:PATHEXT
        if (-not $pathExt) { $pathExt = '.COM;.EXE;.BAT;.CMD' }
        $exts = @($pathExt -split ';' | Where-Object { $_ })
        $dirKey = $dir.TrimEnd('\', '/')
        $onPath = $false
        $before = $null
        $after = $null
        foreach ($entry in ("$env:PATH" -split [regex]::Escape("$sep"))) {
            $e = $entry.Trim('"').TrimEnd('\', '/')
            if (-not $e) { continue }
            if ($e -eq $dirKey) {
                $onPath = $true
                continue
            }
            foreach ($ext in $exts) {
                $cand = Join-Path $e ('sam' + $ext.ToLowerInvariant())
                if (Test-Path -LiteralPath $cand -PathType Leaf) {
                    if (-not $onPath -and -not $before) { $before = $cand }
                    elseif ($onPath -and -not $after) { $after = $cand }
                    break
                }
            }
        }
        if ($onPath -and $before) {
            Say "warning: $before comes before $dest on PATH, so 'sam' still runs $before"
        } elseif ($onPath -and $after) {
            Say "warning: 'sam' now runs $dest instead of $after (later on PATH)"
        } elseif ($before) {
            Say "warning: 'sam' runs $before; $dest replaces it only if $dir comes first on PATH"
        }
        if (-not $onPath) {
            Say "$dir is not on PATH. To add it for your user account, run:"
            Say "    [Environment]::SetEnvironmentVariable('Path', '$dir;' + [Environment]::GetEnvironmentVariable('Path', 'User'), 'User')"
            Say "and for this session:"
            Say "    `$env:Path = '$dir;' + `$env:Path"
        }
    } finally {
        if ($null -ne $client) { $client.Dispose() }
        if ($null -ne $savedProtocol) { [System.Net.ServicePointManager]::SecurityProtocol = $savedProtocol }
        Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue
    }
}

Install-SamRsCli
