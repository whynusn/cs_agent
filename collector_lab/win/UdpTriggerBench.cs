using System;
using System.Diagnostics;
using System.IO;
using System.Net.Sockets;
using System.Text;
using System.Threading;

internal static class Program
{
    private static int Main(string[] args)
    {
        int durationMs = args.Length > 0 ? int.Parse(args[0]) : 15000;
        int packets = 0, invalid = 0;
        var sw = Stopwatch.StartNew();
        using (StreamWriter log = new StreamWriter(@"C:\collector_lab\udp_events.csv", false))
        using (UdpClient client = new UdpClient(50000))
        {
            log.WriteLine("recv_utc_ticks,seq,gen_ticks,latency_us");
            client.Client.ReceiveTimeout = Math.Max(100, durationMs);
            long end = Environment.TickCount + durationMs;
            while (Environment.TickCount < end)
            {
                try
                {
                    var ep = new System.Net.IPEndPoint(System.Net.IPAddress.Loopback, 0);
                    byte[] data = client.Receive(ref ep);
                    long ticks = DateTime.UtcNow.Ticks;
                    if (data.Length < 24) { invalid++; continue; }
                    ulong seq = BitConverter.ToUInt64(data, 0);
                    long gen = BitConverter.ToInt64(data, 8);
                    packets++;
                    log.WriteLine(ticks.ToString() + "," + seq.ToString() + "," + gen.ToString() + "," + ((ticks - gen) * 10).ToString());
                    log.Flush();
                }
                catch (SocketException) { break; }
                catch { invalid++; }
            }
        }
        Console.WriteLine("udp_packets=" + packets + " invalid=" + invalid + " elapsed_ms=" + sw.ElapsedMilliseconds);
        return 0;
    }
}
