using System;
using System.Diagnostics;
using System.IO;
using System.Threading;

internal static class Program
{
    private static int Main(string[] args)
    {
        int durationMs = args.Length > 0 ? int.Parse(args[0]) : 15000;
        string path = @"C:\collector_lab\target_events.csv";
        long lastSeq = 0, events = 0, dedup = 0, invalid = 0;
        var sw = Stopwatch.StartNew();
        using (StreamWriter log = new StreamWriter(@"C:\collector_lab\file_events.csv", false))
        using (FileSystemWatcher watcher = new FileSystemWatcher(@"C:\collector_lab", "target_events.csv"))
        {
            log.WriteLine("event_utc_ticks,seq,gen_ticks,latency_us,dedup");
            watcher.NotifyFilter = NotifyFilters.LastWrite;
            watcher.InternalBufferSize = 65536;
            watcher.Changed += delegate(object sender, FileSystemEventArgs e)
            {
                long ticks = DateTime.UtcNow.Ticks;
                try
                {
                    string[] lines = File.ReadAllLines(path);
                    if (lines.Length < 2) return;
                    string[] parts = lines[lines.Length - 1].Split(',');
                    long gen = long.Parse(parts[0]);
                    long seq = long.Parse(parts[2]);
                    bool dup = seq <= lastSeq;
                    if (!dup) lastSeq = seq; else dedup++;
                    events++;
                    log.WriteLine(ticks.ToString() + "," + seq.ToString() + "," + gen.ToString() + "," + ((ticks - gen) * 10).ToString() + "," + (dup ? "1" : "0"));
                    log.Flush();
                }
                catch { invalid++; }
            };
            watcher.EnableRaisingEvents = true;
            Thread.Sleep(durationMs);
        }
        Console.WriteLine("file_events=" + events + " unique_seqs=" + (events - dedup) + " duplicate_events=" + dedup + " invalid=" + invalid + " elapsed_ms=" + sw.ElapsedMilliseconds);
        return 0;
    }
}
