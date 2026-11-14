using System.Text.Json;
using System.Text.Json.Serialization;

namespace CSAgent.Overlay;

public sealed class OverlayConfig
{
    [JsonPropertyName("serverUrl")] public string ServerUrl { get; set; } = "http://127.0.0.1:8765";
    [JsonPropertyName("sessionKey")] public string SessionKey { get; set; } = "";
    [JsonPropertyName("overlayToken")] public string OverlayToken { get; set; } = "";
    [JsonPropertyName("pollIntervalMs")] public int PollIntervalMs { get; set; } = 1000;
    [JsonPropertyName("lastSequence")] public long LastSequence { get; set; }

    public static OverlayConfig Load(string[] args)
    {
        var config = new OverlayConfig();
        var path = Path.Combine(AppContext.BaseDirectory, "appsettings.json");
        if (File.Exists(path))
        {
            var loaded = JsonSerializer.Deserialize<OverlayConfig>(File.ReadAllText(path));
            if (loaded is not null) config = loaded;
        }

        for (var index = 0; index < args.Length - 1; index += 2)
        {
            var value = args[index + 1];
            switch (args[index].TrimStart('-').ToLowerInvariant())
            {
                case "server": config.ServerUrl = value; break;
                case "session-key": config.SessionKey = value; break;
                case "token": config.OverlayToken = value; break;
                case "interval": config.PollIntervalMs = int.Parse(value); break;
                case "last-sequence": config.LastSequence = long.Parse(value); break;
            }
        }

        var envSession = Environment.GetEnvironmentVariable("CS_AGENT_SESSION_KEY");
        if (!string.IsNullOrWhiteSpace(envSession)) config.SessionKey = envSession;
        var envToken = Environment.GetEnvironmentVariable("CS_AGENT_OVERLAY_TOKEN");
        if (!string.IsNullOrWhiteSpace(envToken)) config.OverlayToken = envToken;
        return config;
    }
}

public sealed class PushEnvelope
{
    [JsonPropertyName("type")] public string Type { get; set; } = "decision";
    [JsonPropertyName("push_id")] public string PushId { get; set; } = "";
    [JsonPropertyName("session_id")] public string SessionId { get; set; } = "";
    [JsonPropertyName("session_key")] public string SessionKey { get; set; } = "";
    [JsonPropertyName("decision_id")] public string? DecisionId { get; set; }
    [JsonPropertyName("sequence")] public long Sequence { get; set; }
    [JsonPropertyName("expires_at")] public string? ExpiresAt { get; set; }
    [JsonPropertyName("replace_key")] public string? ReplaceKey { get; set; }
    [JsonPropertyName("decision")] public DecisionPayload? Decision { get; set; }
}

public sealed class DecisionPayload
{
    [JsonPropertyName("decision")] public string? Decision { get; set; }
    [JsonPropertyName("reply_draft")] public string? ReplyDraft { get; set; }
    [JsonPropertyName("reply_drafts")] public List<string>? ReplyDrafts { get; set; }
    [JsonPropertyName("recommended_action")] public string? RecommendedAction { get; set; }
    [JsonPropertyName("action_steps")] public List<string>? ActionSteps { get; set; }
    [JsonPropertyName("reply_cautions")] public List<string>? ReplyCautions { get; set; }
    [JsonPropertyName("context_revision")] public int ContextRevision { get; set; }
}

public sealed class PushListResponse
{
    [JsonPropertyName("items")] public List<PushEnvelope> Items { get; set; } = new();
    [JsonPropertyName("last_sequence")] public long LastSequence { get; set; }
}
