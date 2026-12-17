; Built by scripts/package-alpha.py from the same binaries as the portable ZIP.
[Setup]
AppId=com.lauf.jiji
AppName=Jiji
AppVersion={#AppVersion}
AppPublisher=William Scullion
AppPublisherURL=https://jijiworkbench.com/
AppSupportURL=https://github.com/scullionw/jiji/issues
AppUpdatesURL=https://github.com/scullionw/jiji/releases/tag/alpha
VersionInfoVersion={#NumericVersion}
VersionInfoProductTextVersion={#AppVersion}
VersionInfoTextVersion={#AppVersion}
VersionInfoDescription=Jiji Setup
PrivilegesRequired=lowest
SetupArchitecture=x64
MinVersion=10.0
DefaultDirName={userpf}\Jiji
DisableDirPage=yes
DisableProgramGroupPage=yes
DisableReadyPage=yes
UninstallDisplayIcon={app}\jiji-desktop.exe
UninstallDisplayName=Jiji
SetupIconFile=jiji.ico
WizardStyle=modern dynamic
WizardImageFile={#Payload}\..\icon.png
WizardSmallImageFile={#Payload}\..\icon.png
ChangesEnvironment=yes
RestartApplications=no
Compression=lzma2
SolidCompression=yes

[Messages]
WizardSelectTasks=Install Jiji
SelectTasksDesc=Set up Jiji {#AppVersion} for your Windows account.
SelectTasksLabel2=Jiji will appear in the Start menu. Choose any extra options, then click Install.
FinishedHeadingLabel=Jiji is ready
FinishedLabel=Open Jiji from the Start menu. To explore a sample repository, choose Try Demo on a new tab.

[Tasks]
Name: "addtopath"; Description: "Add the jiji command to my PATH (restart terminals to use it)"
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; Flags: unchecked

[Files]
; Alphas of one patch share the same numeric file version.
Source: "{#Payload}\jiji-desktop.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Payload}\jiji.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Payload}\LICENSE"; DestDir: "{app}"; DestName: "LICENSE.txt"; Flags: ignoreversion

[Icons]
Name: "{userprograms}\Jiji"; Filename: "{app}\jiji-desktop.exe"; AppUserModelID: "com.lauf.jiji"
Name: "{userdesktop}\Jiji"; Filename: "{app}\jiji-desktop.exe"; AppUserModelID: "com.lauf.jiji"; Tasks: desktopicon

[Run]
Filename: "{app}\jiji-desktop.exe"; Description: "{cm:LaunchProgram,Jiji}"; Flags: nowait postinstall skipifsilent

[Code]
const
  SettingsKey = 'Software\com.lauf.jiji';

// Center the square app icon in the finish page's portrait illustration area.
procedure InitializeWizard;
begin
  with WizardForm.WizardBitmapImage2 do begin
    Left := Width div 6;
    Width := Width - 2 * Left;
    Top := (Height - Width) div 2;
    Height := Width;
  end;
end;

procedure CurPageChanged(CurPageID: Integer);
begin
  if CurPageID = wpSelectTasks then
    WizardForm.NextButton.Caption := SetupMessage(msgButtonInstall);
end;

// Edit only the current user's unexpanded PATH. Remember ownership across
// upgrades so uninstall never removes a directory the user added themselves.
procedure UpdatePath(Add: Boolean);
var
  Dir, Path, Owned: String;
  Entries: TArrayOfString;
  I, J: Integer;
begin
  Dir := ExpandConstant('{app}');
  if not RegQueryStringValue(HKCU, 'Environment', 'Path', Path) then begin
    if RegValueExists(HKCU, 'Environment', 'Path') then Exit;
    Path := '';
  end;
  Entries := StringSplit(Path, [';'], stAll);
  if Add then begin
    if Pos(';', Dir) > 0 then Exit;
    for I := 0 to GetArrayLength(Entries) - 1 do
      if SameText(RemoveBackslashUnlessRoot(RemoveQuotes(Trim(Entries[I]))), Dir) then Exit;
    if Path = '' then Path := Dir
    else if Path[Length(Path)] = ';' then Path := Path + Dir + ';'
    else Path := Path + ';' + Dir;
    if RegWriteExpandStringValue(HKCU, 'Environment', 'Path', Path) then
      RegWriteStringValue(HKCU, SettingsKey, 'AddedPath', Dir);
  end else if RegQueryStringValue(HKCU, SettingsKey, 'AddedPath', Owned) and
              SameText(Owned, Dir) then begin
    for I := GetArrayLength(Entries) - 1 downto 0 do
      if Entries[I] = Owned then begin
        for J := I to GetArrayLength(Entries) - 2 do Entries[J] := Entries[J+1];
        SetArrayLength(Entries, GetArrayLength(Entries) - 1);
        RegWriteExpandStringValue(HKCU, 'Environment', 'Path', StringJoin(';', Entries));
        Break;
      end;
    RegDeleteValue(HKCU, SettingsKey, 'AddedPath');
    RegDeleteKeyIfEmpty(HKCU, SettingsKey);
  end;
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssPostInstall then UpdatePath(WizardIsTaskSelected('addtopath'));
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usUninstall then UpdatePath(False);
end;
