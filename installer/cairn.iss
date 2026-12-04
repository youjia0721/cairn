; Cairn — Windows installer.
;
; Installs per user (%LOCALAPPDATA%\Programs\Cairn) so no UAC prompt is needed
; and the bundled Python runtime stays writable (it writes __pycache__ on first
; use). The layout must mirror dist/: Cairn.exe resolves runtime/ and
; extensions/ relative to its own directory, so those names are not cosmetic.

#ifndef AppVersion
  #define AppVersion "0.1.4-beta.8"
#endif

; Windows version resources are four numbers; a pre-release suffix is not one.
; Pass /DAppVersionNumeric when building a pre-release.
#ifndef AppVersionNumeric
  #define AppVersionNumeric "0.1.4"
#endif

#define AppName "Cairn"
#define AppExe "Cairn.exe"
#define ProjectUrl "https://github.com/youjia0721/cairn"

[Setup]
AppId={{6F1B0A52-3C7E-4D5A-9B62-1E7A9C4D8F31}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher=Cairn contributors
AppPublisherURL={#ProjectUrl}
AppSupportURL={#ProjectUrl}/issues
AppUpdatesURL={#ProjectUrl}/releases
DefaultDirName={localappdata}\Programs\Cairn
DefaultGroupName=Cairn
DisableProgramGroupPage=yes
AllowNoIcons=yes
LicenseFile=..\LICENSE
OutputDir=..\dist\release
OutputBaseFilename=Cairn-{#AppVersion}-windows-x64-setup
SetupIconFile=cairn.ico
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
PrivilegesRequired=lowest
UninstallDisplayIcon={app}\Cairn.exe
UninstallDisplayName={#AppName} {#AppVersion}
VersionInfoVersion={#AppVersionNumeric}.0
VersionInfoProductName={#AppName}
VersionInfoCompany=Cairn contributors
VersionInfoDescription=Cairn installer
CloseApplications=yes
RestartApplications=no

[Languages]
Name: "en"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "..\dist\Cairn.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\dist\runtime\*"; DestDir: "{app}\runtime"; Flags: ignoreversion recursesubdirs createallsubdirs
Source: "..\dist\extensions\*"; DestDir: "{app}\extensions"; Flags: ignoreversion recursesubdirs createallsubdirs
Source: "..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\Cairn"; Filename: "{app}\{#AppExe}"; WorkingDir: "{app}"
Name: "{autodesktop}\Cairn"; Filename: "{app}\{#AppExe}"; WorkingDir: "{app}"; Tasks: desktopicon

[Run]
Filename: "{app}\{#AppExe}"; Description: "{cm:LaunchProgram,Cairn}"; WorkingDir: "{app}"; Flags: nowait postinstall skipifsilent

[UninstallDelete]
; runtime/ is entirely ours, but Python writes __pycache__ into it at run time;
; removing the tree is how the uninstall actually returns to the prior state.
; extensions/ is deliberately not removed: a user may have added manifests.
;
; %LOCALAPPDATA%\Cairn\ai lives outside {app} on purpose. It holds the AI
; configuration (protocol, endpoint, model, limits), the DSH home and session
; logs. An upgrade must keep them, so nothing here may touch that directory.
Type: filesandordirs; Name: "{app}\runtime"
