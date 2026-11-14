using System;
using System.Diagnostics;
using System.Runtime.InteropServices;
using System.Text;

internal static class Injector
{
    [DllImport("kernel32.dll", SetLastError=true)] static extern IntPtr OpenProcess(uint access, bool inherit, int pid);
    [DllImport("kernel32.dll", SetLastError=true)] static extern bool CloseHandle(IntPtr h);
    [DllImport("kernel32.dll", SetLastError=true)] static extern IntPtr VirtualAllocEx(IntPtr h, IntPtr addr, UIntPtr size, uint type, uint protect);
    [DllImport("kernel32.dll", SetLastError=true)] static extern bool WriteProcessMemory(IntPtr h, IntPtr baseAddr, byte[] buffer, UIntPtr size, out IntPtr written);
    [DllImport("kernel32.dll", SetLastError=true)] static extern IntPtr GetModuleHandleA(string name);
    [DllImport("kernel32.dll", SetLastError=true, CharSet=CharSet.Ansi)] static extern IntPtr GetProcAddress(IntPtr module, string name);
    [DllImport("kernel32.dll", SetLastError=true)] static extern IntPtr CreateRemoteThread(IntPtr h, IntPtr attrs, UIntPtr stack, IntPtr start, IntPtr param, uint flags, out uint tid);
    [DllImport("kernel32.dll", SetLastError=true)] static extern bool WaitForSingleObject(IntPtr h, int ms);
    [DllImport("kernel32.dll", SetLastError=true)] static extern bool GetExitCodeThread(IntPtr h, out uint code);

    static int Main(string[] args)
    {
        string processName = args.Length > 0 ? args[0] : "QianniuLikeTarget64";
        string dllPath = args.Length > 1 ? args[1] : @"C:\collector_lab\dllscan.dll";
        Process[] ps = Process.GetProcessesByName(processName);
        if (ps.Length == 0) { Console.WriteLine("process_not_found"); return 2; }
        IntPtr h = OpenProcess(0x1F0FFF, false, ps[0].Id);
        if (h == IntPtr.Zero) { Console.WriteLine("open_failed err=" + Marshal.GetLastWin32Error()); return 3; }
        long t0 = DateTime.UtcNow.Ticks;
        IntPtr remote = VirtualAllocEx(h, IntPtr.Zero, (UIntPtr)((dllPath.Length+1)*2), 0x3000, 0x04);
        if (remote == IntPtr.Zero) { Console.WriteLine("alloc_failed err=" + Marshal.GetLastWin32Error()); return 4; }
        IntPtr written;
        if (!WriteProcessMemory(h, remote, Encoding.Unicode.GetBytes(dllPath + "\0"), (UIntPtr)((dllPath.Length+1)*2), out written)) { Console.WriteLine("write_failed"); return 5; }
        IntPtr load = GetProcAddress(GetModuleHandleA("kernel32.dll"), "LoadLibraryW");
        if (load == IntPtr.Zero) { Console.WriteLine("loadlibrary_addr_failed"); return 6; }
        long t1 = DateTime.UtcNow.Ticks;
        uint tid;
        IntPtr thread = CreateRemoteThread(h, IntPtr.Zero, UIntPtr.Zero, load, remote, 0, out tid);
        if (thread == IntPtr.Zero) { Console.WriteLine("thread_failed err=" + Marshal.GetLastWin32Error()); return 7; }
        WaitForSingleObject(thread, 5000);
        uint code;
        GetExitCodeThread(thread, out code);
        long t2 = DateTime.UtcNow.Ticks;
        Console.WriteLine("injected pid=" + ps[0].Id + " exitCode=0x" + code.ToString("X") + " prepare_ms=" + ((t1-t0)/10000.0).ToString("0.0") + " load_ms=" + ((t2-t1)/10000.0).ToString("0.0"));
        CloseHandle(thread); CloseHandle(h);
        return 0;
    }
}
