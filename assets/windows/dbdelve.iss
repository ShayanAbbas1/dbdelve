; Windows installer. Invoked from dev/package-windows.ps1, which passes the
; version, the staged zip directory, and the output path. The installer wraps
; that same tree: dbdelve.exe, the ODBC bridge beside it, and the font
; licences the OFL asks to travel with the binary.
;
; PrivilegesRequired=lowest plus OverridesAllowed=dialog is the AppData vs
; Program Files choice. "Just for me" lands in %LOCALAPPDATA%\Programs\DBDelve
; with no elevation. "All users" lands in Program Files and asks for admin.
; Connections and query history stay in %APPDATA%\dbdelve either way; uninstall
; leaves them there, the same as Linux's install.sh --uninstall.
;
; AppId is load-bearing: Inno Setup uses it to find a previous install, so
; changing it orphans the uninstaller and stacks a second copy. The GUID is
; this installer's, not a Windows identity the app itself reads.
;
;
; /UPDATE is DBDelve's own switch, passed only by the app updating itself
; (src/update/windows.rs), always with /VERYSILENT /SUPPRESSMSGBOXES
; /NOCLOSEAPPLICATIONS and the install's mode and folder. Windows will not
; overwrite or delete a running executable, only rename it, and the app stays
; open while this runs, so with /UPDATE the [Code] below moves dbdelve.exe,
; the ODBC bridge's executable and the plugins folder into a folder ending
; .dbdelve-old inside {app} before anything is installed, and moves them back
; if the install fails. Before anything moves into it, the folder gets
; dbdelve-unrestored.txt, which keeps every clearing away from it; that goes
; only once the install has finished or everything is back, so a failed undo
; or a run cut short leaves the old files where nothing but uninstalling
; removes them (the marker lists what could not be put back). An unmarked
; folder goes on the next run of this installer, on uninstall, and at the
; app's next start where it may write there. Without /UPDATE nothing is
; moved: an ordinary run behaves as it always has.
;
; Defines required on the iscc command line:
;   MyAppVersion  from Cargo.toml
;   StageDir      the staged zip directory (absolute)
;   OutputDir     where the setup exe is written
;   OutputBase    filename without .exe
;
; Optional:
;   Channel       "nightly" builds DBDelve Nightly's installer: its own AppId,
;                 name, folder, Start Menu entry and icon, so it installs beside
;                 stable and neither upgrades over the other. Its data is in
;                 %APPDATA%\dbdelve-nightly. The exe is dbdelve.exe in both.

#ifndef MyAppVersion
  #error MyAppVersion must be defined (/DMyAppVersion=...)
#endif
#ifndef StageDir
  #error StageDir must be defined (/DStageDir=...)
#endif
#ifndef OutputDir
  #error OutputDir must be defined (/DOutputDir=...)
#endif
#ifndef OutputBase
  #error OutputBase must be defined (/DOutputBase=...)
#endif

#ifndef Channel
  #define Channel "stable"
#endif

#if Channel == "nightly"
  #define MyAppName "DBDelve Nightly"
  #define MyAppIcon "dbdelve-nightly.ico"
#else
  #define MyAppName "DBDelve"
  #define MyAppIcon "dbdelve.ico"
#endif
#define MyAppPublisher "Shayan Abbas"
#define MyAppURL "https://github.com/ShayanAbbas1/dbdelve"
#define MyAppExeName "dbdelve.exe"

[Setup]
#if Channel == "nightly"
AppId={{221ADDEE-C041-4E6A-A2E9-72E92DF71DCF}
#else
AppId={{300CEAF2-D7A2-4D97-B94B-20ED16631AF4}
#endif
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppPublisher={#MyAppPublisher}
AppPublisherURL={#MyAppURL}
AppSupportURL={#MyAppURL}/issues
AppUpdatesURL={#MyAppURL}/releases
AppCopyright=Copyright (C) 2026 Shayan Abbas and contributors
DefaultDirName={autopf}\{#MyAppName}
DefaultGroupName={#MyAppName}
AllowNoIcons=yes
LicenseFile={#StageDir}\LICENSE
OutputDir={#OutputDir}
OutputBaseFilename={#OutputBase}
SetupIconFile={#SourcePath}{#MyAppIcon}
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
UninstallDisplayIcon={app}\{#MyAppExeName}
DisableProgramGroupPage=yes
; Copying over a running dbdelve.exe fails; ask to close it first.
CloseApplications=yes
RestartApplications=no
UsedUserAreasWarning=no
; Explorer caches associations: without the notification [Registry]'s Open With
; entries show only after it restarts.
ChangesAssociations=yes

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Messages]
; Name the two destinations the dialog actually picks. {autopf} is Program
; Files when elevated and %LOCALAPPDATA%\Programs when not; the labels have
; to say that, or the dialog only talks about "users".
PrivilegesRequiredOverrideTitle=Choose install location
PrivilegesRequiredOverrideInstruction=Where should {#MyAppName} be installed?
PrivilegesRequiredOverrideCurrentUser=&Just for me (AppData, no administrator)
PrivilegesRequiredOverrideCurrentUserRecommended=&Just for me (AppData, no administrator) [recommended]
PrivilegesRequiredOverrideAllUsers=&All users (Program Files, requires administrator)
PrivilegesRequiredOverrideAllUsersRecommended=&All users (Program Files, requires administrator) [recommended]

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[InstallDelete]
; An upgrade only adds and overwrites. A plugin a later release drops or
; renames would otherwise linger here, and discover() prefers this directory.
Type: filesandordirs; Name: "{app}\plugins"

[UninstallDelete]
Type: filesandordirs; Name: "{app}\*.dbdelve-old"

[Files]
Source: "{#StageDir}\dbdelve.exe"; DestDir: "{app}"; Flags: ignoreversion
; Beside the executable, where db::plugin::discover() looks.
Source: "{#StageDir}\plugins\*"; DestDir: "{app}\plugins"; Flags: ignoreversion recursesubdirs createallsubdirs
Source: "{#StageDir}\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\NOTICES.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\licenses\*"; DestDir: "{app}\licenses"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{group}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; Tasks: desktopicon

[Registry]
; Open With for the files DBDelve opens, under HKA: the current user's
; classes for "Just for me", the machine's for "All users". Each extension only
; lists the ProgID in its OpenWithProgids and never has its default written, so
; whatever opens the file on a double-click keeps doing so until the user picks
; DBDelve there. The ProgID differs per channel, as the AppId does, so stable and
; Nightly are listed apart and uninstalling one leaves the other's.
#if Channel == "nightly"
  #define MyProgId "DBDelveNightly.Database"
  #define MyDataProgId "DBDelveNightly.DataFile"
#else
  #define MyProgId "DBDelve.Database"
  #define MyDataProgId "DBDelve.DataFile"
#endif
Root: HKA; Subkey: "Software\Classes\{#MyProgId}"; ValueType: string; ValueName: ""; ValueData: "Database"; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\{#MyProgId}\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\{#MyAppExeName},0"
Root: HKA; Subkey: "Software\Classes\{#MyProgId}\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#MyAppExeName}"" ""%1"""
; SQLite's extensions, then DuckDB's: Engine::from_extension's lists.
Root: HKA; Subkey: "Software\Classes\.db\OpenWithProgids"; ValueType: string; ValueName: "{#MyProgId}"; ValueData: ""; Flags: uninsdeletevalue
Root: HKA; Subkey: "Software\Classes\.sqlite\OpenWithProgids"; ValueType: string; ValueName: "{#MyProgId}"; ValueData: ""; Flags: uninsdeletevalue
Root: HKA; Subkey: "Software\Classes\.sqlite3\OpenWithProgids"; ValueType: string; ValueName: "{#MyProgId}"; ValueData: ""; Flags: uninsdeletevalue
Root: HKA; Subkey: "Software\Classes\.db3\OpenWithProgids"; ValueType: string; ValueName: "{#MyProgId}"; ValueData: ""; Flags: uninsdeletevalue
Root: HKA; Subkey: "Software\Classes\.duckdb\OpenWithProgids"; ValueType: string; ValueName: "{#MyProgId}"; ValueData: ""; Flags: uninsdeletevalue
Root: HKA; Subkey: "Software\Classes\.ddb\OpenWithProgids"; ValueType: string; ValueName: "{#MyProgId}"; ValueData: ""; Flags: uninsdeletevalue
; A separate type keeps Explorer from calling CSV files databases.
Root: HKA; Subkey: "Software\Classes\{#MyDataProgId}"; ValueType: string; ValueName: ""; ValueData: "Data file"; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\{#MyDataProgId}\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\{#MyAppExeName},0"
Root: HKA; Subkey: "Software\Classes\{#MyDataProgId}\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#MyAppExeName}"" ""%1"""
Root: HKA; Subkey: "Software\Classes\.csv\OpenWithProgids"; ValueType: string; ValueName: "{#MyDataProgId}"; ValueData: ""; Flags: uninsdeletevalue
Root: HKA; Subkey: "Software\Classes\.tsv\OpenWithProgids"; ValueType: string; ValueName: "{#MyDataProgId}"; ValueData: ""; Flags: uninsdeletevalue
Root: HKA; Subkey: "Software\Classes\.tab\OpenWithProgids"; ValueType: string; ValueName: "{#MyDataProgId}"; ValueData: ""; Flags: uninsdeletevalue
Root: HKA; Subkey: "Software\Classes\.txt\OpenWithProgids"; ValueType: string; ValueName: "{#MyDataProgId}"; ValueData: ""; Flags: uninsdeletevalue
Root: HKA; Subkey: "Software\Classes\.parquet\OpenWithProgids"; ValueType: string; ValueName: "{#MyDataProgId}"; ValueData: ""; Flags: uninsdeletevalue
Root: HKA; Subkey: "Software\Classes\.parq\OpenWithProgids"; ValueType: string; ValueName: "{#MyDataProgId}"; ValueData: ""; Flags: uninsdeletevalue
Root: HKA; Subkey: "Software\Classes\.pq\OpenWithProgids"; ValueType: string; ValueName: "{#MyDataProgId}"; ValueData: ""; Flags: uninsdeletevalue
Root: HKA; Subkey: "Software\Classes\.json\OpenWithProgids"; ValueType: string; ValueName: "{#MyDataProgId}"; ValueData: ""; Flags: uninsdeletevalue
Root: HKA; Subkey: "Software\Classes\.jsonl\OpenWithProgids"; ValueType: string; ValueName: "{#MyDataProgId}"; ValueData: ""; Flags: uninsdeletevalue
Root: HKA; Subkey: "Software\Classes\.ndjson\OpenWithProgids"; ValueType: string; ValueName: "{#MyDataProgId}"; ValueData: ""; Flags: uninsdeletevalue
Root: HKA; Subkey: "Software\Classes\.geojsonl\OpenWithProgids"; ValueType: string; ValueName: "{#MyDataProgId}"; ValueData: ""; Flags: uninsdeletevalue
Root: HKA; Subkey: "Software\Classes\.geojson\OpenWithProgids"; ValueType: string; ValueName: "{#MyDataProgId}"; ValueData: ""; Flags: uninsdeletevalue
Root: HKA; Subkey: "Software\Classes\.xls\OpenWithProgids"; ValueType: string; ValueName: "{#MyDataProgId}"; ValueData: ""; Flags: uninsdeletevalue
Root: HKA; Subkey: "Software\Classes\.xlsx\OpenWithProgids"; ValueType: string; ValueName: "{#MyDataProgId}"; ValueData: ""; Flags: uninsdeletevalue
Root: HKA; Subkey: "Software\Classes\.xlsm\OpenWithProgids"; ValueType: string; ValueName: "{#MyDataProgId}"; ValueData: ""; Flags: uninsdeletevalue
Root: HKA; Subkey: "Software\Classes\.xlsb\OpenWithProgids"; ValueType: string; ValueName: "{#MyDataProgId}"; ValueData: ""; Flags: uninsdeletevalue
Root: HKA; Subkey: "Software\Classes\.ods\OpenWithProgids"; ValueType: string; ValueName: "{#MyDataProgId}"; ValueData: ""; Flags: uninsdeletevalue

[Run]
Filename: "{app}\{#MyAppExeName}"; Description: "{cm:LaunchProgram,{#StringChange(MyAppName, '&', '&&')}}"; Flags: nowait postinstall skipifsilent

[Code]
const
  SetAsideSuffix = '.dbdelve-old';
  { The same as UNRESTORED in src/update/windows.rs. }
  UnrestoredMarker = 'dbdelve-unrestored.txt';

var
  SetAsideDir: String;
  SetAsideFrom: TArrayOfString;
  SetAsideTo: TArrayOfString;
  InstallDone: Boolean;

function IsUpdate: Boolean;
var
  I: Integer;
begin
  Result := False;
  for I := 1 to ParamCount do
    if CompareText(ParamStr(I), '/UPDATE') = 0 then
      Result := True;
end;

{ Best effort: what still runs from an earlier update stays until next time. }
procedure ClearSetAside;
var
  FindRec: TFindRec;
  Path: String;
begin
  if FindFirst(ExpandConstant('{app}\*') + SetAsideSuffix, FindRec) then
    try
      repeat
        Path := ExpandConstant('{app}\') + FindRec.Name;
        if FindRec.Attributes and FILE_ATTRIBUTE_DIRECTORY = 0 then
          DeleteFile(Path)
        else if FileExists(AddBackslash(Path) + UnrestoredMarker) then
          Log('DBDelve update: kept ' + Path + ', which an update did not finish or put back')
        else
          DelTree(Path, True, True, True);
      until not FindNext(FindRec);
    finally
      FindClose(FindRec);
    end;
end;

function ProtectionText: String;
begin
  Result := 'DBDelve moved its installed files here while updating. Until the ' +
    'update finishes, or puts them back, this may be the only copy of them, so ' +
    'nothing clears this folder while this file is in it. Anything a failed ' +
    'update could not put back is listed below, with where it belongs.' + #13#10;
end;

{ Once nothing in the folder is needed. A marker that will not go leaves the
  folder protected, and never cleared, rather than failing a finished install. }
procedure ReleaseSetAside;
var
  Marker: String;
begin
  if SetAsideDir = '' then
    Exit;
  Marker := AddBackslash(SetAsideDir) + UnrestoredMarker;
  if not FileExists(Marker) then
    Exit;
  if DeleteFile(Marker) then
    Log('DBDelve update: released ' + SetAsideDir)
  else
    Log('DBDelve update: could not release ' + SetAsideDir + ', so nothing will clear it');
end;

function SetAside(const Name, Aside: String): Boolean;
var
  From, Dest: String;
  Count: Integer;
begin
  Result := True;
  From := ExpandConstant('{app}\') + Name;
  if not FileExists(From) and not DirExists(From) then
    Exit;
  Dest := AddBackslash(Aside) + ExtractFileName(Name);
  if not RenameFile(From, Dest) then begin
    Log('DBDelve update: could not set aside ' + From + ' to ' + Dest);
    Result := False;
    Exit;
  end;
  Count := GetArrayLength(SetAsideFrom);
  SetArrayLength(SetAsideFrom, Count + 1);
  SetArrayLength(SetAsideTo, Count + 1);
  SetAsideFrom[Count] := From;
  SetAsideTo[Count] := Dest;
  Log('DBDelve update: set aside ' + From + ' to ' + Dest);
end;

{ In reverse, so the plugins folder is back before the bridge returns into
  it. Whatever a failed install left in the way goes first. What will not go
  back stays listed, for DeinitializeSetup to try again, and keeps the
  marker in place; the list written into it is for whoever finds it. }
procedure PutBack;
var
  I, Count: Integer;
  KeptFrom, KeptTo: TArrayOfString;
  Listed: String;
begin
  Count := 0;
  Listed := '';
  for I := GetArrayLength(SetAsideFrom) - 1 downto 0 do begin
    if DirExists(SetAsideFrom[I]) then
      DelTree(SetAsideFrom[I], True, True, True)
    else if FileExists(SetAsideFrom[I]) then
      DeleteFile(SetAsideFrom[I]);
    ForceDirectories(ExtractFileDir(SetAsideFrom[I]));
    if RenameFile(SetAsideTo[I], SetAsideFrom[I]) then
      Log('DBDelve update: put back ' + SetAsideFrom[I])
    else begin
      Log('DBDelve update: could not put back ' + SetAsideFrom[I] + ' from ' + SetAsideTo[I]);
      SetArrayLength(KeptFrom, Count + 1);
      SetArrayLength(KeptTo, Count + 1);
      KeptFrom[Count] := SetAsideFrom[I];
      KeptTo[Count] := SetAsideTo[I];
      Count := Count + 1;
      Listed := Listed + SetAsideFrom[I] + ' <- ' + SetAsideTo[I] + #13#10;
    end;
  end;
  { Back in the order they were set aside, so a retry still runs in reverse. }
  SetArrayLength(SetAsideFrom, Count);
  SetArrayLength(SetAsideTo, Count);
  for I := 0 to Count - 1 do begin
    SetAsideFrom[I] := KeptFrom[Count - 1 - I];
    SetAsideTo[I] := KeptTo[Count - 1 - I];
  end;
  if Count = 0 then
    ReleaseSetAside
  else if not SaveStringToFile(AddBackslash(SetAsideDir) + UnrestoredMarker, ProtectionText + Listed, False) then
    Log('DBDelve update: could not list in ' + SetAsideDir + ' what was not put back');
end;

{ Runs before Setup looks for files in use and before [InstallDelete]. }
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Aside: String;
begin
  Result := '';
  ClearSetAside;
  if not IsUpdate then
    Exit;
  Aside := ExpandConstant('{app}\') + GetDateTimeString('yyyymmddhhnnsszzz', #0, #0) + SetAsideSuffix;
  if not CreateDir(Aside) then begin
    Result := 'Could not create ' + Aside + '.';
    Exit;
  end;
  if not SaveStringToFile(AddBackslash(Aside) + UnrestoredMarker, ProtectionText, False) then begin
    Log('DBDelve update: could not protect ' + Aside);
    DelTree(Aside, True, True, True);
    Result := 'Could not protect ' + Aside + ' before moving anything into it.';
    Exit;
  end;
  SetAsideDir := Aside;
  Log('DBDelve update: protected ' + Aside);
  if not SetAside('dbdelve.exe', Aside) then begin
    PutBack;
    Result := 'Could not move the running DBDelve aside.';
    Exit;
  end;
  if not SetAside('plugins\odbc\bin\dbdelve-odbc.exe', Aside) then begin
    PutBack;
    Result := 'Could not move the running ODBC bridge aside.';
    Exit;
  end;
  { Whole, so a failed update can put it back: left in place, the
    InstallDelete section would delete it beyond any putting back.
    A comment line must not start with a bracket: Inno reads it as a
    section tag. }
  if not SetAside('plugins', Aside) then begin
    PutBack;
    Result := 'Could not move the plugins folder aside.';
  end;
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssPostInstall then begin
    InstallDone := True;
    ReleaseSetAside;
    ClearSetAside;
  end;
end;

procedure DeinitializeSetup;
begin
  if not InstallDone then
    PutBack;
end;
