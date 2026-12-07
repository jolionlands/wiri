using System;
using System.Runtime.InteropServices;
public static class WiriLifecycleWitness {
    private delegate IntPtr WindowProc(IntPtr hwnd, uint message, IntPtr wParam, IntPtr lParam);
    [StructLayout(LayoutKind.Sequential, CharSet=CharSet.Unicode)]
    private struct WindowClass {
        public uint size, style; public WindowProc procedure; public int classExtra, windowExtra;
        public IntPtr instance, icon, cursor, background; public string menu, name; public IntPtr smallIcon;
    }
    [StructLayout(LayoutKind.Sequential)]
    private struct Message { public IntPtr hwnd; public uint message; public UIntPtr wParam; public IntPtr lParam; public uint time; public int x, y; public uint privateData; }
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode)] private static extern IntPtr GetModuleHandle(string name);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] private static extern ushort RegisterClassEx(ref WindowClass windowClass);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] private static extern IntPtr CreateWindowEx(uint extended, string windowClass, string title, uint style, int x, int y, int width, int height, IntPtr parent, IntPtr menu, IntPtr instance, IntPtr data);
    [DllImport("user32.dll")] private static extern IntPtr DefWindowProc(IntPtr hwnd, uint message, IntPtr wParam, IntPtr lParam);
    [DllImport("user32.dll")] private static extern int GetMessage(out Message message, IntPtr window, uint min, uint max);
    [DllImport("user32.dll")] private static extern bool TranslateMessage(ref Message message);
    [DllImport("user32.dll")] private static extern IntPtr DispatchMessage(ref Message message);
    [DllImport("user32.dll")] private static extern void PostQuitMessage(int code);
    private static WindowProc procedure = Procedure;
    private static int activations;
    private static IntPtr Procedure(IntPtr window, uint message, IntPtr wParam, IntPtr lParam) {
        if (message == 6 && (wParam.ToInt64() & 0xffff) != 0) ++activations;
        if (message == 0x8032) return new IntPtr(activations);
        if (message == 2) { PostQuitMessage(0); return IntPtr.Zero; }
        return DefWindowProc(window, message, wParam, lParam);
    }
    public static int Main(string[] args) {
        IntPtr instance = GetModuleHandle(null);
        WindowClass windowClass = new WindowClass(); windowClass.size=(uint)Marshal.SizeOf(windowClass);
        windowClass.procedure=procedure; windowClass.instance=instance; windowClass.background=new IntPtr(6); windowClass.name="WiriLifecycleWitness";
        if (args.Length == 1 && args[0] == "--wallpaper-host") windowClass.name = "Progman";
        if (RegisterClassEx(ref windowClass) == 0) return 2;
        IntPtr window = CreateWindowEx(0, windowClass.name, "Wiri lifecycle fixture", 0x10CF0000, 120, 100, 520, 280, IntPtr.Zero, IntPtr.Zero, instance, IntPtr.Zero);
        if (window == IntPtr.Zero) return 3;
        CreateWindowEx(0, "STATIC", "Owned private desktop window. It must survive manager shutdown.", 0x50000000, 20, 30, 440, 80, window, IntPtr.Zero, instance, IntPtr.Zero);
        Message message; int result;
        while ((result=GetMessage(out message, IntPtr.Zero, 0, 0)) > 0) { TranslateMessage(ref message); DispatchMessage(ref message); }
        return result == 0 ? 0 : 4;
    }
}
