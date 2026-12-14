# This helper writes only the bounded result protocol on stdout.
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$mode = $env:CODEXHUB_TUNNEL_MODE
$request = $env:CODEXHUB_TUNNEL_ROW -split '\|'
$env:CODEXHUB_TUNNEL_MODE = $null
$env:CODEXHUB_TUNNEL_ROW = $null
$folder = [Environment]::GetFolderPath('LocalApplicationData')
$scriptPath = Join-Path $folder 'OpenAI\Codex\remote-control\start-tunnels.ps1'
$sshPath = Join-Path ([Environment]::SystemDirectory) 'OpenSSH\ssh.exe'
$sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
$utf8 = [Text.UTF8Encoding]::new($false, $true)
$pinned = 'BE37C326268374ADB08FC84D46BE4F2222BFB6116450898532620CC4F34ACDEB'
$anchor = 'function Write-TunnelLog {'
$mark = [regex]'(?m)^\$tunnels = @\([^\r\n]+ # CodexHub proxy v1:[^\r\n]+\r?\n'
$meta = 'Handle','Name','ProcessId','CreationDate','ParentProcessId'

function Read-Source {
    $info = Get-Item -LiteralPath $scriptPath
    if ($info.Length -gt 65536 -or ($info.Attributes -band [IO.FileAttributes]::ReparsePoint)) { throw 'unsafe' }
    # Preserve all original bytes including any UTF-8 BOM.
    return $utf8.GetString([IO.File]::ReadAllBytes($scriptPath))
}

function New-Exclusion($aliasName, $ownerKey, $controller, $proof) {
    return ('$tunnels = @($tunnels | Where-Object { $_.Host -cne ''' + $aliasName +
        ''' }) # CodexHub proxy v1:' + $aliasName + ':' + $ownerKey + ':' + $controller + ':' + $proof + [Environment]::NewLine)
}

function Read-Layout([string]$source) {
    # Only canonical exclusions at one fixed insertion point may differ from the original.
    $base = $mark.Replace($source, '')
    $hash = [BitConverter]::ToString([Security.Cryptography.SHA256]::Create().ComputeHash($utf8.GetBytes($base))).Replace('-','')
    if ($hash -cne $pinned) { throw 'unknown layout' }
    $localPort = [uint16]([regex]::Match($base, '(?m)^\$proxyPort = (\d+)').Groups[1].Value)
    $remotePort = [uint16]([regex]::Match($base, '(?m)^\$remotePort = (\d+)').Groups[1].Value)
    $aliases = @([regex]::Matches($base, "(?m)^\s*Host = '([a-zA-Z0-9_.-]{1,128})'") | ForEach-Object { $_.Groups[1].Value })
    $owners = @{}
    $controllers = @{}
    $directives = @{}
    $proofs = @{}
    $canonical = ''
    foreach ($line in $mark.Matches($source)) {
        $fields = (($line.Value.TrimEnd() -split ' # CodexHub proxy v1:', 2)[1] -split ':')
        $name, $key, $controller, $records = $fields
        if ($fields.Count -ne 4 -or $aliases -cnotcontains $name -or $owners.ContainsKey($name) -or
            $controller -cnotmatch '^[1-9][0-9]{0,9}~[1-9][0-9]{0,18}$' -or
            $key -cnotmatch '^[a-f0-9]{64}$') { throw 'invalid exclusion' }
        $inLine = @{}
        foreach ($entry in ($records -split ',')) {
            if ($entry -cnotmatch '^([A-Za-z0-9_.-]+)~[1-9][0-9]{0,9}~[1-9][0-9]{0,9}~[1-9][0-9]{0,18}$' -or
                $aliases -cnotcontains $Matches[1] -or $inLine.ContainsKey($Matches[1])) { throw 'invalid record' }
            $inLine[$Matches[1]] = $true
            $proofs[$entry] = $true
        }
        if (-not $inLine.ContainsKey($name)) { throw 'missing record' }
        $owners[$name] = $key
        $controllers[$name] = $controller
        $directives[$name] = New-Exclusion $name $key $controller $records
        $canonical += $directives[$name]
    }
    if (-not $base.Replace($anchor,$canonical + $anchor).Equals($source)) { throw 'unsafe edit' }
    return [pscustomobject]@{ Owners=$owners; Proofs=$proofs; Names=$aliases; LocalPort=$localPort; RemotePort=$remotePort
        Controllers=$controllers; Directives=$directives }
}

# An interrupted commit may have changed the file while the old watcher still runs.
function Test-PreviousWatcher($layout, $aliasName) {
    if (-not $layout.Controllers.ContainsKey($aliasName)) { return $false }
    $watcher, $created = $layout.Controllers[$aliasName] -split '~'
    try {
        $p = [Diagnostics.Process]::GetProcessById([int]$watcher)
        return (-not $p.HasExited -and $p.StartTime.ToFileTimeUtc().ToString() -ceq $created)
    } catch [ArgumentException] { return $false }
}

function Read-OwnProcess($row) {
    if (-not $row -or -not $row.CreationDate -or $row.ProcessId -eq $PID) { return }
    $owner = Invoke-CimMethod -InputObject $row -MethodName GetOwnerSid -OperationTimeoutSec 3 -ErrorAction SilentlyContinue
    if (-not $owner -or $owner.ReturnValue -ne 0 -or $owner.Sid -ne $sid) { return }
    # Fetch command lines only after matching the current SID. Retain a handle for identity checks.
    $item = Get-CimInstance Win32_Process -Filter ("ProcessId=" + [uint32]$row.ProcessId) -OperationTimeoutSec 3 -Property ($meta + 'CommandLine' + 'ExecutablePath')
    if (-not $item -or $item.Name -ne $row.Name -or $item.CreationDate -ne $row.CreationDate -or
        $item.ParentProcessId -ne $row.ParentProcessId -or -not $item.ExecutablePath -or -not $item.CommandLine) { return }
    try {
        $process = [Diagnostics.Process]::GetProcessById($item.ProcessId)
        [void]$process.Handle
        $started = $process.StartTime.ToFileTimeUtc()
        if ($process.HasExited -or [Math]::Abs($started - $item.CreationDate.ToFileTimeUtc()) -ge 10000 -or
            $process.MainModule.FileName -ne $item.ExecutablePath) { return }
    } catch { return }
    $exe = [regex]::Escape($item.ExecutablePath)
    $prefix = '^\s*(?i:"' + $exe + '"|' + $exe + ')\s+'
    return [pscustomobject]@{ Id=$item.ProcessId; Parent=$item.ParentProcessId; Start=$started.ToString();
        Process=$process; Path=$item.ExecutablePath; Prefix=$prefix; Command=$item.CommandLine }
}

function Find-Supervisor {
    $file = [regex]::Escape($scriptPath)
    $tail = '((?:(?:-NoLogo|-NoProfile|-NonInteractive|-WindowStyle\s+Hidden|-ExecutionPolicy\s+Bypass)\s+)*-File\s+(?:"' + $file + '"|' + $file + '"))\s*$'
    $filter = "(Name='pwsh.exe' OR Name='powershell.exe') AND CommandLine LIKE '%start-tunnels.ps1%'"
    $current = $null
    foreach ($row in @(Get-CimInstance Win32_Process -Filter $filter -OperationTimeoutSec 3 -Property $meta)) {
        $item = Read-OwnProcess $row
        if ($item -and $item.Command -match ($item.Prefix + $tail)) {
            if ($current) { throw 'multiple supervisors' }
            $current = [pscustomobject]@{ Id=$item.Id; Start=$item.Start; Process=$item.Process; Path=$item.Path; Arguments=$Matches[1] }
        }
    }
    return $current
}

function Find-Forwards($layout, $supervisor) {
    $argsPrefix = '-N -T -o BatchMode=yes -o ExitOnForwardFailure=yes -o TCPKeepAlive=yes -o ServerAliveInterval=30 -o ServerAliveCountMax=3 -o ConnectTimeout=15 -R '
    $argsPrefix += '127.0.0.1:' + $layout.RemotePort + ':127.0.0.1:' + $layout.LocalPort + ' '
    $seen = @{}
    foreach ($row in @(Get-CimInstance Win32_Process -Filter "Name='ssh.exe' AND CommandLine LIKE '%-R 127.0.0.1:%'" -OperationTimeoutSec 6 -Property $meta)) {
        if ($row.ParentProcessId -ne $supervisor.Id -and -not $layout.Proofs.Count) { continue }
        $item = Read-OwnProcess $row
        if (-not $item -or $item.Path -ne $sshPath) { continue }
        foreach ($name in $layout.Names) {
            $pattern = $item.Prefix + [regex]::Escape($argsPrefix + $name) + '\s*$'
            if ($item.Command -cnotmatch $pattern) { continue }
            $record = @($name,$item.Id,$item.Parent,$item.Start) -join '~'
            $fromLiveParent = $supervisor -and $item.Parent -eq $supervisor.Id -and [long]$item.Start -ge [long]$supervisor.Start
            # Older siblings remain alive when only their supervisor is replaced.
            if (-not $fromLiveParent -and -not $layout.Proofs.ContainsKey($record)) { continue }
            if ($seen.ContainsKey($name)) { throw 'ambiguous forward' }
            $seen[$name] = $true
            [pscustomobject]@{ Name=$name; Id=$item.Id; Parent=$item.Parent; Start=$item.Start; Record=$record; Process=$item.Process }
        }
    }
}

function Test-Children($rows) {
    foreach ($row in $rows) {
        if ($row.Process.HasExited -or $row.Process.StartTime.ToFileTimeUtc().ToString() -ne $row.Start) { throw 'SSH changed' }
    }
}

function Replace-Source([string]$previous, [string]$next) {
    $suffix = [DateTime]::UtcNow.ToString('yyyyMMddHHmmssfff') + '.' + [guid]::NewGuid().ToString('N')
    $stage = $scriptPath + '.codexhub.' + $suffix + '.stage'
    $backup = $scriptPath + '.codexhub.bak.' + $suffix
    $stream = [IO.File]::Open($stage, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None)
    try {
        $raw = $utf8.GetBytes($next)
        $stream.Write($raw, 0, $raw.Length)
        $stream.Flush($true)
    } finally { $stream.Dispose() }
    if (-not (Read-Source).Equals($previous)) { throw 'script changed' }
    # Atomic same-directory replacement retains the exact previous file on each transition.
    [IO.File]::Replace($stage, $scriptPath, $backup)
}

function Stop-VerifiedSupervisor($target) {
    $live = Find-Supervisor
    if (-not $live -or $live.Id -ne $target.Id -or $live.Start -ne $target.Start -or $live.Process.HasExited -or
        $live.Path -ne $target.Path -or $live.Arguments -cne $target.Arguments) { throw 'supervisor changed' }
    # Only this exact PowerShell process. No process tree, SSH, VBS or scheduled task control.
    $live.Process.Kill()
    if (-not $live.Process.WaitForExit(4500)) { throw 'supervisor timeout' }
}

function Start-VerifiedSupervisor($original) {
    # The logon task may already have restarted the same signed script.
    if (-not (Find-Supervisor)) {
        Start-Process -FilePath $original.Path -ArgumentList $original.Arguments -WindowStyle Hidden
    }
    for ($i=0; $i -lt 6; $i++) {
        Start-Sleep -Milliseconds 400
        $now = Find-Supervisor
        if ($now -and $now.Start -ne $original.Start) {
            Start-Sleep -Milliseconds 650
            if (-not $now.Process.HasExited) { return }
        }
    }
    throw 'supervisor not restored'
}

function Invoke-Handover($before,$after,$supervisor,$rows,$resume) {
    $lock = $null
    try {
        Test-Children $rows
        if (-not $resume) { Replace-Source $before $after }
        $lock = [IO.File]::Open($scriptPath, 'Open', 'Read', 'Read')
        if (-not (Read-Source).Equals($after)) { throw 'incorrect replacement' }
        Test-Children $rows
        Stop-VerifiedSupervisor $supervisor
        Start-VerifiedSupervisor $supervisor
        Test-Children $rows
        return 'ok'
    } catch {
        if ($lock) { $lock.Dispose(); $lock = $null }
        try {
            if ((Read-Source).Equals($after)) { Replace-Source $after $before }
            $lock = [IO.File]::Open($scriptPath, 'Open', 'Read', 'Read')
            if (-not (Read-Source).Equals($before)) { throw 'concurrent edit' }
            if ($supervisor.Process.HasExited) {
                $replacement = Find-Supervisor
                if ($replacement) { Stop-VerifiedSupervisor $replacement }
                Start-VerifiedSupervisor $supervisor
            }
            Test-Children $rows
            return 'restored'
        } catch { return 'check' }
    } finally { if ($lock) { $lock.Dispose() } }
}

function Invoke-Request {
    if (-not [IO.File]::Exists($scriptPath)) { return }
    $source = Read-Source
    try { $layout = Read-Layout $source } catch {
        if ($mode -eq 'discover' -or $mode -eq 'owns') { return }
        throw
    }
    $name,$ownerKey,$localPort,$remotePort,$childId,$parentId,$started = $request
    if ($mode -ne 'discover' -and ($layout.Names -cnotcontains $name -or $ownerKey -cnotmatch '^[a-f0-9]{64}$' -or
        $layout.LocalPort -ne $localPort -or $layout.RemotePort -ne $remotePort)) { return }
    if ($mode -eq 'owns') {
        if ($layout.Owners[$name] -ceq $ownerKey -and -not (Test-PreviousWatcher $layout $name)) { return 'yes' }
        return 'no'
    }
    $supervisor = Find-Supervisor
    $rows = @(Find-Forwards $layout $supervisor)
    if ($mode -eq 'discover') {
        foreach ($r in $rows) {
            $key = [string]$layout.Owners[$r.Name]
            if (Test-PreviousWatcher $layout $r.Name) { $key = '' }
            @($r.Id,$r.Parent,$layout.LocalPort,$layout.RemotePort,$r.Name,$r.Start,$key) -join '|'
        }
        return
    }
    if ($mode -notin 'preview','release' -or -not $supervisor -or $request.Count -ne 7) { throw 'invalid handover' }
    $target = @($rows | Where-Object { $_.Name -ceq $name -and $_.Id -eq $childId -and $_.Parent -eq $parentId -and $_.Start -ceq $started })
    if ($target.Count -ne 1) { throw 'SSH changed' }
    $controller = @($supervisor.Id, $supervisor.Start) -join '~'
    $resume = $layout.Owners.ContainsKey($name)
    if ($resume) {
        if ($layout.Owners[$name] -cne $ownerKey) { throw 'another owner' }
        if (-not (Test-PreviousWatcher $layout $name)) { return 'ok' }
        if ($layout.Controllers[$name] -cne $controller) { throw 'supervisor changed' }
        $changed = $source
        $source = $source.Replace($layout.Directives[$name], '')
        $layout = Read-Layout $source
    } else {
        $line = New-Exclusion $name $ownerKey $controller ($rows.Record -join ',')
        $changed = $source.Replace($anchor,$line + $anchor)
    }
    $check = Read-Layout $changed
    if ($check.Owners[$name] -cne $ownerKey -or $check.Owners.Count -ne ($layout.Owners.Count+1)) { throw 'exclusion check' }
    $tokens = $null
    $errors = $null
    [void][Management.Automation.Language.Parser]::ParseInput($changed,[ref]$tokens,[ref]$errors)
    if ($errors.Count) { throw 'syntax check' }
    Test-Children $rows
    if ($mode -eq 'preview') { return 'ok' }
    Invoke-Handover $source $changed $supervisor $rows $resume
}

$mutex = $null
$held = $false
try {
    if ($mode -ceq 'release') {
        $mutex = [Threading.Mutex]::new($false, 'Local\CodexHubTunnelHandover')
        try { $held = $mutex.WaitOne(0) } catch [Threading.AbandonedMutexException] { $held = $true }
        if (-not $held) { throw 'handover busy' }
    }
    foreach ($line in @(Invoke-Request)) { [Console]::WriteLine($line) }
    [Console]::WriteLine('!')
} finally {
    if ($held) { $mutex.ReleaseMutex() }
    if ($mutex) { $mutex.Dispose() }
}
