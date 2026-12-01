[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$Bin,
    [Parameter(Mandatory = $true)][string]$BaselineConfig,
    [Parameter(Mandatory = $true)][string]$ReloadConfig,
    [Parameter(Mandatory = $true)][string]$ExpectedVersion,
    [string]$EvidenceRoot,
    [hashtable]$FixtureEnvironment = @{}
)

# Run only with a reviewed, matching daemon/settings pair and standalone fixture
# configurations. This creates a desktop but never switches the input desktop.
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
function Assert([bool]$Condition, [string]$Message) {
    if (-not $Condition) { throw $Message }
}
function Normalize-Path([string]$Path) {
    return [IO.Path]::GetFullPath($Path.Replace('\\?\', '')).TrimEnd('\').ToLowerInvariant()
}
function Snapshot-Value([string]$KeyPath, [string]$Name) {
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($KeyPath)
    try {
        if ($null -eq $key -or $Name -notin $key.GetValueNames()) { return 'absent' }
        return ($key.GetValueKind($Name).ToString() + ':' +
            $key.GetValue($Name, $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames))
    } finally { if ($null -ne $key) { $key.Dispose() } }
}

$Bin = (Get-Item -LiteralPath $Bin).FullName
$BaselineConfig = (Get-Item -LiteralPath $BaselineConfig).FullName
$ReloadConfig = (Get-Item -LiteralPath $ReloadConfig).FullName
$daemonPath = (Get-Item -LiteralPath (Join-Path $Bin 'wiri.exe')).FullName
$settingsPath = (Get-Item -LiteralPath (Join-Path $Bin 'wiri-settings.exe')).FullName
$id = [Guid]::NewGuid().ToString('N')
if (-not $EvidenceRoot) {
    $EvidenceRoot = Join-Path ([IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..\..'))) ('.scratch\native-settings-desktop-' + $id)
}
$root = [IO.Path]::GetFullPath($EvidenceRoot)
Assert (-not (Test-Path -LiteralPath $root)) 'EvidenceRoot must be a new, owned directory.'
Assert (-not ('WiriNativeDesktop' -as [type])) 'Use a fresh PowerShell process for each qualification.'

$nativeSource = @'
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

public sealed class WiriNativeDesktop : IDisposable {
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
                    bool liveParent = owned.Exists(delegate(WiriOwnedProcess p) { return p.Id == entry.parentId && p.Alive; });
                    if (!known && liveParent) {
                        IntPtr handle = OpenProcess(0x101001, false, entry.processId);
                        if (handle != IntPtr.Zero) {
                            uint size = 32768; StringBuilder image = new StringBuilder((int)size);
                            if (!QueryFullProcessImageName(handle, 0, image, ref size)) { CloseHandle(handle); throw new Win32Exception(); }
                            string path = Path.GetFullPath(image.ToString());
                            if (!allowedImages.Contains(path)) {
                                CloseHandle(handle);
                                OwnershipAudit.Add("EXCLUDED descendant " + entry.processId + " parent " + entry.parentId + " " + path);
                                throw new InvalidOperationException("Unexpected descendant image; it was not adopted or terminated: " + path);
                            }
                            WiriOwnedProcess child = new WiriOwnedProcess { Handle=handle, Id=entry.processId, Image=path };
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
'@
Add-Type -ReferencedAssemblies System.Drawing -TypeDefinition $nativeSource

$userPipe = [WiriNativeDesktop]::UserPipe()
Assert ([WiriNativeDesktop]::PipeAbsent($userPipe)) 'An actual user/session daemon pipe exists. Nothing was started or stopped.'
if (-not [string]::IsNullOrWhiteSpace($env:WIRI_PIPE)) {
    Assert ([WiriNativeDesktop]::PipeAbsent($env:WIRI_PIPE.Trim())) 'The inherited daemon pipe exists. Nothing was started or stopped.'
}
$pipe = '\\.\pipe\wiri_settings_desktop_' + $id
Assert ([WiriNativeDesktop]::PipeAbsent($pipe)) 'The unique fixture pipe unexpectedly exists.'
New-Item -ItemType Directory -Path $root | Out-Null
[IO.File]::WriteAllText((Join-Path $root '.wiri-native-desktop-fixture'), $id)
New-Item -ItemType Directory -Path (Join-Path $root 'Local'), (Join-Path $root 'Roaming') | Out-Null
$config = Join-Path $root 'config.kdl'
$reload = Join-Path $root 'reload.kdl'
[IO.File]::Copy($BaselineConfig, $config)
[IO.File]::Copy($ReloadConfig, $reload)
Assert ((Get-FileHash -LiteralPath $config).Hash -ne (Get-FileHash -LiteralPath $reload).Hash) 'Baseline and reload fixture configurations must differ.'
$environment = @{}
foreach ($entry in $FixtureEnvironment.GetEnumerator()) { $environment[$entry.Key] = [string]$entry.Value }
$environment['WIRI_PIPE'] = $pipe
$environment['WIRI_CONFIG'] = $config
$environment['NIRI_CONFIG'] = $config
$environment['APPDATA'] = Join-Path $root 'Roaming'
$environment['LOCALAPPDATA'] = Join-Path $root 'Local'
$pathBefore = Snapshot-Value 'Environment' 'Path'
$startupBefore = Snapshot-Value 'Software\Microsoft\Windows\CurrentVersion\Run' 'Wiri'

# This executable is only a lifecycle witness. It has a real top-level Win32
# window on the private desktop and does not load Wiri or any owner document.
$witnessSource = @'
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
    private static IntPtr Procedure(IntPtr window, uint message, IntPtr wParam, IntPtr lParam) {
        if (message == 2) { PostQuitMessage(0); return IntPtr.Zero; }
        return DefWindowProc(window, message, wParam, lParam);
    }
    public static int Main() {
        IntPtr instance = GetModuleHandle(null);
        WindowClass windowClass = new WindowClass(); windowClass.size=(uint)Marshal.SizeOf(windowClass);
        windowClass.procedure=procedure; windowClass.instance=instance; windowClass.background=new IntPtr(6); windowClass.name="WiriLifecycleWitness";
        if (RegisterClassEx(ref windowClass) == 0) return 2;
        IntPtr window = CreateWindowEx(0, windowClass.name, "Wiri lifecycle fixture", 0x10CF0000, 120, 100, 520, 280, IntPtr.Zero, IntPtr.Zero, instance, IntPtr.Zero);
        if (window == IntPtr.Zero) return 3;
        CreateWindowEx(0, "STATIC", "Owned private desktop window. It must survive manager shutdown.", 0x50000000, 20, 30, 440, 80, window, IntPtr.Zero, instance, IntPtr.Zero);
        Message message; int result;
        while ((result=GetMessage(out message, IntPtr.Zero, 0, 0)) > 0) { TranslateMessage(ref message); DispatchMessage(ref message); }
        return result == 0 ? 0 : 4;
    }
}
'@
$witnessPath = Join-Path $root 'witness.exe'
Add-Type -TypeDefinition $witnessSource -OutputAssembly $witnessPath -OutputType WindowsApplication

function Wait-Window($Session, $Process, [string]$Class) {
    $watch = [Diagnostics.Stopwatch]::StartNew()
    while ($watch.ElapsedMilliseconds -lt 15000) {
        $window = $Session.FindWindow($Process, $Class)
        if ($window -ne [IntPtr]::Zero) { return $window }
        Start-Sleep -Milliseconds 100
    }
    throw "Owned $Class window was not created on the private desktop."
}
function Read-Status($Process) {
    Assert ($Process.Alive) 'The explicit fixture daemon already exited.'
    $reply = [WiriNativeDesktop]::Request($pipe, $Process.Id, '{"type":"settings_status"}') | ConvertFrom-Json
    Assert ($reply.success -eq $true) 'The fixture daemon rejected SettingsStatus.'
    $identity = $reply.result
    Assert ($identity.pid -eq $Process.Id) 'SettingsStatus PID does not match the owned process and OS pipe owner.'
    Assert ($identity.version -ceq $ExpectedVersion) "Unexpected daemon version: $($identity.version)"
    Assert ((Normalize-Path $identity.executable) -ceq (Normalize-Path $daemonPath)) 'SettingsStatus executable does not match the explicit fixture daemon.'
    Assert ((Normalize-Path $identity.config_path) -ceq (Normalize-Path $config)) 'SettingsStatus did not report the explicit fixture config.'
    Assert (-not $identity.config_failed) "The fixture config failed: $($identity.config_error)"
    return $identity
}
function Wait-Status($Process, [long]$AfterRevision = -1) {
    $watch = [Diagnostics.Stopwatch]::StartNew(); $problem = ''
    while ($watch.ElapsedMilliseconds -lt 15000) {
        try {
            $identity = Read-Status $Process
            if ([long]$identity.config_revision -gt $AfterRevision) { return $identity }
        } catch { $problem = $_.Exception.Message }
        Assert ($Process.Alive) "Owned fixture daemon exited before valid status. $problem"
        Start-Sleep -Milliseconds 100
    }
    throw "No matching SettingsStatus/reload generation was observed. $problem"
}
function Save-SettingsState($Session, [IntPtr]$Window, [string]$Name, [scriptblock]$Accept) {
    $Session.Navigate($Window, 5)
    $Session.Refresh($Window)
    $watch = [Diagnostics.Stopwatch]::StartNew()
    do {
        $text = $Session.Text($Window)
        if (& $Accept $text) {
            [IO.File]::WriteAllText((Join-Path $root ($Name + '.txt')), $text)
            $Session.Capture($Window, (Join-Path $root ($Name + '.png')))
            return
        }
        Start-Sleep -Milliseconds 100
    } while ($watch.ElapsedMilliseconds -lt 15000)
    [IO.File]::WriteAllText((Join-Path $root ($Name + '-unexpected.txt')), $text)
    throw "Native Settings did not show the expected $Name state."
}
function Assert-NoChildren($Session) {
    $unexpected = @($Session.DiscoverUnexpectedChildren())
    Assert ($unexpected.Count -eq 0) ('Unexpected fixture child processes: ' + ($unexpected -join ', '))
}

$session = $null; $daemon = $null; $settings = $null; $witness = $null; $firstSettings = $null
$result = [ordered]@{
    passed = $false; private_desktop_never_switched = $true; fixture_pipe = $pipe
    actual_user_pipe = $userPipe; expected_version = $ExpectedVersion; config = $config
    daemon = $daemonPath; settings = $settingsPath
    daemon_sha256 = (Get-FileHash -LiteralPath $daemonPath).Hash
    settings_sha256 = (Get-FileHash -LiteralPath $settingsPath).Hash
    baseline_sha256 = (Get-FileHash -LiteralPath $config).Hash
    reload_sha256 = (Get-FileHash -LiteralPath $reload).Hash
    observed = @(); forced_cleanup = @(); error = $null
}
try {
    $session = [WiriNativeDesktop]::new($id, @($daemonPath, $settingsPath, $witnessPath))
    $result['desktop'] = $session.Name
    foreach ($fixture in @($config, $reload)) {
        $validation = $session.Launch($daemonPath, @('--config', $fixture, 'validate'), $environment)
        Assert ($validation.Wait(15000)) 'Owned offline config validation timed out.'
        Assert ($validation.ExitCode -eq 0) "Fixture config did not pass Wiri validation: $fixture"
    }
    $witness = $session.Launch($witnessPath, @(), $environment)
    $witnessWindow = Wait-Window $session $witness 'WiriLifecycleWitness'
    $session.Capture($witnessWindow, (Join-Path $root '00-witness-before.png'))

    # First launch uses only the fixture APPDATA. Null override entries remove
    # inherited selectors, rather than leaving an empty environment variable.
    $firstEnvironment = $environment.Clone()
    $firstEnvironment['WIRI_CONFIG'] = $null
    $firstEnvironment['NIRI_CONFIG'] = $null
    $defaultConfig = Join-Path $root 'Roaming\wiri\config.kdl'
    Assert (-not (Test-Path -LiteralPath $defaultConfig)) 'The first-launch fixture default config already exists.'
    $firstSettings = $session.Launch($settingsPath, @(), $firstEnvironment)
    $firstWindow = Wait-Window $session $firstSettings 'WiriSettingsWindow'
    Save-SettingsState $session $firstWindow '00-first-launch-settings' { param($text) $text.Contains('Wiri is stopped.') -and $text.Contains($ExpectedVersion) -and $text.Contains($defaultConfig) }
    Assert (Test-Path -LiteralPath $defaultConfig -PathType Leaf) 'First launch did not create the fixture default config.'
    $validation = $session.Launch($daemonPath, @('--config', $defaultConfig, 'validate'), $firstEnvironment)
    Assert ($validation.Wait(15000)) 'Owned first-launch default validation timed out.'
    Assert ($validation.ExitCode -eq 0) 'The generated first-launch config did not pass the real Wiri validator.'
    Start-Sleep -Milliseconds 750
    Assert ([WiriNativeDesktop]::PipeAbsent($pipe)) 'First launch unexpectedly started a fixture daemon.'
    Assert ([WiriNativeDesktop]::PipeAbsent($userPipe)) 'An actual user/session daemon appeared; it will not be controlled.'
    Assert-NoChildren $session
    $result['first_launch_settings_pid'] = $firstSettings.Id
    $result['first_launch_config'] = $defaultConfig
    $result['first_launch_config_sha256'] = (Get-FileHash -LiteralPath $defaultConfig).Hash
    $session.CloseWindow($firstWindow)
    $firstExited = $firstSettings.Wait(10000)
    $result['first_launch_process_exited_after_close'] = $firstExited
    $result['first_launch_window_exists_after_close'] = $session.WindowExists($firstSettings, $firstWindow)
    Assert ($firstExited) 'First-launch Settings did not exit after closing its window.'
    Assert ($firstSettings.ExitCode -eq 0) 'First-launch Settings did not exit cleanly.'
    $result.observed += 'First launch without config selectors created a valid fixture Roaming config and left both daemon pipes absent; closing its window ended its process.'

    $settings = $session.Launch($settingsPath, @('--config', $config), $environment)
    $settingsWindow = Wait-Window $session $settings 'WiriSettingsWindow'
    Save-SettingsState $session $settingsWindow '01-settings-stopped' { param($text) $text.Contains('Wiri is stopped.') -and $text.Contains($ExpectedVersion) -and $text.Contains($settingsPath) -and $text.Contains($config) }
    Start-Sleep -Milliseconds 750
    Assert ([WiriNativeDesktop]::PipeAbsent($pipe)) 'Opening Settings unexpectedly started a fixture daemon.'
    Assert ([WiriNativeDesktop]::PipeAbsent($userPipe)) 'An actual user/session daemon appeared; it will not be controlled.'
    Assert-NoChildren $session
    $result.observed += 'Opening native Settings showed the matching build and left both daemon pipes absent.'

    # No startup programs, help overlay or tray are allowed in this test.
    $daemon = $session.Launch($daemonPath, @('--config', $config, '--no-autostart', '--no-startup-overlay', '--no-tray'), $environment)
    $result['daemon_pid'] = $daemon.Id
    $result['settings_pid'] = $settings.Id
    $result['witness_pid'] = $witness.Id
    $running = Wait-Status $daemon 0
    $running | ConvertTo-Json -Depth 8 | Set-Content -LiteralPath (Join-Path $root '02-running-status.json') -Encoding UTF8
    Save-SettingsState $session $settingsWindow '02-settings-running' { param($text) $text.Contains("Process $($daemon.Id)") -and $text.Contains($daemonPath) -and $text.Contains($config) -and $text.Contains($ExpectedVersion) }
    $censusWatch = [Diagnostics.Stopwatch]::StartNew()
    do {
        $census = [WiriNativeDesktop]::Request($pipe, $daemon.Id, '{"type":"windows"}') | ConvertFrom-Json
        Assert ($census.success -eq $true) 'The owned daemon rejected the window census.'
        $managed = @($census.result.windows)
        Assert (@($managed | Where-Object { $_.pid -ne $witness.Id }).Count -eq 0) 'The private daemon managed a window outside the owned witness.'
        $witnessManaged = @($managed | Where-Object { $_.pid -eq $witness.Id -and $_.id -eq $witnessWindow.ToInt64() }).Count -eq 1
        if (-not $witnessManaged) { Start-Sleep -Milliseconds 100 }
    } while (-not $witnessManaged -and $censusWatch.ElapsedMilliseconds -lt 10000)
    $census | ConvertTo-Json -Depth 12 | Set-Content -LiteralPath (Join-Path $root '02-managed-windows.json') -Encoding UTF8
    Assert ($witnessManaged) 'The daemon did not manage the actual witness window on the private desktop.'
    Assert-NoChildren $session
    $result.observed += 'The explicit private desktop daemon reported the expected OS PID, executable, build and config; Settings displayed it. Only the witness was managed; Settings was excluded.'

    $stagedConfig = Join-Path $root 'reload-staged.kdl'
    [IO.File]::WriteAllBytes($stagedConfig, [IO.File]::ReadAllBytes($reload))
    [IO.File]::Replace($stagedConfig, $config, (Join-Path $root 'config.before-reload.kdl'))
    $beforeReload = Read-Status $daemon
    $reloadReply = [WiriNativeDesktop]::Request($pipe, $daemon.Id, '{"type":"reload_config"}') | ConvertFrom-Json
    Assert ($reloadReply.success -eq $true) 'The owned daemon rejected the explicit IPC reload.'
    $reloaded = Wait-Status $daemon ([long]$beforeReload.config_revision)
    $result['revision_before_reload'] = $beforeReload.config_revision
    $result['revision_after_reload'] = $reloaded.config_revision
    $reloaded | ConvertTo-Json -Depth 8 | Set-Content -LiteralPath (Join-Path $root '03-reloaded-status.json') -Encoding UTF8
    Save-SettingsState $session $settingsWindow '03-settings-reloaded' { param($text) $text.Contains("Process $($daemon.Id)") -and $text.Contains($daemonPath) -and $text.Contains($config) }
    $result.observed += 'An OS-owner-checked IPC reload accepted the changed fixture config and advanced config_revision.'

    $session.Navigate($settingsWindow, 0)
    $session.Refresh($settingsWindow)
    $stopWatch = [Diagnostics.Stopwatch]::StartNew()
    $stopClicked = $false
    do {
        $null = Read-Status $daemon
        $stopClicked = $session.TryClickStop($settingsWindow)
        if (-not $stopClicked) { Start-Sleep -Milliseconds 100 }
    } while (-not $stopClicked -and $stopWatch.ElapsedMilliseconds -lt 15000)
    Assert ($stopClicked) 'The native Home Stop Wiri button did not become enabled for the matching owned daemon.'
    $result['stop_method'] = 'native Home Stop Wiri button and production controller'
    $daemonExitedAfterStop = $daemon.Wait(15000)
    $result['daemon_exited_after_native_stop'] = $daemonExitedAfterStop
    if (-not $daemonExitedAfterStop) {
        # Preserve the failed Home/controller state before finally's guarded
        # Quit fallback changes it. Captures still target only the owned HWND.
        try {
            [IO.File]::WriteAllText((Join-Path $root '04-native-stop-failed.txt'), $session.Text($settingsWindow))
            $session.Capture($settingsWindow, (Join-Path $root '04-native-stop-failed.png'))
        } catch { $result['stop_failure_capture_error'] = $_.Exception.ToString() }
        try {
            Read-Status $daemon | ConvertTo-Json -Depth 8 | Set-Content -LiteralPath (Join-Path $root '04-native-stop-failed-status.json') -Encoding UTF8
        } catch { $result['stop_failure_status_error'] = $_.Exception.ToString() }
    }
    Assert ($daemonExitedAfterStop) 'The owned daemon did not exit after clicking native Stop Wiri.'
    Assert ($daemon.ExitCode -eq 0) "The owned daemon exited with $($daemon.ExitCode)."
    $stopWatch.Restart()
    do {
        $stopText = $session.Text($settingsWindow)
        $stopConfirmed = $stopText.Contains('Wiri stopped. Your application windows remain open.')
        if (-not $stopConfirmed) { Start-Sleep -Milliseconds 100 }
    } while (-not $stopConfirmed -and $stopWatch.ElapsedMilliseconds -lt 15000)
    [IO.File]::WriteAllText((Join-Path $root '04-native-stop-controller.txt'), $stopText)
    $session.Capture($settingsWindow, (Join-Path $root '04-native-stop-controller.png'))
    Assert ($stopConfirmed) 'The native Stop controller did not report observed graceful process exit.'
    Assert ([WiriNativeDesktop]::PipeAbsent($pipe)) 'The fixture pipe remained after graceful daemon exit.'
    Assert ($witness.Alive) 'The owned witness application exited when the manager stopped.'
    Assert (($session.FindWindow($witness, 'WiriLifecycleWitness')) -ne [IntPtr]::Zero) 'The witness application window did not survive manager shutdown.'
    $session.Capture($witnessWindow, (Join-Path $root '04-witness-after-stop.png'))
    Save-SettingsState $session $settingsWindow '04-settings-stopped-again' { param($text) $text.Contains('Wiri is stopped.') }
    Assert-NoChildren $session
    $result.observed += 'The real native Stop Wiri button/controller observed graceful daemon exit; the fixture pipe disappeared and the managed witness application and its window stayed alive.'

    $session.CloseWindow($settingsWindow)
    $settingsExited = $settings.Wait(10000)
    $result['settings_process_exited_after_close'] = $settingsExited
    $result['settings_window_exists_after_close'] = $session.WindowExists($settings, $settingsWindow)
    Assert ($settingsExited) 'Native Settings did not exit after closing its window.'
    Assert ($settings.ExitCode -eq 0) "Native Settings exited with $($settings.ExitCode)."
    Assert ([WiriNativeDesktop]::PipeAbsent($pipe)) 'Closing Settings unexpectedly created a fixture daemon.'
    $session.CloseWindow($witnessWindow)
    Assert ($witness.Wait(5000)) 'The owned witness did not close normally.'
    Assert ($witness.ExitCode -eq 0) 'The owned witness did not exit cleanly.'
    Assert-NoChildren $session
    $result.observed += 'Closing native Settings ended its process; the witness also closed normally.'
    $result.passed = $true
} catch {
    $result.error = $_.Exception.ToString()
    throw
} finally {
    # If qualification failed, try graceful shutdown only after rechecking our
    # exact daemon identity and OS pipe owner. Never address the actual user pipe.
    if ($null -ne $daemon -and $daemon.Alive) {
        try {
            $null = Read-Status $daemon
            $null = [WiriNativeDesktop]::Request($pipe, $daemon.Id, '{"type":"quit"}')
            $null = $daemon.Wait(3000)
        } catch { }
    }
    if ($null -ne $session) {
        $session.Dispose()
        $result.forced_cleanup = @($session.ForcedCleanup)
        $session.OwnershipAudit | Set-Content -LiteralPath (Join-Path $root 'ownership-processes.txt') -Encoding UTF8
        if ($result.forced_cleanup.Count -ne 0) { $result.passed = $false }
    }
    try {
        $pathUnchanged = (Snapshot-Value 'Environment' 'Path') -ceq $pathBefore
        $startupUnchanged = (Snapshot-Value 'Software\Microsoft\Windows\CurrentVersion\Run' 'Wiri') -ceq $startupBefore
        $result['actual_user_path_unchanged'] = $pathUnchanged
        $result['actual_user_startup_unchanged'] = $startupUnchanged
        $result['actual_user_pipe_absent_after'] = [WiriNativeDesktop]::PipeAbsent($userPipe)
        $result['daemon_image_unchanged'] = (Get-FileHash -LiteralPath $daemonPath).Hash -ceq $result.daemon_sha256
        $result['settings_image_unchanged'] = (Get-FileHash -LiteralPath $settingsPath).Hash -ceq $result.settings_sha256
        if (-not $pathUnchanged -or -not $startupUnchanged -or -not $result.actual_user_pipe_absent_after -or
            -not $result.daemon_image_unchanged -or -not $result.settings_image_unchanged) { $result.passed = $false }
    } catch {
        $result.passed = $false
        $result['preservation_error'] = $_.Exception.ToString()
    }
    $result | ConvertTo-Json -Depth 10 | Set-Content -LiteralPath (Join-Path $root 'result.json') -Encoding UTF8
}
Assert ($result.passed) "Private desktop qualification did not pass; see $root\result.json"
Write-Output ("PASS: native Settings lifecycle on a never-switched private desktop. Evidence: " + $root)
