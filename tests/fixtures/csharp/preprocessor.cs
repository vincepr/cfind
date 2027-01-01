#define TRACE
#nullable enable
#pragma warning disable CS1591 // it's "quoted" {
using System;
#if NET8_0_OR_GREATER
using System.Threading;
#else
using System.Threading.Tasks;
#endif

namespace Acme.Conditional
{
    #region Types { that's a name

    public class Clock
    {
#if NET8_0_OR_GREATER
        private readonly Lock _gate = new();
        public void Modern() { }
#elif NETSTANDARD2_0 || (NET48 && !DEBUG)
        public void Older()
        {
        }
#else
        public void Oldest() { }
        public int Property { get; set; }
#endif

        public int Now()
        {
#if DEBUG
            Console.WriteLine("{");
#endif
#if NET48
            return 1;
#else
            if (true) { return 2; }
#endif
        }

#if DEBUG
        [Obsolete]
#endif
        public void WithConditionalAttribute() { }

#region Nested
#if A
#if B
        public void InBoth() { }
#endif
        public void InOuter() { }
#endif
#endregion
        #warning This is not "closed
        #line 200 "Special.cs"
        #line default
        public void Last() { }
    }

    #endregion
}
