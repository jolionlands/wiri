using System;
using System.Collections;
using System.Collections.Generic;
using System.ComponentModel;
using System.Diagnostics;
using System.Drawing;
using System.Drawing.Imaging;
using System.IO;
using System.IO.Pipes;
using System.Runtime.InteropServices;
using System.Text;

public sealed class WiriOwnedProcess {
    internal IntPtr Handle;
    public uint Id { get; internal set; }
    public string Image { get; internal set; }
    public bool Alive { get { return WiriNativeDesktop.WaitForSingleObject(Handle, 0) == 258; } }
    public bool Wait(int milliseconds) { return WiriNativeDesktop.WaitForSingleObject(Handle, (uint)milliseconds) == 0; }
    public uint ExitCode {
        get { uint code; if (!WiriNativeDesktop.GetExitCodeProcess(Handle, out code)) throw new Win32Exception(); return code; }
    }
}

public sealed partial class WiriNativeDesktop : IDisposable {
    [StructLayout(LayoutKind.Sequential, CharSet=CharSet.Unicode)]
    private struct StartupInfo {
        public int cb; public string reserved, desktop, title;
        public int x, y, xSize, ySize, xCountChars, yCountChars, fillAttribute, flags;
        public short showWindow, reserved2; public IntPtr lpReserved2, stdin, stdout, stderr;
    }
    [StructLayout(LayoutKind.Sequential)]
    private struct ProcessInfo { public IntPtr process, thread; public uint processId, threadId; }
    [StructLayout(LayoutKind.Sequential, CharSet=CharSet.Unicode)]
    private struct ProcessEntry {
        public uint size, usage, processId; public UIntPtr heap; public uint moduleId, threads, parentId;
        public int priority; public uint flags;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst=260)] public string exe;
    }
    [StructLayout(LayoutKind.Sequential)]
    private struct Rect { public int left, top, right, bottom; }
    private delegate bool EnumWindow(IntPtr hwnd, IntPtr parameter);
    [DllImport("user32.dll", CharSet=CharSet.Unicode, SetLastError=true)]
    private static extern IntPtr CreateDesktop(string name, IntPtr device, IntPtr mode, int flags, uint access, IntPtr security);
    [DllImport("user32.dll")] private static extern bool CloseDesktop(IntPtr desktop);
    [DllImport("user32.dll")] private static extern bool EnumDesktopWindows(IntPtr desktop, EnumWindow callback, IntPtr parameter);
    [DllImport("user32.dll")] private static extern bool EnumChildWindows(IntPtr parent, EnumWindow callback, IntPtr parameter);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] private static extern int GetClassName(IntPtr hwnd, StringBuilder text, int size);
    [DllImport("user32.dll")] private static extern uint GetWindowThreadProcessId(IntPtr hwnd, out uint processId);
    [DllImport("user32.dll")] private static extern bool IsWindow(IntPtr hwnd);
    [DllImport("user32.dll")] private static extern bool IsWindowVisible(IntPtr hwnd);
    [DllImport("user32.dll")] private static extern bool ShowWindowAsync(IntPtr hwnd, int command);
    [DllImport("user32.dll")] private static extern bool IsWindowEnabled(IntPtr hwnd);
    [DllImport("user32.dll")] private static extern int GetDlgCtrlID(IntPtr hwnd);
    [DllImport("user32.dll")] private static extern IntPtr GetDlgItem(IntPtr hwnd, int id);
    [DllImport("user32.dll")] private static extern bool GetWindowRect(IntPtr hwnd, out Rect rect);
    [DllImport("user32.dll")] private static extern bool PrintWindow(IntPtr hwnd, IntPtr hdc, uint flags);
    [DllImport("user32.dll")] private static extern IntPtr SetThreadDpiAwarenessContext(IntPtr context);
    [DllImport("user32.dll", CharSet=CharSet.Unicode, SetLastError=true)]
    private static extern IntPtr SendMessageTimeout(IntPtr hwnd, uint message, IntPtr wParam, IntPtr lParam, uint flags, uint timeout, out UIntPtr result);
    [DllImport("user32.dll")] private static extern bool PostMessage(IntPtr hwnd, uint message, IntPtr wParam, IntPtr lParam);
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)]
    private static extern bool CreateProcess(string application, StringBuilder command, IntPtr processAttributes, IntPtr threadAttributes,
        bool inheritHandles, uint flags, IntPtr environment, string directory, ref StartupInfo startup, out ProcessInfo info);
    [DllImport("kernel32.dll")] private static extern bool CloseHandle(IntPtr handle);
    [DllImport("kernel32.dll", SetLastError=true)] private static extern bool TerminateProcess(IntPtr process, uint exitCode);
    [DllImport("kernel32.dll", SetLastError=true)] internal static extern uint WaitForSingleObject(IntPtr handle, uint milliseconds);
    [DllImport("kernel32.dll", SetLastError=true)] internal static extern bool GetExitCodeProcess(IntPtr process, out uint exitCode);
    [DllImport("kernel32.dll", SetLastError=true)] private static extern bool GetProcessTimes(IntPtr process, out long created, out long exited, out long kernel, out long user);
    [DllImport("kernel32.dll", SetLastError=true)] private static extern IntPtr OpenProcess(uint access, bool inherit, uint processId);
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)] private static extern bool QueryFullProcessImageName(IntPtr process, uint flags, StringBuilder path, ref uint size);
    [DllImport("kernel32.dll", SetLastError=true)] private static extern IntPtr CreateToolhelp32Snapshot(uint flags, uint processId);
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode)] private static extern bool Process32First(IntPtr snapshot, ref ProcessEntry entry);
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode)] private static extern bool Process32Next(IntPtr snapshot, ref ProcessEntry entry);
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)] private static extern bool WaitNamedPipe(string name, uint timeout);
    [DllImport("kernel32.dll", SetLastError=true)] private static extern bool GetNamedPipeServerProcessId(IntPtr pipe, out uint processId);
    [DllImport("kernel32.dll", SetLastError=true)] private static extern bool ProcessIdToSessionId(uint processId, out uint sessionId);
    [DllImport("advapi32.dll", CharSet=CharSet.Unicode, SetLastError=true)] private static extern bool GetUserName(StringBuilder name, ref uint size);

    private IntPtr desktop;
    private readonly List<WiriOwnedProcess> owned = new List<WiriOwnedProcess>();
    private readonly HashSet<string> allowedImages = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
    public string Name { get; private set; }
    public readonly List<string> ForcedCleanup = new List<string>();
    public readonly List<string> OwnershipAudit = new List<string>();
    public WiriNativeDesktop(string id, string[] expectedImages) {
        foreach (string image in expectedImages) allowedImages.Add(Path.GetFullPath(image));
        Name = "WiriLifecycle-" + id;
        desktop = CreateDesktop(Name, IntPtr.Zero, IntPtr.Zero, 0, 0x10000000, IntPtr.Zero);
        if (desktop == IntPtr.Zero) throw new Win32Exception();
        // There is deliberately no SwitchDesktop or SetThreadDesktop call.
    }
    public static string QuoteArgument(string value) {
        StringBuilder quoted = new StringBuilder("\""); int slashes = 0;
        foreach (char c in value) {
            if (c == '\\') { slashes++; continue; }
            if (c == '"') quoted.Append('\\', slashes * 2 + 1);
            else quoted.Append('\\', slashes);
            quoted.Append(c); slashes = 0;
        }
        return quoted.Append('\\', slashes * 2).Append('"').ToString();
    }
    public static string UserPipe() {
        uint size = 512, session;
        StringBuilder name = new StringBuilder((int)size);
        if (!GetUserName(name, ref size)) throw new Win32Exception();
        if (!ProcessIdToSessionId((uint)Process.GetCurrentProcess().Id, out session)) throw new Win32Exception();
        StringBuilder safe = new StringBuilder();
        foreach (char c in name.ToString()) safe.Append((c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') ||
            (c >= '0' && c <= '9') || c == '-' || c == '_' || c == '.' ? c : '_');
        if (safe.Length == 0) safe.Append("user");
        return @"\\.\pipe\wiri_control_" + safe + "_" + session;
    }
    public static bool PipeAbsent(string name) {
        if (WaitNamedPipe(name, 1)) return false;
        int error = Marshal.GetLastWin32Error();
        if (error == 2) return true;
        if (error == 121 || error == 231 || error == 5) return false;
        throw new Win32Exception(error, "Cannot prove pipe is absent: " + name);
    }
    public WiriOwnedProcess Launch(string image, string[] arguments, IDictionary overrides) {
        if (!allowedImages.Contains(Path.GetFullPath(image))) throw new ArgumentException("Image was not registered for this fixture.");
        Dictionary<string,string> variables = new Dictionary<string,string>(StringComparer.OrdinalIgnoreCase);
        foreach (DictionaryEntry item in Environment.GetEnvironmentVariables()) variables[(string)item.Key] = (string)item.Value;
        foreach (DictionaryEntry item in overrides) {
            // PowerShell can wrap pipeline-produced strings in PSObject even
            // inside a Hashtable passed through the IDictionary boundary.
            string key = Convert.ToString(item.Key);
            if (item.Value == null) variables.Remove(key);
            else variables[key] = Convert.ToString(item.Value);
        }
        List<string> keys = new List<string>(variables.Keys); keys.Sort(StringComparer.OrdinalIgnoreCase);
        StringBuilder block = new StringBuilder();
        foreach (string key in keys) block.Append(key).Append('=').Append(variables[key]).Append('\0');
        block.Append('\0');
        IntPtr environment = Marshal.StringToHGlobalUni(block.ToString());
        try {
            StringBuilder command = new StringBuilder(QuoteArgument(image));
            foreach (string argument in arguments) command.Append(' ').Append(QuoteArgument(argument));
            StartupInfo startup = new StartupInfo(); startup.cb = Marshal.SizeOf(startup);
            startup.desktop = "WinSta0\\" + Name; startup.flags = 1; startup.showWindow = 4;
            ProcessInfo info;
            if (!CreateProcess(image, command, IntPtr.Zero, IntPtr.Zero, false, 0x08000400, environment,
                Path.GetDirectoryName(image), ref startup, out info)) throw new Win32Exception();
            CloseHandle(info.thread);
            WiriOwnedProcess process = new WiriOwnedProcess { Handle=info.process, Id=info.processId, Image=image };
            owned.Add(process); OwnershipAudit.Add("OWNED launch " + process.Id + " " + process.Image); return process;
        } finally { Marshal.FreeHGlobal(environment); }
    }
    public string[] DiscoverUnexpectedChildren() {
        return DiscoverUnexpectedChildren(null);
    }
    // A snapshot's parent ID can refer to the previous user of a recycled PID.
    // A replacement may already have outlived its parent when we discover it.
    public static bool WithinParentLifetime(long start, long exit, long childStart) {
        return start <= childStart && (exit == 0 || childStart <= exit);
    }
    private WiriOwnedProcess OpenChild(WiriOwnedProcess parent, uint id, bool successor) {
        // Inspect with query rights only. Keep the handle open through adoption
        // so the verified process cannot be replaced by another user of its ID.
        IntPtr query = OpenProcess(0x1000, false, id);
        if (query == IntPtr.Zero) return null;
        try {
            long start, exit, childStart, unused, kernel, user;
            bool live = parent.Alive;
            if (!GetProcessTimes(parent.Handle, out start, out exit, out kernel, out user) ||
                !GetProcessTimes(query, out childStart, out unused, out kernel, out user)) throw new Win32Exception();
            if (!WithinParentLifetime(start, live ? 0 : exit, childStart)) {
                OwnershipAudit.Add("EXCLUDED stale parent ID " + parent.Id + " for " + id);
                return null;
            }
            uint size = 32768; StringBuilder image = new StringBuilder((int)size);
            if (!QueryFullProcessImageName(query, 0, image, ref size)) throw new Win32Exception();
            string path = Path.GetFullPath(image.ToString());
            if (!allowedImages.Contains(path) ||
                (successor && !String.Equals(parent.Image, path, StringComparison.OrdinalIgnoreCase))) {
                OwnershipAudit.Add("EXCLUDED descendant " + id + " parent " + parent.Id + " " + path);
                throw new InvalidOperationException("Unexpected descendant image; it was not adopted or terminated: " + path);
            }
            IntPtr handle = OpenProcess(0x101001, false, id);
            if (handle == IntPtr.Zero) return null;
            return new WiriOwnedProcess { Handle=handle, Id=id, Image=path };
        } finally { CloseHandle(query); }
    }
    private string[] DiscoverUnexpectedChildren(WiriOwnedProcess replacing) {
        List<string> unexpected = new List<string>(); bool added;
        do {
            added = false;
            IntPtr snapshot = CreateToolhelp32Snapshot(2, 0);
            if (snapshot == new IntPtr(-1)) throw new Win32Exception();
            try {
                ProcessEntry entry = new ProcessEntry(); entry.size = (uint)Marshal.SizeOf(entry);
                bool more = Process32First(snapshot, ref entry);
                while (more) {
                    bool known = owned.Exists(delegate(WiriOwnedProcess p) { return p.Id == entry.processId; });
                    WiriOwnedProcess parent = owned.Find(delegate(WiriOwnedProcess p) { return p.Id == entry.parentId; });
                    // The handed-off parent can exit between polls. Its retained
                    // handle, parent ID and the fixture's exact image still apply.
                    bool successor = replacing != null && replacing.Id == entry.parentId;
                    if (!known && parent != null && (successor || parent.Alive)) {
                        WiriOwnedProcess child = OpenChild(parent, entry.processId, successor);
                        if (child != null) {
                            owned.Add(child); unexpected.Add(child.Id + ": " + child.Image); added = true;
                            OwnershipAudit.Add("OWNED descendant " + child.Id + " parent " + entry.parentId + " " + child.Image);
                        }
                    }
                    more = Process32Next(snapshot, ref entry);
                }
            } finally { CloseHandle(snapshot); }
        } while (added);
        return unexpected.ToArray();
    }
    private void RequireOwnedWindow(IntPtr window) {
        uint id; GetWindowThreadProcessId(window, out id);
        if (!IsWindow(window) || !owned.Exists(delegate(WiriOwnedProcess p) { return p.Id == id && p.Alive; }))
            throw new InvalidOperationException("Window is not owned by a retained live fixture process.");
    }
    public IntPtr FindWindow(WiriOwnedProcess process, string className) {
        if (!process.Alive) throw new InvalidOperationException("Owned process exited: " + process.Image + " (" + process.ExitCode + ")");
        IntPtr found = IntPtr.Zero;
        EnumDesktopWindows(desktop, delegate(IntPtr window, IntPtr parameter) {
            uint id; GetWindowThreadProcessId(window, out id);
            StringBuilder name = new StringBuilder(256); GetClassName(window, name, name.Capacity);
            if (id == process.Id && IsWindowVisible(window) && name.ToString() == className) found = window;
            return true;
        }, IntPtr.Zero);
        return found;
    }
    public bool WindowExists(WiriOwnedProcess process, IntPtr window) {
        if (!owned.Contains(process)) throw new InvalidOperationException("Process is not retained by this fixture.");
        uint id; GetWindowThreadProcessId(window, out id);
        return process.Alive && IsWindow(window) && id == process.Id;
    }
    private static UIntPtr Message(IntPtr window, uint message, IntPtr wParam, IntPtr lParam) {
        UIntPtr result;
        if (SendMessageTimeout(window, message, wParam, lParam, 2, 1500, out result) == IntPtr.Zero)
            throw new InvalidOperationException("Owned native control did not answer a bounded message.");
        return result;
    }
    public void Navigate(IntPtr window, int index) {
        RequireOwnedWindow(window);
        IntPtr navigation = GetDlgItem(window, 100);
        if (navigation == IntPtr.Zero) throw new InvalidOperationException("Settings navigation control was not found.");
        Message(navigation, 0x186, new IntPtr(index), IntPtr.Zero);
        Message(window, 0x111, new IntPtr(100 | (1 << 16)), navigation);
    }
    public void Refresh(IntPtr window) {
        RequireOwnedWindow(window); IntPtr refresh = GetDlgItem(window, 103);
        if (refresh == IntPtr.Zero) throw new InvalidOperationException("Settings refresh control was not found.");
        Message(refresh, 0xF5, IntPtr.Zero, IntPtr.Zero);
    }
    public bool TryClickStop(IntPtr window) {
        RequireOwnedWindow(window); IntPtr stop = IntPtr.Zero;
        // Home controls are children of the native scroll panel, so find the
        // actual button rather than synthesizing WM_COMMAND on the main window.
        EnumChildWindows(window, delegate(IntPtr child, IntPtr parameter) {
            StringBuilder name = new StringBuilder(256); GetClassName(child, name, name.Capacity);
            if (GetDlgCtrlID(child) == 105 && name.ToString().Equals("Button", StringComparison.OrdinalIgnoreCase)) stop = child;
            return true;
        }, IntPtr.Zero);
        if (stop == IntPtr.Zero || !IsWindowEnabled(stop)) return false;
        try {
            RequireOwnedWindow(stop);
            Message(stop, 0xF5, IntPtr.Zero, IntPtr.Zero); // BM_CLICK follows the production button/controller route.
            return true;
        } catch { if (!IsWindow(stop)) return false; throw; }
    }
    public string Text(IntPtr window) {
        RequireOwnedWindow(window); StringBuilder text = new StringBuilder();
        List<IntPtr> children = new List<IntPtr>();
        EnumChildWindows(window, delegate(IntPtr child, IntPtr parameter) {
            children.Add(child);
            return true;
        }, IntPtr.Zero);
        foreach (IntPtr child in children) {
            if (!IsWindow(child)) continue; // Async status refresh can rebuild the page.
            try {
                int length = (int)Message(child, 0xE, IntPtr.Zero, IntPtr.Zero).ToUInt64();
                if (length < 0 || length > 65536) throw new InvalidOperationException("Unexpected native control text length.");
                if (length != 0) {
                    IntPtr buffer = Marshal.AllocHGlobal((length + 1) * 2);
                    try { Message(child, 0xD, new IntPtr(length + 1), buffer); text.AppendLine(Marshal.PtrToStringUni(buffer)); }
                    finally { Marshal.FreeHGlobal(buffer); }
                }
            } catch { if (IsWindow(child)) throw; }
        }
        return text.ToString();
    }
    public void Capture(IntPtr window, string destination) {
        RequireOwnedWindow(window); IntPtr oldDpi = SetThreadDpiAwarenessContext(new IntPtr(-4));
        try {
            Rect rect; if (!GetWindowRect(window, out rect)) throw new Win32Exception();
            using (Bitmap bitmap = new Bitmap(rect.right-rect.left, rect.bottom-rect.top)) {
                using (Graphics graphics = Graphics.FromImage(bitmap)) {
                    IntPtr hdc = graphics.GetHdc();
                    try { if (!PrintWindow(window, hdc, 2)) throw new Win32Exception(); }
                    finally { graphics.ReleaseHdc(hdc); }
                }
                bitmap.Save(destination, ImageFormat.Png);
            }
        } finally { SetThreadDpiAwarenessContext(oldDpi); }
    }
    private const string SourceBinding = "DesktopIslands.SourceWindow.Binding.v1";
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] private static extern bool SetProp(IntPtr window, string name, IntPtr value);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] private static extern IntPtr RemoveProp(IntPtr window, string name);
    [DllImport("user32.dll")] private static extern bool SetWindowPos(IntPtr window, IntPtr after, int x, int y, int width, int height, uint flags);
    [DllImport("user32.dll")] private static extern IntPtr SetParent(IntPtr window, IntPtr parent);
    [DllImport("user32.dll")] private static extern IntPtr GetParent(IntPtr window);
    [DllImport("user32.dll", EntryPoint="GetWindowLongW")] private static extern int GetStyle(IntPtr window, int index);
    [DllImport("user32.dll", EntryPoint="SetWindowLongW")] private static extern int SetStyle(IntPtr window, int index, int style);
    public void ParkSource(IntPtr window) {
        RequireOwnedWindow(window);
        if (!SetProp(window, SourceBinding, new IntPtr(73)) ||
            !SetWindowPos(window, IntPtr.Zero, -6400, -6400, 400, 280, 0x14))
            throw new Win32Exception();
    }
    public void ReleaseSource(IntPtr window) {
        RequireOwnedWindow(window);
        if (RemoveProp(window, SourceBinding) != new IntPtr(73)) throw new Win32Exception();
    }
    public int AttachWallpaper(IntPtr window, IntPtr shell) {
        RequireOwnedWindow(window);
        RequireOwnedWindow(shell);
        int style = GetStyle(window, -16);
        SetStyle(window, -16, (style & 0x10000000) | 0x40000000);
        SetParent(window, shell);
        if (GetParent(window) != shell || !SetWindowPos(window, IntPtr.Zero, 23, 41, 280, 190, 0x34))
            throw new Win32Exception();
        return style;
    }
    public void DetachWallpaper(IntPtr window, int style) {
        RequireOwnedWindow(window);
        SetParent(window, IntPtr.Zero);
        SetStyle(window, -16, style);
        if (GetParent(window) != IntPtr.Zero || !SetWindowPos(window, IntPtr.Zero, 100, 100, 520, 280, 0x34))
            throw new Win32Exception();
    }
    public int[] Edges(IntPtr window) {
        RequireOwnedWindow(window);
        Rect bounds;
        if (!GetWindowRect(window, out bounds)) throw new Win32Exception();
        return new int[] { bounds.left, bounds.top, bounds.right, bounds.bottom };
    }
    public uint Activations(IntPtr window) {
        RequireOwnedWindow(window);
        return Message(window, 0x8032, IntPtr.Zero, IntPtr.Zero).ToUInt32();
    }
    public void HideWindow(IntPtr window) {
        RequireOwnedWindow(window);
        if (!ShowWindowAsync(window, 0)) throw new InvalidOperationException("Private window could not be hidden.");
    }
    public void CloseWindow(IntPtr window) {
        RequireOwnedWindow(window);
        if (!PostMessage(window, 0x10, IntPtr.Zero, IntPtr.Zero)) throw new Win32Exception();
    }
    public static string Request(string path, uint expectedPid, string json) {
        if (expectedPid == 0 || !path.StartsWith(@"\\.\pipe\", StringComparison.OrdinalIgnoreCase))
            throw new ArgumentException("Only an explicitly owned local pipe can be controlled.");
        using (NamedPipeClientStream pipe = new NamedPipeClientStream(".", path.Substring(9), PipeDirection.InOut, PipeOptions.Asynchronous)) {
            pipe.Connect(2000);
            uint actualPid;
            if (!GetNamedPipeServerProcessId(pipe.SafePipeHandle.DangerousGetHandle(), out actualPid)) throw new Win32Exception();
            if (actualPid != expectedPid) throw new InvalidOperationException("Pipe process changed; no request was sent.");
            byte[] request = Encoding.UTF8.GetBytes(json + "\n");
            if (!pipe.WriteAsync(request, 0, request.Length).Wait(2000)) throw new TimeoutException("Owned pipe write timed out.");
            using (MemoryStream reply = new MemoryStream()) {
                Stopwatch watch = Stopwatch.StartNew(); byte[] chunk = new byte[4096];
                while (watch.ElapsedMilliseconds < 3000) {
                    System.Threading.Tasks.Task<int> read = pipe.ReadAsync(chunk, 0, chunk.Length);
                    if (!read.Wait((int)Math.Max(1, 3000-watch.ElapsedMilliseconds))) throw new TimeoutException("Owned pipe reply timed out.");
                    if (read.Result == 0) throw new IOException("Owned pipe closed without a framed reply.");
                    int newline = Array.IndexOf(chunk, (byte)10, 0, read.Result);
                    reply.Write(chunk, 0, newline < 0 ? read.Result : newline);
                    if (reply.Length > 1048576) throw new IOException("Owned pipe reply exceeds 1 MiB.");
                    if (newline >= 0) return Encoding.UTF8.GetString(reply.ToArray()).TrimEnd('\r');
                }
                throw new TimeoutException("Owned pipe reply timed out.");
            }
        }
    }
    public void Dispose() {
        try { DiscoverUnexpectedChildren(); } catch (Exception error) { OwnershipAudit.Add("Cleanup discovery: " + error.Message); }
        foreach (WiriOwnedProcess process in owned) {
            if (process.Alive) {
                ForcedCleanup.Add(process.Id + ": " + process.Image);
                OwnershipAudit.Add("TERMINATE retained " + process.Id + " " + process.Image);
                TerminateProcess(process.Handle, 99); process.Wait(3000);
            } else { OwnershipAudit.Add("EXITED retained " + process.Id + " " + process.Image); }
            CloseHandle(process.Handle); process.Handle = IntPtr.Zero;
        }
        owned.Clear();
        if (desktop != IntPtr.Zero) { CloseDesktop(desktop); desktop = IntPtr.Zero; }
    }
}
