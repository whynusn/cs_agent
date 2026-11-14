namespace CSAgent.Overlay;

internal static class Program
{
    [STAThread]
    private static void Main(string[] args)
    {
        ApplicationConfiguration.Initialize();
        var config = OverlayConfig.Load(args);
        Application.Run(new MainForm(config));
    }
}
