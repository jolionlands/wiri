// Compiled together with private-desktop.cs by test-tray-restart.ps1.
public sealed partial class WiriNativeDesktop {
    [DllImport("user32.dll")] private static extern int GetMenuItemCount(IntPtr menu);
    [DllImport("user32.dll")] private static extern uint GetMenuState(IntPtr menu, uint index, uint flags);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)]
    private static extern int GetMenuString(IntPtr menu, uint item, StringBuilder text, int size, uint flags);

    // Deliver a notification to the private tray window, then drive the
    // actual popup with window messages. No cursor movement or global input.
    public void ChooseTrayItem(WiriOwnedProcess daemon, string label) {
        if (!owned.Contains(daemon) || !daemon.Alive) throw new InvalidOperationException("Missing daemon.");
        IntPtr tray = IntPtr.Zero;
        EnumDesktopWindows(desktop, delegate(IntPtr window, IntPtr parameter) {
            uint id; GetWindowThreadProcessId(window, out id);
            StringBuilder name = new StringBuilder(256);
            GetClassName(window, name, name.Capacity);
            if (id == daemon.Id && name.ToString() == "WiriTrayWnd") tray = window;
            return true;
        }, IntPtr.Zero);
        RequireOwnedWindow(tray);
        // WM_TRAYICON, WM_RBUTTONUP
        if (!PostMessage(tray, 0x464, new IntPtr(1), new IntPtr(0x205))) throw new Win32Exception();
        Stopwatch watch = Stopwatch.StartNew();
        IntPtr popup;
        while ((popup = FindWindow(daemon, "#32768")) == IntPtr.Zero) {
            if (watch.ElapsedMilliseconds >= 3000) throw new TimeoutException("Tray menu did not open.");
            System.Threading.Thread.Sleep(10);
        }
        RequireOwnedWindow(popup);
        // MN_GETHMENU, then verify the label where the keyboard will land.
        IntPtr menu = new IntPtr((long)Message(popup, 0x1e1, IntPtr.Zero, IntPtr.Zero).ToUInt64());
        int up = label == "Restart Wiri" ? 1 : 0;
        int index = GetMenuItemCount(menu) - 1 - up;
        StringBuilder text = new StringBuilder(256);
        if (index < 0 || GetMenuString(menu, (uint)index, text, text.Capacity, 0x400) == 0 || text.ToString() != label)
            throw new InvalidOperationException("Expected " + label + ", found " + text);
        PostMenuKey(tray, 0x26); // Up selects the last item in a newly opened menu.
        WaitForMenuSelection(menu, index + up);
        if (up == 1) {
            PostMenuKey(tray, 0x26); // Up
            WaitForMenuSelection(menu, index);
        }
        PostMenuKey(tray, 0x0d); // Enter
    }
    private static void WaitForMenuSelection(IntPtr menu, int index) {
        Stopwatch watch = Stopwatch.StartNew();
        while (watch.ElapsedMilliseconds < 2000) {
            uint state = GetMenuState(menu, (uint)index, 0x400);
            if (state != UInt32.MaxValue && (state & 0x80) != 0) return;
            System.Threading.Thread.Sleep(10);
        }
        string marked = "";
        for (int i = 0; i < GetMenuItemCount(menu); i++) {
            if ((GetMenuState(menu, (uint)i, 0x400) & 0x80) != 0) marked += i + " ";
        }
        throw new TimeoutException("Tray menu did not highlight item " + index + ", selected: " + marked);
    }
    private void PostMenuKey(IntPtr tray, int key) {
        RequireOwnedWindow(tray);
        if (!PostMessage(tray, 0x100, new IntPtr(key), new IntPtr(1))) throw new Win32Exception();
        if (!PostMessage(tray, 0x101, new IntPtr(key), new IntPtr(unchecked((int)0xc0000001)))) throw new Win32Exception();
    }
    public WiriOwnedProcess Replacement(WiriOwnedProcess daemon) {
        if (!owned.Contains(daemon)) throw new InvalidOperationException("Missing daemon.");
        DiscoverUnexpectedChildren(daemon);
        return owned.Find(delegate(WiriOwnedProcess p) {
            return p.Id != daemon.Id && p.Alive && String.Equals(p.Image, daemon.Image, StringComparison.OrdinalIgnoreCase);
        });
    }
}
