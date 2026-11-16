using System;
using System.Collections.Concurrent;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Linq;
using System.Net;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;
using System.Windows.Automation;

namespace CsAgent.Collector
{
    internal static class CollectorVersion
    {
        public const string Value = "2.0.0-alpha3";
    }

    internal sealed class OutboxStats
    {
        public int Files;
        public long Bytes;
    }

    internal static class CollectorMetrics
    {
        private static long _scanCycles;
        private static long _fullScans;
        private static long _hotScans;
        private static long _throttledScanCycles;
        private static long _parseHits;
        private static long _msgpackParseHits;
        private static long _jsonParseHits;
        private static long _signatureParseHits;
        private static long _otherParseHits;
        private static long _eventsDiscovered;
        private static long _eventsDeduplicated;
        private static long _eventsEnqueued;
        private static long _postAttempts;
        private static long _postSuccesses;
        private static long _postFailures;
        private static long _postRetries;
        private static long _queueHighWatermark;

        public static void RecordScan(bool fullScan)
        {
            Interlocked.Increment(ref _scanCycles);
            if (fullScan) Interlocked.Increment(ref _fullScans);
            else Interlocked.Increment(ref _hotScans);
        }

        public static void RecordThrottledScan()
        {
            Interlocked.Increment(ref _throttledScanCycles);
        }

        public static void RecordParseHit(string source)
        {
            Interlocked.Increment(ref _parseHits);
            string name = source ?? "";
            if (string.Equals(name, "memory_msgpack", StringComparison.Ordinal)) Interlocked.Increment(ref _msgpackParseHits);
            else if (string.Equals(name, "memory_json", StringComparison.Ordinal)) Interlocked.Increment(ref _jsonParseHits);
            else if (string.Equals(name, "memory_signature", StringComparison.Ordinal)) Interlocked.Increment(ref _signatureParseHits);
            else Interlocked.Increment(ref _otherParseHits);
        }

        public static void RecordEventDiscovered()
        {
            Interlocked.Increment(ref _eventsDiscovered);
        }

        public static void RecordEventDeduplicated()
        {
            Interlocked.Increment(ref _eventsDeduplicated);
        }

        public static void RecordEventEnqueued()
        {
            Interlocked.Increment(ref _eventsEnqueued);
        }

        public static void RecordPostAttempt()
        {
            Interlocked.Increment(ref _postAttempts);
        }

        public static void RecordPostSuccess()
        {
            Interlocked.Increment(ref _postSuccesses);
        }

        public static void RecordPostFailure()
        {
            Interlocked.Increment(ref _postFailures);
        }

        public static void RecordPostRetry()
        {
            Interlocked.Increment(ref _postRetries);
        }

        public static void RecordQueueLength(int length)
        {
            long current = Interlocked.Read(ref _queueHighWatermark);
            while (length > current)
            {
                long previous = Interlocked.CompareExchange(ref _queueHighWatermark, length, current);
                if (previous == current) break;
                current = previous;
            }
        }

        public static Dictionary<string, object> Snapshot()
        {
            Dictionary<string, object> sources = new Dictionary<string, object>();
            sources["memory_msgpack"] = Interlocked.Read(ref _msgpackParseHits);
            sources["memory_json"] = Interlocked.Read(ref _jsonParseHits);
            sources["memory_signature"] = Interlocked.Read(ref _signatureParseHits);
            sources["other"] = Interlocked.Read(ref _otherParseHits);

            Dictionary<string, object> map = new Dictionary<string, object>();
            map["scan_cycles"] = Interlocked.Read(ref _scanCycles);
            map["full_scans"] = Interlocked.Read(ref _fullScans);
            map["hot_scans"] = Interlocked.Read(ref _hotScans);
            map["throttled_scan_cycles"] = Interlocked.Read(ref _throttledScanCycles);
            map["parse_hits"] = Interlocked.Read(ref _parseHits);
            map["parse_hit_sources"] = sources;
            map["events_discovered"] = Interlocked.Read(ref _eventsDiscovered);
            map["events_deduplicated"] = Interlocked.Read(ref _eventsDeduplicated);
            map["events_enqueued"] = Interlocked.Read(ref _eventsEnqueued);
            map["post_attempts"] = Interlocked.Read(ref _postAttempts);
            map["post_successes"] = Interlocked.Read(ref _postSuccesses);
            map["post_failures"] = Interlocked.Read(ref _postFailures);
            map["post_retries"] = Interlocked.Read(ref _postRetries);
            map["queue_high_watermark"] = Interlocked.Read(ref _queueHighWatermark);
            return map;
        }
    }

    internal sealed class SeenCache
    {
        private readonly object _lock = new object();
        private readonly HashSet<string> _set = new HashSet<string>();
        private readonly Queue<string> _queue = new Queue<string>();
        private readonly int _capacity;

        public SeenCache(int capacity) { _capacity = capacity; }

        public bool TryAdd(string key)
        {
            lock (_lock)
            {
                if (_set.Contains(key)) return false;
                _set.Add(key);
                _queue.Enqueue(key);
                while (_queue.Count > _capacity)
                {
                    string old = _queue.Dequeue();
                    _set.Remove(old);
                }
                return true;
            }
        }
    }

    internal sealed class OutboxStore
    {
        private readonly string _directory;
        private readonly int _maxFiles;
        private readonly long _maxBytes;
        private readonly object _lock = new object();
        private readonly System.Web.Script.Serialization.JavaScriptSerializer _serializer =
            new System.Web.Script.Serialization.JavaScriptSerializer();
        private bool _initialized;
        private int _count;
        private long _bytes;

        public OutboxStore(string directory, int maxFiles, long maxBytes)
        {
            _directory = directory;
            _maxFiles = Math.Max(1, maxFiles);
            _maxBytes = Math.Max(1024L * 1024, maxBytes);
            try { Directory.CreateDirectory(directory); }
            catch { _directory = ""; }
        }

        public OutboxStats GetStats()
        {
            lock (_lock)
            {
                EnsureInitializedLocked();
                OutboxStats stats = new OutboxStats();
                stats.Files = _count;
                stats.Bytes = _bytes;
                return stats;
            }
        }

        private void EnsureInitializedLocked()
        {
            if (_initialized || string.IsNullOrEmpty(_directory) || !Directory.Exists(_directory)) return;
            foreach (string path in Directory.GetFiles(_directory, "*.json"))
            {
                try
                {
                    FileInfo info = new FileInfo(path);
                    _count++;
                    _bytes += info.Length;
                }
                catch { }
            }
            _initialized = true;
        }

        private static Dictionary<string, object> ToDictionary(CollectedMessage message)
        {
            Dictionary<string, object> map = new Dictionary<string, object>();
            map["event_id"] = message.EventId;
            map["mid"] = message.Mid;
            map["conversation_id"] = message.ConversationId;
            map["platform_session_id"] = message.PlatformSessionId;
            map["buyer_id"] = message.BuyerId;
            map["operator_account"] = message.OperatorAccount;
            map["sender_id"] = message.SenderId;
            map["receiver_id"] = message.ReceiverId;
            map["sender_role"] = message.SenderRole;
            map["receiver_role"] = message.ReceiverRole;
            map["message_text"] = message.MessageText;
            map["occurred_at"] = message.OccurredAt.ToUniversalTime().ToString("yyyy-MM-dd'T'HH:mm:ss.fff'Z'");
            map["direction"] = message.Direction;
            map["message_type"] = message.MessageType;
            map["detection_source"] = message.DetectionSource;
            map["sequence"] = (long)message.Sequence;
            map["memory_address"] = message.MemoryAddress.ToString("X16");
            map["order_key"] = message.OrderKey;
            return map;
        }

        public void Save(CollectedMessage message)
        {
            if (string.IsNullOrEmpty(_directory)) return;
            string json = _serializer.Serialize(ToDictionary(message));
            byte[] payload = Encoding.UTF8.GetBytes(json);
            int size = payload.Length;
            string temp = null;
            try
            {
                lock (_lock)
                {
                    EnsureInitializedLocked();
                    string path = PathFor(message.EventId);
                    if (File.Exists(path)) return;
                    temp = path + ".tmp";
                    File.WriteAllBytes(temp, payload);
                    File.Move(temp, path);
                    temp = null;
                    _count++;
                    _bytes += size;
                    EnforceLimitsLocked(path, size);
                }
            }
            catch (Exception ex)
            {
                Log.Warn("outbox.save_failed", "event_id", message.EventId, "error", ex.GetType().Name);
            }
            finally
            {
                if (temp != null)
                {
                    try { File.Delete(temp); } catch { }
                }
            }
        }

        public void Delete(string eventId)
        {
            if (string.IsNullOrEmpty(_directory)) return;
            try
            {
                lock (_lock)
                {
                    EnsureInitializedLocked();
                    string path = PathFor(eventId);
                    if (!File.Exists(path)) return;
                    FileInfo info = new FileInfo(path);
                    long size = info.Length;
                    File.Delete(path);
                    if (_count > 0) _count--;
                    _bytes = Math.Max(0, _bytes - size);
                }
            }
            catch { }
        }

        public List<CollectedMessage> Load()
        {
            List<CollectedMessage> messages = new List<CollectedMessage>();
            if (string.IsNullOrEmpty(_directory) || !Directory.Exists(_directory)) return messages;
            lock (_lock)
            {
                EnsureInitializedLocked();
                foreach (string path in Directory.GetFiles(_directory, "*.json"))
                {
                    try
                    {
                        Dictionary<string, object> map = _serializer.Deserialize<Dictionary<string, object>>(File.ReadAllText(path, Encoding.UTF8));
                        if (map == null || !map.ContainsKey("event_id")) continue;
                        CollectedMessage message = new CollectedMessage();
                        message.EventId = Convert.ToString(map["event_id"]);
                        message.Mid = Get(map, "mid");
                        message.ConversationId = Get(map, "conversation_id");
                        message.PlatformSessionId = Get(map, "platform_session_id");
                        message.BuyerId = Get(map, "buyer_id");
                        message.OperatorAccount = Get(map, "operator_account");
                        message.SenderId = Get(map, "sender_id");
                        message.ReceiverId = Get(map, "receiver_id");
                        message.SenderRole = Get(map, "sender_role", "customer");
                        message.ReceiverRole = Get(map, "receiver_role", "agent");
                        message.MessageText = Get(map, "message_text");
                        message.Direction = Get(map, "direction", "in");
                        message.MessageType = Get(map, "message_type", "text");
                        message.DetectionSource = Get(map, "detection_source", "outbox");
                        message.OccurredAt = ParseTime(Get(map, "occurred_at"));
                        message.Sequence = ToUInt64(map.ContainsKey("sequence") ? map["sequence"] : null);
                        message.MemoryAddress = ToUInt64FromHex(Get(map, "memory_address"));
                        message.OrderKey = ToInt64(map.ContainsKey("order_key") ? map["order_key"] : null);
                        messages.Add(message);
                    }
                    catch { }
                }
            }
            return messages;
        }

        private static string Get(Dictionary<string, object> map, string key, string fallback = null)
        {
            object value;
            if (!map.TryGetValue(key, out value) || value == null) return fallback;
            string text = Convert.ToString(value);
            return string.IsNullOrEmpty(text) ? fallback : text;
        }

        private static DateTime ParseTime(string value)
        {
            DateTime parsed;
            if (!string.IsNullOrEmpty(value) && DateTime.TryParse(value, out parsed)) return parsed.ToUniversalTime();
            return DateTime.UtcNow;
        }

        private static ulong ToUInt64(object value)
        {
            if (value == null) return 0;
            try { return (ulong)Convert.ToInt64(value); }
            catch { return 0; }
        }

        private static long ToInt64(object value)
        {
            if (value == null) return 0;
            try { return Convert.ToInt64(value); }
            catch { return 0; }
        }

        private static ulong ToUInt64FromHex(string value)
        {
            ulong parsed;
            if (string.IsNullOrWhiteSpace(value) || !ulong.TryParse(value, System.Globalization.NumberStyles.HexNumber, null, out parsed)) return 0;
            return parsed;
        }

        private void EnforceLimitsLocked(string currentPath, long currentSize)
        {
            if (_count <= _maxFiles && _bytes <= _maxBytes) return;
            string overflowDirectory = Path.Combine(_directory, "overflow");
            try { Directory.CreateDirectory(overflowDirectory); }
            catch { return; }

            while (_count > _maxFiles || _bytes > _maxBytes)
            {
                string oldest = null;
                DateTime oldestTime = DateTime.MaxValue;
                long oldestSize = 0;
                foreach (string path in Directory.GetFiles(_directory, "*.json"))
                {
                    try
                    {
                        FileInfo info = new FileInfo(path);
                        if (info.LastWriteTimeUtc < oldestTime)
                        {
                            oldest = path;
                            oldestTime = info.LastWriteTimeUtc;
                            oldestSize = info.Length;
                        }
                    }
                    catch { }
                }
                if (string.IsNullOrEmpty(oldest)) break;

                string destination = Path.Combine(overflowDirectory, Path.GetFileName(oldest));
                if (File.Exists(destination))
                {
                    string unique = Path.GetFileNameWithoutExtension(oldest) + "_" + Guid.NewGuid().ToString("N") + ".json";
                    destination = Path.Combine(overflowDirectory, unique);
                }
                try
                {
                    File.Move(oldest, destination);
                    if (_count > 0) _count--;
                    _bytes = Math.Max(0, _bytes - oldestSize);
                    Log.Warn("outbox.overflow_moved",
                        "event_file", Path.GetFileName(oldest),
                        "count", _count.ToString(),
                        "bytes", _bytes.ToString());
                }
                catch { break; }

                if (string.Equals(oldest, currentPath, StringComparison.OrdinalIgnoreCase)) break;
            }
        }

        private string PathFor(string eventId)
        {
            using (System.Security.Cryptography.SHA256 sha = System.Security.Cryptography.SHA256.Create())
            {
                byte[] bytes = sha.ComputeHash(Encoding.UTF8.GetBytes(eventId ?? ""));
                StringBuilder builder = new StringBuilder(64);
                foreach (byte item in bytes) builder.Append(item.ToString("x2"));
                return Path.Combine(_directory, builder.ToString() + ".json");
            }
        }
    }

    internal sealed class EventQueue
    {
        private readonly ConcurrentQueue<CollectedMessage> _queue = new ConcurrentQueue<CollectedMessage>();
        private readonly OutboxStore _outbox;

        public EventQueue(OutboxStore outbox) { _outbox = outbox; }

        public int Count { get { return _queue.Count; } }

        public void Enqueue(CollectedMessage message, bool persist = true)
        {
            if (persist) _outbox.Save(message);
            _queue.Enqueue(message);
        }

        public bool TryDequeue(out CollectedMessage message) { return _queue.TryDequeue(out message); }

        public List<CollectedMessage> LoadPersisted() { return _outbox.Load(); }
    }

    internal sealed class TriggerSignal
    {
        private readonly AutoResetEvent _event = new AutoResetEvent(false);
        private long _count;

        public void Signal(string source)
        {
            Interlocked.Increment(ref _count);
            _event.Set();
        }

        public bool Wait(int milliseconds) { return _event.WaitOne(milliseconds); }
    }

    internal sealed class MemoryRegion
    {
        public IntPtr Base;
        public ulong Size;
    }

    internal sealed class RegionCandidate
    {
        public IntPtr Base;
        public ulong Size;
        public ulong MaxSequence;
        public long MaxOrderKey;
        public int HitCount;
        public long MinOffset = long.MaxValue;
        public long MaxOffset = long.MinValue;

        public void OnHit(long offset, ulong sequence, long orderKey)
        {
            HitCount++;
            if (sequence > MaxSequence) MaxSequence = sequence;
            if (orderKey > MaxOrderKey) MaxOrderKey = orderKey;
            if (offset < MinOffset) MinOffset = offset;
            if (offset > MaxOffset) MaxOffset = offset;
        }
    }

    internal sealed class MemoryPattern
    {
        public byte[] Bytes;
        public bool IsUtf16;
        public bool IsLabRecord;
        public string Name;

        public MemoryPattern(string text, bool isUtf16, bool isLabRecord, string name)
        {
            Bytes = isUtf16 ? Encoding.Unicode.GetBytes(text) : Encoding.UTF8.GetBytes(text);
            IsUtf16 = isUtf16;
            IsLabRecord = isLabRecord;
            Name = name;
        }

        public MemoryPattern(byte[] bytes, string name)
        {
            Bytes = bytes;
            IsUtf16 = false;
            IsLabRecord = false;
            Name = name;
        }
    }

    internal sealed class MemoryScanner
    {
        private const uint ProcessQueryInformation = 0x0400;
        private const uint ProcessVmRead = 0x0010;
        private const uint MemCommit = 0x1000;
        private const uint MemPrivate = 0x20000;
        private const int RecordSize = 256;

        [StructLayout(LayoutKind.Sequential)]
        private struct MemoryBasicInformation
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
        private static extern IntPtr OpenProcess(uint access, bool inheritHandle, int processId);

        [DllImport("kernel32.dll", SetLastError = true)]
        private static extern bool CloseHandle(IntPtr handle);

        [DllImport("kernel32.dll", SetLastError = true)]
        private static extern IntPtr VirtualQueryEx(IntPtr process, IntPtr address, out MemoryBasicInformation buffer, UIntPtr length);

        [DllImport("kernel32.dll", SetLastError = true)]
        private static extern bool ReadProcessMemory(IntPtr process, IntPtr baseAddress, byte[] buffer, IntPtr size, out IntPtr read);

        private readonly CollectorConfig _config;
        private readonly SeenCache _seen;
        private readonly EventQueue _output;
        private readonly object _stateLock = new object();
        private readonly List<MemoryPattern> _patterns = new List<MemoryPattern>();
        private MemoryRegion _hotWindow;
        private Dictionary<int, uint> _pageHashes = new Dictionary<int, uint>();
        private int _targetPid;
        private string _targetName;
        private DateTime _lastFullScan = DateTime.MinValue;
        public int Scans;
        public int FullScans;
        public int NewEvents;
        public int LastNewEvents;
        public string LastStatus = "starting";

        public MemoryScanner(CollectorConfig config, SeenCache seen, EventQueue output)
        {
            _config = config;
            _seen = seen;
            _output = output;
            if (!string.IsNullOrWhiteSpace(config.SignatureText))
            {
                _patterns.Add(new MemoryPattern(config.SignatureText, false, true, "signature"));
            }
            if (config.JsonParserEnabled)
            {
                _patterns.Add(new MemoryPattern(new byte[] { 0x82, 0x01, 0x8B, 0x01, 0x81, 0x01 }, "qn_msgpack"));
                _patterns.Add(new MemoryPattern("{\"sid\":\"", false, false, "sid_json"));
                _patterns.Add(new MemoryPattern("\"mid\":\"", false, false, "json_ascii"));
                _patterns.Add(new MemoryPattern("\"mid\":\"", true, false, "json_utf16"));
            }
        }

        public void ScanOnce(bool forceFull)
        {
            Process target = FindTarget();
            if (target == null)
            {
                ResetState("target_not_found");
                return;
            }

            IntPtr handle = IntPtr.Zero;
            try
            {
                handle = OpenProcess(ProcessQueryInformation | ProcessVmRead, false, target.Id);
                if (handle == IntPtr.Zero)
                {
                    ResetState("open_process_failed");
                    return;
                }

                bool needFull = forceFull;
                MemoryRegion hot;
                lock (_stateLock)
                {
                    needFull |= _hotWindow == null || _targetPid != target.Id;
                    hot = _hotWindow;
                }

                int newEvents;
                if (needFull)
                {
                    newEvents = FullScan(handle, target);
                    _lastFullScan = DateTime.UtcNow;
                    FullScans++;
                }
                else
                {
                    newEvents = HotScan(handle, target, hot);
                }

                CollectorMetrics.RecordScan(needFull);
                Scans++;
                NewEvents += newEvents;
                LastNewEvents = newEvents;
                LastStatus = (needFull ? "full:" : "hot:") + target.Id + ":new=" + newEvents;
            }
            finally
            {
                if (handle != IntPtr.Zero) CloseHandle(handle);
                try { target.Dispose(); } catch { }
            }
        }

        public bool ShouldForceFull(DateTime now)
        {
            lock (_stateLock)
            {
                if (_hotWindow == null) return true;
                return (now - _lastFullScan).TotalMilliseconds >= _config.FullIntervalMs;
            }
        }

        private void ResetState(string reason)
        {
            lock (_stateLock)
            {
                _hotWindow = null;
                _pageHashes = new Dictionary<int, uint>();
                _targetPid = 0;
                _targetName = null;
            }
            LastStatus = reason;
        }

        private Process FindTarget()
        {
            Process best = null;
            long bestWorkingSet = -1;
            foreach (string name in _config.ProcessNames)
            {
                Process[] processes = null;
                try { processes = Process.GetProcessesByName(name); }
                catch { continue; }
                if (processes == null) continue;
                try
                {
                    foreach (Process process in processes)
                    {
                        long workingSet;
                        try { workingSet = process.WorkingSet64; }
                        catch { workingSet = 0; }
                        if (workingSet > bestWorkingSet)
                        {
                            best = process;
                            bestWorkingSet = workingSet;
                        }
                    }
                }
                finally
                {
                    foreach (Process process in processes)
                    {
                        if (ReferenceEquals(process, best)) continue;
                        try { process.Dispose(); } catch { }
                    }
                }
            }
            return best;
        }

        private static bool IsReadableRegion(MemoryBasicInformation info)
        {
            bool commit = (info.State & MemCommit) != 0;
            bool privateKey = (info.Type & MemPrivate) != 0;
            bool readable = info.Protect == 0x04 || info.Protect == 0x08 || info.Protect == 0x40 || info.Protect == 0x80;
            return commit && privateKey && readable;
        }

        private static List<MemoryRegion> GetRegions(IntPtr process)
        {
            List<MemoryRegion> regions = new List<MemoryRegion>();
            long address = 0x10000;
            while (address < 0x7FFFFFFE0000L)
            {
                MemoryBasicInformation info;
                IntPtr returned = VirtualQueryEx(process, (IntPtr)address, out info, (UIntPtr)Marshal.SizeOf(typeof(MemoryBasicInformation)));
                if (returned == IntPtr.Zero) break;
                long size = info.RegionSize.ToInt64();
                if (size <= 0) break;
                long baseAddress = info.BaseAddress.ToInt64();
                if (IsReadableRegion(info) && size >= 1024 * 1024 && size <= 1024L * 1024 * 1024)
                {
                    regions.Add(new MemoryRegion { Base = info.BaseAddress, Size = (ulong)size });
                }
                address = baseAddress + size;
            }
            return regions;
        }

        private int FullScan(IntPtr process, Process target)
        {
            List<MemoryRegion> regions = GetRegions(process);
            Dictionary<long, RegionCandidate> candidates = new Dictionary<long, RegionCandidate>();
            List<CollectedMessage> messages = new List<CollectedMessage>();
            int events = 0;

            foreach (MemoryRegion region in regions)
            {
                RegionCandidate candidate = new RegionCandidate { Base = region.Base, Size = region.Size };
                int before = messages.Count;
                ScanRegionChunked(process, region, messages, candidate);
                if (messages.Count > before || candidate.HitCount > 0) candidates[region.Base.ToInt64()] = candidate;
                if (messages.Count >= _config.MaxEventsPerFullScan) break;
            }

            RegionCandidate best = null;
            foreach (RegionCandidate candidate in candidates.Values)
            {
                if (best == null) { best = candidate; continue; }
                bool newer = candidate.MaxSequence > best.MaxSequence || candidate.MaxOrderKey > best.MaxOrderKey;
                bool similarAndLarger = candidate.MaxSequence >= best.MaxSequence && candidate.Size > best.Size;
                if (newer || similarAndLarger) best = candidate;
            }

            lock (_stateLock)
            {
                _targetPid = target.Id;
                _targetName = target.ProcessName;
                _hotWindow = null;
                _pageHashes = new Dictionary<int, uint>();
                if (best != null && best.HitCount > 0)
                {
                    long start = best.MinOffset / (1024L * 1024L);
                    start = Math.Max(0, (start - 1) * 1024L * 1024L);
                    long end = Math.Min((long)best.Size, ((best.MaxOffset / (1024L * 1024L)) + 2) * 1024L * 1024L);
                    if (end <= start) { start = 0; end = Math.Min((long)best.Size, _config.MaxHotWindowBytes); }
                    if (end - start > _config.MaxHotWindowBytes) end = start + _config.MaxHotWindowBytes;
                    _hotWindow = new MemoryRegion
                    {
                        Base = new IntPtr(best.Base.ToInt64() + start),
                        Size = (ulong)(end - start)
                    };
                }
            }

            foreach (CollectedMessage message in messages)
            {
                CollectorMetrics.RecordEventDiscovered();
                if (_seen.TryAdd(message.EventId))
                {
                    _output.Enqueue(message);
                    CollectorMetrics.RecordEventEnqueued();
                    events++;
                    if (events >= _config.MaxEventsPerFullScan) break;
                }
                else
                {
                    CollectorMetrics.RecordEventDeduplicated();
                }
            }
            return events;
        }

        private void ScanRegionChunked(IntPtr process, MemoryRegion region, List<CollectedMessage> messages, RegionCandidate candidate)
        {
            int chunkSize = _config.MaxChunkBytes;
            if (region.Size < (ulong)chunkSize) chunkSize = (int)region.Size;
            int overlap = 64 * 1024;
            ulong offset = 0;
            while (offset < region.Size)
            {
                int want = (int)Math.Min((ulong)chunkSize, region.Size - offset);
                byte[] buffer = new byte[want];
                IntPtr read;
                if (!ReadProcessMemory(process, new IntPtr(region.Base.ToInt64() + (long)offset), buffer, (IntPtr)want, out read) || read == IntPtr.Zero)
                {
                    break;
                }
                int length = (int)read;
                ScanBuffer(buffer, 0, length, region.Base.ToInt64() + (long)offset, messages, candidate);
                if (length < want) break;
                if (offset + (ulong)length >= region.Size) break;
                offset += (ulong)Math.Max(1, length - overlap);
            }
        }

        private int HotScan(IntPtr process, Process target, MemoryRegion window)
        {
            int size = (int)Math.Min(window.Size, (ulong)_config.MaxHotWindowBytes);
            byte[] buffer = new byte[size];
            IntPtr read;
            if (!ReadProcessMemory(process, window.Base, buffer, (IntPtr)size, out read) || read == IntPtr.Zero)
            {
                ResetState("hot_read_failed");
                return 0;
            }
            int length = (int)read;
            List<CollectedMessage> messages = new List<CollectedMessage>();
            RegionCandidate candidate = new RegionCandidate { Base = window.Base, Size = (ulong)length };
            int chunk = 64 * 1024;
            Dictionary<int, uint> hashes = new Dictionary<int, uint>();
            for (int offset = 0; offset < length; offset += chunk)
            {
                int len = Math.Min(chunk, length - offset);
                uint hash = FnvHash(buffer, offset, len);
                uint old;
                bool changed = !_pageHashes.TryGetValue(offset, out old) || old != hash;
                hashes[offset] = hash;
                if (changed) ScanBuffer(buffer, offset, len, window.Base.ToInt64(), messages, candidate);
            }
            lock (_stateLock)
            {
                _pageHashes = hashes;
            }

            int events = 0;
            foreach (CollectedMessage message in messages)
            {
                CollectorMetrics.RecordEventDiscovered();
                if (_seen.TryAdd(message.EventId))
                {
                    _output.Enqueue(message);
                    CollectorMetrics.RecordEventEnqueued();
                    events++;
                }
                else
                {
                    CollectorMetrics.RecordEventDeduplicated();
                }
            }
            return events;
        }

        private void ScanBuffer(byte[] buffer, int start, int length, long absoluteBase, List<CollectedMessage> messages, RegionCandidate candidate)
        {
            int end = start + length;
            OperatorIdentityDiscovery.ScanBuffer(_config, buffer, start, length);
            foreach (MemoryPattern pattern in _patterns)
            {
                int first = pattern.Bytes[0];
                for (int i = start; i <= end - pattern.Bytes.Length; i++)
                {
                    if (buffer[i] != first) continue;
                    bool match = true;
                    for (int j = 1; j < pattern.Bytes.Length; j++)
                    {
                        if (buffer[i + j] != pattern.Bytes[j]) { match = false; break; }
                    }
                    if (!match) continue;

                    CollectedMessage message = null;
                    if (pattern.IsLabRecord)
                    {
                        if (i <= end - RecordSize) message = ParseLabRecord(buffer, i, absoluteBase + i);
                    }
                    else if (string.Equals(pattern.Name, "qn_msgpack", StringComparison.Ordinal))
                    {
                        message = QianniuMessagePackParser.Parse(buffer, i, end, absoluteBase + i, _config);
                    }
                    else
                    {
                        bool requireEnvelope = string.Equals(pattern.Name, "sid_json", StringComparison.Ordinal);
                        message = QianniuJsonLikeParser.Parse(buffer, i, end, pattern.IsUtf16, absoluteBase + i, requireEnvelope, _config);
                    }
                    if (message != null)
                    {
                        messages.Add(message);
                        CollectorMetrics.RecordParseHit(message.DetectionSource);
                        if (candidate != null)
                        {
                            candidate.OnHit(i, message.Sequence, message.OrderKey);
                        }
                    }
                }
            }
        }

        private static CollectedMessage ParseLabRecord(byte[] buffer, int offset, long address)
        {
            ulong sequence = BitConverter.ToUInt64(buffer, offset + 8);
            long ticks = BitConverter.ToInt64(buffer, offset + 16);
            int messageLength = BitConverter.ToInt32(buffer, offset + 32);
            if (sequence == 0 || messageLength < 0 || messageLength > 200) return null;
            if (ticks < 630000000000000000L || ticks > 690000000000000000L) return null;
            string text = Encoding.UTF8.GetString(buffer, offset + 36, messageLength);
            return new CollectedMessage
            {
                EventId = "qn-lab-" + sequence.ToString(),
                Mid = sequence.ToString(),
                ConversationId = "lab-conversation",
                BuyerId = "lab-buyer",
                MessageText = text,
                OccurredAt = new DateTime(ticks, DateTimeKind.Utc),
                DetectionSource = "memory_signature",
                Sequence = sequence,
                OrderKey = (long)sequence,
                MemoryAddress = (ulong)address
            };
        }

        private void DumpMemoryWindow(byte[] buffer, int start, int stop, long address, string mid)
        {
            try
            {
                string directory = Path.Combine(_config.LogDirectory, "debug_dumps");
                Directory.CreateDirectory(directory);
                string name = "empty_" + (string.IsNullOrWhiteSpace(mid) ? "unknown" : mid) + "_" + address.ToString("X16") + ".bin";
                string path = Path.Combine(directory, name);
                if (File.Exists(path)) return;
                using (FileStream stream = File.Create(path))
                {
                    stream.Write(buffer, start, stop - start);
                }
                Log.Info("debug.dump_written", "mid", mid, "bytes", (stop - start).ToString());
            }
            catch { }
        }

        private static uint FnvHash(byte[] buffer, int start, int length)
        {
            uint hash = 2166136261;
            for (int i = start; i < start + length; i++)
            {
                hash ^= buffer[i];
                hash *= 16777619;
            }
            return hash;
        }
    }

    internal sealed class UiaWatcher
    {
        private readonly CollectorConfig _config;
        private readonly TriggerSignal _trigger;
        private Thread _thread;
        private bool _running;
        private AutomationPropertyChangedEventHandler _propertyHandler;
        private StructureChangedEventHandler _structureHandler;
        private AutomationElement _window;
        private int _events;
        private int _polls;
        private string _lastTextHash = "";
        private string _lastStatus = "starting";
        private long _lastSignalTick;

        public UiaWatcher(CollectorConfig config, TriggerSignal trigger)
        {
            _config = config;
            _trigger = trigger;
        }

        public string Status { get { return _lastStatus + ":events=" + _events + ":polls=" + _polls; } }

        public void Start()
        {
            if (!_config.UiaEnabled) return;
            _running = true;
            _thread = new Thread(Loop);
            _thread.SetApartmentState(ApartmentState.STA);
            _thread.IsBackground = true;
            _thread.Start();
        }

        public void Stop()
        {
            _running = false;
            Unsubscribe();
            if (_thread != null && _thread.IsAlive) _thread.Join(1000);
        }

        private void Loop()
        {
            while (_running)
            {
                try
                {
                    AutomationElement window = FindWindow();
                    if (window == null)
                    {
                        Unsubscribe();
                        _lastStatus = "window_not_found";
                        Thread.Sleep(_config.UiaPollIntervalMs);
                        continue;
                    }
                    int windowPid = GetWindowPid(window);
                    try
                    {
                        OperatorIdentityDiscovery.FromWindowTitle(_config, window.Current.Name);
                    }
                    catch { }
                    if (_window == null || _propertyHandler == null || GetWindowPid(_window) != windowPid)
                    {
                        Unsubscribe();
                        Subscribe(window);
                    }
                    PollTree(window);
                    Thread.Sleep(_config.UiaPollIntervalMs);
                }
                catch (Exception ex)
                {
                    _lastStatus = "error:" + ex.GetType().Name;
                    Unsubscribe();
                    Thread.Sleep(Math.Max(1000, _config.UiaPollIntervalMs));
                }
            }
        }

        private AutomationElement FindWindow()
        {
            foreach (string processName in _config.ProcessNames)
            {
                Process[] processes = null;
                try { processes = Process.GetProcessesByName(processName); }
                catch { continue; }
                if (processes == null) continue;
                try
                {
                    foreach (Process process in processes)
                    {
                        try
                        {
                            Condition condition = new PropertyCondition(AutomationElement.ProcessIdProperty, process.Id);
                            AutomationElement window = AutomationElement.RootElement.FindFirst(TreeScope.Children, condition);
                            if (window != null) return window;
                        }
                        catch { }
                    }
                }
                finally
                {
                    foreach (Process process in processes)
                    {
                        try { process.Dispose(); } catch { }
                    }
                }
            }
            return null;
        }

        private void Subscribe(AutomationElement window)
        {
            _window = window;
            _propertyHandler = delegate(object sender, AutomationPropertyChangedEventArgs args)
            {
                OnUiActivity("uia_property");
            };
            _structureHandler = delegate(object sender, StructureChangedEventArgs args)
            {
                OnUiActivity("uia_structure");
            };
            Automation.AddAutomationPropertyChangedEventHandler(
                _window, TreeScope.Element | TreeScope.Descendants, _propertyHandler, ValuePattern.ValueProperty);
            Automation.AddAutomationPropertyChangedEventHandler(
                _window, TreeScope.Element | TreeScope.Descendants, _propertyHandler, AutomationElement.NameProperty);
            Automation.AddStructureChangedEventHandler(
                _window, TreeScope.Element | TreeScope.Descendants, _structureHandler);
            _lastStatus = "subscribed";
            Log.Info("uia.subscribed", "pid", GetWindowPid(_window).ToString());
        }

        private void OnUiActivity(string source)
        {
            Interlocked.Increment(ref _events);
            long now = Environment.TickCount;
            long last = Interlocked.Read(ref _lastSignalTick);
            if (now - last >= 50)
            {
                Interlocked.Exchange(ref _lastSignalTick, now);
                _trigger.Signal(source);
            }
        }

        private void Unsubscribe()
        {
            if (_window == null) return;            try
            {
                if (_propertyHandler != null)
                {
                    Automation.RemoveAutomationPropertyChangedEventHandler(_window, _propertyHandler);
                }
                if (_structureHandler != null)
                {
                    Automation.RemoveStructureChangedEventHandler(_window, _structureHandler);
                }
            }
            catch { }
            _propertyHandler = null;
            _structureHandler = null;
            _window = null;
            _lastStatus = "unsubscribed";
        }

        private static int GetWindowPid(AutomationElement element)
        {
            try { return element.Current.ProcessId; }
            catch { return 0; }
        }

        private void PollTree(AutomationElement root)
        {
            Interlocked.Increment(ref _polls);
            StringBuilder builder = new StringBuilder();
            Stack<AutomationElement> stack = new Stack<AutomationElement>();
            stack.Push(root);
            int count = 0;
            while (stack.Count > 0 && count < _config.UiaMaxNodes)
            {
                AutomationElement element = stack.Pop();
                count++;
                try
                {
                    string text = element.Current.Name;
                    if (string.IsNullOrEmpty(text))
                    {
                        try
                        {
                            ValuePattern value = element.GetCurrentPattern(ValuePattern.Pattern) as ValuePattern;
                            if (value != null) text = value.Current.Value;
                        }
                        catch { }
                    }
                    if (!string.IsNullOrEmpty(text)) builder.Append(text).Append('\n');
                    TreeWalker walker = TreeWalker.ControlViewWalker;
                    AutomationElement child = walker.GetFirstChild(element);
                    while (child != null)
                    {
                        stack.Push(child);
                        child = walker.GetNextSibling(child);
                    }
                }
                catch { }
            }
            string hash = Convert.ToBase64String(Encoding.UTF8.GetBytes(builder.ToString()));
            if (hash != _lastTextHash)
            {
                _lastTextHash = hash;
                _trigger.Signal("uia_poll");
            }
            _lastStatus = "polling";
        }
    }

    internal sealed class FileWatcher
    {
        private readonly CollectorConfig _config;
        private readonly TriggerSignal _trigger;
        private readonly List<FileSystemWatcher> _watchers = new List<FileSystemWatcher>();

        public FileWatcher(CollectorConfig config, TriggerSignal trigger)
        {
            _config = config;
            _trigger = trigger;
        }

        public void Start()
        {
            if (!_config.FileEnabled) return;
            foreach (string pattern in _config.FilePathPatterns)
            {
                try
                {
                    string expanded = Environment.ExpandEnvironmentVariables(pattern);
                    string directory = expanded;
                    string filter = "*";
                    if (File.Exists(expanded))
                    {
                        directory = Path.GetDirectoryName(expanded);
                        filter = Path.GetFileName(expanded);
                    }
                    else if (!Directory.Exists(expanded))
                    {
                        Directory.CreateDirectory(directory);
                    }
                    FileSystemWatcher watcher = new FileSystemWatcher(directory, filter);
                    watcher.NotifyFilter = NotifyFilters.LastWrite | NotifyFilters.FileName | NotifyFilters.Size;
                    watcher.InternalBufferSize = 64 * 1024;
                    watcher.Changed += delegate { _trigger.Signal("file"); };
                    watcher.Created += delegate { _trigger.Signal("file"); };
                    watcher.Renamed += delegate { _trigger.Signal("file"); };
                    watcher.EnableRaisingEvents = true;
                    _watchers.Add(watcher);
                    Log.Info("file.watching", "path", expanded);
                }
                catch (Exception ex)
                {
                    Log.Warn("file.watch_failed", "path", pattern, "error", ex.GetType().Name);
                }
            }
        }

        public void Stop()
        {
            foreach (FileSystemWatcher watcher in _watchers)
            {
                try { watcher.EnableRaisingEvents = false; watcher.Dispose(); }
                catch { }
            }
            _watchers.Clear();
        }
    }

    internal sealed class UdpWatcher
    {
        private readonly CollectorConfig _config;
        private readonly TriggerSignal _trigger;
        private Thread _thread;
        private bool _running;

        public UdpWatcher(CollectorConfig config, TriggerSignal trigger)
        {
            _config = config;
            _trigger = trigger;
        }

        public void Start()
        {
            if (!_config.UdpEnabled || _config.UdpPort <= 0) return;
            _running = true;
            _thread = new Thread(Loop);
            _thread.IsBackground = true;
            _thread.Start();
        }

        public void Stop()
        {
            _running = false;
            try
            {
                using (System.Net.Sockets.UdpClient client = new System.Net.Sockets.UdpClient())
                {
                    client.Send(new byte[] { 0 }, 1, new System.Net.IPEndPoint(System.Net.IPAddress.Loopback, _config.UdpPort));
                }
            }
            catch { }
            if (_thread != null && _thread.IsAlive) _thread.Join(500);
        }

        private void Loop()
        {
            try
            {
                using (System.Net.Sockets.UdpClient client = new System.Net.Sockets.UdpClient(_config.UdpPort))
                {
                    client.Client.ReceiveTimeout = 1000;
                    while (_running)
                    {
                        try
                        {
                            System.Net.IPEndPoint endpoint = new System.Net.IPEndPoint(System.Net.IPAddress.Any, 0);
                            byte[] data = client.Receive(ref endpoint);
                            if (data != null && data.Length > 0) _trigger.Signal("udp");
                        }
                        catch (System.Net.Sockets.SocketException) { }
                    }
                }
            }
            catch (Exception ex)
            {
                Log.Warn("udp.watch_failed", "port", _config.UdpPort.ToString(), "error", ex.GetType().Name);
            }
        }
    }

    internal sealed class CollectorClient
    {
        private readonly CollectorConfig _config;

        public CollectorClient(CollectorConfig config) { _config = config; }

        public bool PostEvent(CollectedMessage message)
        {
            Dictionary<string, object> payload = new Dictionary<string, object>();
            payload["source"] = "qianniu_local_collector";
            payload["mid"] = message.Mid;
            payload["collector_id"] = _config.CollectorId;
            payload["collector_version"] = CollectorVersion.Value;
            payload["operator_account"] = message.OperatorAccount ?? _config.OperatorAccount;
            payload["detection_source"] = message.DetectionSource;
            payload["direction"] = message.Direction;
            payload["message_type"] = message.MessageType;
            if (!string.IsNullOrWhiteSpace(message.PlatformSessionId)) payload["platform_session_id"] = message.PlatformSessionId;
            if (!string.IsNullOrWhiteSpace(message.SenderId)) payload["sender_id"] = message.SenderId;
            if (!string.IsNullOrWhiteSpace(message.ReceiverId)) payload["receiver_id"] = message.ReceiverId;
            payload["sender_role"] = string.IsNullOrWhiteSpace(message.SenderRole) ? "unknown" : message.SenderRole;
            payload["receiver_role"] = string.IsNullOrWhiteSpace(message.ReceiverRole) ? "unknown" : message.ReceiverRole;
            string actorId = string.Equals(message.Direction, "out", StringComparison.OrdinalIgnoreCase)
                ? (message.OperatorAccount ?? _config.OperatorAccount)
                : message.BuyerId;
            string actorType = string.Equals(message.Direction, "out", StringComparison.OrdinalIgnoreCase) ? "agent" : "customer";
            payload["actor"] = new Dictionary<string, object>
            {
                ["id"] = actorId ?? "",
                ["type"] = actorType,
                ["sender_role"] = string.IsNullOrWhiteSpace(message.SenderRole) ? "unknown" : message.SenderRole,
                ["receiver_role"] = string.IsNullOrWhiteSpace(message.ReceiverRole) ? "unknown" : message.ReceiverRole
            };
            if (message.Sequence != 0) payload["sequence"] = message.Sequence;
            if (message.MemoryAddress != 0) payload["memory_address"] = message.MemoryAddress.ToString("X16");

            Dictionary<string, object> body = new Dictionary<string, object>();
            body["event_id"] = message.EventId;
            body["platform"] = _config.Platform;
            body["shop_id"] = _config.ShopId;
            body["conversation_id"] = message.ConversationId;
            body["event_type"] = "message";
            body["occurred_at"] = message.OccurredAt.ToUniversalTime().ToString("yyyy-MM-dd'T'HH:mm:ss.fff'Z'");
            body["buyer_id"] = message.BuyerId;
            body["message_text"] = message.MessageText;
            body["collector_id"] = _config.CollectorId;
            body["operator_account"] = message.OperatorAccount ?? _config.OperatorAccount;
            body["payload"] = payload;

            string json = new System.Web.Script.Serialization.JavaScriptSerializer().Serialize(body);
            return PostJson("/v1/platform/events", json);
        }

        public void SendHeartbeat(int queueLength, string memoryStatus, string uiaStatus, OutboxStats outbox, int maxPendingEvents)
        {
            try
            {
                Dictionary<string, object> body = new Dictionary<string, object>();
                body["collector_id"] = _config.CollectorId;
                body["shop_id"] = _config.ShopId;
                body["operator_account"] = _config.OperatorAccount;
                body["version"] = CollectorVersion.Value;
                using (Process current = Process.GetCurrentProcess())
                {
                    body["pid"] = current.Id;
                }
                body["hostname"] = Environment.MachineName;
                body["queue_length"] = queueLength;
                body["max_pending_events"] = maxPendingEvents;
                body["memory_status"] = memoryStatus;
                body["uia_status"] = uiaStatus;
                body["outbox_files"] = outbox == null ? 0 : outbox.Files;
                body["outbox_bytes"] = outbox == null ? 0L : outbox.Bytes;
                body["metrics"] = CollectorMetrics.Snapshot();
                body["occurred_at"] = DateTime.UtcNow.ToString("yyyy-MM-dd'T'HH:mm:ss.fff'Z'");
                string json = new System.Web.Script.Serialization.JavaScriptSerializer().Serialize(body);
                PostJson("/v1/platform/collectors/heartbeat", json);
                Log.Info("heartbeat.sent",
                    "queue", queueLength.ToString(),
                    "outbox_files", (outbox == null ? 0 : outbox.Files).ToString(),
                    "outbox_bytes", (outbox == null ? 0L : outbox.Bytes).ToString());
            }
            catch (Exception ex)
            {
                Log.Warn("heartbeat.failed", "error", ex.GetType().Name);
            }
        }

        private bool PostJson(string path, string json)
        {
            HttpWebRequest request = (HttpWebRequest)WebRequest.Create(_config.ServerUrl + path);
            request.Method = "POST";
            request.ContentType = "application/json";
            request.Timeout = _config.HttpTimeoutMs;
            request.ReadWriteTimeout = _config.HttpTimeoutMs;
            request.Proxy = null;
            request.Headers["X-Collector-Id"] = _config.CollectorId;
            request.Headers["X-Shop-Id"] = _config.ShopId;
            if (!string.IsNullOrWhiteSpace(_config.Token)) request.Headers["X-Collector-Token"] = _config.Token;
            byte[] bytes = Encoding.UTF8.GetBytes(json);
            request.ContentLength = bytes.Length;
            using (Stream stream = request.GetRequestStream()) { stream.Write(bytes, 0, bytes.Length); }
            try
            {
                using (HttpWebResponse response = (HttpWebResponse)request.GetResponse())
                {
                    if ((int)response.StatusCode >= 200 && (int)response.StatusCode < 300) return true;
                    throw new IOException("HTTP " + (int)response.StatusCode);
                }
            }
            catch (WebException ex)
            {
                HttpWebResponse response = ex.Response as HttpWebResponse;
                if (response != null) throw new IOException("HTTP " + (int)response.StatusCode);
                throw;
            }
        }
    }

    internal sealed class CollectorApp
    {
        private readonly CollectorConfig _config;
        private readonly TriggerSignal _trigger = new TriggerSignal();
        private readonly SeenCache _seen;
        private readonly OutboxStore _outbox;
        private readonly EventQueue _queue;
        private readonly MemoryScanner _memory;
        private readonly CollectorClient _client;
        private UiaWatcher _uia;
        private FileWatcher _file;
        private UdpWatcher _udp;
        private Thread _scanThread;
        private Thread _postThread;
        private Thread _heartbeatThread;
        private bool _running = true;
        private Mutex _mutex;
        private bool _mutexOwned;

        public CollectorApp(CollectorConfig config)
        {
            _config = config;
            _seen = new SeenCache(config.MaxSeenEvents);
            _outbox = new OutboxStore(Path.Combine(config.LogDirectory, "outbox"), config.MaxOutboxFiles, config.MaxOutboxBytes);
            _queue = new EventQueue(_outbox);
            _memory = new MemoryScanner(config, _seen, _queue);
            _client = new CollectorClient(config);
        }

        public bool TryAcquireSingleInstance()
        {
            string name = "Local\\CsAgentQianniuCollector-" + _config.CollectorId;
            _mutex = new Mutex(true, name, out _mutexOwned);
            if (!_mutexOwned)
            {
                Log.Warn("single_instance.already_running", "mutex", name);
                return false;
            }
            Log.Info("single_instance.acquired", "mutex", name);
            return true;
        }

        public void Run()
        {
            Start();
            while (_running)
            {
                Thread.Sleep(250);
            }
            Stop();
        }

        private void Start()
        {
            Log.Info("collector.start",
                "version", CollectorVersion.Value,
                "collector_id", _config.CollectorId,
                "shop_id", _config.ShopId,
                "server", _config.ServerUrl,
                "config", _config.ConfigPath);
            _uia = new UiaWatcher(_config, _trigger);
            _file = new FileWatcher(_config, _trigger);
            _udp = new UdpWatcher(_config, _trigger);
            foreach (CollectedMessage persisted in _queue.LoadPersisted())
            {
                if (_seen.TryAdd(persisted.EventId)) _queue.Enqueue(persisted, false);
            }
            if (_queue.Count > 0) Log.Info("outbox.loaded", "count", _queue.Count.ToString());
            _uia.Start();
            _file.Start();
            _udp.Start();
            _scanThread = new Thread(ScanLoop);
            _scanThread.IsBackground = true;
            _scanThread.Start();
            _postThread = new Thread(PostLoop);
            _postThread.IsBackground = true;
            _postThread.Start();
            _heartbeatThread = new Thread(HeartbeatLoop);
            _heartbeatThread.IsBackground = true;
            _heartbeatThread.Start();
        }

        public void Stop()
        {
            if (!_running) return;
            _running = false;
            try { _uia.Stop(); } catch { }
            try { _file.Stop(); } catch { }
            try { _udp.Stop(); } catch { }
            if (_scanThread != null && _scanThread.IsAlive) _scanThread.Join(1000);
            if (_postThread != null && _postThread.IsAlive) _postThread.Join(1000);
            if (_heartbeatThread != null && _heartbeatThread.IsAlive) _heartbeatThread.Join(500);
            ReleaseMutex();
            Log.Info("collector.stop", "queue", _queue.Count.ToString());
        }

        private void ReleaseMutex()
        {
            if (_mutex == null) return;
            try
            {
                if (_mutexOwned) _mutex.ReleaseMutex();
                _mutex.Dispose();
            }
            catch { }
            _mutex = null;
        }

        private void ScanLoop()
        {
            int interval = _config.FastIntervalMs;
            DateTime fastUntil = DateTime.MinValue;
            DateTime lastThrottleLog = DateTime.MinValue;
            while (_running)
            {
                int queueLength = _queue.Count;
                CollectorMetrics.RecordQueueLength(queueLength);
                if (queueLength >= _config.MaxPendingEvents)
                {
                    CollectorMetrics.RecordThrottledScan();
                    DateTime now = DateTime.UtcNow;
                    if ((now - lastThrottleLog).TotalMilliseconds >= 10000)
                    {
                        Log.Warn("scan.throttled_queue_full",
                            "queue", queueLength.ToString(),
                            "max_pending_events", _config.MaxPendingEvents.ToString(),
                            "outbox_files", _outbox.GetStats().Files.ToString());
                        lastThrottleLog = now;
                    }
                    Thread.Sleep(1000);
                    continue;
                }

                DateTime started = DateTime.UtcNow;
                bool forceFull = _memory.ShouldForceFull(started);
                try
                {
                    _memory.ScanOnce(forceFull);
                }
                catch (Exception ex)
                {
                    Log.Warn("memory.scan_failed", "error", ex.GetType().Name, "message", ex.Message);
                }

                if (_memory.LastNewEvents > 0)
                {
                    fastUntil = DateTime.UtcNow.AddMilliseconds(_config.FastHoldMs);
                    interval = _config.FastIntervalMs;
                }
                else if (DateTime.UtcNow > fastUntil)
                {
                    interval = Math.Min(_config.SlowIntervalMs, interval * 2);
                }

                int sleep = Math.Max(_config.FastIntervalMs, interval - (int)(DateTime.UtcNow - started).TotalMilliseconds);
                if (_trigger.Wait(sleep))
                {
                    fastUntil = DateTime.UtcNow.AddMilliseconds(_config.FastHoldMs);
                    interval = _config.FastIntervalMs;
                }
            }
        }

        private void PostLoop()
        {
            while (_running || _queue.Count > 0)
            {
                CollectedMessage message;
                if (!_queue.TryDequeue(out message))
                {
                    Thread.Sleep(100);
                    continue;
                }
                CollectorMetrics.RecordPostAttempt();
                try
                {
                    _client.PostEvent(message);
                    _outbox.Delete(message.EventId);
                    CollectorMetrics.RecordPostSuccess();
                    Log.Info("event.posted", "event_id", message.EventId, "source", message.DetectionSource);
                }
                catch (Exception ex)
                {
                    CollectorMetrics.RecordPostFailure();
                    Log.Warn("event.post_failed",
                        "event_id", message.EventId,
                        "source", message.DetectionSource,
                        "error", ex.GetType().Name);
                    Thread.Sleep(_config.RetryDelayMs);
                    _queue.Enqueue(message);
                    CollectorMetrics.RecordPostRetry();
                }
            }
        }

        private void HeartbeatLoop()
        {
            while (_running)
            {
                _client.SendHeartbeat(_queue.Count, _memory.LastStatus, _uia == null ? "disabled" : _uia.Status, _outbox.GetStats(), _config.MaxPendingEvents);
                Thread.Sleep(_config.HeartbeatIntervalMs);
            }
        }
    }

    internal static class Program
    {
        private static int Main(string[] args)
        {
            CollectorConfig config = CollectorConfig.Load(args);
            Log.Initialize(config.LogDirectory);
            CollectorApp app = new CollectorApp(config);
            if (!app.TryAcquireSingleInstance()) return 1;
            Console.CancelKeyPress += delegate { app.Stop(); };
            AppDomain.CurrentDomain.UnhandledException += delegate { app.Stop(); };
            app.Run();
            return 0;
        }
    }
}
