#ifndef SourceDir
  #define SourceDir "dist\staging\Hustfy"
#endif
#ifndef OutputDir
  #define OutputDir "dist"
#endif
#ifndef AppVersion
  #define AppVersion "1.0.0"
#endif

[Setup]
AppId={{8F5E3A21-6C4D-4B9E-A87F-1D2E3F4A5B6C}
AppName=Hustfy
AppVersion={#AppVersion}
AppVerName=Hustfy {#AppVersion}
AppPublisher=Hustfy
DefaultDirName={localappdata}\Programs\Hustfy
DefaultGroupName=Hustfy
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir={#OutputDir}
OutputBaseFilename=Hustfy-v{#AppVersion}-Setup
SetupIconFile=assets\icon.ico
UninstallDisplayIcon={app}\hustfy.exe
UninstallDisplayName=Hustfy
Compression=lzma2/normal
SolidCompression=yes
WizardStyle=modern
CloseApplications=force
CloseApplicationsFilter=hustfy.exe

[Tasks]
Name: "desktopicon"; Description: "Create a desktop shortcut"; GroupDescription: "Additional icons:"; Flags: unchecked

[Files]
Source: "{#SourceDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[Dirs]
Name: "{app}\data"
Name: "{app}\tools"

[Icons]
Name: "{autoprograms}\Hustfy"; Filename: "{app}\hustfy.exe"; WorkingDir: "{app}"; IconFilename: "{app}\hustfy.exe"
Name: "{autodesktop}\Hustfy"; Filename: "{app}\hustfy.exe"; WorkingDir: "{app}"; IconFilename: "{app}\hustfy.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\hustfy.exe"; Description: "Launch Hustfy"; Flags: nowait postinstall skipifsilent
Filename: "{app}\hustfy.exe"; Flags: nowait postinstall; Check: ShouldAutoRelaunch

[InstallDelete]
Type: files; Name: "{app}\hustfy.portable"

[UninstallDelete]
Type: filesandordirs; Name: "{app}\tools"
Type: filesandordirs; Name: "{app}\data"
Type: filesandordirs; Name: "{userappdata}\hustfy"
Type: filesandordirs; Name: "{localappdata}\hustfy"
Type: files; Name: "{app}\hustfy.exe.bak"
Type: dirifempty; Name: "{app}"

[Code]
procedure SHChangeNotify(wEventId: Longint; uFlags: Cardinal; dwItem1, dwItem2: Longint);
external 'SHChangeNotify@shell32.dll stdcall';

procedure StopHustfyProcesses(const TargetDir: string);
var
  EscapedDir: string;
  Params: string;
  ResultCode: Integer;
begin
  EscapedDir := TargetDir;
  StringChangeEx(EscapedDir, '''', '''''', True);
  Params := '-NoProfile -NonInteractive -ExecutionPolicy Bypass -Command "' +
    '$dir = ''' + EscapedDir + '''.TrimEnd(''\'', ''/'') + ''\''; ' +
    'foreach ($n in @(''hustfy'',''ffmpeg'',''ffprobe'',''yt-dlp'',''soffice'',''soffice.bin'',''realesrgan-ncnn-vulkan'')) { ' +
    '$procs = Get-Process -Name $n -ErrorAction SilentlyContinue | ' +
    'Where-Object { $_.Path -and $_.Path.StartsWith($dir, [System.StringComparison]::OrdinalIgnoreCase) }; ' +
    'if ($procs) { $procs | Stop-Process -Force -ErrorAction SilentlyContinue; $procs | Wait-Process -Timeout 5 -ErrorAction SilentlyContinue } }"';
  Exec('powershell.exe', Params, '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
end;

procedure CleanTempArtifacts;
var
  ResultCode: Integer;
begin
  Exec('powershell.exe',
    '-NoProfile -NonInteractive -ExecutionPolicy Bypass -Command "Get-ChildItem -Path $env:TEMP -Filter ''hustfy-*'' -ErrorAction SilentlyContinue | Where-Object { -not ($_.Attributes -band [IO.FileAttributes]::ReparsePoint) } | Remove-Item -Recurse -Force -ErrorAction SilentlyContinue"',
    '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
end;

function ShouldAutoRelaunch: Boolean;
begin
  Result := ExpandConstant('{param:relaunch|0}') = '1';
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssInstall then
    StopHustfyProcesses(ExpandConstant('{app}'));
  if CurStep = ssPostInstall then
    SHChangeNotify($08000000, $0000, 0, 0);
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usUninstall then
    StopHustfyProcesses(ExpandConstant('{app}'));
  if CurUninstallStep = usPostUninstall then
  begin
    RegDeleteValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Run', 'Hustfy');
    CleanTempArtifacts;
  end;
end;
