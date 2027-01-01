using System.Runtime.InteropServices;

namespace Acme.Native
{
    internal static unsafe partial class NativeMethods
    {
        [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        [return: MarshalAs(UnmanagedType.Bool)]
        internal static extern bool GetWindowRect(IntPtr hWnd, [In, Out] ref RECT rect);

        [LibraryImport("libc", EntryPoint = "read", StringMarshalling = StringMarshalling.Utf8)]
        private static partial nint Read(int fd, byte* buffer, nuint count);

        [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
        public delegate int Callback(void* data, [MarshalAs(UnmanagedType.LPStr)] string name);

        [UnmanagedCallersOnly(CallConvs = new[] { typeof(CallConvCdecl) })]
        static int OnEvent(int* a, int** b) { *a = **b; return *a * 2; }

        [StructLayout(LayoutKind.Explicit, Size = 16)]
        internal struct RECT
        {
            [FieldOffset(0)] public int Left;
            [FieldOffset(4)] internal fixed char Name[64];
            public readonly int Width => Right - Left;
        }

        [ComImport, Guid("00000000-0000-0000-C000-000000000046"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
        private interface IUnknown
        {
            [PreserveSig] int QueryInterface(in Guid riid, out IntPtr ppv);
        }
    }
}
