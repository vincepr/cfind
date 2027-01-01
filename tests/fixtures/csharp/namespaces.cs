using Alias = System.Collections.Generic.List<int>;
using static System.Math;
global using System.Linq;
extern alias Legacy;
[assembly: System.Reflection.AssemblyVersion("1.0")]
[module: System.CLSCompliant(false)]

class Global { void InGlobal() { } }

namespace Outer
{
    using System;
    namespace Inner.Deep
    {
        class A { class B { class C { void M() { } } } }
    }
    class AfterInner { }
}

namespace Outer.Inner.Deep { interface ISecond { void Call(); } }
namespace @event.@class { class @struct { @struct() { } int @int { get; } void @void() { } } }
