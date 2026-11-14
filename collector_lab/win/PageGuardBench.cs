using System;
using System.Diagnostics;
using System.IO;
using System.Runtime.InteropServices;
using System.Threading;

internal static class Native
{
    public const uint EXCEPTION_DEBUG_EVENT = 1;
    public const uint EXIT_PROCESS_DEBUG_EVENT = 5;
    public const uint DBG_CONTINUE = 0x00010001;
    public const uint PAGE_READWRITE = 0x04;
    public const uint PAGE_GUARD = 0x100;

    [StructLayout(LayoutKind.Sequential)]
    public struct EXCEPTION_RECORD64
    {
        public uint ExceptionCode;
        public uint ExceptionFlags;
        public ulong ExceptionRecord;
        public ulong ExceptionAddress;
        public uint NumberParameters;
        public uint __unusedAlignment;
        public ulong Info0; public ulong Info1; public ulong Info2; public ulong Info3;
        public ulong Info4; public ulong Info5; public ulong Info6; public ulong Info7;
        public ulong Info8; public ulong Info9; public ulong Info10; public ulong Info11;
        public ulong Info12; public ulong Info13; public ulong Info14;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct EXCEPTION_DEBUG_INFO
    {
        public EXCEPTION_RECORD64 ExceptionRecord;
        public uint dwFirstChance;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct DEBUG_EVENT
    {
        public uint dwDebugEventCode;
        public uint dwProcessId;
        public uint dwThreadId;
        public EXCEPTION_DEBUG_INFO Exception;
    }

    [DllImport("kernel32.dll", SetLastError=true)] public static extern IntPtr OpenProcess(uint access, bool inherit, int pid);
    [DllImport("kernel32.dll", SetLastError=true)] public static extern bool CloseHandle(IntPtr h);
    [DllImport("kernel32.dll", SetLastError=true)] public static extern bool VirtualProtectEx(IntPtr h, IntPtr address, UIntPtr size, uint newProtect, out uint oldProtect);
    [DllImport("kernel32.dll", SetLastError=true)] public static extern bool DebugActiveProcess(int pid);
    [DllImport("kernel32.dll", SetLastError=true)] public static extern bool DebugActiveProcessStop(int pid);
    [DllImport("kernel32.dll", SetLastError=true)] public static extern bool WaitForDebugEvent(out DEBUG_EVENT ev, int milliseconds);
    [DllImport("kernel32.dll", SetLastError=true)] public static extern bool ContinueDebugEvent(int pid, int tid, uint status);
}

internal static class Program
{
    private static int Main(string[] args)
    {
        int durationMs = args.Length > 0 ? int.Parse(args[0]) : 15000;
        Process target = Process.Start(new ProcessStartInfo
        {
            FileName = @"C:\collector_lab\QianniuLikeTarget64.exe",
            Arguments = "100 200 256",
            UseShellExecute = false
        });
        Thread.Sleep(2000);
        string[] info = File.ReadAllLines(@"C:\collector_lab\target_mem.txt");
        string[] parts = info[0].Split(',');
        ulong baseAddr = Convert.ToUInt64(parts[0], 16);
        int pid = int.Parse(parts[1]);
        IntPtr h = Native.OpenProcess(0x1F0FFF, false, pid);
        if (h == IntPtr.Zero) { Console.WriteLine("open_failed"); return 2; }
        if (!Native.DebugActiveProcess(pid)) { Console.WriteLine("debug_attach_failed err=" + Marshal.GetLastWin32Error()); return 3; }
        uint old;
        for (int off = 0; off < 1024*1024; off += 4096)
            Native.VirtualProtectEx(h, (IntPtr)(baseAddr + (ulong)off), (UIntPtr)4096, Native.PAGE_READWRITE | Native.PAGE_GUARD, out old);

        long endTime = Environment.TickCount + durationMs;
        int events = 0, otherExceptions = 0;
        using (StreamWriter log = new StreamWriter(@"C:\collector_lab\pageguard_events.csv", false))
        using (StreamWriter raw = new StreamWriter(@"C:\collector_lab\pageguard_raw.csv", false))
        {
            log.WriteLine("utc_ticks,qpc,event_index");
            raw.WriteLine("utc_ticks,qpc,code,first_chance,exception_address");
            while (Environment.TickCount < endTime && events < 200)
            {
                Native.DEBUG_EVENT ev;
                if (!Native.WaitForDebugEvent(out ev, 1000)) continue;
                bool guard = false, exit = false;
                if (ev.dwDebugEventCode == Native.EXCEPTION_DEBUG_EVENT)
                {
                    uint code = ev.Exception.ExceptionRecord.ExceptionCode;
                    long ticks = DateTime.UtcNow.Ticks;
                    long qpc = Stopwatch.GetTimestamp();
                    raw.WriteLine(ticks.ToString() + "," + qpc.ToString() + ",0x" + code.ToString("X") + "," + ev.Exception.dwFirstChance.ToString() + ",0x" + ev.Exception.ExceptionRecord.ExceptionAddress.ToString("X"));
                    if (code == 0x80000001 || code == 0xC0000005)
                    {
                        events++;
                        log.WriteLine(ticks.ToString() + "," + qpc.ToString() + "," + events.ToString());
                        guard = true;
                    }
                    else otherExceptions++;
                }
                else if (ev.dwDebugEventCode == Native.EXIT_PROCESS_DEBUG_EVENT) exit = true;
                Native.ContinueDebugEvent((int)ev.dwProcessId, (int)ev.dwThreadId, Native.DBG_CONTINUE);
                if (exit) break;
            }
        }
        Native.DebugActiveProcessStop(pid);
        try { target.Kill(); } catch {}
        Console.WriteLine("pageguard_events=" + events + " other_exceptions=" + otherExceptions + " pid=" + pid + " base=0x" + baseAddr.ToString("X"));
        return 0;
    }
}
