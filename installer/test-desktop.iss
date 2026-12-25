; Isolated fixture. No Echo process, desktop, Start menu, or registry entries.
#define AppName "Echo"
#define AppExe "Echo.exe"
#define DesktopFolder "{src}\Desktop"

[Setup]
AppId=EchoDesktopFixture
AppName=EchoDesktopFixture
AppVersion=1
PrivilegesRequired=lowest
CreateUninstallRegKey=no
CloseApplications=no
RestartApplications=no
DefaultDirName={src}\app
DisableProgramGroupPage=yes
OutputBaseFilename=fixture
ArchitecturesInstallIn64BitMode=x64compatible
ArchitecturesAllowed=x64compatible

[Tasks]
Name: "desktopicon"; Description: "Desktop"; Flags: unchecked

[Files]
Source: "test-desktop.iss"; DestDir: "{app}"; DestName: "Echo.exe"; Flags: ignoreversion

[Icons]
Name: "{code:DesktopPath}\{#AppName}"; Filename: "{app}\{#AppExe}"; WorkingDir: "{app}"; Tasks: desktopicon

[InstallDelete]
Type: files; Name: "{code:DesktopPath}\{#AppName}.lnk"; Tasks: not desktopicon; Check: ExistingEchoShortcut

[Code]
#include "desktop.iss"
