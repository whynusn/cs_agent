using System;
using System.Collections.Generic;
using System.Text;
using CsAgent.Collector;
using Xunit;

namespace CsAgent.Collector.Tests
{
    public class CollectorParserTests
    {
        private const string OperatorAccount = "tb940472610424";
        private const string OperatorUserId = "2223362706600";
        private const string BuyerId = "2218407736478";
        private const string BuyerNick = "tb764728668";
        private const string ConversationId = "2223047093745.1-2218407736478.1#11001@cntaobao";

        [Fact]
        public void IdentityDiscovery_ReadsAccountFromWindowTitle()
        {
            var config = new CollectorConfig { OperatorAccount = "wangyu" };

            OperatorIdentityDiscovery.FromWindowTitle(config, OperatorAccount + ":达芬奇-接待中心");

            Assert.Equal(OperatorAccount, config.OperatorAccount);
        }

        [Fact]
        public void IdentityDiscovery_ReplaysMemoryFixtures()
        {
            var config = new CollectorConfig { OperatorAccount = "", OperatorUserId = "" };
            string fixture =
                "padding-padding-padding" +
                "longNick" + OperatorAccount + ":达芬奇" +
                "\x01\x02qn_login_records" +
                "{\"3|" + BuyerId + "\":1794628124116,\"3|" + OperatorUserId + "\":1794704327469}" +
                "trailing-bytes";
            byte[] buffer = Encoding.UTF8.GetBytes(fixture);

            OperatorIdentityDiscovery.ScanBuffer(config, buffer, 0, buffer.Length);

            Assert.Equal(OperatorAccount, config.OperatorAccount);
            Assert.Equal(OperatorUserId, config.OperatorUserId);
        }

        [Fact]
        public void IdentityDiscovery_IgnoresOlderLoginRecord()
        {
            var config = new CollectorConfig { OperatorUserId = BuyerId };
            string fixture = "qn_login_records{\"3|" + BuyerId + "\":1794628124116,\"3|" + OperatorUserId + "\":1794704327469}";
            byte[] buffer = Encoding.UTF8.GetBytes(fixture);

            OperatorIdentityDiscovery.ScanBuffer(config, buffer, 0, buffer.Length);

            Assert.Equal(OperatorUserId, config.OperatorUserId);
        }

        [Fact]
        public void MessagePackParser_ParsesOutgoingTargetRecordsAndRoles()
        {
            var config = new CollectorConfig
            {
                CollectorId = "collector-1",
                ShopId = "MjIyMzA0NzA5Mzc0NQ",
                OperatorAccount = OperatorAccount,
                OperatorUserId = OperatorUserId
            };
            long timestamp = 1794704327469L;
            byte[] payload = MessagePack(
                Map(
                    1L, Map(
                        2L, ConversationId,
                        3L, "1794704327469001",
                        5L, timestamp,
                        6L, Map(
                            2L, Map(
                                1L, "您好，稍等，我帮您查一下订单。",
                                2L, Map(
                                    "sender_nick", OperatorAccount + ":达芬奇",
                                    "receiver_nick", BuyerNick,
                                    "sender", Map("targetId", OperatorUserId, "targetType", "agent"),
                                    "receiver", Map("targetId", BuyerId, "targetType", "customer")))),
                        10L, Map("pushMsgType", "bc_chat"))));

            CollectedMessage message = QianniuMessagePackParser.Parse(payload, 0, payload.Length, 0x7f110000, config);

            Assert.NotNull(message);
            Assert.Equal("qn-1794704327469001", message.EventId);
            Assert.Equal("1794704327469001", message.Mid);
            Assert.Equal(ConversationId, message.ConversationId);
            Assert.Equal(ConversationId, message.PlatformSessionId);
            Assert.Equal(BuyerNick, message.BuyerId);
            Assert.Equal(OperatorAccount, message.OperatorAccount);
            Assert.Equal(OperatorUserId, message.SenderId);
            Assert.Equal(BuyerId, message.ReceiverId);
            Assert.Equal("agent", message.SenderRole);
            Assert.Equal("customer", message.ReceiverRole);
            Assert.Equal("out", message.Direction);
            Assert.Equal("memory_msgpack", message.DetectionSource);
            Assert.Equal("您好，稍等，我帮您查一下订单。", message.MessageText);
            Assert.Equal(DateTimeOffset.FromUnixTimeMilliseconds(timestamp).UtcDateTime, message.OccurredAt);
        }

        [Fact]
        public void MessagePackParser_ParsesIncomingBuyerMessage()
        {
            var config = new CollectorConfig
            {
                CollectorId = "collector-1",
                ShopId = "shop",
                OperatorAccount = OperatorAccount,
                OperatorUserId = OperatorUserId
            };
            long timestamp = 1794704330000L;
            byte[] payload = MessagePack(
                Map(
                    1L, Map(
                        2L, ConversationId,
                        3L, "1794704330000002",
                        5L, timestamp,
                        6L, Map(
                            2L, Map(
                                1L, "我这边付款失败了",
                                2L, Map(
                                    "sender_nick", BuyerNick,
                                    "receiver_nick", OperatorAccount,
                                    "sender", Map("targetId", BuyerId),
                                    "receiver", Map("targetId", OperatorUserId)))))));

            CollectedMessage message = QianniuMessagePackParser.Parse(payload, 0, payload.Length, 0x7f120000, config);

            Assert.NotNull(message);
            Assert.Equal(BuyerId, message.SenderId);
            Assert.Equal(OperatorUserId, message.ReceiverId);
            Assert.Equal("customer", message.SenderRole);
            Assert.Equal("agent", message.ReceiverRole);
            Assert.Equal("in", message.Direction);
            Assert.Equal(BuyerNick, message.BuyerId);
        }

        [Fact]
        public void JsonLikeParser_ReplaysExplicitTargetFixture()
        {
            var config = new CollectorConfig
            {
                CollectorId = "collector-1",
                ShopId = "shop",
                OperatorAccount = OperatorAccount,
                OperatorUserId = OperatorUserId
            };
            string fixture = "{\"mid\":\"1794704330000003\",\"content\":\"订单已经重新提交了\",\"sid\":\"" + ConversationId + "\"," +
                "\"sender\":\"" + BuyerNick + "\",\"receiver\":\"" + OperatorAccount + ":达芬奇\"," +
                "\"senderTargetId\":\"" + BuyerId + "\",\"receiverTargetId\":\"" + OperatorUserId + "\"," +
                "\"msgType\":\"text\",\"timestamp\":1794704330000}";
            byte[] buffer = Encoding.UTF8.GetBytes(fixture);

            CollectedMessage message = QianniuJsonLikeParser.Parse(
                buffer, fixture.IndexOf("\"mid\"", StringComparison.Ordinal), buffer.Length, false, 0x7f130000, true, config);

            Assert.NotNull(message);
            Assert.Equal("1794704330000003", message.Mid);
            Assert.Equal(ConversationId, message.ConversationId);
            Assert.Equal(BuyerId, message.SenderId);
            Assert.Equal(OperatorUserId, message.ReceiverId);
            Assert.Equal("customer", message.SenderRole);
            Assert.Equal("agent", message.ReceiverRole);
            Assert.Equal("in", message.Direction);
            Assert.Equal(BuyerNick, message.BuyerId);
            Assert.Equal(OperatorAccount, message.OperatorAccount);
            Assert.Equal("订单已经重新提交了", message.MessageText);
        }

        [Fact]
        public void JsonLikeParser_RequiresEnvelope()
        {
            var config = new CollectorConfig { OperatorAccount = OperatorAccount };
            byte[] buffer = Encoding.UTF8.GetBytes("some unrelated memory text without message fields");

            CollectedMessage message = QianniuJsonLikeParser.Parse(buffer, 0, buffer.Length, false, 0, true, config);

            Assert.Null(message);
        }

        private static byte[] MessagePack(byte[] value) { return value; }

        private static byte[] Map(params object[] pairs)
        {
            if (pairs == null || pairs.Length % 2 != 0) throw new ArgumentException("pairs");
            int count = pairs.Length / 2;
            List<byte> body = new List<byte>();
            for (int i = 0; i < pairs.Length; i += 2)
            {
                body.AddRange(Encode(pairs[i]));
                body.AddRange(Encode(pairs[i + 1]));
            }

            List<byte> result = new List<byte>();
            if (count <= 15)
            {
                result.Add((byte)(0x80 | count));
            }
            else if (count <= ushort.MaxValue)
            {
                result.Add(0xde);
                result.Add((byte)(count >> 8));
                result.Add((byte)count);
            }
            else
            {
                result.Add(0xdf);
                result.Add((byte)(count >> 24));
                result.Add((byte)(count >> 16));
                result.Add((byte)(count >> 8));
                result.Add((byte)count);
            }
            result.AddRange(body);
            return result.ToArray();
        }

        private static byte[] Encode(object value)
        {
            if (value is byte[] bytes) return bytes;
            if (value is string text) return EncodeString(text);
            if (value is long || value is int || value is short || value is byte) return EncodeLong(Convert.ToInt64(value));
            throw new NotSupportedException(value == null ? "null" : value.GetType().Name);
        }

        private static byte[] EncodeString(string value)
        {
            byte[] bytes = Encoding.UTF8.GetBytes(value);
            List<byte> result = new List<byte>();
            if (bytes.Length <= 31)
            {
                result.Add((byte)(0xa0 | bytes.Length));
            }
            else if (bytes.Length <= byte.MaxValue)
            {
                result.Add(0xd9);
                result.Add((byte)bytes.Length);
            }
            else if (bytes.Length <= ushort.MaxValue)
            {
                result.Add(0xda);
                result.Add((byte)(bytes.Length >> 8));
                result.Add((byte)bytes.Length);
            }
            else
            {
                result.Add(0xdb);
                result.Add((byte)(bytes.Length >> 24));
                result.Add((byte)(bytes.Length >> 16));
                result.Add((byte)(bytes.Length >> 8));
                result.Add((byte)bytes.Length);
            }
            result.AddRange(bytes);
            return result.ToArray();
        }

        private static byte[] EncodeLong(long value)
        {
            if (value >= 0 && value <= 127) return new byte[] { (byte)value };
            if (value < 0 && value >= -32) return new byte[] { unchecked((byte)value) };
            if (value >= 0 && value <= byte.MaxValue) return new byte[] { 0xcc, (byte)value };
            if (value >= 0 && value <= ushort.MaxValue)
            {
                return new byte[] { 0xcd, (byte)(value >> 8), (byte)value };
            }
            if (value >= 0 && value <= uint.MaxValue)
            {
                return new byte[]
                {
                    0xce,
                    (byte)(value >> 24),
                    (byte)(value >> 16),
                    (byte)(value >> 8),
                    (byte)value
                };
            }
            if (value >= 0)
            {
                return new byte[]
                {
                    0xcf,
                    (byte)(value >> 56),
                    (byte)(value >> 48),
                    (byte)(value >> 40),
                    (byte)(value >> 32),
                    (byte)(value >> 24),
                    (byte)(value >> 16),
                    (byte)(value >> 8),
                    (byte)value
                };
            }
            throw new NotSupportedException("negative integers beyond fixint are not needed by these fixtures");
        }
    }
}
