; Pemasang Cari untuk seorang pengguna (tanpa pentadbir).
; Per-user installer for Cari (no administrator).
;
; Built by scripts\package.ps1 (and the release workflow) with Inno Setup 7:
;   ISCC.exe /DAppVersion=0.2.1 /DSrcDir=<folder with cari.exe> /DOutDir=<out> installer\cari.iss
;
; Cari is a single exe. This installer only puts it in a folder the user can
; write ({autopf} is %LOCALAPPDATA%\Programs for a per-user install), adds a
; Start menu entry (and, if ticked, a desktop one) and an entry in
; Settings > Apps for removing it. Because the folder is the user's own, the
; installed copy updates itself like a portable copy does. No cari.portable
; marker: its settings and index live in %LOCALAPPDATA%\Cari.

#ifndef AppVersion
  #error Pass /DAppVersion=x.y.z
#endif
#ifndef SrcDir
  #define SrcDir "..\dist"
#endif
#ifndef OutDir
  #define OutDir "..\dist"
#endif

[Setup]
; Never change AppId: Windows uses it to find an earlier install to upgrade.
AppId={{E24D9305-E37D-404B-9535-0C0AEA8977B6}
AppName=Cari
AppVersion={#AppVersion}
AppVerName=Cari {#AppVersion}
AppPublisher=Dr Hariz
AppPublisherURL=https://github.com/rayz1156/cari
AppSupportURL=https://github.com/rayz1156/cari/issues
AppUpdatesURL=https://github.com/rayz1156/cari/releases
AppCopyright=Copyright (c) Dr Hariz, MIT licence
VersionInfoVersion={#AppVersion}
VersionInfoDescription=Cari setup
PrivilegesRequired=lowest
DefaultDirName={autopf}\Cari
DisableDirPage=yes
DisableProgramGroupPage=yes
DisableReadyPage=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
; The Cari window holds the mutex Local\Cari-UI: Setup and the uninstaller
; ask the user to close Cari first.
AppMutex=Cari-UI
CloseApplications=yes
RestartApplications=no
UninstallDisplayName=Cari
UninstallDisplayIcon={app}\cari.exe
OutputDir={#OutDir}
OutputBaseFilename=Cari-Setup-{#AppVersion}
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; Flags: unchecked

[Files]
Source: "{#SrcDir}\cari.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; DestName: "LICENSE.txt"; Flags: ignoreversion
Source: "{#SrcDir}\THIRD_PARTY_LICENSES.html"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\Cari"; Filename: "{app}\cari.exe"
Name: "{autodesktop}\Cari"; Filename: "{app}\cari.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\cari.exe"; Description: "{cm:LaunchProgram,Cari}"; Flags: nowait postinstall skipifsilent

[UninstallDelete]
; Left by self-updates (cari.old.exe, cari.old-<digits>.exe, cari.new.exe,
; cari.update.lock, cari.probe-<pid>.tmp).
Type: files; Name: "{app}\cari.old*.exe"
Type: files; Name: "{app}\cari.new.exe"
Type: files; Name: "{app}\cari.update.lock"
Type: files; Name: "{app}\cari.probe-*.tmp"
Type: dirifempty; Name: "{app}"

[Code]
// The window may have started the administrator indexer from the installed
// exe (after its UAC prompt). It keeps the exe open, AppMutex does not see
// it, and Restart Manager cannot close it from this unelevated process.
// `cari henti` asks it to stop through its pipe (no administrator needed)
// and returns once the pipe is gone, just before the process exits.
procedure StopIndexer(const Exe: String);
var
  Code: Integer;
begin
  if FileExists(Exe) then
    if Exec(Exe, 'henti', '', SW_HIDE, ewWaitUntilTerminated, Code) and (Code = 0) then
      Sleep(1500);
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  Result := '';
  StopIndexer(ExpandConstant('{app}\cari.exe'));
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usUninstall then
    StopIndexer(ExpandConstant('{app}\cari.exe'));
end;

// Start with Windows lives outside this install: a task and a copy in
// C:\Program Files\Cari, which only an administrator can remove. Removing
// this copy leaves them working, so say so and let the user stop here and
// turn it off in Cari first (Settings, "Start with Windows", one UAC).
function InitializeUninstall(): Boolean;
begin
  Result := True;
  if FileExists(ExpandConstant('{commonpf64}\Cari\cari.exe')) then
    Result := MsgBox(
      'Cari masih bermula bersama Windows (salinan dalam C:\Program Files\Cari).' + #13#10 +
      'Untuk membuangnya juga, pilih No, buka Cari, Tetapan, dan buang tanda ' +
      '"Mula bersama Windows" (atau tekan "Buang Cari dari komputer ini").' + #13#10#13#10 +
      'Cari still starts with Windows (a copy in C:\Program Files\Cari).' + #13#10 +
      'To remove that too, choose No, open Cari, Settings, and untick ' +
      '"Start with Windows" (or use "Remove Cari from this computer").' + #13#10#13#10 +
      'Teruskan membuang salinan ini sahaja? / Remove only this copy?',
      mbConfirmation, MB_YESNO) = IDYES;
end;
