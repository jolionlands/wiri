[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$SetupPath,
    [Parameter(Mandatory = $true)][string]$FixtureRoot
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$FixtureRoot = (Get-Item -LiteralPath $FixtureRoot).FullName
$id = [IO.File]::ReadAllText((Join-Path $FixtureRoot '.wiri-setup-fixture'))
$SetupPath = (Get-Item -LiteralPath $SetupPath).FullName
if ($id -cnotmatch '\A[0-9a-f]{32}\z' -or
    [IO.Path]::GetFileName($SetupPath) -notlike ('*-fixture-' + $id + '.exe') -or
    -not $SetupPath.StartsWith($FixtureRoot + '\', [StringComparison]::OrdinalIgnoreCase)) {
    throw 'Preview accepts only a fixture installer inside its marked owned root.'
}
$out = Join-Path $FixtureRoot 'preview'
if (Test-Path -LiteralPath $out) { throw 'Preview output directory must be new.' }
New-Item -ItemType Directory -Path $out | Out-Null
Add-Type -ReferencedAssemblies System.Drawing -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.Drawing;
using System.Drawing.Imaging;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;

public static class WiriSetupPreview {
    [StructLayout(LayoutKind.Sequential, CharSet=CharSet.Unicode)]
    private struct StartupInfo {
        public int cb; public string reserved; public string desktop; public string title;
        public int x, y, xSize, ySize, xCountChars, yCountChars, fillAttribute, flags;
        public short showWindow, reserved2; public IntPtr lpReserved2, stdin, stdout, stderr;
    }
    [StructLayout(LayoutKind.Sequential)]
    private struct ProcessInfo { public IntPtr process, thread; public uint processId, threadId; }
    [StructLayout(LayoutKind.Sequential)]
    private struct Rect { public int left, top, right, bottom; }
    private delegate bool EnumWindow(IntPtr hwnd, IntPtr parameter);
    [DllImport("user32.dll", CharSet=CharSet.Unicode, SetLastError=true)]
    private static extern IntPtr CreateDesktop(string name, IntPtr device, IntPtr mode, int flags, uint access, IntPtr security);
    [DllImport("user32.dll")] private static extern bool CloseDesktop(IntPtr desktop);
    [DllImport("user32.dll")] private static extern bool EnumDesktopWindows(IntPtr desktop, EnumWindow callback, IntPtr parameter);
    [DllImport("user32.dll")] private static extern bool EnumChildWindows(IntPtr parent, EnumWindow callback, IntPtr parameter);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] private static extern int GetWindowText(IntPtr hwnd, StringBuilder text, int size);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] private static extern int GetClassName(IntPtr hwnd, StringBuilder text, int size);
    [DllImport("user32.dll")] private static extern bool IsWindowVisible(IntPtr hwnd);
    [DllImport("user32.dll")] private static extern uint GetWindowThreadProcessId(IntPtr hwnd, out uint processId);
    [DllImport("user32.dll")] private static extern bool GetWindowRect(IntPtr hwnd, out Rect rect);
    [DllImport("user32.dll")] private static extern bool PrintWindow(IntPtr hwnd, IntPtr hdc, uint flags);
    [DllImport("user32.dll")] private static extern IntPtr SetThreadDpiAwarenessContext(IntPtr context);
    [DllImport("user32.dll")] private static extern IntPtr SendMessage(IntPtr hwnd, uint message, IntPtr wParam, IntPtr lParam);
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)]
    private static extern bool CreateProcess(string application, StringBuilder command, IntPtr processAttributes, IntPtr threadAttributes,
        bool inheritHandles, uint flags, IntPtr environment, string directory, ref StartupInfo startup, out ProcessInfo info);
    [DllImport("kernel32.dll")] private static extern bool CloseHandle(IntPtr handle);
    [DllImport("kernel32.dll", SetLastError=true)] private static extern IntPtr OpenProcess(uint access, bool inherit, uint processId);
    [DllImport("kernel32.dll")] private static extern bool TerminateProcess(IntPtr process, uint exitCode);
    private static Dictionary<uint, IntPtr> owned = new Dictionary<uint, IntPtr>();

    private static void RecordProcess(uint processId) {
        if (owned.ContainsKey(processId)) return;
        IntPtr handle = OpenProcess(1, false, processId);
        if (handle != IntPtr.Zero) owned.Add(processId, handle);
    }

    private static IntPtr FindWizard(IntPtr desktop) {
        IntPtr result = IntPtr.Zero;
        EnumDesktopWindows(desktop, delegate(IntPtr hwnd, IntPtr parameter) {
            uint processId; GetWindowThreadProcessId(hwnd, out processId); RecordProcess(processId);
            StringBuilder name = new StringBuilder(256); GetClassName(hwnd, name, name.Capacity);
            if (IsWindowVisible(hwnd) && name.ToString() == "TWizardForm") result = hwnd;
            return true;
        }, IntPtr.Zero);
        return result;
    }
    private static void Capture(IntPtr hwnd, string destination) {
        Rect rect;
        if (!GetWindowRect(hwnd, out rect)) throw new Win32Exception();
        using (Bitmap bitmap = new Bitmap(rect.right - rect.left, rect.bottom - rect.top)) {
            using (Graphics graphics = Graphics.FromImage(bitmap)) {
                IntPtr hdc = graphics.GetHdc();
                try { if (!PrintWindow(hwnd, hdc, 2)) throw new Win32Exception(); }
                finally { graphics.ReleaseHdc(hdc); }
            }
            bitmap.Save(destination, ImageFormat.Png);
        }
    }
    private static void Next(IntPtr wizard) {
        IntPtr next = IntPtr.Zero;
        EnumChildWindows(wizard, delegate(IntPtr hwnd, IntPtr parameter) {
            StringBuilder caption = new StringBuilder(256); GetWindowText(hwnd, caption, caption.Capacity);
            if (caption.ToString().Replace("&", "").StartsWith("Next")) next = hwnd;
            return true;
        }, IntPtr.Zero);
        if (next == IntPtr.Zero) throw new InvalidOperationException("Native Next button was not found; preview stopped before installation.");
        SendMessage(next, 0x00f5, IntPtr.Zero, IntPtr.Zero);
    }
    public static void Run(string setup, string root, string output) {
        owned.Clear();
        IntPtr oldDpi = SetThreadDpiAwarenessContext(new IntPtr(-4));
        // A new desktop is never switched onto the owner's visible desktop.
        string desktopName = "WiriSetupPreview-" + Guid.NewGuid().ToString("N");
        IntPtr desktop = CreateDesktop(desktopName, IntPtr.Zero, IntPtr.Zero, 0, 0x10000000, IntPtr.Zero);
        if (desktop == IntPtr.Zero) throw new Win32Exception();
        ProcessInfo process = new ProcessInfo();
        try {
            StartupInfo startup = new StartupInfo(); startup.cb = Marshal.SizeOf(startup);
            startup.desktop = "WinSta0\\" + desktopName; startup.flags = 1; startup.showWindow = 5;
            string log = Path.Combine(output, "preview.log");
            StringBuilder command = new StringBuilder("\"" + setup + "\" /SP- /DIR=\"" + Path.Combine(root, "Programs", "Wiri preview") + "\" /LOG=\"" + log + "\"");
            if (!CreateProcess(setup, command, IntPtr.Zero, IntPtr.Zero, false, 0, IntPtr.Zero, root, ref startup, out process)) throw new Win32Exception();
            RecordProcess(process.processId);
            IntPtr wizard = IntPtr.Zero;
            for (int i = 0; i < 60 && wizard == IntPtr.Zero; i++) { Thread.Sleep(100); wizard = FindWizard(desktop); }
            if (wizard == IntPtr.Zero) throw new InvalidOperationException("Setup wizard was not created on the private desktop.");
            Thread.Sleep(300); Capture(wizard, Path.Combine(output, "01-welcome.png"));
            Next(wizard); Thread.Sleep(250); Capture(wizard, Path.Combine(output, "02-directory.png"));
            Next(wizard); Thread.Sleep(250); Capture(wizard, Path.Combine(output, "03-ready.png"));
            File.WriteAllText(Path.Combine(output, "result.txt"), "Real Inno Setup window captured with PrintWindow on a new private desktop. Welcome, directory and ready pages exercised. Install was never clicked. No owner desktop screenshot was taken.\r\n");
        } finally {
            FindWizard(desktop);
            // Every listed PID belongs to the newly created private desktop or its recorded launcher.
            foreach (IntPtr handle in owned.Values) {
                TerminateProcess(handle, 0); CloseHandle(handle);
            }
            owned.Clear();
            if (process.thread != IntPtr.Zero) CloseHandle(process.thread);
            if (process.process != IntPtr.Zero) CloseHandle(process.process);
            CloseDesktop(desktop);
            SetThreadDpiAwarenessContext(oldDpi);
        }
    }
}
'@
[WiriSetupPreview]::Run($SetupPath, $FixtureRoot, $out)
Get-ChildItem -LiteralPath $out -Filter '*.png' | Select-Object FullName,Length
