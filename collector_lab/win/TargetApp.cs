using System;
using System.Diagnostics;
using System.IO;
using System.Net.Sockets;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;
using System.Windows.Forms;

internal static class Native
{
    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern IntPtr VirtualAlloc(IntPtr lpAddress, UIntPtr dwSize, uint flAllocationType, uint flProtect);

    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern bool VirtualLock(IntPtr lpAddress, UIntPtr dwSize);
}

internal sealed class TargetForm : Form
{
    private readonly int intervalMs;
    private readonly int maxMessages;
    private readonly int regionMb;
    private IntPtr mem = IntPtr.Zero;
    private ulong regionBytes;
    private ulong seq;
    private System.Windows.Forms.Timer timer;
    private TextBox currentMessage;
    private ListBox history;
    private Label status;
    private UdpClient udp;
    private readonly object fileLock = new object();
    private const string LogPath = @"C:\collector_lab\target_events.csv";

    public TargetForm(int intervalMs, int maxMessages, int regionMb)
    {
        this.intervalMs = intervalMs;
        this.maxMessages = (uint)maxMessages > 0 ? maxMessages : 120;
        this.regionMb = regionMb;

        Text = "QianniuLikeTarget";
        Width = 720;
        Height = 480;
        StartPosition = FormStartPosition.CenterScreen;
        TopMost = true;

        currentMessage = new TextBox();
        currentMessage.Name = "CurrentMessage";
        currentMessage.Location = new System.Drawing.Point(20, 20);
        currentMessage.Width = 660;
        currentMessage.ReadOnly = true;

        history = new ListBox();
        history.Name = "MessageHistory";
        history.Location = new System.Drawing.Point(20, 60);
        history.Width = 660;
        history.Height = 300;

        status = new Label();
        status.Name = "StatusLabel";
        status.Location = new System.Drawing.Point(20, 380);
        status.Width = 660;
        status.Text = "starting";

        Controls.Add(currentMessage);
        Controls.Add(history);
        Controls.Add(status);

        timer = new System.Windows.Forms.Timer();
        timer.Interval = this.intervalMs;
        timer.Tick += OnTick;

        udp = new UdpClient();
        udp.Connect("127.0.0.1", 50000);

        Load += OnFormLoad;
    }

    private void OnFormLoad(object sender, EventArgs e)
    {
        regionBytes = (ulong)regionMb * 1024UL * 1024UL;
        mem = Native.VirtualAlloc(IntPtr.Zero, (UIntPtr)regionBytes, 0x3000, 0x04);
        if (mem == IntPtr.Zero) throw new OutOfMemoryException("VirtualAlloc failed");
        Native.VirtualLock(mem, (UIntPtr)regionBytes);
        File.WriteAllText(@"C:\collector_lab\target_mem.txt", mem.ToInt64().ToString("X16") + "," + Process.GetCurrentProcess().Id.ToString() + "\r\n");
        FillNoise();
        lock (fileLock)
        {
            File.WriteAllText(LogPath, "gen_ticks,sw_ticks,seq,file_ticks\r\n");
        }
        status.Text = "ready";
        timer.Start();
    }

    private void FillNoise()
    {
        byte[] noise = new byte[1024 * 1024];
        Random rnd = new Random(12345);
        for (int off = 0; off < (int)regionBytes; off += noise.Length)
        {
            rnd.NextBytes(noise);
            Marshal.Copy(noise, 0, IntPtr.Add(mem, off), noise.Length);
        }
    }

    private void OnTick(object sender, EventArgs e)
    {
        seq++;
        long genTicks = DateTime.UtcNow.Ticks;
        long swTicks = Stopwatch.GetTimestamp();
        string text = "客户消息 #" + seq.ToString() + " 需要退款";
        byte[] record = BuildRecord(seq, genTicks, swTicks, text);

        int slot = (int)((seq - 1) % 4096UL);
        int offset = slot * 256;
        Marshal.Copy(record, 0, IntPtr.Add(mem, offset), record.Length);

        long fileTicks = DateTime.UtcNow.Ticks;
        lock (fileLock)
        {
            File.AppendAllText(LogPath,
                genTicks.ToString() + "," + swTicks.ToString() + "," + seq.ToString() + "," + fileTicks.ToString() + "\r\n");
        }

        SendUdp(seq, genTicks, swTicks);

        currentMessage.Text = text + " | seq=" + seq.ToString();
        history.Items.Insert(0, text);
        if (history.Items.Count > 50) history.Items.RemoveAt(50);
        status.Text = "last_seq=" + seq.ToString();

        if (seq >= (ulong)maxMessages)
        {
            timer.Stop();
            status.Text = "done seq=" + seq.ToString();
        }
    }

    private byte[] BuildRecord(ulong seq, long genTicks, long swTicks, string text)
    {
        byte[] rec = new byte[256];
        byte[] magic = Encoding.UTF8.GetBytes("QNLKMSG");
        Array.Copy(magic, 0, rec, 0, magic.Length);
        Array.Copy(BitConverter.GetBytes(seq), 0, rec, 8, 8);
        Array.Copy(BitConverter.GetBytes(genTicks), 0, rec, 16, 8);
        Array.Copy(BitConverter.GetBytes(swTicks), 0, rec, 24, 8);
        byte[] msg = Encoding.UTF8.GetBytes(text);
        int len = Math.Min(msg.Length, 200);
        Array.Copy(BitConverter.GetBytes(len), 0, rec, 32, 4);
        Array.Copy(msg, 0, rec, 36, len);
        return rec;
    }

    private void SendUdp(ulong seq, long genTicks, long swTicks)
    {
        try
        {
            byte[] packet = new byte[32];
            Array.Copy(BitConverter.GetBytes(seq), 0, packet, 0, 8);
            Array.Copy(BitConverter.GetBytes(genTicks), 0, packet, 8, 8);
            Array.Copy(BitConverter.GetBytes(swTicks), 0, packet, 16, 8);
            udp.Send(packet, packet.Length);
        }
        catch { }
    }

    protected override void OnFormClosed(FormClosedEventArgs e)
    {
        if (timer != null) timer.Stop();
        if (udp != null) udp.Close();
        base.OnFormClosed(e);
    }
}

internal static class Program
{
    [STAThread]
    private static void Main(string[] args)
    {
        int interval = args.Length > 0 ? int.Parse(args[0]) : 250;
        int count = args.Length > 1 ? int.Parse(args[1]) : 120;
        int regionMb = args.Length > 2 ? int.Parse(args[2]) : 256;
        Application.EnableVisualStyles();
        Application.SetCompatibleTextRenderingDefault(false);
        Application.Run(new TargetForm(interval, count, regionMb));
    }
}
