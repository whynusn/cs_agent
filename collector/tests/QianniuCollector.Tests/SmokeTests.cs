using CsAgent.Collector;
using Xunit;

namespace CsAgent.Collector.Tests
{
    public class SmokeTests
    {
        [Fact]
        public void PureCollectorSourcesCompile()
        {
            Assert.NotNull(new CollectorConfig());
        }
    }
}
