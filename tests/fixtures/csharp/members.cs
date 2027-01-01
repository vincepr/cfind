namespace Acme.Members;

public class Everything : IList<int>, IDisposable
{
    // Fields and constants are not indexed.
    private const int A = 1, B = 2;
    private readonly Dictionary<string, List<(int, string)>> _map = new() { ["a"] = [(1, "x")] };
    private static readonly Func<int, int> Twice = x => { return x * 2; };
    private int first, second = 3, third;
    public required string Name;
    volatile bool _stopped;
    object[] _array = { 1, "a", new object[] { } };
    event EventHandler _simple;

    static Everything() { }

    public Everything() : this(0) { }

    internal Everything(int a, params string[] names)
        : base(new Options { Name = "x" }, () => { })
    {
        _map.Clear();
    }

    private Everything(string s) => Name = s;

    ~Everything()
    {
        Dispose(false);
    }

    // Properties.
    public int Auto { get; set; }
    public int Initialized { get; private set; } = 42;
    public List<string> Collection { get; init; } = ["a", "b"];
    public required int Required { get; init; }
    public string Expression => _map.ToString();
    public int Full
    {
        get { return first; }
        protected set
        {
            if (value < 0) { throw new ArgumentException(nameof(value)); }
            first = value;
        }
    }
    public int Arrows { get => first; set => first = value; }
    public static Everything Instance { get; } = new Everything
    {
        Name = "instance",
    };
    public override string? this_is_a_name { get; }
    public int[,] Grid { get; }
    public int[][]? Jagged { get; }
    public (int Count, string Name) Tuple { get; }
    public unsafe int* Pointer => null;
    public global::System.DateTime? Date { get; set; }
    public Dictionary<string, Dictionary<int, (bool, string?)>>.Enumerator Nested { get; }

    public int this[int index] { get => 1; set { } }
    public string this[string key, int other] => key;
    int IList<int>.this[int index] { get => 1; set { } }

    // Methods.
    public void Plain() { }
    public void Expression2() => Plain();
    public abstract void Abstract();
    public extern static int Extern(int x);
    partial void Partial();
    void NoModifier(int a, int b = 3) { }
    public async Task<IReadOnlyList<T>> GenericAsync<T, TKey>(
        Expression<Func<T, bool>> predicate,
        CancellationToken cancellationToken = default)
        where T : class, IEntity<TKey>
        where TKey : notnull
    {
        await Task.Yield();
        int Local(int y) { return y; }
        static void StaticLocal() => Plain();
        return [];
    }
    public (int, string)[] ReturnsTuples() => null;
    public ref readonly int ReturnsRef(in int a, ref int b, out int c) { c = 1; return ref a; }
    public int? ReturnsNullable() => null;
    public IEnumerable<KeyValuePair<string, int[]>> ReturnsNestedGenerics()
    {
        yield return default;
        yield break;
    }
    public override bool Equals(object? obj) => obj is Everything { Name: "a" } other && other.Auto == 1;
    public new string ToString() => base.ToString();
    private protected virtual void Dispose(bool disposing) { }

    // Explicit implementations are named after the member.
    void IDisposable.Dispose() { Dispose(true); }
    bool ICollection<int>.IsReadOnly => false;
    global::System.Collections.IEnumerator global::System.Collections.IEnumerable.GetEnumerator() => null;
    event EventHandler INotify.Changed { add { } remove { } }

    // Operators and events are not indexed.
    public static Everything operator +(Everything a, Everything b) => a;
    public static bool operator ==(Everything a, Everything b) { return true; }
    public static bool operator !=(Everything a, Everything b) => !(a == b);
    public static bool operator <(Everything a, Everything b) => true;
    public static bool operator >(Everything a, Everything b) => true;
    public static Everything operator checked -(Everything a, Everything b) => a;
    public static bool operator true(Everything a) => true;
    public static bool operator false(Everything a) => false;
    public static implicit operator int(Everything a) => 1;
    public static explicit operator Everything(string s) => new(s);
    public event EventHandler<(int, int)>? Declared, AlsoDeclared;
    public event EventHandler Custom
    {
        add { _simple += value; }
        remove { _simple -= value; }
    }

    // Function pointers and pointers.
    private unsafe delegate*<int, void> _callback;
    private unsafe delegate* unmanaged[Cdecl]<int, int> _native;
    unsafe void* Allocate(nint size, byte** result) => null;

    [Obsolete] public void OnOneLine() { } public void AlsoOnOneLine() { }
    private
    static
    void
    SplitOverLines
    (
    )
    {
    }
}
