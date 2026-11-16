param(
    [string]$ProcessName = "AliWorkbench",
    [int]$PidOverride = 0,
    [string]$OutPath = "$env:TEMP\qianniu_memory_probe.txt",
    [int]$MaxPerPattern = 250,
    [int]$ChunkSize = 1048576
)

$ErrorActionPreference = "Stop"

Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;

public static class MemProbeNative
{
    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern IntPtr OpenProcess(uint access, bool inherit, int pid);

    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern bool CloseHandle(IntPtr handle);

    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern bool ReadProcessMemory(IntPtr h, IntPtr baseAddress, byte[] buffer, IntPtr size, out IntPtr read);

    [StructLayout(LayoutKind.Sequential)]
    public struct MEMORY_BASIC_INFORMATION
    {
        public IntPtr BaseAddress;
        public IntPtr AllocationBase;
        public uint AllocationProtect;
        public IntPtr RegionSize;
        public uint State;
        public uint Protect;
        public uint Type;
    }

    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern IntPtr VirtualQueryEx(IntPtr h, IntPtr address, out MEMORY_BASIC_INFORMATION info, IntPtr length);
}
"@

$PROCESS_VM_READ = 0x00000010
$PROCESS_QUERY_INFORMATION = 0x0400
$MEM_COMMIT = 0x1000
$READABLE = 0x02 -bor 0x04 -bor 0x20 -bor 0x40 -bor 0x08 # READONLY,READWRITE,EXECUTE_READ,EXECUTE_READWRITE,WRITECOPY

if ($PidOverride -gt 0) {
    $proc = Get-Process -Id $PidOverride -ErrorAction Stop
} else {
    $proc = Get-Process -Name $ProcessName -ErrorAction Stop | Select-Object -First 1
}
if (-not $proc) { throw "process not found" }

$handle = [MemProbeNative]::OpenProcess($PROCESS_VM_READ -bor $PROCESS_QUERY_INFORMATION, $false, $proc.Id)
if ($handle -eq [IntPtr]::Zero) { throw "OpenProcess failed: $([Runtime.InteropServices.Marshal]::GetLastWin32Error())" }

function Get-Context([string]$text, [int]$index, [int]$length) {
    if ([string]::IsNullOrEmpty($text)) { return "" }
    $start = [Math]::Max(0, $index - 120)
    $end = [Math]::Min($text.Length, $index + $length + 160)
    $snippet = $text.Substring($start, $end - $start) -replace "[\x00-\x08\x0B\x0C\x0E-\x1F]", " "
    return $snippet
}

$results = New-Object System.Collections.Generic.List[string]
$utf8 = [System.Text.Encoding]::UTF8
$utf16 = [System.Text.Encoding]::Unicode
$latin1 = [System.Text.Encoding]::GetEncoding(28591)

# High-signal literal searches first. These prove whether known identifiers and
# candidate role/schema keys exist in the live process image.
$literalPatterns = @(
    "sender_nick", "receiver_nick", "sender", "receiver",
    "operatorAccount", "operator_account", "currentAccount", "current_account",
    "loginAccount", "login_account", "loginUser", "login_user", "currentUser",
    "accountId", "account_id", "userId", "user_id", "uid",
    "conversationId", "conversation_id", "sessionId", "session_id", "cid", "sid",
    "userType", "user_type", "actorType", "actor_type", "senderType", "sender_type",
    "fromRole", "toRole", "role", "buyer", "seller", "customer", "agent", "service",
    "cntaobao", "QNLKMSG", "bc_chat", "pushMsgType"
)

$accountRegex = [System.Text.RegularExpressions.Regex]::new("(?i)\btb\d{5,}\b|\bcntaobao[:_a-z0-9-]+|\b\d{8,}\.1\b")
$keyRegex = [System.Text.RegularExpressions.Regex]::new("(?i)(sender|receiver|operator|currentuser|currentuser|loginuser|loginaccount|account|user_?type|actor_?type|role|buyer|seller|session_?id|conversation_?id|sender_?nick|receiver_?nick)")

$seen = New-Object 'System.Collections.Generic.HashSet[string]'
$address = [IntPtr]::Zero
$mbiSize = [Runtime.InteropServices.Marshal]::SizeOf([type][MemProbeNative+MEMORY_BASIC_INFORMATION])
$buffer = New-Object byte[] $ChunkSize
$totalReadable = 0
$regions = 0

while ($true) {
    $info = New-Object MemProbeNative+MEMORY_BASIC_INFORMATION
    $queried = [MemProbeNative]::VirtualQueryEx($handle, $address, [ref]$info, [IntPtr]$mbiSize)
    if ($queried -eq [IntPtr]::Zero) { break }
    $regionSize = [long]$info.RegionSize
    if ($regionSize -le 0) { break }
    if ($info.State -eq $MEM_COMMIT -and (($info.Protect -band $READABLE) -ne 0) -and ($info.Protect -band 0x100) -eq 0) {
        $regions++
        $base = [long]$info.BaseAddress
        $remaining = $regionSize
        $offset = 0
        while ($remaining -gt 0) {
            $readSize = [Math]::Min([long]$ChunkSize, $remaining)
            $read = [IntPtr]::Zero
            $ok = [MemProbeNative]::ReadProcessMemory($handle, [IntPtr]($base + $offset), $buffer, [IntPtr]$readSize, [ref]$read)
            if (-not $ok -or [long]$read -le 0) { break }
            $count = [int]$read
            $totalReadable += $count

            # UTF-16LE often contains UI/service-layer objects and JSON payloads.
            $u16 = $utf16.GetString($buffer, 0, $count)
            foreach ($pat in $literalPatterns) {
                $idx = $u16.IndexOf($pat, [System.StringComparison]::OrdinalIgnoreCase)
                $hits = 0
                while ($idx -ge 0 -and $hits -lt 20) {
                    $snippet = Get-Context $u16 $idx $pat.Length
                    $key = "L16|$pat|$snippet"
                    if ($seen.Add($key)) {
                        $results.Add(("L16`t0x{0:X12}`t{1}`t{2}" -f ($base + $offset + $idx * 2), $pat, $snippet))
                        $hits++
                    }
                    $next = $u16.IndexOf($pat, $idx + $pat.Length, [System.StringComparison]::OrdinalIgnoreCase)
                    if ($next -le $idx) { break }
                    $idx = $next
                }
            }
            foreach ($m in $accountRegex.Matches($u16)) {
                if ($m.Index -lt $count) {
                    $snippet = Get-Context $u16 $m.Index $m.Length
                    $key = "ACC16|$($m.Value)|$snippet"
                    if ($seen.Add($key)) { $results.Add(("ACC16`t0x{0:X12}`t{1}`t{2}" -f ($base + $offset + $m.Index * 2), $m.Value, $snippet)) }
                }
            }

            # UTF-8 / ASCII covers protocol buffers, serialized objects, logs, and native strings.
            $u8 = $utf8.GetString($buffer, 0, $count)
            foreach ($pat in $literalPatterns) {
                $idx = $u8.IndexOf($pat, [System.StringComparison]::OrdinalIgnoreCase)
                $hits = 0
                while ($idx -ge 0 -and $hits -lt 20) {
                    $snippet = Get-Context $u8 $idx $pat.Length
                    $key = "L8|$pat|$snippet"
                    if ($seen.Add($key)) {
                        $results.Add(("L8`t0x{0:X12}`t{1}`t{2}" -f ($base + $offset + $idx), $pat, $snippet))
                        $hits++
                    }
                    $next = $u8.IndexOf($pat, $idx + $pat.Length, [System.StringComparison]::OrdinalIgnoreCase)
                    if ($next -le $idx) { break }
                    $idx = $next
                }
            }
            foreach ($m in $accountRegex.Matches($u8)) {
                if ($m.Index -lt $count) {
                    $snippet = Get-Context $u8 $m.Index $m.Length
                    $key = "ACC8|$($m.Value)|$snippet"
                    if ($seen.Add($key)) { $results.Add(("ACC8`t0x{0:X12}`t{1}`t{2}" -f ($base + $offset + $m.Index), $m.Value, $snippet)) }
                }
            }

            $offset += $readSize
            $remaining -= $readSize
        }
    }
    $nextAddress = [long]$info.BaseAddress + $regionSize
    if ($nextAddress -le [long]$address) { break }
    $address = [IntPtr]$nextAddress
}

[MemProbeNative]::CloseHandle($handle) | Out-Null

"process=$($proc.Id) name=$($proc.ProcessName) regions=$regions readable_bytes=$totalReadable results=$($results.Count)" | Set-Content -Path $OutPath -Encoding UTF8
$results | Select-Object -First 5000 | Add-Content -Path $OutPath -Encoding UTF8
Write-Host "written=$OutPath"
