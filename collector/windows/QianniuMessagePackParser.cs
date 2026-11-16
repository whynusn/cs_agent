using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Text;
using System.Text.RegularExpressions;

namespace CsAgent.Collector
{
    internal static class CollectorText
    {
        internal static Dictionary<object, object> AsMap(object value)
        {
            return value as Dictionary<object, object>;
        }

        internal static string AsText(object value)
        {
            return value as string;
        }

        internal static string GetMapString(Dictionary<object, object> map, string key)
        {
            if (map == null || string.IsNullOrEmpty(key)) return null;
            object value;
            if (!map.TryGetValue(key, out value)) return null;
            return value as string;
        }

        internal static string GetTargetId(Dictionary<object, object> map, params string[] keys)
        {
            if (map == null || keys == null) return null;
            foreach (string key in keys)
            {
                if (string.IsNullOrEmpty(key)) continue;
                object value;
                if (!map.TryGetValue(key, out value) || value == null) continue;

                string direct = value as string;
                if (!string.IsNullOrWhiteSpace(direct)) return direct.Trim();

                Dictionary<object, object> nested = value as Dictionary<object, object>;
                if (nested == null)
                {
                    long numeric;
                    if (value is long && (long)value > 0) return ((long)value).ToString();
                    if (value is int && (int)value > 0) return ((int)value).ToString();
                    if (long.TryParse(value.ToString(), out numeric) && numeric > 0) return numeric.ToString();
                    continue;
                }

                foreach (string idKey in new string[] { "targetId", "target_id", "userId", "user_id", "id" })
                {
                    object idValue;
                    if (!nested.TryGetValue(idKey, out idValue) || idValue == null) continue;
                    string id = idValue as string;
                    if (!string.IsNullOrWhiteSpace(id)) return id.Trim();
                    long numericId;
                    if (idValue is long && (long)idValue > 0) return ((long)idValue).ToString();
                    if (long.TryParse(idValue.ToString(), out numericId) && numericId > 0) return numericId.ToString();
                }
            }
            return null;
        }

        internal static bool IsOperatorIdentity(string value, CollectorConfig config)
        {
            if (string.IsNullOrWhiteSpace(value) || config == null) return false;
            string candidate = value.Trim();
            if (!string.IsNullOrWhiteSpace(config.OperatorAccount) &&
                string.Equals(candidate, config.OperatorAccount, StringComparison.OrdinalIgnoreCase)) return true;
            if (!string.IsNullOrWhiteSpace(config.OperatorUserId))
            {
                string uid = config.OperatorUserId;
                if (string.Equals(candidate, uid, StringComparison.Ordinal)) return true;
                if (string.Equals(candidate, "3" + uid, StringComparison.Ordinal)) return true;
            }
            return false;
        }

        internal static string FirstNonEmpty(params string[] values)
        {
            if (values == null) return null;
            foreach (string value in values)
            {
                if (!string.IsNullOrWhiteSpace(value)) return value.Trim();
            }
            return null;
        }

        internal static string CleanAliId(string nick)
        {
            if (string.IsNullOrWhiteSpace(nick)) return null;
            string value = nick;
            int colon = value.IndexOf(':');
            if (colon >= 0) value = value.Substring(0, colon);
            if (value.StartsWith("cntaobao", StringComparison.OrdinalIgnoreCase)) value = value.Substring("cntaobao".Length);
            return value.Trim();
        }

        internal static object DecodeMessagePack(byte[] buffer, int offset, int end, out int consumed)
        {
            int o = offset;
            if (o >= end) throw new EndOfStreamException();
            byte code = buffer[o++];
            object result;
            if (code <= 0x7f)
            {
                result = (long)code;
            }
            else if (code >= 0xe0)
            {
                result = (long)(sbyte)code;
            }
            else if (code >= 0x80 && code <= 0x8f)
            {
                int count = code & 0x0f;
                Dictionary<object, object> map = new Dictionary<object, object>();
                for (int i = 0; i < count; i++)
                {
                    int keyConsumed;
                    object key = DecodeMessagePack(buffer, o, end, out keyConsumed);
                    o += keyConsumed;
                    int valueConsumed;
                    object item = DecodeMessagePack(buffer, o, end, out valueConsumed);
                    o += valueConsumed;
                    if (key is Dictionary<object, object> || key is List<object>) key = "complex_key";
                    map[key] = item;
                }
                result = map;
            }
            else if (code >= 0x90 && code <= 0x9f)
            {
                int count = code & 0x0f;
                List<object> list = new List<object>(count);
                for (int i = 0; i < count; i++)
                {
                    int itemConsumed;
                    object item = DecodeMessagePack(buffer, o, end, out itemConsumed);
                    o += itemConsumed;
                    list.Add(item);
                }
                result = list;
            }
            else if (code >= 0xa0 && code <= 0xbf)
            {
                int count = code & 0x1f;
                if (o + count > end) throw new EndOfStreamException();
                result = Encoding.UTF8.GetString(buffer, o, count);
                o += count;
            }
            else if (code == 0xc0)
            {
                result = null;
            }
            else if (code == 0xc2)
            {
                result = false;
            }
            else if (code == 0xc3)
            {
                result = true;
            }
            else if (code == 0xc4 || code == 0xc5 || code == 0xc6)
            {
                long count = code == 0xc4 ? buffer[o] : (code == 0xc5 ? ((buffer[o] << 8) | buffer[o + 1]) : ((buffer[o] << 24) | (buffer[o + 1] << 16) | (buffer[o + 2] << 8) | buffer[o + 3]));
                o += code == 0xc4 ? 1 : (code == 0xc5 ? 2 : 4);
                if (count < 0 || o + count > end) throw new EndOfStreamException();
                byte[] bytes = new byte[count];
                Array.Copy(buffer, o, bytes, 0, count);
                o += (int)count;
                result = bytes;
            }
            else if (code == 0xcc)
            {
                result = (long)buffer[o]; o += 1;
            }
            else if (code == 0xcd)
            {
                result = (long)((buffer[o] << 8) | buffer[o + 1]); o += 2;
            }
            else if (code == 0xce)
            {
                result = (long)((buffer[o] << 24) | (buffer[o + 1] << 16) | (buffer[o + 2] << 8) | buffer[o + 3]); o += 4;
            }
            else if (code == 0xcf)
            {
                ulong value = 0;
                for (int i = 0; i < 8; i++) value = (value << 8) | buffer[o + i];
                o += 8;
                result = (long)value;
            }
            else if (code == 0xd0)
            {
                result = (long)(sbyte)buffer[o]; o += 1;
            }
            else if (code == 0xd1)
            {
                result = (long)(short)((buffer[o] << 8) | buffer[o + 1]); o += 2;
            }
            else if (code == 0xd2)
            {
                result = (long)(int)((buffer[o] << 24) | (buffer[o + 1] << 16) | (buffer[o + 2] << 8) | buffer[o + 3]); o += 4;
            }
            else if (code == 0xd3)
            {
                long value = 0;
                for (int i = 0; i < 8; i++) value = (value << 8) | buffer[o + i];
                o += 8;
                result = value;
            }
            else if (code == 0xd9 || code == 0xda || code == 0xdb)
            {
                long count;
                if (code == 0xd9) { count = buffer[o]; o += 1; }
                else if (code == 0xda) { count = (buffer[o] << 8) | buffer[o + 1]; o += 2; }
                else { count = (buffer[o] << 24) | (buffer[o + 1] << 16) | (buffer[o + 2] << 8) | buffer[o + 3]; o += 4; }
                if (count < 0 || o + count > end) throw new EndOfStreamException();
                result = Encoding.UTF8.GetString(buffer, o, (int)count);
                o += (int)count;
            }
            else if (code == 0xdc || code == 0xdd)
            {
                long count;
                if (code == 0xdc) { count = (buffer[o] << 8) | buffer[o + 1]; o += 2; }
                else { count = (buffer[o] << 24) | (buffer[o + 1] << 16) | (buffer[o + 2] << 8) | buffer[o + 3]; o += 4; }
                List<object> list = new List<object>();
                for (long i = 0; i < count; i++)
                {
                    int itemConsumed;
                    object item = DecodeMessagePack(buffer, o, end, out itemConsumed);
                    o += itemConsumed;
                    list.Add(item);
                }
                result = list;
            }
            else if (code == 0xde || code == 0xdf)
            {
                long count;
                if (code == 0xde) { count = (buffer[o] << 8) | buffer[o + 1]; o += 2; }
                else { count = (buffer[o] << 24) | (buffer[o + 1] << 16) | (buffer[o + 2] << 8) | buffer[o + 3]; o += 4; }
                Dictionary<object, object> map = new Dictionary<object, object>();
                for (long i = 0; i < count; i++)
                {
                    int keyConsumed;
                    object key = DecodeMessagePack(buffer, o, end, out keyConsumed);
                    o += keyConsumed;
                    int valueConsumed;
                    object item = DecodeMessagePack(buffer, o, end, out valueConsumed);
                    o += valueConsumed;
                    if (key is Dictionary<object, object> || key is List<object>) key = "complex_key";
                    map[key] = item;
                }
                result = map;
            }
            else
            {
                throw new FormatException("unsupported_messagepack_code");
            }
            consumed = o - offset;
            return result;
        }

        internal static string ExtractStringField(string text, string[] names)
        {
            foreach (string name in names)
            {
                string needle = "\"" + name + "\"";
                int fieldPos = text.IndexOf(needle, StringComparison.Ordinal);
                while (fieldPos >= 0)
                {
                    int colon = text.IndexOf(':', fieldPos + needle.Length);
                    if (colon >= 0 && colon - fieldPos <= needle.Length + 8)
                    {
                        int quote = text.IndexOf('"', colon + 1);
                        if (quote >= 0)
                        {
                            int end = quote + 1;
                            while (end < text.Length)
                            {
                                if (text[end] == '\\') { end += 2; continue; }
                                if (text[end] == '"') break;
                                end++;
                            }
                            if (end < text.Length) return text.Substring(quote + 1, end - quote - 1);
                        }
                    }
                    fieldPos = text.IndexOf(needle, fieldPos + needle.Length, StringComparison.Ordinal);
                }
            }
            return null;
        }
    }

    internal static class QianniuJsonLikeParser
    {
        internal static CollectedMessage Parse(byte[] buffer, int offset, int end, bool utf16, long address, bool requireEnvelope, CollectorConfig config)
        {
            try
            {
                int back = utf16 ? 8192 : 4096;
                int forward = utf16 ? 16384 : 8192;
                int start = Math.Max(0, offset - back);
                int stop = Math.Min(end, offset + forward);
                if (utf16)
                {
                    int remainder = start % 2;
                    if (remainder != 0) start -= remainder;
                }
                string chunk = utf16
                    ? Encoding.Unicode.GetString(buffer, start, stop - start)
                    : Encoding.UTF8.GetString(buffer, start, stop - start);
                string mid = CollectorText.ExtractStringField(chunk, new string[] { "mid", "messageId", "msgId" });
                if (string.IsNullOrWhiteSpace(mid)) return null;
                string content = CollectorText.ExtractStringField(chunk, new string[] { "content", "text", "message", "msg" });
                string sid = CollectorText.ExtractStringField(chunk, new string[] { "sid", "sessionId" });
                string cid = CollectorText.ExtractStringField(chunk, new string[] { "cid", "conversationId", "conversation_id" });
                string conversation = !string.IsNullOrWhiteSpace(sid) ? sid : cid;
                string buyer = CollectorText.ExtractStringField(chunk, new string[] { "buyerId", "buyer_id", "buyer", "unb", "fromUserId" });
                string sender = CollectorText.ExtractStringField(chunk, new string[] { "sender", "fromUser", "from" });
                string receiver = CollectorText.ExtractStringField(chunk, new string[] { "receiver", "toUser", "to" });
                string senderTarget = CollectorText.ExtractStringField(chunk, new string[] {
                    "senderTargetId", "sender_target_id", "senderId", "sender_id", "msg_sender_id", "selfTargetId"
                });
                string receiverTarget = CollectorText.ExtractStringField(chunk, new string[] {
                    "receiverTargetId", "receiver_target_id", "receiverId", "receiver_id", "msg_receiver_id"
                });
                string messageType = CollectorText.ExtractStringField(chunk, new string[] { "msgType", "messageType", "type" });
                string timeValue = CollectorText.ExtractStringField(chunk, new string[] { "occurredAt", "occurred_at", "time", "timestamp", "createTime" });

                bool hasEnvelope = !string.IsNullOrWhiteSpace(sid) || !string.IsNullOrWhiteSpace(sender) ||
                                   !string.IsNullOrWhiteSpace(receiver) || !string.IsNullOrWhiteSpace(content);
                if (requireEnvelope && !hasEnvelope) return null;
                if (!requireEnvelope && !hasEnvelope) return null;
                if (string.IsNullOrWhiteSpace(content) && string.Equals(messageType, "version", StringComparison.OrdinalIgnoreCase)) return null;

                DateTime occurred = DateTime.UtcNow;
                if (!string.IsNullOrWhiteSpace(timeValue))
                {
                    long numeric;
                    if (long.TryParse(timeValue, out numeric))
                    {
                        if (numeric > 1000000000000L) occurred = DateTimeOffset.FromUnixTimeMilliseconds(numeric).UtcDateTime;
                        else if (numeric > 1000000000L) occurred = DateTimeOffset.FromUnixTimeSeconds(numeric).UtcDateTime;
                    }
                    else
                    {
                        DateTime parsed;
                        if (DateTime.TryParse(timeValue, out parsed)) occurred = parsed.ToUniversalTime();
                    }
                }

                string conversationId = conversation;
                if (string.IsNullOrWhiteSpace(conversationId)) conversationId = (config.ShopId + "." + (string.IsNullOrWhiteSpace(buyer) ? "unknown" : buyer) + "#" + config.CollectorId);
                sender = CollectorText.FirstNonEmpty(sender, senderTarget);
                receiver = CollectorText.FirstNonEmpty(receiver, receiverTarget);
                string operatorAccount = config.OperatorAccount;
                if (string.IsNullOrWhiteSpace(operatorAccount))
                {
                    // JSON-only extraction has no reliable shop owner without config.
                    // Prefer the configured operator; otherwise use receiver as a
                    // best-effort default for inbound messages.
                    operatorAccount = receiver ?? sender;
                }
                bool senderIsOperator = CollectorText.IsOperatorIdentity(sender, config) || CollectorText.IsOperatorIdentity(senderTarget, config);
                bool receiverIsOperator = CollectorText.IsOperatorIdentity(receiver, config) || CollectorText.IsOperatorIdentity(receiverTarget, config);
                string direction = senderIsOperator && !receiverIsOperator ? "out" : "in";
                if (string.IsNullOrWhiteSpace(buyer))
                {
                    buyer = direction == "out" ? receiver : sender;
                }
                string senderRole = senderIsOperator ? "agent" : (string.IsNullOrWhiteSpace(sender) ? "unknown" : "customer");
                string receiverRole = receiverIsOperator ? "agent" : (string.IsNullOrWhiteSpace(receiver) ? "unknown" : "customer");

                CollectedMessage message = new CollectedMessage
                {
                    EventId = "qn-" + mid,
                    Mid = mid,
                    ConversationId = conversationId,
                    PlatformSessionId = conversation,
                    BuyerId = buyer,
                    OperatorAccount = operatorAccount,
                    SenderId = senderTarget ?? sender,
                    ReceiverId = receiverTarget ?? receiver,
                    SenderRole = senderRole,
                    ReceiverRole = receiverRole,
                    MessageText = content ?? "",
                    OccurredAt = occurred,
                    Direction = direction,
                    MessageType = string.IsNullOrWhiteSpace(messageType) ? "text" : messageType,
                    DetectionSource = "memory_json",
                    OrderKey = occurred.Ticks,
                    MemoryAddress = (ulong)address
                };
                if (config.DebugDumpEmpty && string.IsNullOrEmpty(message.MessageText))
                {
                }
                return message;
            }
            catch { return null; }
        }

    }

    internal static class QianniuMessagePackParser
    {
        internal static CollectedMessage Parse(byte[] buffer, int offset, int end, long address, CollectorConfig config)
        {
            try
            {
                int consumed;
                object value = CollectorText.DecodeMessagePack(buffer, offset, end, out consumed);
                Dictionary<object, object> top = CollectorText.AsMap(value);
                if (top == null) return null;
                object bodyValue;
                if (!top.TryGetValue(1L, out bodyValue)) return null;
                Dictionary<object, object> body = CollectorText.AsMap(bodyValue);
                if (body == null) return null;

                object conversationValue;
                body.TryGetValue(2L, out conversationValue);
                string conversationId = CollectorText.AsText(conversationValue);
                object messageIdValue;
                body.TryGetValue(3L, out messageIdValue);
                string messageId = CollectorText.AsText(messageIdValue);
                if (string.IsNullOrWhiteSpace(messageId)) return null;
                object timeValue;
                body.TryGetValue(5L, out timeValue);
                if (timeValue == null) return null;
                long timestamp = Convert.ToInt64(timeValue);
                if (timestamp <= 1000000000000L) return null;

                object contentRootValue;
                if (!body.TryGetValue(6L, out contentRootValue)) return null;
                Dictionary<object, object> contentRoot = CollectorText.AsMap(contentRootValue);
                if (contentRoot == null) return null;
                object contentValue;
                if (!contentRoot.TryGetValue(2L, out contentValue)) return null;
                Dictionary<object, object> contentMap = CollectorText.AsMap(contentValue);
                if (contentMap == null) return null;
                object textValue;
                contentMap.TryGetValue(1L, out textValue);
                string messageText = CollectorText.AsText(textValue);
                if (string.IsNullOrWhiteSpace(messageText)) return null;

                Dictionary<object, object> metadata = CollectorText.AsMap(contentMap[2L]);
                if (metadata == null) metadata = new Dictionary<object, object>();
                object pushValue;
                Dictionary<object, object> pushMetadata = null;
                if (body.TryGetValue(10L, out pushValue))
                {
                    pushMetadata = CollectorText.AsMap(pushValue);
                }
                string senderNick = CollectorText.GetMapString(metadata, "sender_nick");
                string receiverNick = CollectorText.GetMapString(metadata, "receiver_nick");
                if (string.IsNullOrWhiteSpace(senderNick) && pushMetadata != null) senderNick = CollectorText.GetMapString(pushMetadata, "sender_nick");
                if (string.IsNullOrWhiteSpace(receiverNick) && pushMetadata != null) receiverNick = CollectorText.GetMapString(pushMetadata, "receiver_nick");

                // Some MessageSDK payloads expose explicit target records in addition
                // to display nicknames. Prefer these when present; use nicknames as a
                // compatible fallback.
                string senderTarget = CollectorText.FirstNonEmpty(
                    CollectorText.GetTargetId(metadata, "sender", "fromUser", "from"),
                    CollectorText.GetTargetId(pushMetadata, "sender", "fromUser", "from"));
                string receiverTarget = CollectorText.FirstNonEmpty(
                    CollectorText.GetTargetId(metadata, "receiver", "toUser", "to"),
                    CollectorText.GetTargetId(pushMetadata, "receiver", "toUser", "to"));
                string sender = CollectorText.CleanAliId(senderNick) ?? senderTarget;
                string receiver = CollectorText.CleanAliId(receiverNick) ?? receiverTarget;
                if (string.IsNullOrWhiteSpace(sender) || string.IsNullOrWhiteSpace(receiver)) return null;

                string pushType = pushMetadata == null ? null : CollectorText.GetMapString(pushMetadata, "pushMsgType");
                if (!string.IsNullOrWhiteSpace(pushType) && !string.Equals(pushType, "bc_chat", StringComparison.Ordinal)) return null;

                bool senderIsOperator = CollectorText.IsOperatorIdentity(sender, config) || CollectorText.IsOperatorIdentity(senderTarget, config);
                bool receiverIsOperator = CollectorText.IsOperatorIdentity(receiver, config) || CollectorText.IsOperatorIdentity(receiverTarget, config);
                string direction = senderIsOperator && !receiverIsOperator ? "out" : "in";
                string buyer = direction == "out" ? receiver : sender;
                string operatorAccount = !string.IsNullOrWhiteSpace(config.OperatorAccount)
                    ? config.OperatorAccount
                    : (receiverIsOperator ? receiver : sender);
                string senderRole = senderIsOperator ? "agent" : "customer";
                string receiverRole = receiverIsOperator ? "agent" : "customer";

                return new CollectedMessage
                {
                    EventId = "qn-" + messageId,
                    Mid = messageId,
                    ConversationId = string.IsNullOrWhiteSpace(conversationId) ? (config.ShopId + "." + buyer + "#" + config.CollectorId) : conversationId,
                    PlatformSessionId = conversationId,
                    BuyerId = buyer,
                    OperatorAccount = operatorAccount,
                    SenderId = senderTarget ?? sender,
                    ReceiverId = receiverTarget ?? receiver,
                    SenderRole = senderRole,
                    ReceiverRole = receiverRole,
                    MessageText = messageText,
                    OccurredAt = DateTimeOffset.FromUnixTimeMilliseconds(timestamp).UtcDateTime,
                    Direction = direction,
                    MessageType = "text",
                    DetectionSource = "memory_msgpack",
                    Sequence = (ulong)timestamp,
                    OrderKey = timestamp,
                    MemoryAddress = (ulong)address
                };
            }
            catch { return null; }
        }
    }
}
