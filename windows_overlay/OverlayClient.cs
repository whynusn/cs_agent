using System.Net.Http.Headers;
using System.Net.Http.Json;
using System.Text;
using System.Text.Json;

namespace CSAgent.Overlay;

public sealed class OverlayClient : IDisposable
{
    private readonly HttpClient _httpClient;
    private readonly OverlayConfig _config;

    public OverlayClient(OverlayConfig config)
    {
        _config = config;
        _httpClient = new HttpClient { BaseAddress = new Uri(config.ServerUrl.TrimEnd('/') + "/") };
        if (!string.IsNullOrWhiteSpace(config.OverlayToken))
        {
            _httpClient.DefaultRequestHeaders.Authorization = new AuthenticationHeaderValue("Bearer", config.OverlayToken);
        }
    }

    public async Task<PushListResponse> GetPushesAsync(long afterSequence, CancellationToken cancellation = default)
    {
        var url = $"v1/overlay/pushes?after_sequence={afterSequence}&limit=20";
        if (!string.IsNullOrWhiteSpace(_config.SessionKey))
        {
            url += "&session_key=" + Uri.EscapeDataString(_config.SessionKey);
        }
        if (!string.IsNullOrWhiteSpace(_config.OverlayToken))
        {
            url += "&token=" + Uri.EscapeDataString(_config.OverlayToken);
        }
        using var response = await _httpClient.GetAsync(url, cancellation);
        response.EnsureSuccessStatusCode();
        return await response.Content.ReadFromJsonAsync<PushListResponse>(cancellationToken: cancellation)
               ?? new PushListResponse();
    }

    public async Task SendActionAsync(string pushId, string action, CancellationToken cancellation = default)
    {
        var url = $"v1/overlay/pushes/{Uri.EscapeDataString(pushId)}/action";
        if (!string.IsNullOrWhiteSpace(_config.OverlayToken))
        {
            url += "?token=" + Uri.EscapeDataString(_config.OverlayToken);
        }
        using var response = await _httpClient.PostAsync(
            url,
            new StringContent(JsonSerializer.Serialize(new { action }), Encoding.UTF8, "application/json"),
            cancellation
        );
        response.EnsureSuccessStatusCode();
    }

    public void Dispose()
    {
        _httpClient.Dispose();
    }
}
