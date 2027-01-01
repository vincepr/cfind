// Statements and expressions that could be mistaken for members.
namespace Acme.Bodies
{
    public class Service
    {
        private readonly Func<int, Task> _handler = async x =>
        {
            await Task.Delay(x);
            void Local() { }
        };

        public int Switch(object o)
        {
            switch (o)
            {
                case int i when i > 0: { return i; }
                case string { Length: > 3 } s: return s.Length;
                default: goto case 1;
            }
            return o switch
            {
                (int a, _) => a,
                [1, .., 2] => 2,
                { } x => 3,
                _ => throw new InvalidOperationException(),
            };
        }

        public void Statements<T>(List<T> items)
        {
            using (var stream = File.OpenRead("a")) { }
            using var other = new MemoryStream();
            foreach (var (key, value) in items.ToDictionary(x => x, x => new { Key = x })) { }
            for (int i = 0, j = 1; i < 10 && j > 2; i++, j--) { }
            do { } while (items.Count < 3);
            lock (this) { checked { var x = 1 + 1; } }
            try { } catch (IOException e) when (e.HResult == 1) { } finally { }
            unsafe { fixed (int* p = &_x) { } }
            var anonymous = new { Name = "x", Nested = new { Value = 1 } };
            var list = new List<int> { 1, 2 };
            Func<int> f = delegate { return 1; };
            Func<int, int> g = static (int a) => { return a; };
            var query = from item in items
                        where item != null
                        group item by item.GetHashCode() into grouped
                        select new { grouped.Key };
            label: items.Clear();
            if (items is [var first, ..] and not null) { } else if (a < b && c > (d)) { } else { }
            var generic = Foo<int, string>.Bar<List<T>>(1);
        }

        public Dictionary<string, Func<int, bool>> Map { get; } = new()
        {
            ["a"] = x => { return x > 1; },
            ["b"] = x => x switch { 1 => true, _ => false },
        };

        public Service Chain() => new ServiceBuilder()
            .With(x => { x.A = 1; })
            .With(y =>
            {
                y.B = new[] { 1, 2 };
            })
            .Build();

        public void After() { }
    }
}
