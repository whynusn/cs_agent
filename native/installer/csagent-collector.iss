; CS Agent Collector installer/updater for Windows x64.
; Built by native/scripts/package-windows.ps1 via Inno Setup 6 (ISCC.exe).

#ifndef AppVersion
  #define AppVersion "0.1.5"
#endif
#ifndef SourceDir
  #define SourceDir "..\dist\csagent-native-0.1.5-win-x64"
#endif
#ifndef OutputDir
  #define OutputDir "..\dist"
#endif
#ifndef OutputBaseFilename
  #define OutputBaseFilename "csagent-collector-setup-0.1.5-win-x64"
#endif

[Setup]
AppId={{B3D6F8A2-4C1E-4A7B-9E2D-6F1C8A5B3D70}
AppName=CS Agent Collector
AppVersion={#AppVersion}
AppVerName=CS Agent Collector {#AppVersion}
AppPublisher=CS Agent
AppPublisherURL=https://csagent.whynu.cc.cd:8443/
DefaultDirName={localappdata}\CsAgent\native-collector
DefaultGroupName=CS Agent Collector
DisableProgramGroupPage=yes
DisableDirPage=yes
DisableReadyPage=yes
UsePreviousAppDir=yes
DirExistsWarning=no
PrivilegesRequired=lowest
ArchitecturesAllowed=x64
ArchitecturesInstallIn64BitMode=x64
OutputDir={#OutputDir}
OutputBaseFilename={#OutputBaseFilename}
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
UninstallDisplayName=CS Agent Collector
CloseApplications=yes
RestartApplications=no
SetupLogging=yes
VersionInfoVersion={#AppVersion}.0
VersionInfoDescription=CS Agent Qianniu Collector Installer
VersionInfoProductName=CS Agent Collector

[Files]
Source: "{#SourceDir}\csagent-collector.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\collector.ini.example"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\collector.ini.example"; DestDir: "{app}"; DestName: "collector.ini"; Flags: onlyifdoesntexist uninsneveruninstall

[Code]
const
  TaskName = 'CS Agent Qianniu Collector';
  RunValueName = 'CSAgentQianniuCollector';

function RunHidden(const FileName, Params: String): Integer;
var
  ResultCode: Integer;
begin
  if Exec(FileName, Params, '', SW_HIDE, ewWaitUntilTerminated, ResultCode) then
    Result := ResultCode
  else
    Result := -1;
end;

function TaskExists(): Boolean;
begin
  Result := RunHidden('schtasks.exe', '/query /tn "' + TaskName + '"') = 0;
end;

procedure StopCollector();
begin
  RunHidden('schtasks.exe', '/end /tn "' + TaskName + '"');
  RunHidden('taskkill.exe', '/IM csagent-collector.exe /F');
  Sleep(500);
end;

procedure MigrateConfig();
var
  ConfigPath: String;
  Lines: TArrayOfString;
  I: Integer;
  Changed: Boolean;
begin
  ConfigPath := ExpandConstant('{app}\collector.ini');
  if not LoadStringsFromFile(ConfigPath, Lines) then
    Exit;
  Changed := False;
  for I := 0 to GetArrayLength(Lines) - 1 do
  begin
    if Trim(Lines[I]) = 'renderer_max_processes = 4' then
    begin
      Lines[I] := 'renderer_max_processes = 1';
      Changed := True;
    end;
  end;
  if Changed then
    SaveStringsToFile(ConfigPath, Lines, False);
end;

procedure EnsureAutoStart();
var
  AppPath, ConfigPath, TaskParams: String;
  ResultCode: Integer;
begin
  AppPath := ExpandConstant('{app}\csagent-collector.exe');
  ConfigPath := ExpandConstant('{app}\collector.ini');
  TaskParams := '/create /tn "' + TaskName + '" /tr "\"' + AppPath + '\" -c \"' + ConfigPath + '\"" /sc minute /mo 1 /it /f';
  if RunHidden('schtasks.exe', TaskParams) = 0 then
  begin
    RunHidden('schtasks.exe', '/run /tn "' + TaskName + '"');
  end
  else if TaskExists() then
  begin
    RunHidden('schtasks.exe', '/run /tn "' + TaskName + '"');
  end
  else
  begin
    RegWriteStringValue(HKEY_CURRENT_USER, 'Software\Microsoft\Windows\CurrentVersion\Run', RunValueName, '"' + AppPath + '" -c "' + ConfigPath + '"');
  end;
  Exec(AppPath, '-c "' + ConfigPath + '"', ExpandConstant('{app}'), SW_HIDE, ewNoWait, ResultCode);
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssInstall then
    StopCollector();
  if CurStep = ssPostInstall then
  begin
    MigrateConfig();
    EnsureAutoStart();
  end;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usUninstall then
  begin
    RunHidden('schtasks.exe', '/end /tn "' + TaskName + '"');
    RunHidden('schtasks.exe', '/delete /tn "' + TaskName + '" /f');
    RunHidden('taskkill.exe', '/IM csagent-collector.exe /F');
    RegDeleteValue(HKEY_CURRENT_USER, 'Software\Microsoft\Windows\CurrentVersion\Run', RunValueName);
  end;
end;
