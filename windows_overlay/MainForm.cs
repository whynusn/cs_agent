namespace CSAgent.Overlay;

public sealed class MainForm : Form
{
    private readonly OverlayConfig _config;
    private readonly OverlayClient _client;
    private readonly System.Windows.Forms.Timer _pollTimer = new();
    private long _lastSequence;
    private PushEnvelope? _currentPush;

    private readonly Label _sessionLabel = new();
    private readonly Label _statusLabel = new();
    private readonly TextBox _draftBox = new();
    private readonly ListBox _stepsList = new();
    private readonly Button _copyButton = new();
    private readonly Button _confirmButton = new();
    private readonly Button _dismissButton = new();
    private readonly Button _reportButton = new();

    public MainForm(OverlayConfig config)
    {
        _config = config;
        _client = new OverlayClient(config);
        _lastSequence = config.LastSequence;
        InitializeUi();
        _pollTimer.Interval = Math.Max(300, config.PollIntervalMs);
        _pollTimer.Tick += async (_, _) => await PollOnceAsync();
        _pollTimer.Start();
    }

    private void InitializeUi()
    {
        Text = "CS Agent — 千牛服务助手";
        FormBorderStyle = FormBorderStyle.None;
        StartPosition = FormStartPosition.Manual;
        Location = new Point(Screen.PrimaryScreen!.WorkingArea.Right - 430, Screen.PrimaryScreen.WorkingArea.Top + 48);
        Size = new Size(410, 330);
        TopMost = true;
        ShowInTaskbar = false;
        BackColor = Color.FromArgb(18, 24, 38);
        ForeColor = Color.White;

        _sessionLabel.Dock = DockStyle.Top;
        _sessionLabel.Height = 28;
        _sessionLabel.Text = string.IsNullOrWhiteSpace(_config.SessionKey) ? "未绑定会话" : _config.SessionKey;
        _sessionLabel.ForeColor = Color.FromArgb(148, 197, 255);

        _statusLabel.Dock = DockStyle.Top;
        _statusLabel.Height = 24;
        _statusLabel.Text = "正在连接本地决策服务…";
        _statusLabel.ForeColor = Color.FromArgb(170, 180, 200);

        _draftBox.Dock = DockStyle.Fill;
        _draftBox.Multiline = true;
        _draftBox.ReadOnly = true;
        _draftBox.ScrollBars = ScrollBars.Vertical;
        _draftBox.BackColor = Color.FromArgb(28, 36, 54);
        _draftBox.ForeColor = Color.White;
        _draftBox.Font = new Font("Microsoft YaHei UI", 11f);
        _draftBox.Text = "等待推荐话术…";

        _stepsList.Dock = DockStyle.Fill;
        _stepsList.BackColor = Color.FromArgb(28, 36, 54);
        _stepsList.ForeColor = Color.FromArgb(225, 230, 240);
        _stepsList.BorderStyle = BorderStyle.None;

        var buttons = new FlowLayoutPanel
        {
            Dock = DockStyle.Bottom,
            Height = 52,
            BackColor = Color.FromArgb(22, 29, 45),
            Padding = new Padding(8, 10, 8, 8),
        };
        foreach (var button in new[] { _copyButton, _confirmButton, _dismissButton, _reportButton })
        {
            button.AutoSize = true;
            button.MinimumSize = new Size(84, 32);
            button.FlatStyle = FlatStyle.Flat;
            button.FlatAppearance.BorderColor = Color.FromArgb(70, 90, 120);
            buttons.Controls.Add(button);
        }
        _copyButton.Text = "复制";
        _confirmButton.Text = "确认发送";
        _dismissButton.Text = "忽略";
        _reportButton.Text = "上报问题";
        _copyButton.Click += async (_, _) => await SendActionAsync("copy", copy: true);
        _confirmButton.Click += async (_, _) => await SendActionAsync("confirm");
        _dismissButton.Click += async (_, _) => await SendActionAsync("dismiss");
        _reportButton.Click += async (_, _) => await SendActionAsync("report");

        var content = new TableLayoutPanel { Dock = DockStyle.Fill, RowCount = 2, ColumnCount = 1 };
        content.RowStyles.Add(new RowStyle(SizeType.Percent, 62));
        content.RowStyles.Add(new RowStyle(SizeType.Percent, 38));
        content.Controls.Add(_draftBox, 0, 0);
        content.Controls.Add(_stepsList, 0, 1);
        Controls.Add(content);
        Controls.Add(buttons);
        Controls.Add(_statusLabel);
        Controls.Add(_sessionLabel);
    }

    private async Task PollOnceAsync()
    {
        try
        {
            var response = await _client.GetPushesAsync(_lastSequence);
            foreach (var push in response.Items)
            {
                if (push.Sequence <= _lastSequence) continue;
                _lastSequence = push.Sequence;
                _currentPush = push;
                DisplayPush(push);
            }
            _statusLabel.Text = $"已连接 · sequence {_lastSequence}";
            _statusLabel.ForeColor = Color.FromArgb(134, 220, 168);
        }
        catch (Exception)
        {
            _statusLabel.Text = "本地服务暂不可达，正在重试…";
            _statusLabel.ForeColor = Color.FromArgb(240, 170, 110);
        }
    }

    private void DisplayPush(PushEnvelope push)
    {
        var decision = push.Decision;
        _sessionLabel.Text = $"会话 {ShortKey(push.SessionKey)} · rev {push.Sequence}";
        _draftBox.Text = decision?.ReplyDraft ?? decision?.ReplyDrafts?.FirstOrDefault() ?? "本轮无草稿。";
        _stepsList.Items.Clear();
        if (!string.IsNullOrWhiteSpace(decision?.RecommendedAction))
        {
            _stepsList.Items.Add("建议：" + decision.RecommendedAction);
        }
        foreach (var step in decision?.ActionSteps ?? new List<string>())
        {
            _stepsList.Items.Add("• " + step);
        }
        foreach (var caution in decision?.ReplyCautions ?? new List<string>())
        {
            _stepsList.Items.Add("! " + caution);
        }
    }

    private async Task SendActionAsync(string action, bool copy = false)
    {
        if (_currentPush is null) return;
        if (copy)
        {
            Clipboard.SetText(_draftBox.Text);
        }
        try
        {
            await _client.SendActionAsync(_currentPush.PushId, action);
            _statusLabel.Text = $"已记录操作：{action}";
        }
        catch (Exception)
        {
            _statusLabel.Text = $"操作 {action} 未送达，请检查服务状态。";
        }
    }

    private static string ShortKey(string value)
    {
        return value.Length <= 34 ? value : value[..34] + "…";
    }

    protected override void OnFormClosed(FormClosedEventArgs e)
    {
        _pollTimer.Stop();
        _client.Dispose();
        base.OnFormClosed(e);
    }
}
