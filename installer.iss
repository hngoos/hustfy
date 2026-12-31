#ifndef SourceDir
  #define SourceDir "dist\staging\Hustfy"
#endif
#ifndef OutputDir
  #define OutputDir "dist"
#endif
#ifndef AppVersion
  #define AppVersion "2.1.1"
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

function SetEnvironmentVariableW(lpName, lpValue: string): Boolean;
external 'SetEnvironmentVariableW@kernel32.dll stdcall';

procedure StopHustfyProcesses(const TargetDir, WaitPid: string);
var
  Params: string;
  ResultCode: Integer;
begin
  SetEnvironmentVariableW('HUSTFY_TARGET_DIR', TargetDir);
  SetEnvironmentVariableW('HUSTFY_WAIT_PID', WaitPid);
  Params := '-NoProfile -NonInteractive -ExecutionPolicy Bypass -Command "' +
    '$wp = 0; if ($env:HUSTFY_WAIT_PID -and [int]::TryParse($env:HUSTFY_WAIT_PID, [ref]$wp) -and $wp -gt 0) { ' +
    'for ($i = 0; $i -lt 16; $i++) { if (-not (Get-Process -Id $wp -ErrorAction SilentlyContinue)) { break }; Start-Sleep -Milliseconds 500 } }; ' +
    '$dir = ([string]$env:HUSTFY_TARGET_DIR).TrimEnd(''\'', ''/'') + ''\''; ' +
    '$names = @(''hustfy.exe'',''ffmpeg.exe'',''ffprobe.exe'',''yt-dlp.exe'',''soffice.exe'',''soffice.bin'',''realesrgan-ncnn-vulkan.exe''); ' +
    'Get-CimInstance Win32_Process -ErrorAction SilentlyContinue | ' +
    'Where-Object { $_.ExecutablePath -and ($names -contains $_.Name.ToLowerInvariant()) -and $_.ExecutablePath.StartsWith($dir, [System.StringComparison]::OrdinalIgnoreCase) } | ' +
    'ForEach-Object { $p = Get-Process -Id $_.ProcessId -ErrorAction SilentlyContinue; if ($p) { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue; $p | Wait-Process -Timeout 5 -ErrorAction SilentlyContinue } }; ' +
    '$prof = Join-Path $dir ''data\webview_profile''; ' +
    'Get-CimInstance Win32_Process -ErrorAction SilentlyContinue | ' +
    'Where-Object { $_.Name -ieq ''msedgewebview2.exe'' -and $_.CommandLine -and $_.CommandLine.IndexOf($prof, [System.StringComparison]::OrdinalIgnoreCase) -ge 0 } | ' +
    'ForEach-Object { $p = Get-Process -Id $_.ProcessId -ErrorAction SilentlyContinue; if ($p) { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue; $p | Wait-Process -Timeout 5 -ErrorAction SilentlyContinue } }"';
  Exec('powershell.exe', Params, '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  SetEnvironmentVariableW('HUSTFY_TARGET_DIR', '');
  SetEnvironmentVariableW('HUSTFY_WAIT_PID', '');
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
    StopHustfyProcesses(ExpandConstant('{app}'), ExpandConstant('{param:waitpid|0}'));
  if CurStep = ssPostInstall then
    SHChangeNotify($08000000, $0000, 0, 0);
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usUninstall then
    StopHustfyProcesses(ExpandConstant('{app}'), '0');
  if CurUninstallStep = usPostUninstall then
  begin
    RegDeleteValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Run', 'Hustfy');
    CleanTempArtifacts;
  end;
end;
