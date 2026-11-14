using System;
using System.Diagnostics;
using System.IO;
using System.Threading;
using System.Windows.Automation;

internal static class Program
{
    private static long lastSeq;
    private static int events;

    private static int Main(string[] args)
    {
        string mode = args.Length > 0 ? args[0] : "poll";
        int intervalMs = args.Length > 1 ? int.Parse(args[1]) : 250;
        int durationMs = args.Length > 2 ? int.Parse(args[2]) : 15000;
        string outputPath = @"C:\collector_lab\uia_" + mode + "_" + intervalMs.ToString() + "ms.csv";
        AutomationElement window = null, message = null;
        long detected = 0;
        var sw = Stopwatch.StartNew();
        TimeSpan lastCpu = Process.GetCurrentProcess().TotalProcessorTime;
        using (StreamWriter log = new StreamWriter(outputPath, false))
        {
            log.WriteLine("utc_ticks,sw_ticks,seq,poll_us,event_text");
            if (mode == "event")
            {
                window = FindWindow(5000);
                if (window == null) { Console.WriteLine("window not found"); return 2; }
                AutomationPropertyChangedEventHandler handler = delegate(object sender, AutomationPropertyChangedEventArgs e)
                {
                    AutomationElement el = sender as AutomationElement;
                    if (el == null) return;
                    try
                    {
                        string text = el.Current.Name;
                        if (string.IsNullOrEmpty(text) || text.IndexOf("客户消息", StringComparison.Ordinal) < 0) return;
                        long ticks = DateTime.UtcNow.Ticks;
                        ulong seq = ParseSeq(text);
                        if ((long)seq > lastSeq)
                        {
                            lastSeq = (long)seq; events++; detected++;
                            log.WriteLine(ticks.ToString() + "," + Stopwatch.GetTimestamp().ToString() + "," + seq.ToString() + ",0," + text);
                            log.Flush();
                        }
                    }
                    catch { }
                };
                Automation.AddAutomationPropertyChangedEventHandler(window, TreeScope.Element | TreeScope.Descendants, handler, ValuePattern.ValueProperty);
                Thread.Sleep(durationMs);
                Automation.RemoveAutomationPropertyChangedEventHandler(window, handler);
            }
            else
            {
                long end = Environment.TickCount + durationMs;
                while (Environment.TickCount < end)
                {
                    long t0 = Stopwatch.GetTimestamp();
                    long ticks = DateTime.UtcNow.Ticks;
                    try
                    {
                        if (window == null) window = FindWindow(0);
                        if (window != null)
                        {
                            if (message == null) message = FindMessage(window);
                            if (message != null)
                            {
                                string text = message.Current.Name;
                                if (string.IsNullOrEmpty(text)) { ValuePattern vp = (ValuePattern)message.GetCurrentPattern(ValuePattern.Pattern); text = vp.Current.Value; }
                                ulong seq = ParseSeq(text);
                                if (seq > (ulong)lastSeq)
                                {
                                    lastSeq = (long)seq; events++; detected++;
                                    log.WriteLine(ticks.ToString() + "," + t0.ToString() + "," + seq.ToString() + ",0," + text);
                                    log.Flush();
                                }
                            }
                        }
                    }
                    catch { window = null; message = null; }
                    long t1 = Stopwatch.GetTimestamp();
                    log.WriteLine(ticks.ToString() + "," + t0.ToString() + "," + lastSeq.ToString() + "," + ((t1 - t0) * 1000000L / Stopwatch.Frequency).ToString() + ",");
                    int remain = intervalMs - (int)((Stopwatch.GetTimestamp() - t0) * 1000 / Stopwatch.Frequency);
                    if (remain > 0) Thread.Sleep(remain);
                }
            }
        }
        TimeSpan cpu = Process.GetCurrentProcess().TotalProcessorTime - lastCpu;
        Console.WriteLine("mode=" + mode + " interval=" + intervalMs + " detections=" + detected + " events=" + events + " cpu_ms=" + cpu.TotalMilliseconds.ToString("0") + " elapsed_ms=" + sw.ElapsedMilliseconds);
        return 0;
    }

    private static AutomationElement FindWindow(int timeoutMs)
    {
        long end = Environment.TickCount + timeoutMs;
        do
        {
            try
            {
                AutomationElement root = AutomationElement.RootElement;
                PropertyCondition cond = new PropertyCondition(AutomationElement.NameProperty, "QianniuLikeTarget");
                AutomationElement win = root.FindFirst(TreeScope.Children, cond);
                if (win != null) return win;
            }
            catch { }
            Thread.Sleep(100);
        } while (Environment.TickCount < end);
        return null;
    }

    private static AutomationElement FindMessage(AutomationElement window)
    {
        PropertyCondition cond = new PropertyCondition(AutomationElement.AutomationIdProperty, "CurrentMessage");
        AutomationElement el = window.FindFirst(TreeScope.Element | TreeScope.Descendants, cond);
        if (el == null)
        {
            Condition isEdit = new PropertyCondition(AutomationElement.ControlTypeProperty, ControlType.Edit);
            el = window.FindFirst(TreeScope.Element | TreeScope.Descendants, isEdit);
        }
        return el;
    }

    private static ulong ParseSeq(string text)
    {
        int pos = text.IndexOf("seq=", StringComparison.Ordinal);
        if (pos < 0) return 0;
        pos += 4;
        ulong v = 0;
        while (pos < text.Length && text[pos] >= '0' && text[pos] <= '9') { v = v * 10 + (ulong)(text[pos] - '0'); pos++; }
        return v;
    }
}
