using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;

internal static class Native
{
    public const uint PROCESS_QUERY_INFORMATION = 0x0400;
    public const uint PROCESS_VM_READ = 0x0010;
    public const uint MEM_COMMIT = 0x1000;
    public const uint MEM_PRIVATE = 0x20000;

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
    public static extern IntPtr OpenProcess(uint dwDesiredAccess, bool bInheritHandle, int dwProcessId);

    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern bool CloseHandle(IntPtr hObject);

    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern IntPtr VirtualQueryEx(IntPtr hProcess, IntPtr lpAddress, out MEMORY_BASIC_INFORMATION lpBuffer, UIntPtr dwLength);

    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern bool ReadProcessMemory(IntPtr hProcess, IntPtr lpBaseAddress, byte[] lpBuffer, IntPtr nSize, out IntPtr lpNumberOfBytesRead);
}

internal sealed class RegionInfo
{
    public IntPtr Base;
    public ulong Size;
}

internal static class Program
{
    private static readonly byte[] Magic = Encoding.UTF8.GetBytes("QNLKMSG");
    private static HashSet<ulong> seen = new HashSet<ulong>();
    private static RegionInfo hot;
    private static IntPtr hotBase = IntPtr.Zero;
    private static ulong hotSize;
    private const int HotWindow = 1024 * 1024;
    private static Dictionary<int, uint> pageHashes = new Dictionary<int, uint>();
    private const int RecordSize = 256;

    private static int Main(string[] args)
    {
        int intervalMs = args.Length > 0 ? int.Parse(args[0]) : 1000;
        int durationMs = args.Length > 1 ? int.Parse(args[1]) : 10000;
        string mode = args.Length > 2 ? args[2] : "full";
        string outputPath = @"C:\collector_lab\memory_" + mode + "_" + intervalMs.ToString() + "ms.csv";
        long endTime = Environment.TickCount + durationMs;
        int scans = 0, hits = 0, newHits = 0, misses = 0;
        long totalBytes = 0, totalScanTicks = 0;
        TimeSpan lastCpu = Process.GetCurrentProcess().TotalProcessorTime;
        var sw = Stopwatch.StartNew();

        using (StreamWriter log = new StreamWriter(outputPath, false))
        {
            log.WriteLine("scan_utc_ticks,scan_sw_ticks,duration_us,bytes_read,regions,hits,new_hits,misses,cpu_us,mode");
            log.Flush();

            while (Environment.TickCount < endTime)
            {
                long t0 = Stopwatch.GetTimestamp();
                long utc = DateTime.UtcNow.Ticks;
                int bytes = 0, regions = 0, h = 0, nh = 0, miss = 0;
                List<ulong> detected = new List<ulong>();

                if (mode == "hot" || mode == "hash")
                {
                    if (hot == null)
                    {
                        List<RegionInfo> regions0 = GetTargetRegions();
                        RegionInfo bestRegion = null;
                        List<Record> bestRecords = null;
                        ulong bestMaxSeq = 0;
                        foreach (RegionInfo r in regions0)
                        {
                            byte[] buf = new byte[(int)Math.Min(r.Size, 1024UL * 1024UL * 1024UL)];
                            IntPtr read;
                            if (ReadRegion(r, buf, out bytes))
                            {
                                regions++;
                                List<Record> rs = ParseBuffer(buf, bytes);
                                if (rs.Count > 0)
                                {
                                    ulong maxSeq = 0;
                                    foreach (Record rr in rs) if (rr.Seq > maxSeq) maxSeq = rr.Seq;
                                    if (bestRegion == null || maxSeq > bestMaxSeq + 16 || (maxSeq >= bestMaxSeq - 16 && r.Size > bestRegion.Size))
                                    {
                                        bestMaxSeq = Math.Max(bestMaxSeq, maxSeq); bestRegion = r; bestRecords = rs;
                                    }
                                }
                            }
                        }
                        if (bestRegion != null) { hot = bestRegion; SetHotWindow(bestRecords, bestRegion.Size); }
                        else miss++;
                    }
                    if (hot != null)
                    {
                        if (mode == "hot")
                        {
                            RegionInfo window = new RegionInfo();
                            window.Base = hotBase;
                            window.Size = hotSize;
                            byte[] buf = new byte[(int)hotSize];
                            IntPtr read;
                            if (ReadRegion(window, buf, out bytes))
                            {
                                regions = 1;
                                List<Record> rs = ParseBuffer(buf, bytes);
                                h = rs.Count;
                                foreach (Record r in rs) { if (seen.Add(r.Seq)) { nh++; detected.Add(r.Seq); } }
                            }
                            else miss++;
                        }
                        else
                        {
                            RegionInfo window = new RegionInfo();
                            window.Base = hotBase;
                            window.Size = hotSize;
                            byte[] buf = new byte[(int)hotSize];
                            IntPtr read;
                            if (ReadRegion(window, buf, out bytes))
                            {
                                regions = 1;
                                int chunk = 64 * 1024;
                                for (int off = 0; off < bytes; off += chunk)
                                {
                                    int len = Math.Min(chunk, bytes - off);
                                    uint hash = Fnv(buf, off, len);
                                    uint old;
                                    bool existed = pageHashes.TryGetValue(off, out old);
                                    if (!existed || old != hash)
                                    {
                                        pageHashes[off] = hash;
                                        List<Record> rs = ParseBuffer(buf, off, len);
                                        h += rs.Count;
                                        foreach (Record r in rs) { if (seen.Add(r.Seq)) { nh++; detected.Add(r.Seq); } }
                                    }
                                }
                            }
                            else miss++;
                        }
                    }
                }
                else
                {
                    List<RegionInfo> rs0 = GetTargetRegions();
                    foreach (RegionInfo r in rs0)
                    {
                        byte[] buf = new byte[(int)Math.Min(r.Size, 1024UL * 1024UL * 1024UL)];
                        IntPtr read;
                        int got;
                        if (ReadRegion(r, buf, out got))
                        {
                            regions++;
                            bytes += got;
                            List<Record> rs = ParseBuffer(buf, got);
                            h += rs.Count;
                            foreach (Record r2 in rs) { if (seen.Add(r2.Seq)) { nh++; detected.Add(r2.Seq); } }
                        }
                        else miss++;
                    }
                }

                long t1 = Stopwatch.GetTimestamp();
                TimeSpan cpu = Process.GetCurrentProcess().TotalProcessorTime;
                scans++; hits += h; newHits += nh; misses += miss;
                totalBytes += bytes; totalScanTicks += (t1 - t0);
                log.WriteLine(utc.ToString() + "," + t0.ToString() + "," + ((t1 - t0) * 1000000L / Stopwatch.Frequency).ToString() + "," +
                    bytes.ToString() + "," + regions.ToString() + "," + h.ToString() + "," + nh.ToString() + "," + miss.ToString() + "," +
                    ((cpu - lastCpu).Ticks * 10).ToString() + "," + mode);
                log.Flush();
                if (detected.Count > 0)
                {
                    using (StreamWriter ev = new StreamWriter(@"C:\collector_lab\memory_events.csv", true))
                    {
                        foreach (ulong s in detected) ev.WriteLine(DateTime.UtcNow.Ticks.ToString() + "," + s.ToString() + "," + mode);
                    }
                }
                lastCpu = cpu;
                int remain = intervalMs - (int)((Stopwatch.GetTimestamp() - t0) * 1000 / Stopwatch.Frequency);
                if (remain > 0) System.Threading.Thread.Sleep(remain);
            }
        }

        Console.WriteLine("mode=" + mode + " interval=" + intervalMs + " scans=" + scans + " avg_us=" + (totalScanTicks * 1000000L / Stopwatch.Frequency / Math.Max(1, scans)) +
            " bytes=" + totalBytes + " hits=" + hits + " new=" + newHits + " misses=" + misses + " cpu_ms=" + Process.GetCurrentProcess().TotalProcessorTime.TotalMilliseconds.ToString("0"));
        return 0;
    }

    private static void SetHotWindow(List<Record> records, ulong regionSize)
    {
        int min = int.MaxValue, max = int.MinValue;
        foreach (Record r in records)
        {
            if (r.Offset < min) min = r.Offset;
            if (r.Offset > max) max = r.Offset;
        }
        long start = ((long)min / HotWindow) * HotWindow - HotWindow;
        if (start < 0) start = 0;
        long end = (((long)max / HotWindow) + 2) * HotWindow;
        if (end > (long)regionSize) end = (long)regionSize;
        if (end <= start) { start = 0; end = (long)regionSize; }
        try { hotBase = IntPtr.Add(hot.Base, (int)start); } catch { hotBase = hot.Base; start = 0; end = (long)regionSize; }
        hotSize = (ulong)(end - start);
    }

    private static List<RegionInfo> GetTargetRegions()
    {
        List<RegionInfo> result = new List<RegionInfo>();
        Process[] ps = Process.GetProcessesByName("QianniuLikeTarget");
        if (ps.Length == 0) return result;
        IntPtr h = Native.OpenProcess(Native.PROCESS_QUERY_INFORMATION | Native.PROCESS_VM_READ, false, ps[0].Id);
        if (h == IntPtr.Zero) return result;
        try
        {
            long addr = 0;
            while (addr < 0x7FFFFFFF0000L)
            {
                Native.MEMORY_BASIC_INFORMATION mbi;
                IntPtr got = Native.VirtualQueryEx(h, (IntPtr)addr, out mbi, (UIntPtr)Marshal.SizeOf(typeof(Native.MEMORY_BASIC_INFORMATION)));
                if (got == IntPtr.Zero) break;
                long size = mbi.RegionSize.ToInt64();
                if (size <= 0) break;
                bool commit = (mbi.State & Native.MEM_COMMIT) != 0;
                bool priv = (mbi.Type & Native.MEM_PRIVATE) != 0;
                bool readable = mbi.Protect == 0x04 || mbi.Protect == 0x08 || mbi.Protect == 0x40 || mbi.Protect == 0x80;
                if (commit && priv && readable && size >= 1024 * 1024 && size <= 1024L * 1024 * 1024)
                {
                    RegionInfo r = new RegionInfo();
                    r.Base = mbi.BaseAddress;
                    r.Size = (ulong)size;
                    result.Add(r);
                }
                addr = mbi.BaseAddress.ToInt64() + size;
            }
        }
        finally { Native.CloseHandle(h); }
        return result;
    }

    private static bool ReadRegion(RegionInfo r, byte[] buf, out int read)
    {
        read = 0;
        Process[] ps = Process.GetProcessesByName("QianniuLikeTarget");
        if (ps.Length == 0) return false;
        IntPtr h = Native.OpenProcess(Native.PROCESS_QUERY_INFORMATION | Native.PROCESS_VM_READ, false, ps[0].Id);
        if (h == IntPtr.Zero) return false;
        try
        {
            IntPtr got;
            int want = (int)Math.Min((ulong)buf.Length, r.Size);
            if (!Native.ReadProcessMemory(h, r.Base, buf, (IntPtr)want, out got)) return false;
            read = (int)got;
            return read > 0;
        }
        finally { Native.CloseHandle(h); }
    }

    private sealed class Record { public ulong Seq; public long GenTicks; public string Text; public int Offset; }

    private static List<Record> ParseBuffer(byte[] buf, int len) { return ParseBuffer(buf, 0, len); }

    private static List<Record> ParseBuffer(byte[] buf, int start, int len)
    {
        List<Record> result = new List<Record>();
        int end = start + len - RecordSize;
        for (int i = start; i <= end; i++)
        {
            if (buf[i] != Magic[0] || buf[i + 1] != Magic[1] || buf[i + 2] != Magic[2] || buf[i + 3] != Magic[3] ||
                buf[i + 4] != Magic[4] || buf[i + 5] != Magic[5] || buf[i + 6] != Magic[6]) continue;
            ulong seq = BitConverter.ToUInt64(buf, i + 8);
            long gen = BitConverter.ToInt64(buf, i + 16);
            int msgLen = BitConverter.ToInt32(buf, i + 32);
            if (seq == 0 || gen < 638000000000000000L || msgLen < 0 || msgLen > 200) continue;
            Record r = new Record();
            r.Seq = seq; r.GenTicks = gen; r.Text = Encoding.UTF8.GetString(buf, i + 36, msgLen); r.Offset = i;
            result.Add(r);
            i += RecordSize - 1;
        }
        return result;
    }

    private static uint Fnv(byte[] buf, int start, int len)
    {
        uint hash = 2166136261;
        for (int i = start; i < start + len; i++) { hash ^= buf[i]; hash *= 16777619; }
        return hash;
    }
}
