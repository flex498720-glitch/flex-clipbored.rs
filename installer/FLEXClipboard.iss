#define MyAppName "FLEX Clipboard"
#define MyAppVersion "0.2.0"
#define MyAppExeName "flex-clipboard-ui.exe"

[Setup]
AppId={{8C9E2A41-6F3B-4D7A-9B12-5E4C1D8A7F30}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppPublisher="FLEX Clipboard"
DefaultDirName={localappdata}\Programs\FLEXClipboard
DefaultGroupName={#MyAppName}
DisableProgramGroupPage=yes
OutputDir=..\binaries
OutputBaseFilename=FLEXClipboard-Setup-{#MyAppVersion}-x64
Compression=lzma2
SolidCompression=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
UninstallDisplayIcon={app}\{#MyAppExeName}
WizardStyle=modern
; User clipboard history in %USERPROFILE%\.flex-clipboard is never touched.

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "startup"; Description: "Launch FLEX Clipboard when Windows starts"; GroupDescription: "Startup:"

[Files]
Source: "..\binaries\flex-clipboard-ui.exe"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\FLEX Clipboard"; Filename: "{app}\{#MyAppExeName}"
Name: "{group}\Uninstall FLEX Clipboard"; Filename: "{uninstallexe}"

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "FLEXClipboard"; ValueData: """{app}\{#MyAppExeName}"" --tray"; Flags: uninsdeletevalue; Tasks: startup

[Run]
Filename: "{app}\{#MyAppExeName}"; Parameters: "--tray"; Flags: nowait postinstall skipifsilent; Description: "Launch FLEX Clipboard"

[Code]
procedure StopRunningApp;
var
  Code: Integer;
begin
  Exec('taskkill.exe', '/IM flex-clipboard-ui.exe /F', '', SW_HIDE, ewWaitUntilTerminated, Code);
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssInstall then
    StopRunningApp;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usUninstall then
    StopRunningApp;
end;
