namespace Shop.Tests
{
    using Xunit;

    public class OrderTests : IClassFixture<DatabaseFixture>, IAsyncLifetime
    {
        private readonly Mock<IClock> _clock = new Mock<IClock>(MockBehavior.Strict);

        [Fact(DisplayName = "An order { with braces }")]
        public void Total_IsSumOfLines() => Assert.Equal(3, new Order { Lines = { new(1), new(2) } }.Total);

        [Theory]
        [InlineData("a", new[] { 1, 2 }, typeof(List<>))]
        [InlineData("]", null, typeof(Dictionary<,>))]
        [MemberData(nameof(Cases), MemberType = typeof(OrderTests))]
        public async Task Parses_Everything(string input, int[]? expected, Type type)
        {
            _clock.Setup(x => x.Now).Returns(() => new DateTime(2024, 1, 1));
            await Assert.ThrowsAsync<ArgumentException>(async () => { await Task.Yield(); });
        }

        public static IEnumerable<object?[]> Cases
        {
            get
            {
                yield return new object?[] { "x", 1 };
            }
        }

        public static TheoryData<string, int> More => new() { { "a", 1 }, { "b", 2 } };

        public Task InitializeAsync() => Task.CompletedTask;
        Task IAsyncLifetime.DisposeAsync() => Task.CompletedTask;

        private sealed class Fake : IClock { DateTime IClock.Now => default; }
    }
}
