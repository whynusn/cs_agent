using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Text;
using System.Text.RegularExpressions;

namespace CsAgent.Collector
{
    internal sealed class CollectorConfig
    {
        public string ConfigPath = "";
        public string ServerUrl = "http://127.0.0.1:8765";
        public string Token = "";
        public string CollectorId = "";
        public string ShopId = "unknown-shop";
        public string OperatorAccount = "";
        public string OperatorUserId = "";
        public string Platform = "taobao";

        public bool MemoryEnabled = true;
        public List<string> ProcessNames = new List<string>(new string[] { "Qianniu", "qianniu", "AliWorkbench", "QianniuLikeTarget64" });
        public string SignatureText = "QNLKMSG";
        public bool JsonParserEnabled = true;
        public int FastIntervalMs = 250;
        public int SlowIntervalMs = 5000;
        public int FullIntervalMs = 15000;
        public int FastHoldMs = 30000;
        public int MaxChunkBytes = 8 * 1024 * 1024;
        public int MaxHotWindowBytes = 4 * 1024 * 1024;
        public int MaxEventsPerFullScan = 2000;
        public int MaxSeenEvents = 100000;
        public bool DebugDumpEmpty = false;

        public bool UiaEnabled = true;
        public int UiaPollIntervalMs = 1000;
        public int UiaMaxNodes = 240;

        public bool FileEnabled = false;
        public List<string> FilePathPatterns = new List<string>();

        public bool UdpEnabled = false;
        public int UdpPort = 0;

        public int HttpTimeoutMs = 8000;
        public int HeartbeatIntervalMs = 30000;
        public int RetryDelayMs = 2000;
        public int MaxPendingEvents = 5000;
        public int MaxOutboxFiles = 20000;
        public long MaxOutboxBytes = 256L * 1024 * 1024;
        public string LogDirectory = "";

        private static string GetString(Dictionary<string, string> map, string key, string fallback)
        {
            string value;
            if (map.TryGetValue(key, out value) && !string.IsNullOrWhiteSpace(value)) return value.Trim();
            return fallback;
        }

        private static int GetInt(Dictionary<string, string> map, string key, int fallback)
        {
            string value;
            if (!map.TryGetValue(key, out value) || string.IsNullOrWhiteSpace(value)) return fallback;
            int parsed;
            if (int.TryParse(value.Trim(), out parsed)) return parsed;
            return fallback;
        }

        private static long GetLong(Dictionary<string, string> map, string key, long fallback)
        {
            string value;
            if (!map.TryGetValue(key, out value) || string.IsNullOrWhiteSpace(value)) return fallback;
            long parsed;
            if (long.TryParse(value.Trim(), out parsed)) return parsed;
            return fallback;
        }

        private static bool GetBool(Dictionary<string, string> map, string key, bool fallback)
        {
            string value;
            if (!map.TryGetValue(key, out value) || string.IsNullOrWhiteSpace(value)) return fallback;
            value = value.Trim().ToLowerInvariant();
            if (value == "1" || value == "true" || value == "yes" || value == "on") return true;
            if (value == "0" || value == "false" || value == "no" || value == "off") return false;
            return fallback;
        }

        private static List<string> GetList(Dictionary<string, string> map, string key, List<string> fallback)
        {
            string value;
            if (!map.TryGetValue(key, out value) || string.IsNullOrWhiteSpace(value)) return fallback;
            return value.Split(new char[] { ',', ';' }, StringSplitOptions.RemoveEmptyEntries)
                .Select(item => item.Trim()).Where(item => item.Length > 0).ToList();
        }

        public static CollectorConfig Load(string[] args)
        {
            string explicitPath = null;
            for (int i = 0; i < args.Length - 1; i++)
            {
                if (string.Equals(args[i], "-c", StringComparison.OrdinalIgnoreCase) ||
                    string.Equals(args[i], "--config", StringComparison.OrdinalIgnoreCase))
                {
                    explicitPath = args[i + 1];
                }
            }

            string exeDir = AppDomain.CurrentDomain.BaseDirectory;
            string localPath = Path.Combine(exeDir, "collector.ini");
            string appDataPath = Path.Combine(
                Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),
                "CsAgent", "collector.ini");
            string path = null;
            if (!string.IsNullOrEmpty(explicitPath) && File.Exists(explicitPath)) path = explicitPath;
            else if (File.Exists(localPath)) path = localPath;
            else if (File.Exists(appDataPath)) path = appDataPath;

            Dictionary<string, string> map = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
            if (path != null)
            {
                string section = "";
                foreach (string rawLine in File.ReadAllLines(path))
                {
                    string line = rawLine.Trim();
                    if (line.Length == 0 || line.StartsWith("#") || line.StartsWith(";")) continue;
                    if (line.StartsWith("[") && line.EndsWith("]"))
                    {
                        section = line.Substring(1, line.Length - 2).Trim().ToLowerInvariant();
                        continue;
                    }
                    int eq = line.IndexOf('=');
                    if (eq <= 0) continue;
                    string key = section + "." + line.Substring(0, eq).Trim().ToLowerInvariant();
                    map[key] = line.Substring(eq + 1).Trim();
                }
            }

            CollectorConfig config = new CollectorConfig();
            config.ConfigPath = path ?? "";
            config.ServerUrl = GetString(map, "server.url", config.ServerUrl).TrimEnd('/');
            config.Token = GetString(map, "server.token", Environment.GetEnvironmentVariable("CS_AGENT_COLLECTOR_TOKEN") ?? "");
            config.ShopId = GetString(map, "collector.shop_id", Environment.GetEnvironmentVariable("CS_AGENT_SHOP_ID") ?? config.ShopId);
            config.Platform = GetString(map, "collector.platform", config.Platform);
            config.OperatorAccount = GetString(map, "collector.operator_account", Environment.UserName ?? "");
            config.CollectorId = GetString(map, "collector.id", Environment.MachineName ?? "collector");
            config.MemoryEnabled = GetBool(map, "memory.enabled", config.MemoryEnabled);
            config.ProcessNames = GetList(map, "memory.process_names", config.ProcessNames);
            config.SignatureText = GetString(map, "memory.signature_text", config.SignatureText);
            config.JsonParserEnabled = GetBool(map, "memory.json_parser_enabled", config.JsonParserEnabled);
            config.FastIntervalMs = Math.Max(50, GetInt(map, "memory.fast_interval_ms", config.FastIntervalMs));
            config.SlowIntervalMs = Math.Max(config.FastIntervalMs, GetInt(map, "memory.slow_interval_ms", config.SlowIntervalMs));
            config.FullIntervalMs = Math.Max(1000, GetInt(map, "memory.full_interval_ms", config.FullIntervalMs));
            config.FastHoldMs = Math.Max(1000, GetInt(map, "memory.fast_hold_ms", config.FastHoldMs));
            config.MaxChunkBytes = Math.Max(64 * 1024, GetInt(map, "memory.max_chunk_bytes", config.MaxChunkBytes));
            config.MaxHotWindowBytes = Math.Max(64 * 1024, GetInt(map, "memory.max_hot_window_bytes", config.MaxHotWindowBytes));
            config.MaxEventsPerFullScan = Math.Max(1, GetInt(map, "memory.max_events_per_full_scan", config.MaxEventsPerFullScan));
            config.MaxSeenEvents = Math.Max(1000, GetInt(map, "memory.max_seen_events", config.MaxSeenEvents));
            config.DebugDumpEmpty = GetBool(map, "memory.debug_dump_empty", config.DebugDumpEmpty);
            config.UiaEnabled = GetBool(map, "uia.enabled", config.UiaEnabled);
            config.UiaPollIntervalMs = Math.Max(100, GetInt(map, "uia.poll_interval_ms", config.UiaPollIntervalMs));
            config.UiaMaxNodes = Math.Max(20, GetInt(map, "uia.max_nodes", config.UiaMaxNodes));
            config.FileEnabled = GetBool(map, "file.enabled", config.FileEnabled);
            config.FilePathPatterns = GetList(map, "file.paths", config.FilePathPatterns);
            config.UdpEnabled = GetBool(map, "udp.enabled", config.UdpEnabled);
            config.UdpPort = GetInt(map, "udp.port", config.UdpPort);
            config.HttpTimeoutMs = Math.Max(1000, GetInt(map, "server.timeout_ms", config.HttpTimeoutMs));
            config.HeartbeatIntervalMs = Math.Max(5000, GetInt(map, "server.heartbeat_interval_ms", config.HeartbeatIntervalMs));
            config.RetryDelayMs = Math.Max(250, GetInt(map, "server.retry_delay_ms", config.RetryDelayMs));
            config.MaxPendingEvents = Math.Max(1, GetInt(map, "outbox.max_pending_events", config.MaxPendingEvents));
            config.MaxOutboxFiles = Math.Max(100, GetInt(map, "outbox.max_files", config.MaxOutboxFiles));
            config.MaxOutboxBytes = Math.Max(1024L * 1024, GetLong(map, "outbox.max_bytes", config.MaxOutboxBytes));
            config.LogDirectory = GetString(map, "log.directory", Path.Combine(exeDir, "logs"));
            return config;
        }
    }

    internal static class OperatorIdentityDiscovery
    {
        private static bool _loggedAccount;
        private static bool _loggedUserId;

        public static void FromWindowTitle(CollectorConfig config, string title)
        {
            if (config == null || string.IsNullOrWhiteSpace(title)) return;
            // Workbench titles look like "tb940...:达芬奇-接待中心" after login.
            var match = System.Text.RegularExpressions.Regex.Match(title, @"^\s*([^:：\s]{3,64})\s*[:：]");
            if (!match.Success) return;
            TrySetAccount(config, match.Groups[1].Value, "window_title");
        }

        public static void ScanBuffer(CollectorConfig config, byte[] buffer, int start, int length)
        {
            if (config == null || buffer == null || length <= 0) return;
            int end = start + length;

            int nickIndex = FindAscii(buffer, start, end, "longNick");
            if (nickIndex >= 0)
            {
                string text = DecodeContext(buffer, start, end, nickIndex, 2048);
                var match = System.Text.RegularExpressions.Regex.Match(text, @"longNick\s*([A-Za-z0-9_]{3,64})");
                if (match.Success) TrySetAccount(config, match.Groups[1].Value, "memory_long_nick");
            }

            int loginIndex = FindAscii(buffer, start, end, "qn_login_records");
            if (loginIndex >= 0)
            {
                string text = DecodeContext(buffer, start, end, loginIndex, 4096);
                TryParseLoginRecords(config, text);
            }
        }

        private static void TrySetAccount(CollectorConfig config, string value, string source)
        {
            if (string.IsNullOrWhiteSpace(value)) return;
            string account = value.Trim();
            if (account.Length < 3 || account.Length > 64) return;
            if (string.Equals(account, config.OperatorAccount, StringComparison.OrdinalIgnoreCase)) return;
            string previous = config.OperatorAccount;
            config.OperatorAccount = account;
            if (!_loggedAccount)
            {
                Log.Info("operator.account_discovered", "source", source, "account", account, "previous", previous);
                _loggedAccount = true;
            }
        }

        private static void TryParseLoginRecords(CollectorConfig config, string text)
        {
            if (string.IsNullOrWhiteSpace(text)) return;
            var matches = System.Text.RegularExpressions.Regex.Matches(
                text, @"""(?:3\|)?(?<uid>\d{8,20})""\s*:\s*(?<time>\d{10,20})");
            string bestUid = null;
            long bestTime = -1;
            foreach (System.Text.RegularExpressions.Match match in matches)
            {
                long time;
                if (!long.TryParse(match.Groups["time"].Value, out time)) continue;
                if (time <= bestTime) continue;
                bestTime = time;
                bestUid = match.Groups["uid"].Value;
            }
            if (string.IsNullOrWhiteSpace(bestUid) || string.Equals(bestUid, config.OperatorUserId, StringComparison.Ordinal)) return;
            string previous = config.OperatorUserId;
            config.OperatorUserId = bestUid;
            if (!_loggedUserId)
            {
                Log.Info("operator.user_id_discovered", "user_id", bestUid, "previous", previous, "timestamp", bestTime.ToString());
                _loggedUserId = true;
            }
        }

        private static string DecodeContext(byte[] buffer, int start, int end, int index, int radius)
        {
            int decodeStart = Math.Max(start, index - 256);
            int decodeEnd = Math.Min(end, index + radius);
            if (decodeEnd <= decodeStart) return "";
            return Encoding.UTF8.GetString(buffer, decodeStart, decodeEnd - decodeStart);
        }

        private static int FindAscii(byte[] buffer, int start, int end, string needle)
        {
            if (string.IsNullOrEmpty(needle) || end - start < needle.Length) return -1;
            int last = end - needle.Length;
            for (int i = start; i <= last; i++)
            {
                if (buffer[i] != needle[0]) continue;
                bool match = true;
                for (int j = 1; j < needle.Length; j++)
                {
                    if (buffer[i + j] != needle[j]) { match = false; break; }
                }
                if (match) return i;
            }
            return -1;
        }
    }

    internal static class Log
    {
        private static readonly object Lock = new object();
        private static string _path;

        public static void Initialize(string directory)
        {
            try
            {
                Directory.CreateDirectory(directory);
                _path = Path.Combine(directory, "collector.log");
            }
            catch
            {
                _path = null;
            }
        }

        public static void Info(string eventName, params string[] fields) { Write("INFO", eventName, fields); }
        public static void Warn(string eventName, params string[] fields) { Write("WARN", eventName, fields); }
        public static void Error(string eventName, params string[] fields) { Write("ERROR", eventName, fields); }

        private static void Write(string level, string eventName, string[] fields)
        {
            string line = DateTime.UtcNow.ToString("yyyy-MM-dd'T'HH:mm:ss.fff'Z'") + " " + level + " " + eventName;
            if (fields != null)
            {
                for (int i = 0; i + 1 < fields.Length; i += 2)
                {
                    line += " " + fields[i] + "=" + Encode(fields[i + 1]);
                }
            }
            line += Environment.NewLine;
            if (_path != null)
            {
                try
                {
                    lock (Lock)
                    {
                        File.AppendAllText(_path, line, Encoding.UTF8);
                        FileInfo info = new FileInfo(_path);
                        if (info.Length > 10 * 1024 * 1024)
                        {
                            string backup = _path + ".1";
                            if (File.Exists(backup)) File.Delete(backup);
                            File.Move(_path, backup);
                        }
                    }
                }
                catch { }
            }
            try { Console.Write(line); } catch { }
        }

        private static string Encode(string value)
        {
            if (value == null) return "";
            bool needsQuote = value.IndexOf(' ') >= 0 || value.IndexOf('"') >= 0 || value.IndexOf('=') >= 0;
            string safe = value.Replace("\r", "\\r").Replace("\n", "\\n");
            return needsQuote ? "\"" + safe.Replace("\"", "\\\"") + "\"" : safe;
        }
    }

    internal sealed class CollectedMessage
    {
        public string EventId;
        public string Mid;
        public string ConversationId;
        public string PlatformSessionId;
        public string BuyerId;
        public string OperatorAccount;
        public string SenderId;
        public string ReceiverId;
        public string SenderRole = "customer";
        public string ReceiverRole = "agent";
        public string MessageText;
        public DateTime OccurredAt;
        public string Direction = "in";
        public string MessageType = "text";
        public string DetectionSource;
        public ulong Sequence;
        public long OrderKey;
        public ulong MemoryAddress;
    }
}
