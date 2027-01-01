// Words that are keywords only in some places.
namespace Acme.Words
{
    public class Words
    {
        public int get { get; set; }
        public int value { get => 1; }
        public string record { get; }
        public string required { get; }
        public int partial => 1;
        public int field { get; set; }
        public void async() { }
        public void union(int a) { }
        public void extension() { }
        public void file(string file, int record, bool partial) { }
        public async Task async2() { await Task.Yield(); }
        public int when(int where, int select, int from) => from;
        public var var(var var) => var;
        public dynamic nameof { get; }
        public int add { get; }
        public Task<int> yield() => null;
        public async void managed() { }
        int global;
        scoped notAModifier;
        union notAType;
    }
}
