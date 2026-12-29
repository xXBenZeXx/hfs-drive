; Setup for HFS Drive. Built by build.ps1, which passes Version, Bin and, for PCs with ARM, Arm.

#ifndef Version
  #error Please use build.ps1
#endif
#define WinFsp "winfsp-2.2.26323.msi"

[Setup]
AppId={{8E1B2C64-3A0D-4F0E-9C55-5C1D3B7A9F21}
AppName=HFS Drive
AppVersion={#Version}
AppVerName=HFS Drive {#Version}
AppPublisher=HFS Drive
VersionInfoVersion={#Version}
DefaultDirName={autopf}\HFS Drive
DisableDirPage=yes
DisableProgramGroupPage=yes
PrivilegesRequired=admin
#ifdef Arm
ArchitecturesAllowed=x64os or arm64
ArchitecturesInstallIn64BitMode=x64os or arm64
#else
ArchitecturesAllowed=x64os
ArchitecturesInstallIn64BitMode=x64os
#endif
MinVersion=10.0.17763
OutputDir=output
OutputBaseFilename=HFS-Drive-Setup-{#Version}
SetupIconFile=..\app\assets\hfsdrive.ico
UninstallDisplayIcon={app}\hfsdrive-tray.exe
UninstallDisplayName=HFS Drive
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
ShowLanguageDialog=auto
CloseApplications=no
ChangesAssociations=yes
; Only the settings of the user who removes the program are deleted.
UsedUserAreasWarning=no

[Languages]
Name: "en"; MessagesFile: "compiler:Default.isl"
Name: "de"; MessagesFile: "compiler:Languages\German.isl"

[Messages]
; The usual text mentions a button that is not there.
en.ReadyLabel2a=Click Install to continue with the installation.
de.ReadyLabel2a=Klicken Sie auf "Installieren", um mit der Installation zu beginnen.

[CustomMessages]
en.Show=Open HFS Drive
de.Show=HFS Drive öffnen
en.Ready=HFS Drive shows drives with the formats Mac OS Extended (HFS+) and APFS in the Explorer.
de.Ready=HFS Drive zeigt Laufwerke mit den Formaten Mac OS Extended (HFS+) und APFS im Explorer.
en.ReadyUpdates=HFS Drive looks for new versions at github.com, at most once a day.%nYou can switch this off under "About HFS Drive".
de.ReadyUpdates=HFS Drive sucht höchstens einmal am Tag bei github.com nach neuen Versionen.%nDas lässt sich unter "Info über HFS Drive" ausschalten.
en.ReadyWinFsp=This program is installed as well, because HFS Drive needs it:%nWinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos%nhttps://github.com/winfsp/winfsp
de.ReadyWinFsp=Dieses Programm wird mitinstalliert, weil HFS Drive es braucht:%nWinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos%nhttps://github.com/winfsp/winfsp
en.InstallingWinFsp=Installing WinFsp ...
de.InstallingWinFsp=WinFsp wird installiert ...
en.StartingService=Starting HFS Drive ...
de.StartingService=HFS Drive wird gestartet ...
en.WinFspFailed=WinFsp could not be installed (error %1). HFS Drive needs it to show drives. Please restart the computer and run this setup again.
de.WinFspFailed=WinFsp konnte nicht installiert werden (Fehler %1). HFS Drive braucht es, um Laufwerke anzuzeigen. Bitte den Computer neu starten und dieses Setup noch einmal ausführen.
en.ServiceFailed=The background service of HFS Drive could not be started. Please restart the computer. If that does not help, run this setup again.
de.ServiceFailed=Der Hintergrunddienst von HFS Drive konnte nicht gestartet werden. Bitte den Computer neu starten. Hilft das nicht, dieses Setup noch einmal ausführen.
en.DiskImage=Mac disk image
de.DiskImage=Mac-Abbild
en.OpenWith=Open with HFS Drive
de.OpenWith=Mit HFS Drive öffnen
en.StopFailed=The running HFS Drive could not be closed. Please eject all Mac drives, restart the computer and run this setup again.
de.StopFailed=Das laufende HFS Drive konnte nicht beendet werden. Bitte alle Mac-Laufwerke auswerfen, den Computer neu starten und dieses Setup noch einmal ausführen.

[InstallDelete]
; Version 0.1.0 had German instructions as well.
Type: files; Name: "{app}\LIESMICH.txt"

[Files]
Source: "{#Bin}\hfsdrive.exe"; DestDir: "{app}"; Flags: ignoreversion; Check: not IsArm64
Source: "{#Bin}\hfsdrive-tray.exe"; DestDir: "{app}"; Flags: ignoreversion; Check: not IsArm64
#ifdef Arm
Source: "{#Arm}\hfsdrive.exe"; DestDir: "{app}"; Flags: ignoreversion; Check: IsArm64
Source: "{#Arm}\hfsdrive-tray.exe"; DestDir: "{app}"; Flags: ignoreversion; Check: IsArm64
#endif
Source: "..\LICENSE.txt"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\THIRD-PARTY.txt"; DestDir: "{app}"; Flags: ignoreversion
Source: "output\README.txt"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\DETAILS.md"; DestDir: "{app}"; DestName: "DETAILS.txt"; Flags: ignoreversion
Source: "..\app\assets\hfsdrive.png"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#WinFsp}"; DestDir: "{tmp}"; Flags: deleteafterinstall; Check: NeedsWinFsp

[Icons]
Name: "{autoprograms}\HFS Drive"; Filename: "{app}\hfsdrive-tray.exe"

[Registry]
Root: HKLM; Subkey: "SOFTWARE\HFS Drive"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\HFS Drive"; Flags: dontcreatekey uninsdeletekey
Root: HKLM; Subkey: "SOFTWARE\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "HFS Drive"; ValueData: """{app}\hfsdrive-tray.exe"" --background"; Flags: uninsdeletevalue

; Name and picture of the messages, which are made in toast.rs. Windows opens their links by itself, so the
; number in CustomActivator belongs to nothing. Microsoft recommends one all the same, so that every version
; of Windows keeps the messages in the notification center.
Root: HKLM; Subkey: "SOFTWARE\Classes\AppUserModelId\HFSDrive.HFSDrive"; ValueType: string; ValueName: "DisplayName"; ValueData: "HFS Drive"; Flags: uninsdeletekey
Root: HKLM; Subkey: "SOFTWARE\Classes\AppUserModelId\HFSDrive.HFSDrive"; ValueType: string; ValueName: "IconUri"; ValueData: "{app}\hfsdrive.png"
Root: HKLM; Subkey: "SOFTWARE\Classes\AppUserModelId\HFSDrive.HFSDrive"; ValueType: string; ValueName: "CustomActivator"; ValueData: "{{220EE99C-2BCE-42C4-99C4-1B5C887A49E5}"
; Windows notes here when the last message came.
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Notifications\Settings\HFSDrive.HFSDrive"; Flags: dontcreatekey uninsdeletekey
; Links from messages about a drive lead back to the program.
Root: HKLM; Subkey: "SOFTWARE\Classes\hfs-drive"; ValueType: string; ValueData: "URL:HFS Drive"; Flags: uninsdeletekey
Root: HKLM; Subkey: "SOFTWARE\Classes\hfs-drive"; ValueType: string; ValueName: "URL Protocol"; ValueData: ""
Root: HKLM; Subkey: "SOFTWARE\Classes\hfs-drive\shell\open\command"; ValueType: string; ValueData: """{app}\hfsdrive-tray.exe"" ""%1"""

; Disk images. If another program already opens them, it stays that way.
Root: HKLM; Subkey: "SOFTWARE\Classes\HFSDrive.Image"; ValueType: string; ValueData: "{cm:DiskImage}"; Flags: uninsdeletekey
Root: HKLM; Subkey: "SOFTWARE\Classes\HFSDrive.Image\DefaultIcon"; ValueType: string; ValueData: "{app}\hfsdrive-tray.exe,0"
Root: HKLM; Subkey: "SOFTWARE\Classes\HFSDrive.Image\shell\open\command"; ValueType: string; ValueData: """{app}\hfsdrive-tray.exe"" ""%1"""
Root: HKLM; Subkey: "SOFTWARE\Classes\.dmg"; ValueType: string; ValueData: "HFSDrive.Image"; Flags: createvalueifdoesntexist
Root: HKLM; Subkey: "SOFTWARE\Classes\.dmg\OpenWithProgids"; ValueType: string; ValueName: "HFSDrive.Image"; Flags: uninsdeletevalue
Root: HKLM; Subkey: "SOFTWARE\Classes\.sparseimage"; ValueType: string; ValueData: "HFSDrive.Image"; Flags: createvalueifdoesntexist
Root: HKLM; Subkey: "SOFTWARE\Classes\.sparseimage\OpenWithProgids"; ValueType: string; ValueName: "HFSDrive.Image"; Flags: uninsdeletevalue

; Backups on a NAS are folders, so there is a command for those with the right name.
Root: HKLM; Subkey: "SOFTWARE\Classes\Directory\shell\HFSDrive"; ValueType: string; ValueName: "MUIVerb"; ValueData: "{cm:OpenWith}"; Flags: uninsdeletekey
Root: HKLM; Subkey: "SOFTWARE\Classes\Directory\shell\HFSDrive"; ValueType: string; ValueName: "Icon"; ValueData: "{app}\hfsdrive-tray.exe,0"
Root: HKLM; Subkey: "SOFTWARE\Classes\Directory\shell\HFSDrive"; ValueType: string; ValueName: "AppliesTo"; ValueData: "System.FileName:~>"".sparsebundle"" OR System.FileName:~>"".backupbundle"""
Root: HKLM; Subkey: "SOFTWARE\Classes\Directory\shell\HFSDrive\command"; ValueType: string; ValueData: """{app}\hfsdrive-tray.exe"" ""%1"""
; The command "Eject" for drives and their symbol are made by the program, see explorer.rs. When it ends, it takes them away.
Root: HKCU; Subkey: "Software\Classes\Drive"; Flags: dontcreatekey uninsdeletekeyifempty
Root: HKCU; Subkey: "Software\Classes\Drive\shell"; Flags: dontcreatekey uninsdeletekeyifempty
Root: HKCU; Subkey: "Software\Classes\Drive\shell\HFSDrive.Eject"; Flags: dontcreatekey uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\Applications\Explorer.exe"; Flags: dontcreatekey uninsdeletekeyifempty
Root: HKCU; Subkey: "Software\Classes\Applications\Explorer.exe\Drives"; Flags: dontcreatekey uninsdeletekeyifempty

[Run]
Filename: "{app}\hfsdrive-tray.exe"; Parameters: "--background"; Flags: nowait runasoriginaluser
Filename: "{app}\hfsdrive-tray.exe"; Description: "{cm:Show}"; Flags: nowait postinstall skipifsilent runasoriginaluser

[UninstallRun]
Filename: "{app}\hfsdrive-tray.exe"; Parameters: "--quit"; RunOnceId: "tray"
; Copies that belong to other users who are logged in.
Filename: "{sys}\taskkill.exe"; Parameters: "/F /IM hfsdrive-tray.exe"; Flags: runhidden; RunOnceId: "trays"
Filename: "{app}\hfsdrive.exe"; Parameters: "service remove"; Flags: runhidden; RunOnceId: "service"

[UninstallDelete]
Type: files; Name: "{app}\log.txt"
Type: files; Name: "{app}\log.old.txt"

[Code]
const
  FailedCode = 20;
var
  Restart, Failed, Stopped: Boolean;

{ The bundled version, or a newer one, is not there yet. }
function NeedsWinFsp: Boolean;
var
  Dir, Name: String;
  MS, LS: Cardinal;
begin
  Result := True;
  Name := 'bin\winfsp-x64.dll';
  if IsArm64 then
    Name := 'bin\winfsp-a64.dll';
  if RegQueryStringValue(HKLM32, 'SOFTWARE\WinFsp', 'InstallDir', Dir) then
    if GetVersionNumbers(AddBackslash(Dir) + Name, MS, LS) then
      Result := MS < $00020002;
end;

function UpdateReadyMemo(Space, NewLine, MemoUserInfo, MemoDir, MemoType, MemoComponents, MemoGroup, MemoTasks: String): String;
begin
  Result := CustomMessage('Ready') + NewLine + NewLine + CustomMessage('ReadyUpdates');
  if NeedsWinFsp then
    Result := Result + NewLine + NewLine + CustomMessage('ReadyWinFsp');
end;

{ Windows needs a moment to let go of a program that has ended, longer if a virus scanner looks at it. }
function CanBeReplaced(Name: String): Boolean;
var
  I: Integer;
begin
  Result := not FileExists(Name);
  for I := 1 to 60 do begin
    if Result then
      Exit;
    try
      TFileStream.Create(Name, fmOpenReadWrite or fmShareDenyNone).Free;
      Result := True;
    except
      Sleep(500);
    end;
  end;
end;

{ An older version is still running. Its drives are ejected, then the files can be replaced. }
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Code: Integer;
begin
  Result := '';
  if FileExists(ExpandConstant('{app}\hfsdrive.exe')) then begin
    Stopped := True;
    if not Exec(ExpandConstant('{app}\hfsdrive.exe'), 'service stop', '', SW_HIDE, ewWaitUntilTerminated, Code) or (Code <> 0) then
      Result := CustomMessage('StopFailed');
    Exec(ExpandConstant('{app}\hfsdrive-tray.exe'), '--quit', '', SW_HIDE, ewWaitUntilTerminated, Code);
    Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM hfsdrive-tray.exe', '', SW_HIDE, ewWaitUntilTerminated, Code);
    if not CanBeReplaced(ExpandConstant('{app}\hfsdrive.exe')) or not CanBeReplaced(ExpandConstant('{app}\hfsdrive-tray.exe')) then
      Result := CustomMessage('StopFailed');
  end;
end;

{ If nothing was installed in the end, the older version goes on. }
procedure DeinitializeSetup;
var
  Code: Integer;
begin
  if Stopped then begin
    Exec(ExpandConstant('{app}\hfsdrive.exe'), 'service install', '', SW_HIDE, ewWaitUntilTerminated, Code);
    ExecAsOriginalUser(ExpandConstant('{app}\hfsdrive-tray.exe'), '--background', '', SW_HIDE, ewNoWait, Code);
  end;
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  Code: Integer;
  Msi: String;
begin
  if CurStep <> ssPostInstall then
    Exit;
  Msi := ExpandConstant('{tmp}\{#WinFsp}');
  if FileExists(Msi) then begin
    WizardForm.StatusLabel.Caption := CustomMessage('InstallingWinFsp');
    if not Exec(ExpandConstant('{sys}\msiexec.exe'), '/i "' + Msi + '" /qn /norestart', '', SW_HIDE, ewWaitUntilTerminated, Code) then
      Code := -1;
    Log('WinFsp: ' + IntToStr(Code));
    { 3010 and 1641 mean that it worked, but the computer has to be restarted. }
    Restart := (Code = 3010) or (Code = 1641);
    if (Code <> 0) and not Restart then begin
      Failed := True;
      SuppressibleMsgBox(FmtMessage(CustomMessage('WinFspFailed'), [IntToStr(Code)]), mbError, MB_OK, IDOK);
    end;
  end;
  WizardForm.StatusLabel.Caption := CustomMessage('StartingService');
  Stopped := False;
  if not Exec(ExpandConstant('{app}\hfsdrive.exe'), 'service install', '', SW_HIDE, ewWaitUntilTerminated, Code) then
    Code := -1;
  Log('Service: ' + IntToStr(Code));
  if Code <> 0 then begin
    Failed := True;
    SuppressibleMsgBox(CustomMessage('ServiceFailed'), mbError, MB_OK, IDOK);
  end;
end;

{ winget does not show any messages. It only sees this number. }
function GetCustomSetupExitCode: Integer;
begin
  Result := 0;
  if Failed then
    Result := FailedCode;
end;

function NeedRestart: Boolean;
begin
  Result := Restart;
end;

{ Another program may have taken over the disk images in the meantime. }
procedure ForgetType(Ending: String);
var
  Program_: String;
begin
  if RegQueryStringValue(HKLM, 'SOFTWARE\Classes\' + Ending, '', Program_) and (Program_ = 'HFSDrive.Image') then
    RegDeleteValue(HKLM, 'SOFTWARE\Classes\' + Ending, '');
  RegDeleteKeyIfEmpty(HKLM, 'SOFTWARE\Classes\' + Ending + '\OpenWithProgids');
  RegDeleteKeyIfEmpty(HKLM, 'SOFTWARE\Classes\' + Ending);
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usPostUninstall then begin
    ForgetType('.dmg');
    ForgetType('.sparseimage');
  end;
end;
