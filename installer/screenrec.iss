; screenrec installer (Inno Setup 6). Build:
;   cargo build --release
;   ISCC installer\screenrec.iss            -> dist\screenrec-setup-<version>.exe
; Per-user install: no admin prompt, goes to %LOCALAPPDATA%\Programs\screenrec.

#define AppVersion "0.1.0"

[Setup]
AppId={{6E1C4C1B-5F0B-4C55-9B7A-3D2F2C1E9A10}
AppName=screenrec
AppVersion={#AppVersion}
AppVerName=screenrec {#AppVersion}
AppPublisher=Bruno Gomes
AppPublisherURL=https://github.com/brunogomes30/screenrec
AppSupportURL=https://github.com/brunogomes30/screenrec/issues
DefaultDirName={autopf}\screenrec
DefaultGroupName=screenrec
DisableProgramGroupPage=yes
DisableDirPage=auto
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0.19041
OutputDir=..\dist
OutputBaseFilename=screenrec-setup-{#AppVersion}
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
UninstallDisplayIcon={app}\screenrec-tray.exe
UninstallDisplayName=screenrec
ChangesEnvironment=yes
CloseApplications=yes
LicenseFile=..\LICENSE

[Tasks]
Name: "startup"; Description: "Start screenrec with Windows"
Name: "path"; Description: "Add the screenrec command to PATH (for the command line and AI agents)"
Name: "desktopicon"; Description: "Create a desktop shortcut"; Flags: unchecked

[Files]
Source: "..\target\release\screenrec-tray.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\target\release\screenrec.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\AGENTS.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\screenrec"; Filename: "{app}\screenrec-tray.exe"; Comment: "Screen recorder (tray icon)"
Name: "{autodesktop}\screenrec"; Filename: "{app}\screenrec-tray.exe"; Tasks: desktopicon

[Registry]
; Same value the tray's "Start with Windows" menu item writes, so the two stay in sync.
; (Removed at uninstall by the [Code] section, only if it still points at this install.)
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "screenrec"; ValueData: """{app}\screenrec-tray.exe"""; Tasks: startup
Root: HKCU; Subkey: "Environment"; ValueType: expandsz; ValueName: "Path"; ValueData: "{olddata};{app}"; Tasks: path; Check: NeedsAddPath(ExpandConstant('{app}'))

[Run]
Filename: "{app}\screenrec-tray.exe"; Description: "Start screenrec now"; Flags: nowait postinstall skipifsilent

[UninstallRun]
Filename: "{sys}\taskkill.exe"; Parameters: "/IM screenrec-tray.exe /F"; Flags: runhidden; RunOnceId: "KillTray"

[UninstallDelete]
Type: files; Name: "{app}\*.log"

[Code]
function NeedsAddPath(Dir: string): Boolean;
var
  Path: string;
begin
  if not RegQueryStringValue(HKEY_CURRENT_USER, 'Environment', 'Path', Path) then
    Path := '';
  Result := Pos(';' + Uppercase(Dir) + ';', ';' + Uppercase(Path) + ';') = 0;
end;

procedure RemoveFromPath(Dir: string);
var
  Path: string;
  P: Integer;
begin
  if not RegQueryStringValue(HKEY_CURRENT_USER, 'Environment', 'Path', Path) then
    exit;
  Path := ';' + Path + ';';
  P := Pos(';' + Uppercase(Dir) + ';', Uppercase(Path));
  if P = 0 then
    exit;
  Delete(Path, P, Length(Dir) + 1);
  Path := Copy(Path, 2, Length(Path) - 2);
  RegWriteExpandStringValue(HKEY_CURRENT_USER, 'Environment', 'Path', Path);
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Code: Integer;
begin
  // An older screenrec-tray.exe would lock its file; close it (recordings in progress are
  // left alone: Windows' Restart Manager asks about screenrec.exe if one is running).
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/IM screenrec-tray.exe /F', '', SW_HIDE, ewWaitUntilTerminated, Code);
  Result := '';
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  RunCmd: string;
begin
  if CurUninstallStep = usPostUninstall then
  begin
    RemoveFromPath(ExpandConstant('{app}'));
    // The tray's own "Start with Windows" entry (turned on from its menu), only if it points at
    // this install: a screenrec built or installed elsewhere keeps its entry.
    if RegQueryStringValue(HKEY_CURRENT_USER, 'Software\Microsoft\Windows\CurrentVersion\Run', 'screenrec', RunCmd) and
       (Pos(Uppercase(ExpandConstant('{app}')), Uppercase(RunCmd)) > 0) then
      RegDeleteValue(HKEY_CURRENT_USER, 'Software\Microsoft\Windows\CurrentVersion\Run', 'screenrec');
  end;
end;
