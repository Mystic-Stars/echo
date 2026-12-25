; Echo 安装脚本（Inno Setup 6.3+）
;
; 一般不直接编译这个文件，而是运行 scripts/package.ps1：
;   它先做 release 构建，再调用 ISCC.exe /DAppVersion=<workspace 版本> installer\echo.iss
; 手动编译：ISCC.exe /DAppVersion=0.1.0 installer\echo.iss
;
; 本文件必须保存为 UTF-8（带 BOM），否则中文会乱码。
; 路径都相对于本文件所在目录（installer\）。

#ifndef AppVersion
  #define AppVersion "0.0.0-dev"
#endif

#define DesktopFolder "{userdesktop}"
#define AppName       "Echo"
#define AppExe        "Echo.exe"
#define DaemonExe     "EchoDaemon.exe"
#define AppAumid      "Echo.App"
#define BuildDir      "..\target\release"

; ---------------------------------------------------------------- 语言
; Inno Setup 6 不一定自带简体中文（部分版本只在 Unofficial 翻译里提供）：
;   1. 编译器自带 Languages\ChineseSimplified.isl → 用它；
;   2. 否则 installer\ChineseSimplified.isl 存在 → 用它（可从 Inno Setup 官网的翻译页面取得后放进来）；
;   3. 都没有 → 回退到默认英文向导，下面 [CustomMessages] 里的中文文案照常生效。
#if FileExists(AddBackslash(CompilerPath) + "Languages\ChineseSimplified.isl")
  #define LangFile "compiler:Languages\ChineseSimplified.isl"
#elif FileExists(AddBackslash(SourcePath) + "ChineseSimplified.isl")
  #define LangFile "ChineseSimplified.isl"
#else
  #define LangFile "compiler:Default.isl"
  #pragma message "未找到 ChineseSimplified.isl，安装向导将使用英文界面（见 installer/README.md）"
#endif

[Setup]
; AppId 固定不变：升级、卸载都靠它识别同一个程序。不要修改。
AppId={{905233E2-4232-44C5-B5E9-FDCF61D004BC}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher={#AppName}
AppCopyright=Copyright (C) {#AppName}

; 按用户安装，不弹 UAC
PrivilegesRequired=lowest
DefaultDirName={localappdata}\Programs\{#AppName}
DisableDirPage=auto
DisableProgramGroupPage=yes
UsePreviousAppDir=yes
UsePreviousTasks=yes
UsedUserAreasWarning=no

; Windows 10 1903+，x64
MinVersion=10.0.18362
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible

; 输出 → dist\Echo-Setup-<版本>.exe
OutputDir=..\dist
OutputBaseFilename=Echo-Setup-{#AppVersion}
Compression=lzma2/max
SolidCompression=yes

; 外观：现代向导 + 波波插画（由 tools/icon-gen 的 wizard 子命令生成，纸白底）
WizardStyle=modern
DisableWelcomePage=no
WizardImageFile=wizard-image.bmp,wizard-image@2x.bmp
WizardSmallImageFile=wizard-small.bmp,wizard-small@2x.bmp
SetupIconFile=..\assets\app.ico
ShowLanguageDialog=no

; 卸载信息（「设置 → 应用」里显示）
UninstallDisplayName={#AppName}
UninstallDisplayIcon={app}\{#AppExe}

; 覆盖安装时关闭占用文件的 Echo.exe（daemon 在 PrepareToInstall 里先用 --quit 通知退出）
CloseApplications=yes
CloseApplicationsFilter=*.exe
RestartApplications=no

[Languages]
Name: "chs"; MessagesFile: "{#LangFile}"

[CustomMessages]
; 不带语言前缀：对所有语言生效。界面文案按 DESIGN.md 第 10 节：简洁、中性、不卖萌。
TaskGroupShortcuts=快捷方式：
TaskDesktopIcon=创建桌面快捷方式
TaskGroupStartup=启动：
TaskAutostart=开机时自动启动 Echo
LaunchEcho=立即打开 Echo
ShortcutComment=查看你的屏幕使用和键盘记录
AskDeleteData=是否同时删除 Echo 的记录数据？%n%n选择「否」会保留数据，以后重新安装可以继续使用。

[Tasks]
Name: "desktopicon"; Description: "{cm:TaskDesktopIcon}"; GroupDescription: "{cm:TaskGroupShortcuts}"; Flags: unchecked
Name: "autostart";   Description: "{cm:TaskAutostart}";   GroupDescription: "{cm:TaskGroupStartup}"

[Files]
Source: "{#BuildDir}\{#DaemonExe}";        DestDir: "{app}"; Flags: ignoreversion
Source: "{#BuildDir}\{#AppExe}";           DestDir: "{app}"; Flags: ignoreversion
Source: "THIRD-PARTY-NOTICES.txt";         DestDir: "{app}"; Flags: ignoreversion

[Icons]
; 开始菜单快捷方式带 AUMID，Toast 通知依赖它
Name: "{autoprograms}\{#AppName}"; Filename: "{app}\{#AppExe}"; WorkingDir: "{app}"; Comment: "{cm:ShortcutComment}"; AppUserModelID: "{#AppAumid}"
Name: "{code:DesktopPath}\{#AppName}";  Filename: "{app}\{#AppExe}"; WorkingDir: "{app}"; Comment: "{cm:ShortcutComment}"; Tasks: desktopicon

[InstallDelete]
Type: files; Name: "{code:DesktopPath}\{#AppName}.lnk"; Tasks: not desktopicon; Check: ExistingEchoShortcut

[Registry]
; 开机自启：值为带引号的 daemon 完整路径（设置页读写同一个键）
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "{#AppName}"; ValueData: """{app}\{#DaemonExe}"""; Flags: uninsdeletevalue; Tasks: autostart
; 本次没勾选开机自启 → 删掉旧值
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: none; ValueName: "{#AppName}"; Flags: deletevalue; Tasks: not autostart
; echo:// URL 协议：Toast 按钮用协议激活（echo://open/home、echo://snooze/sedentary?minutes=10），
; Windows 启动 "Echo.exe" "echo://..."。卸载时整个键删除。
Root: HKCU; Subkey: "Software\Classes\echo"; ValueType: string; ValueName: ""; ValueData: "URL:Echo"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\echo"; ValueType: string; ValueName: "URL Protocol"; ValueData: ""
Root: HKCU; Subkey: "Software\Classes\echo\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: """{app}\{#AppExe}"",0"
Root: HKCU; Subkey: "Software\Classes\echo\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#AppExe}"" ""%1"""

[Run]
; 安装完成后启动 daemon（静默安装 / 升级也启动）
Filename: "{app}\{#DaemonExe}"; WorkingDir: "{app}"; Flags: nowait
; 可选：立即打开界面
Filename: "{app}\{#AppExe}"; WorkingDir: "{app}"; Description: "{cm:LaunchEcho}"; Flags: nowait postinstall skipifsilent
; 从设置页「立即更新」触发的静默安装（带 /relaunch=1）：装完重新打开界面
Filename: "{app}\{#AppExe}"; WorkingDir: "{app}"; Flags: nowait; Check: ShouldRelaunch

[UninstallRun]
; 卸载前通知 daemon 退出（--quit 最多等 5 秒）
Filename: "{app}\{#DaemonExe}"; Parameters: "--quit"; Flags: runhidden waituntilterminated; RunOnceId: "QuitDaemon"

[Code]
#include "desktop.iss"

var
  DeleteUserData: Boolean;

{ 应用内更新：Echo.exe 以 /SILENT /relaunch=1 启动安装包，装完后重新打开界面 }
function ShouldRelaunch: Boolean;
begin
  Result := WizardSilent and (ExpandConstant('{param:relaunch|0}') = '1');
end;

{ 通知正在运行的 daemon 退出。--quit 自己最多等 5 秒；没在运行时会立即返回。 }
procedure QuitDaemon(const Exe: String);
var
  ResultCode: Integer;
begin
  if FileExists(Exe) then
    Exec(Exe, '--quit', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
end;

{ 覆盖安装：复制文件之前先让旧版 daemon 退出。Echo.exe 交给 CloseApplications 处理。 }
function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  QuitDaemon(ExpandConstant('{app}\{#DaemonExe}'));
  Result := '';
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  DataDir: String;
begin
  case CurUninstallStep of
    usUninstall:
      begin
        { 默认保留数据；静默卸载不询问，直接保留 }
        DeleteUserData := False;
        if not UninstallSilent then
          DeleteUserData := MsgBox(CustomMessage('AskDeleteData'),
            mbConfirmation, MB_YESNO or MB_DEFBUTTON2) = IDYES;
        { [UninstallRun] 之外再保险一次：确保 daemon 已退出，文件才能删掉 }
        QuitDaemon(ExpandConstant('{app}\{#DaemonExe}'));
      end;
    usPostUninstall:
      begin
        { 自启项可能是设置页写的（安装时没勾选任务），这里无条件清掉 }
        RegDeleteValue(HKEY_CURRENT_USER, 'Software\Microsoft\Windows\CurrentVersion\Run', '{#AppName}');
        { daemon 如果为 Toast 注册过 AUMID，一并清掉 }
        RegDeleteKeyIncludingSubkeys(HKEY_CURRENT_USER, 'Software\Classes\AppUserModelId\{#AppAumid}');
        if DeleteUserData then
        begin
          DataDir := ExpandConstant('{localappdata}\{#AppName}');
          if DirExists(DataDir) then
            DelTree(DataDir, True, True, True);
        end;
      end;
  end;
end;
