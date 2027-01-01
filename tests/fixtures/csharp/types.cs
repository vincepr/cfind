// Every kind of type, with the headers they can have.
using System;
using System.Collections.Generic;

namespace Acme.Catalog
{
    /// <summary>Not a class: class Commented { }</summary>
    [Serializable]
    public abstract partial class Product<TKey, TValue> : Entity<TKey>, IComparable<Product<TKey, TValue>>
        where TKey : struct, IEquatable<TKey>
        where TValue : class?, new()
    {
        protected internal sealed class Comparer : IEqualityComparer<(TKey Key, TValue[] Values)>
        {
        }

        private readonly struct Snapshot { }

        private enum State { None, Active = 1 << 2, Deleted = Active | 4, }

        public delegate TResult Selector<in TSource, out TResult>(TSource source, int index);
    }

    public record Person(string FirstName, string LastName);

    public sealed record class Employee(string FirstName, string LastName, [property: Key] int Id)
        : Person(FirstName, LastName), IDisposable
    {
        public string Full => $"{FirstName} {LastName}";
    }

    public readonly record struct Point(double X = 0, double Y = 0)
    {
        public Point() : this(1, 1) { }
    }

    public ref struct Lexer(ReadOnlySpan<char> text)
    {
        private readonly ReadOnlySpan<char> _text = text;
        public int Length => _text.Length;
    }

    public class Repository(DbContext context, ILogger<Repository> logger) : Base(context), IRepository;

    public interface IShape<TSelf> where TSelf : IShape<TSelf>
    {
        static abstract TSelf Zero { get; }
        static virtual bool IsEmpty(TSelf shape) => false;
        double Area { get; }
        double Scale(double factor);
        string Describe() { return "shape"; }
    }

    [Flags]
    internal enum Access : byte
    {
        Read = 0b_0001,
        [Obsolete("use Read")] Write = 0x02,
    }

    public delegate void Changed(object? sender, EventArgs e);

    file static class Extensions
    {
        public static bool IsNone<T>(this T? value) where T : struct => !value.HasValue;
    }

    unsafe struct Buffer
    {
        public fixed byte Data[16];
        int* next;
    }

    class Empty { }
    class Empty2;
    struct
        SplitOverLines
        <T>
        :
        IDisposable
    {
    }
}
