{ Inno 6.7+ 的 RedirectionGuard 可使 IPersistFile::Save 在桌面联接上返回
  0x800701C0。保持进程保护，只为当前普通用户读取桌面本身的本地联接目标。 }
function OpenDesktopDir(Name: String; Access, Share: DWORD; Security: Integer;
  Creation, Flags: DWORD; Template: THandle): THandle;
  external 'CreateFileW@kernel32.dll stdcall';
function ReadDesktopDir(Handle: THandle; Code: DWORD; Input, InputSize: Integer;
  Buffer: String; Size: DWORD; var Returned: DWORD; Overlapped: Integer): Boolean;
  external 'DeviceIoControl@kernel32.dll stdcall';
function CloseDesktopDir(Handle: THandle): Boolean;
  external 'CloseHandle@kernel32.dll stdcall';

function DesktopPath(Param: String): String;
var
  Handle: THandle;
  Buffer, Target: String;
  Count, Offset, Size: DWORD;
begin
  Result := ExpandConstant('{#DesktopFolder}');
  if IsAdmin then
    Exit;
  { OPEN_EXISTING，FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT }
  Handle := OpenDesktopDir(Result, 0, 7, 0, 3, $02200000, 0);
  if Handle = THandle(-1) then
    Exit;
  try
    { FSCTL_GET_REPARSE_POINT。按 UTF-16 字读取 REPARSE_DATA_BUFFER 的原始字节。 }
    SetLength(Buffer, 8192);
    if not ReadDesktopDir(Handle, $900A8, 0, 0, Buffer, 16384, Count, 0) then
      Exit;
    { IO_REPARSE_TAG_MOUNT_POINT = $A0000003。偏移与长度以字节为单位。 }
    if (Count < 16) or (Ord(Buffer[1]) <> 3) or (Ord(Buffer[2]) <> $A000) then
      Exit;
    Offset := Ord(Buffer[5]);
    Size := Ord(Buffer[6]);
    if (Offset mod 2 <> 0) or (Size mod 2 <> 0) or (16 + Offset + Size > Count) then
      Exit;
    Target := Copy(Buffer, 9 + Offset div 2, Size div 2);
    if (Copy(Target, 1, 4) = '\??\') and (Copy(Target, 6, 2) = ':\') and
       DirExists(Copy(Target, 5, Length(Target))) then
      Result := Copy(Target, 5, Length(Target));
  finally
    CloseDesktopDir(Handle);
  end;
end;

{ 升级取消任务时，只移除指向原安装的 Echo 快捷方式，保留用户的同名文件。 }
function ExistingEchoShortcut: Boolean;
var
  Link, Exe: String;
  Shell, Shortcut: Variant;
begin
  Result := False;
  Exe := ExpandConstant('{app}\{#AppExe}');
  if not FileExists(Exe) then
    Exit;
  Link := AddBackslash(DesktopPath('')) + '{#AppName}.lnk';
  if not FileExists(Link) then
    Exit;
  try
    Shell := CreateOleObject('WScript.Shell');
    Shortcut := Shell.CreateShortcut(Link);
    Result := (CompareText(Shortcut.TargetPath, Exe) = 0) and
      (Shortcut.Arguments = '');
  except
    Log('Cannot verify desktop shortcut, keeping it: ' + GetExceptionMessage);
  end;
end;
