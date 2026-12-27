; Compile through scripts/package-windows.ps1. No installed scripting runtime.
#ifndef Stage
  #error Stage must point to the validated package staging directory.
#endif
#ifndef LegacyDaemonHash
  ; Locally audited ARM64 0.1.0 (8159b8f), 2026-11-11. Unknown builds are refused.
  #define LegacyDaemonHash "33ae437d11031c0aa31916ebc0c2677c43c608a025af837b0d86093ccfe2d82b"
  #define LegacyCtlHash "ecbf41414156cae094a79c76f02dc7da4804ff90d31c5b55247132c6f94e36c1"
#endif
#ifdef Fixture
  #define ProductId "Wiri.Setup.Test." + FixtureId
  #define MenuGroup "Wiri Setup Test " + FixtureId
#else
  #define ProductId "Wiri.Native"
  #define MenuGroup "Wiri"
#endif

[Setup]
AppId={#ProductId}
AppName=Wiri
AppVersion={#ProductVersion}
AppVerName=Wiri {#ProductVersion}
AppPublisher=Wiri contributors
AppPublisherURL=https://github.com/jolionlands/wiri
AppSupportURL=https://github.com/jolionlands/wiri/issues
AppUpdatesURL=https://github.com/jolionlands/wiri/releases
VersionInfoVersion={#ProductVersion}
PrivilegesRequired=lowest
#if PackageArch == "arm64"
ArchitecturesAllowed=arm64
ArchitecturesInstallIn64BitMode=arm64
#else
ArchitecturesAllowed=x64compatible and not arm64
ArchitecturesInstallIn64BitMode=x64compatible
#endif
#ifdef Fixture
DefaultDirName={#FixtureRoot}\Programs\Wiri
#else
DefaultDirName={localappdata}\Programs\Wiri
#endif
DefaultGroupName={#MenuGroup}
DisableProgramGroupPage=yes
DisableWelcomePage=no
AllowNoIcons=no
UsePreviousAppDir=yes
UsePreviousGroup=no
UninstallFilesDir={app}\.setup
UninstallDisplayName=Wiri
UninstallDisplayIcon={app}\wiri-settings.exe
Uninstallable=yes
CreateUninstallRegKey=yes
CloseApplications=no
RestartApplications=no
ChangesEnvironment=yes
SetupLogging=yes
WizardStyle=modern dynamic
OutputDir={#Stage}
OutputBaseFilename={#OutputBase}
Compression=lzma2
SolidCompression=yes

[Files]
; Payload removal is hash-checked by CurUninstallStepChanged. Modified files survive.
Source: "{#Stage}\payload\wiri.exe"; DestDir: "{app}"; Flags: ignoreversion uninsneveruninstall
Source: "{#Stage}\payload\wiri-ctl.exe"; DestDir: "{app}"; Flags: ignoreversion uninsneveruninstall
Source: "{#Stage}\payload\wiri-settings.exe"; DestDir: "{app}"; Flags: ignoreversion uninsneveruninstall
Source: "{#Stage}\payload\README.md"; DestDir: "{app}"; Flags: ignoreversion uninsneveruninstall
Source: "{#Stage}\payload\LICENSE"; DestDir: "{app}"; Flags: ignoreversion uninsneveruninstall
Source: "{#Stage}\payload\WINDOWS-SETUP.md"; DestDir: "{app}"; Flags: ignoreversion uninsneveruninstall
Source: "{#Stage}\payload\examples\default_config.kdl"; DestDir: "{app}\examples"; Flags: ignoreversion uninsneveruninstall
Source: "{#Stage}\package.ini"; DestDir: "{app}\.setup"; DestName: "installed.ini"; Flags: ignoreversion
Source: "{#Stage}\package.json"; DestDir: "{app}\.setup"; Flags: ignoreversion
Source: "{#Stage}\package.ini"; Flags: dontcopy

[Icons]
Name: "{group}\Wiri"; Filename: "{app}\wiri.exe"; WorkingDir: "{app}"; Comment: "Start the Wiri window manager"; Flags: uninsneveruninstall
Name: "{group}\Wiri Settings"; Filename: "{app}\wiri-settings.exe"; WorkingDir: "{app}"; Comment: "Configure Wiri without starting window management"; Flags: uninsneveruninstall

[Code]
type
  TRegistration = record
    Exists: Boolean;
    Kind: LongWord;
    Value: String;
  end;

var
  RecoveryDir, Receipt, PackageIni: String;
  PathBefore, PathAfter, RunBefore, RunAfter: TRegistration;
  FirstPathBefore, FirstPathInstalled: TRegistration;
  PathOwned, PathChanged, RunChanged, Prepared, Completed: Boolean;
  RemovedDaemon, RemovedCtl: Boolean;

function RegOpenKeyExW(hKey: LongWord; SubKey: String; Options, Access: LongWord;
  var NewKey: LongWord): LongInt;
  external 'RegOpenKeyExW@advapi32.dll stdcall';
function RegQueryValueExW(hKey: LongWord; ValueName: String; Reserved: LongWord;
  var ValueType: LongWord; Data: LongWord; var DataSize: LongWord): LongInt;
  external 'RegQueryValueExW@advapi32.dll stdcall';
function RegCloseKey(hKey: LongWord): LongInt;
  external 'RegCloseKey@advapi32.dll stdcall';
function ExpandEnvironmentStringsW(Source, Dest: String; Size: LongWord): LongWord;
  external 'ExpandEnvironmentStringsW@kernel32.dll stdcall';

function ExpandEnvironment(const Value: String): String;
var Count: LongWord;
begin
  SetLength(Result, 32768);
  Count := ExpandEnvironmentStringsW(Value, Result, 32768);
  if (Count = 0) or (Count > 32768) then RaiseException('Cannot resolve an environment path.');
  SetLength(Result, Count - 1);
end;

function EnvironmentKey: String;
begin
#ifdef Fixture
  Result := 'Software\Wiri\InstallerFixtures\{#FixtureId}\Environment';
#else
  Result := 'Environment';
#endif
end;

function RunKey: String;
begin
#ifdef Fixture
  Result := 'Software\Wiri\InstallerFixtures\{#FixtureId}\Run';
#else
  Result := 'Software\Microsoft\Windows\CurrentVersion\Run';
#endif
end;

function LegacyDir: String;
begin
#ifdef Fixture
  Result := '{#FixtureLegacy}';
#else
  Result := ExpandConstant('{%USERPROFILE}\.local\bin');
#endif
end;

function RecoveryRoot: String;
begin
#ifdef Fixture
  Result := '{#FixtureRoot}\recovery';
#else
  Result := ExpandConstant('{localappdata}\wiri\setup-recovery');
#endif
end;

function SamePath(A, B: String): Boolean;
begin
  Result := CompareText(RemoveBackslashUnlessRoot(ExpandFileName(A)),
    RemoveBackslashUnlessRoot(ExpandFileName(B))) = 0;
end;

function HexText(const Value: String): String;
var I: Integer;
begin
  Result := '';
  for I := 1 to Length(Value) do Result := Result + Format('%.4x', [Ord(Value[I])]);
end;

function UnhexText(const Value: String): String;
var I: Integer;
begin
  if Length(Value) mod 4 <> 0 then RaiseException('Invalid recovery registration text.');
  Result := '';
  I := 1;
  while I <= Length(Value) do begin
    Result := Result + Chr(StrToInt('$' + Copy(Value, I, 4)));
    I := I + 4;
  end;
end;

procedure ReadRegistration(const KeyName, ValueName: String; var Value: TRegistration);
var Key, Size: LongWord;
begin
  Value.Exists := RegValueExists(HKCU, KeyName, ValueName);
  Value.Kind := 1;
  Value.Value := '';
  if not Value.Exists then Exit;
  if RegOpenKeyExW(HKCU, KeyName, 0, $101, Key) <> 0 then
    RaiseException('Cannot read registration: ' + KeyName);
  try
    Size := 0;
    if RegQueryValueExW(Key, ValueName, 0, Value.Kind, 0, Size) <> 0 then
      RaiseException('Cannot determine registration type: ' + ValueName);
  finally
    RegCloseKey(Key);
  end;
  if (Value.Kind <> 1) and (Value.Kind <> 2) then
    RaiseException('Refusing to modify a non-string registration: ' + ValueName);
  if not RegQueryStringValue(HKCU, KeyName, ValueName, Value.Value) then
    RaiseException('Cannot read registration value: ' + ValueName);
end;

procedure WriteRegistration(const KeyName, ValueName: String; const Value: TRegistration);
var OK: Boolean;
begin
  if not Value.Exists then begin
    if RegValueExists(HKCU, KeyName, ValueName) then
      if not RegDeleteValue(HKCU, KeyName, ValueName) then RaiseException('Cannot remove registration: ' + ValueName);
    Exit;
  end;
  if Value.Kind = 2 then OK := RegWriteExpandStringValue(HKCU, KeyName, ValueName, Value.Value)
  else OK := RegWriteStringValue(HKCU, KeyName, ValueName, Value.Value);
  if not OK then RaiseException('Cannot write registration: ' + ValueName);
end;

function SameRegistration(const A, B: TRegistration): Boolean;
begin
  Result := (A.Exists = B.Exists) and (A.Kind = B.Kind) and (A.Value = B.Value);
end;

procedure WriteIni(const Section, Name, Value, FileName: String);
begin
  if not SetIniString(Section, Name, Value, FileName) then
    RaiseException('Cannot persist the installation/recovery receipt: ' + FileName);
end;

procedure BackupUninstallRegistration(const FileName: String);
var Names: TArrayOfString; I, J: Integer; KeyName, Section, Bytes: String;
  Key, Kind, Size: LongWord; Data: AnsiString;
begin
  KeyName := 'Software\Microsoft\Windows\CurrentVersion\Uninstall\{#ProductId}_is1';
  WriteIni('key', 'name.utf16hex', HexText(KeyName), FileName);
  WriteIni('key', 'existed', IntToStr(Ord(RegKeyExists(HKCU, KeyName))), FileName);
  if not RegKeyExists(HKCU, KeyName) then Exit;
  if not RegGetValueNames(HKCU, KeyName, Names) then RaiseException('Cannot inventory the existing Installed Apps registration.');
  if RegOpenKeyExW(HKCU, KeyName, 0, $101, Key) <> 0 then RaiseException('Cannot open the existing Installed Apps registration.');
  try
    WriteIni('key', 'count', IntToStr(GetArrayLength(Names)), FileName);
    for I := 0 to GetArrayLength(Names) - 1 do begin
      Size := 0;
      if RegQueryValueExW(Key, Names[I], 0, Kind, 0, Size) <> 0 then RaiseException('Cannot read the existing registration type.');
      if not RegQueryBinaryValue(HKCU, KeyName, Names[I], Data) then RaiseException('Cannot back up the existing registration bytes.');
      Bytes := '';
      for J := 1 to Length(Data) do Bytes := Bytes + Lowercase(Format('%.2x', [Ord(Data[J])]));
      Section := 'value' + IntToStr(I);
      WriteIni(Section, 'name.utf16hex', HexText(Names[I]), FileName);
      WriteIni(Section, 'kind', IntToStr(Kind), FileName);
      WriteIni(Section, 'bytes.hex', Bytes, FileName);
    end;
  finally
    RegCloseKey(Key);
  end;
end;

procedure SaveRegistration(const Prefix: String; const Value: TRegistration; const FileName: String);
begin
  WriteIni('registry', Prefix + '.exists', IntToStr(Ord(Value.Exists)), FileName);
  WriteIni('registry', Prefix + '.kind', IntToStr(Value.Kind), FileName);
  WriteIni('registry', Prefix + '.utf16hex', HexText(Value.Value), FileName);
end;

procedure LoadRegistration(const Prefix, FileName: String; var Value: TRegistration);
begin
  Value.Exists := GetIniInt('registry', Prefix + '.exists', 0, 0, 1, FileName) = 1;
  Value.Kind := GetIniInt('registry', Prefix + '.kind', 1, 1, 2, FileName);
  Value.Value := UnhexText(GetIniString('registry', Prefix + '.utf16hex', '', FileName));
end;

const LastPayload = 6;

function PayloadName(I: Integer): String;
begin
  case I of
    0: Result := 'wiri.exe';
    1: Result := 'wiri-ctl.exe';
    2: Result := 'wiri-settings.exe';
    3: Result := 'README.md';
    4: Result := 'WINDOWS-SETUP.md';
    5: Result := 'examples\default_config.kdl';
    6: Result := 'LICENSE';
  end;
end;

function ShortcutName(I: Integer): String;
begin
  if I = 0 then Result := 'Wiri.lnk' else Result := 'Wiri Settings.lnk';
end;

function MatchesHash(const FileName, Hash: String): Boolean;
begin
  Result := (Length(Hash) = 64) and FileExists(FileName);
  if Result then Result := CompareText(GetSHA256OfFile(FileName), Hash) = 0;
end;

function ExistingReceipt: Boolean;
begin
  Result := (GetIniString('package', 'name', '', Receipt) = 'Wiri') and
    (GetIniInt('package', 'schema', 0, 0, 1, Receipt) = 1) and
    SamePath(UnhexText(GetIniString('install', 'directory.utf16hex', '', Receipt)), ExpandConstant('{app}'));
end;

function StartupTarget(const Command: String; var Arguments: String): String;
var I: Integer;
begin
  Result := ''; Arguments := '';
  if Length(Command) = 0 then Exit;
  if Command[1] = '"' then begin
    I := 2;
    while (I <= Length(Command)) and (Command[I] <> '"') do I := I + 1;
    if I > Length(Command) then Exit;
    Result := Copy(Command, 2, I - 2);
    Arguments := Copy(Command, I + 1, Length(Command));
  end else begin
    ; { Only accept the whole known executable prefix; unquoted paths can contain spaces. }
    for I := 1 to Length(Command) - 3 do
      if CompareText(Copy(Command, I, 4), '.exe') = 0 then begin
        Result := Copy(Command, 1, I + 3);
        Arguments := Copy(Command, I + 4, Length(Command));
        Exit;
      end;
  end;
end;

function HasPathEntry(const Value, Directory: String): Boolean;
var I, Start: Integer; Token: String;
begin
  Result := False; Start := 1;
  for I := 1 to Length(Value) + 1 do begin
    if (I > Length(Value)) or (Value[I] = ';') then begin
      Token := Copy(Value, Start, I - Start);
      Token := TrimRight(TrimLeft(Token));
      if (Length(Token) > 1) and (Token[1] = '"') and (Token[Length(Token)] = '"') then
        Token := Copy(Token, 2, Length(Token) - 2);
      if (Token <> '') and SamePath(ExpandEnvironment(Token), Directory) then begin
        Result := True; Exit;
      end;
      Start := I + 1;
    end;
  end;
end;

procedure BackupFile(const Source, Dest: String);
begin
  if not ForceDirectories(ExtractFileDir(Dest)) then RaiseException('Cannot create backup directory.');
  if not CopyFile(Source, Dest, True) then RaiseException('Cannot back up ' + Source + ' to ' + Dest + ': ' + SysErrorMessage(DLLGetLastError));
  if not MatchesHash(Dest, GetSHA256OfFile(Source)) then RaiseException('Backup verification failed: ' + Source);
end;

function InitializeSetup: Boolean;
begin
  Result := True;
#ifdef Fixture
  if not FileExists('{#FixtureRoot}\.wiri-setup-fixture') then Result := False;
#endif
end;

procedure InitializeWizard;
begin
  WizardForm.WelcomeLabel2.Caption :=
    'Install or repair Wiri for this Windows account.' + #13#10#13#10 +
    'Setup adds Wiri and Wiri Settings to Start. It preserves existing configuration and backups.' + #13#10#13#10 +
    'Setup does not start window management. Start with Windows keeps its current setting.';
end;

function UpdateReadyMemo(Space, NewLine, MemoUserInfoInfo, MemoDirInfo, MemoTypeInfo,
  MemoComponentsInfo, MemoGroupInfo, MemoTasksInfo: String): String;
begin
  Result := MemoDirInfo + NewLine + MemoGroupInfo + NewLine +
    'CLI: one canonical application directory on the current user PATH.' + NewLine +
    'Migration: only SHA-256-verified older Wiri images are backed up and removed.' + NewLine +
    'Existing configuration, logs and user files remain in place.' + NewLine +
    'Setup does not launch Wiri or enable startup.';
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var I, N: Integer; Name, FileName, Hash, Args, Target, Folder, RegisteredDir: String; IsRepair, WasPathOwned: Boolean; FindRec: TFindRec;
begin
  Result := '';
  if Prepared then Exit;
  try
    Receipt := ExpandConstant('{app}\.setup\installed.ini');
    if RegQueryStringValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Uninstall\{#ProductId}_is1',
      'InstallLocation', RegisteredDir) then
      if (RegisteredDir <> '') and not SamePath(RegisteredDir, ExpandConstant('{app}')) then
        RaiseException('Wiri is already registered at ' + RegisteredDir + '. Repair that installation or uninstall it before choosing another directory.');
#ifdef Fixture
    if Pos(Lowercase('{#FixtureRoot}\'), Lowercase(ExpandConstant('{app}') + '\')) <> 1 then
      RaiseException('Fixture application directory must be inside its owned root.');
#endif
    if SamePath(ExpandConstant('{app}'), LegacyDir) or
      SamePath(ExpandConstant('{app}'), ExpandConstant('{%USERPROFILE}')) or
      SamePath(ExpandConstant('{app}'), ExpandConstant('{userappdata}\wiri')) or
      SamePath(ExpandConstant('{app}'), ExpandConstant('{localappdata}\wiri')) then
      RaiseException('Choose a dedicated Wiri application directory, separate from user data and legacy binaries.');
    ExtractTemporaryFile('package.ini');
    PackageIni := ExpandConstant('{tmp}\package.ini');
    IsRepair := ExistingReceipt;
    if not IsRepair then begin
      if FindFirst(ExpandConstant('{app}\.setup\*'), FindRec) then begin
        try
          repeat
            if (FindRec.Name <> '.') and (FindRec.Name <> '..') then
              RaiseException('The chosen directory contains unknown setup metadata. Choose an empty application directory.');
          until not FindNext(FindRec);
        finally
          FindClose(FindRec);
        end;
      end;
    end;
    for I := 0 to LastPayload do begin
      Name := PayloadName(I); FileName := ExpandConstant('{app}\') + Name;
      if DirExists(FileName) then RaiseException('A directory occupies a package file: ' + FileName);
      if FileExists(FileName) then begin
        Hash := GetIniString('files', Name, '', PackageIni);
        if not MatchesHash(FileName, Hash) then begin
          if not IsRepair then RaiseException('Refusing to replace an unknown existing file: ' + FileName);
          Hash := GetIniString('files', Name, '', Receipt);
          if not MatchesHash(FileName, Hash) then RaiseException('Existing package file was modified; preserve or move it before repair: ' + FileName);
        end;
      end;
    end;
    for I := 0 to 1 do begin
      Name := ShortcutName(I); FileName := ExpandConstant('{group}\') + Name;
      if FileExists(FileName) then begin
        if not IsRepair then RaiseException('An unrelated Start Menu shortcut occupies ' + FileName);
        if not MatchesHash(FileName, GetIniString('icons', Name, '', Receipt)) then
          RaiseException('The Start Menu shortcut was modified; preserve or move it before repair: ' + FileName);
      end;
    end;
    if FileExists(LegacyDir + '\wiri.exe') and not MatchesHash(LegacyDir + '\wiri.exe', '{#LegacyDaemonHash}') then
      RaiseException('Unknown legacy wiri.exe. Setup will not replace or remove it.');
    if FileExists(LegacyDir + '\wiri-ctl.exe') and not MatchesHash(LegacyDir + '\wiri-ctl.exe', '{#LegacyCtlHash}') then
      RaiseException('Unknown legacy wiri-ctl.exe. Setup will not replace or remove it.');
    ReadRegistration(EnvironmentKey, 'Path', PathBefore);
    ReadRegistration(RunKey, 'wiri', RunBefore);
    PathAfter := PathBefore;
    PathOwned := False;
    WasPathOwned := False;
    FirstPathBefore := PathBefore;
    if IsRepair then begin
      PathOwned := GetIniInt('install', 'path.owned', 0, 0, 1, Receipt) = 1;
      WasPathOwned := PathOwned;
      if PathOwned then begin
        LoadRegistration('path.original', Receipt, FirstPathBefore);
        LoadRegistration('path.installed', Receipt, FirstPathInstalled);
      end;
    end;
    if not HasPathEntry(PathBefore.Value, ExpandConstant('{app}')) then begin
      PathOwned := True;
      PathAfter.Exists := True;
      if PathAfter.Value <> '' then
        if PathAfter.Value[Length(PathAfter.Value)] <> ';' then PathAfter.Value := PathAfter.Value + ';';
      PathAfter.Value := PathAfter.Value + ExpandConstant('{app}');
    end;
    ; { Keep the first postimage across repair, so later unrelated PATH edits are never rolled back. }
    if not WasPathOwned then FirstPathInstalled := PathAfter;
    RunAfter := RunBefore;
    if RunBefore.Exists then begin
      Target := StartupTarget(RunBefore.Value, Args);
      if SamePath(Target, LegacyDir + '\wiri.exe') and MatchesHash(Target, '{#LegacyDaemonHash}') then
        RunAfter.Value := '"' + ExpandConstant('{app}\wiri.exe') + '"' + Args
      else if not (IsRepair and SamePath(Target, ExpandConstant('{app}\wiri.exe'))) then
        RaiseException('The existing Wiri startup entry is not verified as owned. Preserve or resolve it before setup.');
    end;
    Folder := RecoveryRoot + '\setup-' + GetDateTimeString('yyyymmdd-hhnnss', '-', ':');
    N := 0;
    RecoveryDir := Folder;
    while DirExists(RecoveryDir) do begin N := N + 1; RecoveryDir := Folder + '-' + IntToStr(N); end;
    if not ForceDirectories(RecoveryDir) then RaiseException('Cannot create recovery directory.');
    BackupUninstallRegistration(RecoveryDir + '\installed-apps.ini');
    SaveRegistration('path.before', PathBefore, RecoveryDir + '\recovery.ini');
    SaveRegistration('path.after', PathAfter, RecoveryDir + '\recovery.ini');
    SaveRegistration('run.before', RunBefore, RecoveryDir + '\recovery.ini');
    SaveRegistration('run.after', RunAfter, RecoveryDir + '\recovery.ini');
    WriteIni('install', 'directory.utf16hex', HexText(ExpandConstant('{app}')), RecoveryDir + '\recovery.ini');
    WriteIni('install', 'legacy.utf16hex', HexText(LegacyDir), RecoveryDir + '\recovery.ini');
    for I := 0 to LastPayload do begin
      Name := PayloadName(I); FileName := ExpandConstant('{app}\') + Name;
      if FileExists(FileName) then BackupFile(FileName, RecoveryDir + '\previous\' + Name);
    end;
    if FileExists(Receipt) then BackupFile(Receipt, RecoveryDir + '\previous\installed.ini');
    for I := 0 to 1 do begin
      Name := ShortcutName(I); FileName := ExpandConstant('{group}\') + Name;
      if FileExists(FileName) then BackupFile(FileName, RecoveryDir + '\shortcuts\' + Name);
    end;
    if FileExists(LegacyDir + '\wiri.exe') then BackupFile(LegacyDir + '\wiri.exe', RecoveryDir + '\legacy\wiri.exe');
    if FileExists(LegacyDir + '\wiri-ctl.exe') then BackupFile(LegacyDir + '\wiri-ctl.exe', RecoveryDir + '\legacy\wiri-ctl.exe');
    Prepared := True;
  except
    Result := GetExceptionMessage;
  end;
end;

procedure RemoveLegacy(const Name, Expected: String; var Removed: Boolean);
var FileName: String;
begin
  FileName := LegacyDir + '\' + Name;
  if not FileExists(FileName) then Exit;
  if not MatchesHash(FileName, Expected) then RaiseException('Legacy image changed during setup; migration stopped.');
  if not DeleteFile(FileName) then RaiseException('Cannot remove legacy Wiri image. Stop Wiri using Settings and retry.');
  Removed := True;
end;

procedure CurStepChanged(CurStep: TSetupStep);
var Current: TRegistration; RepairCommand, UninstallKey, Name: String; I: Integer;
begin
  ; { Inno explicitly protects its source executable before ssInstall. }
  if CurStep = ssInstall then BackupFile(ExpandConstant('{srcexe}'), RecoveryDir + '\WiriSetup.exe');
  if CurStep = ssPostInstall then begin
    ReadRegistration(EnvironmentKey, 'Path', Current);
    if not SameRegistration(Current, PathBefore) then RaiseException('User PATH changed during setup; retry to preserve the new value.');
    ReadRegistration(RunKey, 'wiri', Current);
    if not SameRegistration(Current, RunBefore) then RaiseException('Wiri startup changed during setup; retry to preserve the new value.');
    ; { The durable receipt must succeed before moving the old executable or registrations. }
    WriteIni('install', 'directory.utf16hex', HexText(ExpandConstant('{app}')), Receipt);
    WriteIni('install', 'recovery.utf16hex', HexText(RecoveryDir), Receipt);
    WriteIni('install', 'path.owned', IntToStr(Ord(PathOwned)), Receipt);
    SaveRegistration('path.original', FirstPathBefore, Receipt);
    SaveRegistration('path.installed', FirstPathInstalled, Receipt);
    for I := 0 to 1 do begin
      Name := ShortcutName(I);
      WriteIni('icons', Name, GetSHA256OfFile(ExpandConstant('{group}\') + Name), Receipt);
    end;
    RepairCommand := '"' + RecoveryDir + '\WiriSetup.exe" /CURRENTUSER /REPAIR /DIR="' + ExpandConstant('{app}') + '"';
    UninstallKey := 'Software\Microsoft\Windows\CurrentVersion\Uninstall\{#ProductId}_is1';
    if not RegWriteStringValue(HKCU, UninstallKey, 'ModifyPath', RepairCommand) then RaiseException('Cannot register Repair.');
    if not RegWriteDWordValue(HKCU, UninstallKey, 'NoModify', 0) then RaiseException('Cannot register Repair availability.');
    if not RegWriteStringValue(HKCU, UninstallKey, 'InstallReceipt', Receipt) then RaiseException('Cannot register the installation receipt.');
    if not RegWriteStringValue(HKCU, UninstallKey, 'RecoveryDirectory', RecoveryDir) then RaiseException('Cannot register the recovery directory.');
    RemoveLegacy('wiri.exe', '{#LegacyDaemonHash}', RemovedDaemon);
    RemoveLegacy('wiri-ctl.exe', '{#LegacyCtlHash}', RemovedCtl);
    PathChanged := not SameRegistration(PathBefore, PathAfter);
    if PathChanged then WriteRegistration(EnvironmentKey, 'Path', PathAfter);
    RunChanged := not SameRegistration(RunBefore, RunAfter);
    if RunChanged then WriteRegistration(RunKey, 'wiri', RunAfter);
    Log('Recovery inventory: ' + RecoveryDir);
  end;
  if CurStep = ssDone then Completed := True;
end;

procedure DeinitializeSetup;
var Current: TRegistration;
begin
  if Completed or not Prepared then Exit;
  ; { Custom migration rollback never overwrites a concurrent registration or file edit. }
  try
    if PathChanged then begin
      ReadRegistration(EnvironmentKey, 'Path', Current);
      if SameRegistration(Current, PathAfter) then WriteRegistration(EnvironmentKey, 'Path', PathBefore);
    end;
    if RunChanged then begin
      ReadRegistration(RunKey, 'wiri', Current);
      if SameRegistration(Current, RunAfter) then WriteRegistration(RunKey, 'wiri', RunBefore);
    end;
    if RemovedDaemon and not FileExists(LegacyDir + '\wiri.exe') then
      CopyFile(RecoveryDir + '\legacy\wiri.exe', LegacyDir + '\wiri.exe', True);
    if RemovedCtl and not FileExists(LegacyDir + '\wiri-ctl.exe') then
      CopyFile(RecoveryDir + '\legacy\wiri-ctl.exe', LegacyDir + '\wiri-ctl.exe', True);
  except
    Log('Registration rollback needs manual recovery: ' + RecoveryDir + ': ' + GetExceptionMessage);
  end;
end;

function RemoveOwnedPathEntry(const Value, Directory: String): String;
var I, Start: Integer; Token: String;
begin
  Result := Value; Start := 1;
  for I := 1 to Length(Value) + 1 do begin
    if (I > Length(Value)) or (Value[I] = ';') then begin
      Token := Copy(Value, Start, I - Start);
      Token := TrimRight(TrimLeft(Token));
      if (Token <> '') and SamePath(Token, Directory) then begin
        if I <= Length(Value) then Delete(Result, Start, I - Start + 1)
        else if Start > 1 then Delete(Result, Start - 1, I - Start + 1)
        else Result := '';
        Exit;
      end;
      Start := I + 1;
    end;
  end;
end;

procedure RemoveOwnedFile(const FileName, Expected: String);
var Attempt: Integer; LastError: LongInt;
begin
  ; { Explorer and security scanners can briefly hold a newly created shortcut. }
  for Attempt := 1 to 20 do begin
    if not MatchesHash(FileName, Expected) then Exit;
    if DeleteFile(FileName) then Exit;
    LastError := DLLGetLastError;
    Sleep(100);
  end;
  RaiseException('Cannot remove ' + FileName + ': ' + SysErrorMessage(LastError) + '. Stop Wiri using Settings, then retry.');
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var Current, Installed, Original: TRegistration; I: Integer; Name, FileName, Args, Target: String;
begin
  if CurUninstallStep = usUninstall then begin
    Receipt := ExpandConstant('{app}\.setup\installed.ini');
    if not ExistingReceipt then RaiseException('Installation receipt is missing or invalid. Use the retained setup to repair before removal.');
    if GetIniInt('install', 'path.owned', 0, 0, 1, Receipt) = 1 then begin
      Log('Removing setup-owned PATH entry.');
      ReadRegistration(EnvironmentKey, 'Path', Current);
      LoadRegistration('path.installed', Receipt, Installed);
      LoadRegistration('path.original', Receipt, Original);
      if SameRegistration(Current, Installed) then WriteRegistration(EnvironmentKey, 'Path', Original)
      else if Current.Exists then begin
        Current.Value := RemoveOwnedPathEntry(Current.Value, ExpandConstant('{app}'));
        WriteRegistration(EnvironmentKey, 'Path', Current);
      end;
    end;
    ReadRegistration(RunKey, 'wiri', Current);
    if Current.Exists then begin
      Target := StartupTarget(Current.Value, Args);
      if SamePath(Target, ExpandConstant('{app}\wiri.exe')) then begin
        Current.Exists := False;
        WriteRegistration(RunKey, 'wiri', Current);
      end;
    end;
    for I := 0 to LastPayload do begin
      Name := PayloadName(I); FileName := ExpandConstant('{app}\') + Name;
      RemoveOwnedFile(FileName, GetIniString('files', Name, '', Receipt));
    end;
    for I := 0 to 1 do begin
      Name := ShortcutName(I); FileName := ExpandConstant('{group}\') + Name;
      RemoveOwnedFile(FileName, GetIniString('icons', Name, '', Receipt));
    end;
  end;
  if CurUninstallStep = usPostUninstall then begin
    ; { RemoveDir removes empty directories only. Never recurse through application/user data. }
    RemoveDir(ExpandConstant('{app}\examples'));
    RemoveDir(ExpandConstant('{app}\.setup'));
    RemoveDir(ExpandConstant('{app}'));
    RemoveDir(ExpandConstant('{group}'));
  end;
end;
