; Solen Windows 安装脚本（Inno Setup 7.1.1+）
;
; 由 scripts/windows_installer.py 调用 ISCC.exe 编译，需通过 /D 传入：
;   AppVersion  工作区版本号，如 0.6.1
;   AppArch     目标架构：x64 或 arm64（默认 x64）
;   RepoRoot    仓库根目录绝对路径
;   CrtDir      随带的 Microsoft Visual C++ 运行库 DLL 目录（vcruntime140.dll 等）
;   OutDir      安装包输出目录（默认 target\release）

#ifndef AppVersion
  #error "必须传入 /DAppVersion=<主.次.修订>"
#endif
#ifndef AppArch
  #define AppArch "x64"
#endif
#if AppArch == "arm64"
  #define ArchFilter "arm64"
#elif AppArch == "x64"
  #define ArchFilter "x64compatible"
#else
  #error "AppArch 仅支持 x64 或 arm64"
#endif
#ifndef RepoRoot
  #error "必须传入 /DRepoRoot=<仓库根目录>"
#endif
#ifndef CrtDir
  #error "必须传入 /DCrtDir=<MSVC 运行库 DLL 目录>"
#endif
#ifndef OutDir
  #define OutDir RepoRoot + "\target\release"
#endif

[Setup]
; 固定 AppId：注册表卸载键为 io.github.solen-app.solen_is1，与旧 NSIS 的 Uninstall\Solen、Uninstall\hs-dlx 互不冲突
AppId=io.github.solen-app.solen
AppName=Solen
AppVersion={#AppVersion}
AppVerName=Solen {#AppVersion}
AppPublisher=Solen
AppPublisherURL=https://github.com/solen-app/solen
AppSupportURL=https://github.com/solen-app/solen/issues
DefaultDirName={code:GetDefaultInstallDir}
UsePreviousAppDir=yes
DisableWelcomePage=yes
DisableProgramGroupPage=yes
DisableReadyPage=yes
DisableDirPage=no
DirExistsWarning=no
AllowNetworkDrive=no
AllowUNCPath=no
PrivilegesRequired=lowest
ArchitecturesAllowed={#ArchFilter}
ArchitecturesInstallIn64BitMode={#ArchFilter}
CloseApplications=yes
CloseApplicationsFilter=solen.exe,mpv.exe
RestartApplications=no
ShowLanguageDialog=no
LanguageDetectionMethod=uilanguage
UsePreviousLanguage=no
Compression=lzma2/ultra64
SolidCompression=yes
OutputDir={#OutDir}
OutputBaseFilename=solen_{#AppVersion}_{#AppArch}-setup
SetupIconFile={#RepoRoot}\apps\desktop\assets\icons\icon.ico
UninstallDisplayIcon={app}\solen.exe
UninstallDisplayName=Solen
; 强制深色 + 日蚀底色 + 着色器渲染的右下角日冕弧背景 + Solen 图标替换默认纸箱图
WizardStyle=modern dark hidebevels includetitlebar
WizardBackColor=#04060A
WizardBackImageFile={#RepoRoot}\packaging\windows\installer-bg.png
WizardBackImageOpacity=255
WizardKeepAspectRatio=yes
WizardSmallImageFile={#RepoRoot}\apps\desktop\assets\icons\128.png
WizardImageAlphaFormat=defined
VersionInfoVersion={#AppVersion}.0
VersionInfoProductName=Solen
VersionInfoProductVersion={#AppVersion}
VersionInfoDescription=Solen Installer

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"
Name: "chinesesimplified"; MessagesFile: "compiler:Languages\ChineseSimplified.isl"
Name: "chinesetraditional"; MessagesFile: "compiler:Languages\ChineseTraditional.isl"

[CustomMessages]
chinesesimplified.SelectDirSubtitle=任务库、插件与内置网页数据将保存在安装目录的 data 文件夹中。
chinesesimplified.CreateDesktopIcon=创建桌面快捷方式
chinesesimplified.FreeSpaceLabel=所在磁盘可用空间：%1
chinesesimplified.FreeSpaceUnknown=无法读取所在磁盘的可用空间
chinesesimplified.DirNotWritable=当前用户对该目录没有写入权限。Solen 仅安装在当前用户下且应用数据保存在安装目录内，请选择其他目录（例如用户目录或 D:\Solen）。
chinesesimplified.DiskSpaceLow=所选磁盘可用空间不足（至少需要 256 MB），请清理空间或选择其他磁盘。
chinesesimplified.UninstallRemoveData=是否同时删除 Solen 的应用数据（任务库、插件、内置网页数据与缓存）？%n%n选择「否」将保留安装目录中的 data 文件夹，重新安装后可继续使用。
chinesesimplified.LaunchSolen=运行 Solen
chinesesimplified.ManagedDirectory=此目录已用于便携版或包管理器安装的 Solen。请选择其他目录，原有任务库会保留。
chinesesimplified.SharedDirectory=此目录下的 data 文件夹已有其他数据。请将 Solen 安装到单独的空文件夹。
chinesesimplified.DataPreserved=无法确认 data 文件夹中的所有数据都属于 Solen。卸载后将保留此文件夹。
chinesesimplified.BridgeBusy=无法释放 Solen 程序文件。请退出 Solen 和使用 Solen 扩展的浏览器后重试。
chinesesimplified.CleanupFailed=无法清理以下项目，请检查权限或文件占用情况。%n%1

chinesetraditional.SelectDirSubtitle=任務庫、外掛與內建網頁資料將儲存在安裝目錄的 data 資料夾中。
chinesetraditional.CreateDesktopIcon=建立桌面捷徑
chinesetraditional.FreeSpaceLabel=所在磁碟可用空間：%1
chinesetraditional.FreeSpaceUnknown=無法讀取所在磁碟的可用空間
chinesetraditional.DirNotWritable=目前使用者對該目錄沒有寫入權限。Solen 僅安裝在目前使用者下且應用程式資料儲存在安裝目錄內，請選擇其他目錄（例如使用者目錄或 D:\Solen）。
chinesetraditional.DiskSpaceLow=所選磁碟可用空間不足（至少需要 256 MB），請清理空間或選擇其他磁碟。
chinesetraditional.UninstallRemoveData=是否同時刪除 Solen 的應用程式資料（任務庫、外掛、內建網頁資料與快取）？%n%n選擇「否」將保留安裝目錄中的 data 資料夾，重新安裝後可繼續使用。
chinesetraditional.LaunchSolen=執行 Solen
chinesetraditional.ManagedDirectory=此目錄已用於可攜版或套件管理員安裝的 Solen。請選擇其他目錄，原有任務庫會保留。
chinesetraditional.SharedDirectory=此目錄下的 data 資料夾已有其他資料。請將 Solen 安裝到獨立的空資料夾。
chinesetraditional.DataPreserved=無法確認 data 資料夾中的所有資料都屬於 Solen。解除安裝後將保留此資料夾。
chinesetraditional.BridgeBusy=無法釋放 Solen 程式檔案。請結束 Solen 和使用 Solen 擴充功能的瀏覽器後重試。
chinesetraditional.CleanupFailed=無法清理下列項目，請檢查權限或檔案是否正在使用。%n%1

english.SelectDirSubtitle=Task database, plugins, and web data are stored in the data folder inside the install directory.
english.CreateDesktopIcon=Create a desktop shortcut
english.FreeSpaceLabel=Available disk space: %1
english.FreeSpaceUnknown=Unable to read available disk space
english.DirNotWritable=You do not have write permission for this folder. Solen installs for the current user and stores its data inside the install folder. Please choose another folder (for example, your user folder or D:\Solen).
english.DiskSpaceLow=The selected drive does not have enough free space (at least 256 MB required). Please free up space or choose another drive.
english.UninstallRemoveData=Do you also want to delete Solen application data (tasks, plugins, web data, and cache)?%n%nChoose "No" to keep the data folder for future reinstallations.
english.LaunchSolen=Launch Solen
english.ManagedDirectory=This folder contains a portable or package-managed copy of Solen. Choose a different folder to keep its task database intact.
english.SharedDirectory=The data folder here already contains other files. Install Solen in a separate empty folder.
english.DataPreserved=Solen cannot verify that all files in the data folder belong to this installation. The folder will be kept.
english.BridgeBusy=Could not release the Solen program file. Exit Solen and browsers using the Solen extension, then try again.
english.CleanupFailed=Could not remove the following item. Check permissions and close any application using it.%n%1

[Dirs]
; 预先创建 data 目录，使应用按「数据跟着安装目录走」模式写入此处
Name: "{app}\data"

[Files]
Source: "{#RepoRoot}\target\release\solen.exe"; DestDir: "{app}"; Flags: ignoreversion; BeforeInstall: ReleaseBrowserHosts
Source: "{#CrtDir}\vcruntime140.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#CrtDir}\vcruntime140_1.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#CrtDir}\msvcp140.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#RepoRoot}\apps\desktop\LICENSES\*"; DestDir: "{app}\LICENSES"; Flags: ignoreversion recursesubdirs createallsubdirs
Source: "{#RepoRoot}\third_party\player\dist\*"; DestDir: "{app}\player"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{userprograms}\Solen"; Filename: "{app}\solen.exe"; AppUserModelID: "io.github.solen-app.solen"
Name: "{userdesktop}\Solen"; Filename: "{app}\solen.exe"; AppUserModelID: "io.github.solen-app.solen"; Check: ShouldCreateDesktopIcon

[Run]
Filename: "{app}\solen.exe"; Description: "{cm:LaunchSolen}"; Flags: nowait postinstall skipifsilent

[Code]
const
  MIN_FREE_BYTES = 268435456; { 256 MiB }

var
  FreeSpaceLabel: TNewStaticText;
  DesktopCheckBox: TNewCheckBox;
  RemoveUserData: Boolean;

function HasCommandLineSwitch(const SwitchName: String): Boolean;
var
  I: Integer;
begin
  Result := False;
  for I := 1 to ParamCount do
  begin
    if CompareText(ParamStr(I), SwitchName) = 0 then
    begin
      Result := True;
      Exit;
    end;
  end;
end;

function TrimOuterQuotes(const Value: String): String;
begin
  Result := Trim(Value);
  if (Length(Result) >= 2) and (Result[1] = '"') and (Result[Length(Result)] = '"') then
    Result := Copy(Result, 2, Length(Result) - 2);
end;

function ReadNsisInstallDir(const ProductName: String): String;
var
  Raw: String;
begin
  Result := '';
  if RegQueryStringValue(
    HKCU,
    'Software\Microsoft\Windows\CurrentVersion\Uninstall\' + ProductName,
    'InstallLocation',
    Raw
  ) then
  begin
    Result := RemoveBackslashUnlessRoot(TrimOuterQuotes(Raw));
    if Result <> '' then
      Exit;
  end;
  if RegQueryStringValue(HKCU, 'Software\github\' + ProductName, '', Raw) then
    Result := RemoveBackslashUnlessRoot(TrimOuterQuotes(Raw));
end;

function GetDefaultInstallDir(Param: String): String;
var
  LegacyDir: String;
  UserProfile: String;
begin
  { 若曾以旧 NSIS 安装过同名 Solen，复用原目录以便平滑替换 }
  LegacyDir := ReadNsisInstallDir('Solen');
  if LegacyDir <> '' then
  begin
    Result := LegacyDir;
    Exit;
  end;
  UserProfile := RemoveBackslashUnlessRoot(Trim(GetEnv('USERPROFILE')));
  if UserProfile <> '' then
    Result := AddBackslash(UserProfile) + 'Solen'
  else
    Result := ExpandConstant('{localappdata}\Solen');
end;

function FindExistingAncestor(const Dir: String): String;
var
  Cur: String;
  Parent: String;
begin
  Result := '';
  Cur := RemoveBackslashUnlessRoot(Trim(Dir));
  while Cur <> '' do
  begin
    if DirExists(Cur) then
    begin
      Result := Cur;
      Exit;
    end;
    Parent := RemoveBackslashUnlessRoot(ExtractFileDir(Cur));
    if (Parent = '') or (CompareText(Parent, Cur) = 0) then
      Exit;
    Cur := Parent;
  end;
end;

function FormatBytes(const Bytes: Int64): String;
var
  Mb: Int64;
  GbTenths: Int64;
begin
  if Bytes >= 1073741824 then
  begin
    GbTenths := (Bytes * 10) div 1073741824;
    Result := IntToStr(GbTenths div 10) + '.' + IntToStr(GbTenths mod 10) + ' GB';
  end
  else
  begin
    Mb := Bytes div 1048576;
    Result := IntToStr(Mb) + ' MB';
  end;
end;

procedure UpdateFreeSpace;
var
  Ancestor: String;
  FreeBytes: Int64;
  TotalBytes: Int64;
begin
  if FreeSpaceLabel = nil then
    Exit;
  Ancestor := FindExistingAncestor(WizardForm.DirEdit.Text);
  if (Ancestor <> '') and GetSpaceOnDisk64(Ancestor, FreeBytes, TotalBytes) then
    FreeSpaceLabel.Caption := FmtMessage(CustomMessage('FreeSpaceLabel'), [FormatBytes(FreeBytes)])
  else
    FreeSpaceLabel.Caption := CustomMessage('FreeSpaceUnknown');
end;

procedure DirEditChanged(Sender: TObject);
begin
  UpdateFreeSpace;
end;

function CanWriteToDirectory(const Dir: String): Boolean;
var
  Normalized: String;
  Ancestor: String;
  ProbeDir: String;
  ProbeFile: String;
begin
  Result := False;
  Normalized := RemoveBackslashUnlessRoot(Trim(Dir));
  if Normalized = '' then
    Exit;
  if DirExists(Normalized) then
  begin
    ProbeFile := GenerateUniqueName(Normalized, '.tmp');
    if SaveStringToFile(ProbeFile, 'ok', False) then
    begin
      DeleteFile(ProbeFile);
      Result := True;
    end;
    Exit;
  end;
  { 目标目录尚未创建（如 C:\Solen）：Windows 根目录默认允许建文件夹但禁止直接建文件，
    改在最近已存在父目录下探测创建子目录并在其内读写文件，避免误拦 }
  Ancestor := FindExistingAncestor(Normalized);
  if Ancestor = '' then
    Exit;
  ProbeDir := GenerateUniqueName(Ancestor, '.tmp');
  if not CreateDir(ProbeDir) then
    Exit;
  try
    ProbeFile := GenerateUniqueName(ProbeDir, '.tmp');
    if SaveStringToFile(ProbeFile, 'ok', False) then
    begin
      DeleteFile(ProbeFile);
      Result := True;
    end;
  finally
    RemoveDir(ProbeDir);
  end;
end;

procedure InitializeWizard;
begin
  { 隐藏老式黄色文件夹图标与冗余引导语，让单页保持简洁 }
  WizardForm.SelectDirBitmapImage.Visible := False;
  WizardForm.SelectDirBrowseLabel.Visible := False;
  WizardForm.DiskSpaceLabel.Visible := False;

  WizardForm.SelectDirLabel.Left := WizardForm.DirEdit.Left;
  WizardForm.SelectDirLabel.Top := ScaleY(12);
  WizardForm.SelectDirLabel.Width := WizardForm.SelectDirPage.ClientWidth - WizardForm.DirEdit.Left;
  WizardForm.SelectDirLabel.Caption := CustomMessage('SelectDirSubtitle');

  WizardForm.DirEdit.Top := WizardForm.SelectDirLabel.Top + WizardForm.SelectDirLabel.Height + ScaleY(16);
  WizardForm.DirBrowseButton.Top :=
    WizardForm.DirEdit.Top + ((WizardForm.DirEdit.Height - WizardForm.DirBrowseButton.Height) div 2);

  FreeSpaceLabel := TNewStaticText.Create(WizardForm.SelectDirPage);
  FreeSpaceLabel.Parent := WizardForm.SelectDirPage;
  FreeSpaceLabel.AutoSize := False;
  FreeSpaceLabel.Left := WizardForm.DirEdit.Left;
  FreeSpaceLabel.Top := WizardForm.DirEdit.Top + WizardForm.DirEdit.Height + ScaleY(10);
  FreeSpaceLabel.Width := WizardForm.DirEdit.Width;
  FreeSpaceLabel.Height := ScaleY(18);

  DesktopCheckBox := TNewCheckBox.Create(WizardForm.SelectDirPage);
  DesktopCheckBox.Parent := WizardForm.SelectDirPage;
  DesktopCheckBox.Left := WizardForm.DirEdit.Left;
  DesktopCheckBox.Top := FreeSpaceLabel.Top + FreeSpaceLabel.Height + ScaleY(20);
  DesktopCheckBox.Width := WizardForm.SelectDirPage.ClientWidth - DesktopCheckBox.Left;
  DesktopCheckBox.Height := ScaleY(22);
  DesktopCheckBox.Caption := CustomMessage('CreateDesktopIcon');
  DesktopCheckBox.Checked := True;

  WizardForm.DirEdit.OnChange := @DirEditChanged;
  UpdateFreeSpace;
end;

procedure CurPageChanged(CurPageID: Integer);
begin
  if CurPageID = wpSelectDir then
    WizardForm.NextButton.Caption := SetupMessage(msgButtonInstall);
end;

function PlainDirectory(const Path: String): Boolean;
var
  Entry: TFindRec;
begin
  Result := False;
  if FindFirst(Path, Entry) then
  begin
    Result := ((Entry.Attributes and FILE_ATTRIBUTE_DIRECTORY) <> 0) and
      ((Entry.Attributes and FILE_ATTRIBUTE_REPARSE_POINT) = 0);
    FindClose(Entry);
  end;
end;

function DirectoryEmpty(const Path: String): Boolean;
var
  Entry: TFindRec;
begin
  Result := False;
  if FindFirst(AddBackslash(Path) + '*', Entry) then
  try
    repeat
      if (Entry.Name <> '.') and (Entry.Name <> '..') then
        Exit;
    until not FindNext(Entry);
    Result := True;
  finally
    FindClose(Entry);
  end;
end;

{ 只有 Solen 首次启动时在空目录中创建的普通空文件才允许卸载时清理。 }
function OwnsData(const Dir: String): Boolean;
var
  Entry: TFindRec;
begin
  Result := False;
  if not PlainDirectory(Dir) then
    Exit;
  if FindFirst(AddBackslash(Dir) + '.solen-data', Entry) then
  begin
    Result := ((Entry.Attributes and (FILE_ATTRIBUTE_DIRECTORY or FILE_ATTRIBUTE_REPARSE_POINT)) = 0)
      and (Entry.SizeHigh = 0) and (Entry.SizeLow = 0);
    FindClose(Entry);
  end;
end;

function CanUseDataDirectory(const Dir: String): Boolean;
begin
  if not DirExists(Dir) then
  begin
    Result := not FileExists(Dir);
    Exit;
  end;
  Result := False;
  if not PlainDirectory(Dir) then
    Exit;
  { 旧库还没有归属标记。启动时，应用在写入前以只读方式确认任务库的表结构。 }
  Result := OwnsData(Dir) or DirectoryEmpty(Dir) or
    (FileExists(AddBackslash(Dir) + 'tasks.sqlite') and
      (FileExists(AddBackslash(Dir) + 'tasks.sqlite.lock') or
       FileExists(ExpandConstant('{app}\solen.exe'))));
end;

{ 浏览器可在桌面程序退出后继续保持标准输入打开。只关闭目标目录、当前会话的浏览器宿主。 }
function CurrentProcessId: Cardinal;
  external 'GetCurrentProcessId@kernel32.dll stdcall setuponly';
function ProcessIdToSessionId(Pid: Cardinal; var Session: Cardinal): BOOL;
  external 'ProcessIdToSessionId@kernel32.dll stdcall setuponly';
function OpenProcess(Access: Cardinal; Inherit: BOOL; Pid: Cardinal): THandle;
  external 'OpenProcess@kernel32.dll stdcall setuponly';
function TerminateProcess(Process: THandle; Code: Cardinal): BOOL;
  external 'TerminateProcess@kernel32.dll stdcall setuponly';
function WaitForSingleObject(Obj: THandle; Timeout: Cardinal): Cardinal;
  external 'WaitForSingleObject@kernel32.dll stdcall setuponly';
function CloseHandle(Obj: THandle): BOOL;
  external 'CloseHandle@kernel32.dll stdcall setuponly';

const
  Origin = 'chrome-extension://';
  SynchronizeAndTerminate = $00100001;
  WaitTimeout = 258;

function BrowserCommand(const Command: String): Boolean;
var
  Args: TArrayOfString;
  Arg: String;
  I: Integer;
begin
  Result := False;
  Args := StringSplitEx(Command, [' ', #9], '"', stExcludeEmpty);
  if (GetArrayLength(Args) < 2) or (GetArrayLength(Args) > 3) then
    Exit;
  { 仅接受完整参数外层的引号，转义引号不能按普通分隔符解释。 }
  for I := 0 to GetArrayLength(Args) - 1 do
  begin
    Args[I] := RemoveQuotes(Args[I]);
    if (Pos('"', Args[I]) <> 0) or (Args[I] = '') then
      Exit;
  end;
  Arg := Args[1];
  if GetArrayLength(Args) = 3 then
  begin
    if Args[2] = 'browser-extension@solenapp.org' then
    begin
      Result := CompareText(ExtractFileName(Arg), 'org.solenapp.solen.firefox.json') = 0;
      Exit;
    end;
    if Pos('--parent-window=', Args[2]) <> 1 then
      Exit;
  end;
  if Pos(Origin, Arg) <> 1 then
    Exit;
  Delete(Arg, 1, Length(Origin));
  if Copy(Arg, 33, 1) = '/' then
    Delete(Arg, 33, 1);
  if Length(Arg) <> 32 then
    Exit;
  for I := 1 to 32 do
    if (Arg[I] < 'a') or (Arg[I] > 'p') then
      Exit;
  Result := True;
end;

function TargetsProgram(const Item: Variant; const Exe: String): Boolean;
begin
  Result := not VarIsNull(Item.ExecutablePath) and (CompareText(String(Item.ExecutablePath), Exe) = 0);
end;

function IsBrowserHost(const Item: Variant): Boolean;
begin
  Result := not VarIsNull(Item.CommandLine) and BrowserCommand(Item.CommandLine);
end;

procedure CloseBrowserHosts(const Exe: String);
var
  Session, Pid: Cardinal;
  Locator, Wmi, Items, Item, Current: Variant;
  Query: String;
  I: Integer;
  Process: THandle;
  Probe: TFileStream;
begin
  if not FileExists(Exe) then
    Exit;
  { 可写时无需查询进程，也不依赖 WMI。 }
  try
    Probe := TFileStream.Create(Exe, fmOpenWrite or fmShareDenyNone);
    Probe.Free;
    Exit;
  except
    Log('Checking browser hosts before replacing solen.exe: ' + GetExceptionMessage);
  end;
  if not ProcessIdToSessionId(CurrentProcessId, Session) then
    RaiseException(SysErrorMessage(DLLGetLastError));
  Locator := CreateOleObject('WbemScripting.SWbemLocator');
  Wmi := Locator.ConnectServer('.', 'root\cimv2');
  Query := 'SELECT ProcessId, ExecutablePath, CommandLine FROM Win32_Process WHERE Name="solen.exe" AND SessionId=' + UIntToStr(Session);
  Items := Wmi.ExecQuery(Query);
  { 桌面进程仍在运行时，不能打断浏览器等待的交接回复。 }
  for I := 0 to Items.Count - 1 do
  begin
    Item := Items.ItemIndex(I);
    if TargetsProgram(Item, Exe) and not IsBrowserHost(Item) then
      Exit;
  end;
  for I := 0 to Items.Count - 1 do
  begin
    Item := Items.ItemIndex(I);
    if not TargetsProgram(Item, Exe) then
      Continue;
    Pid := Item.ProcessId;
    Process := OpenProcess(SynchronizeAndTerminate, False, Pid);
    if Process = 0 then
    begin
      { 短连接宿主可在枚举后自行退出。 }
      if DLLGetLastError = 87 then
        Continue;
      RaiseException(SysErrorMessage(DLLGetLastError));
    end;
    try
      { 取得句柄后重新核对，避免枚举与打开之间 PID 被复用。 }
      Current := Wmi.ExecQuery(Query + ' AND ProcessId=' + UIntToStr(Pid));
      if Current.Count <> 1 then
        Continue;
      Item := Current.ItemIndex(0);
      if TargetsProgram(Item, Exe) and IsBrowserHost(Item) then
      begin
        if WaitForSingleObject(Process, 250) = WaitTimeout then
          if not TerminateProcess(Process, 0) then
            if WaitForSingleObject(Process, 0) <> 0 then
              RaiseException(CustomMessage('BridgeBusy'));
        if WaitForSingleObject(Process, 3000) <> 0 then
          RaiseException(CustomMessage('BridgeBusy'));
        Log('Browser host exited: ' + UIntToStr(Pid));
      end;
    finally
      if not CloseHandle(Process) then
        RaiseException(SysErrorMessage(DLLGetLastError));
    end;
  end;
end;

{ 系统已协调关闭桌面程序，在替换可执行文件前检查仍在等待浏览器的宿主。 }
procedure ReleaseBrowserHosts;
begin
  if (HasCommandLineSwitch('/NOCLOSEAPPLICATIONS') and not HasCommandLineSwitch('/CLOSEAPPLICATIONS')) or
     (HasCommandLineSwitch('/NOFORCECLOSEAPPLICATIONS') and not HasCommandLineSwitch('/FORCECLOSEAPPLICATIONS')) then
    Exit;
  try
    CloseBrowserHosts(ExpandConstant('{app}\solen.exe'));
  except
    Log('Browser host check failed: ' + GetExceptionMessage);
    RaiseException(CustomMessage('BridgeBusy'));
  end;
end;

{ 安装向导、静默安装与应用内升级共用此检查。 }
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Managed: String;
begin
  Result := '';
  Managed := ExpandConstant('{app}\.solen-managed-by');
  if FileExists(Managed) or DirExists(Managed) then
    Result := CustomMessage('ManagedDirectory')
  else if not CanUseDataDirectory(ExpandConstant('{app}\data')) then
    Result := CustomMessage('SharedDirectory')
  else
  begin
    { 在 RestartManager 检查之前先释放无窗口、不响应 WM_CLOSE 的孤立浏览器宿主，避免静默升级被 RmShutdown 误判中止；
      若桌面主进程仍在运行，CloseBrowserHosts 会主动跳过并在 BeforeInstall 阶段再次兜底释放。 }
    try
      ReleaseBrowserHosts;
    except
      Result := GetExceptionMessage;
    end;
  end;
end;

function NextButtonClick(CurPageID: Integer): Boolean;
var
  TargetDir: String;
  Ancestor: String;
  FreeBytes: Int64;
  TotalBytes: Int64;
  IsInPlaceUpgrade: Boolean;
begin
  Result := True;
  if CurPageID <> wpSelectDir then
    Exit;
  TargetDir := Trim(WizardForm.DirEdit.Text);
  if (TargetDir = '') or (not CanWriteToDirectory(TargetDir)) then
  begin
    if not WizardSilent then
      SuppressibleMsgBox(CustomMessage('DirNotWritable'), mbError, MB_OK, IDOK);
    Result := False;
    Exit;
  end;
  { 静默原地升级或目标目录已有 solen.exe 时仅覆盖少量程序文件，不做 256 MiB 首次安装空间门槛拦截 }
  IsInPlaceUpgrade := WizardSilent or FileExists(AddBackslash(TargetDir) + 'solen.exe');
  if not IsInPlaceUpgrade then
  begin
    Ancestor := FindExistingAncestor(TargetDir);
    if (Ancestor <> '') and GetSpaceOnDisk64(Ancestor, FreeBytes, TotalBytes) then
    begin
      if FreeBytes < MIN_FREE_BYTES then
      begin
        SuppressibleMsgBox(CustomMessage('DiskSpaceLow'), mbError, MB_OK, IDOK);
        Result := False;
        Exit;
      end;
    end;
  end;
end;

function ShouldCreateDesktopIcon: Boolean;
begin
  if WizardSilent then
    Result := not HasCommandLineSwitch('/NS')
  else
    Result := (DesktopCheckBox <> nil) and DesktopCheckBox.Checked;
end;

procedure RegisterLegacyCloseResource(const ProductName, BinaryName: String);
var
  OldDir: String;
  OldBin: String;
begin
  OldDir := ReadNsisInstallDir(ProductName);
  if OldDir = '' then
    Exit;
  OldBin := AddBackslash(OldDir) + BinaryName;
  if FileExists(OldBin) then
    RegisterExtraCloseApplicationsResource(OldBin);
end;

procedure RegisterExtraCloseApplicationsResources;
begin
  { 将可能常驻后台托盘的旧版 0.5.x hs-dlx.exe 与旧目录 solen.exe 注册进 Restart Manager，安装前统一关闭以释放旧库锁与文件占用 }
  RegisterLegacyCloseResource('Solen', 'solen.exe');
  RegisterLegacyCloseResource('hs-dlx', 'hs-dlx.exe');
end;

procedure CleanupLegacyNsis(const ProductName, BinaryName: String; const SameProduct: Boolean);
var
  OldDir: String;
  CurrentDir: String;
  OldBin: String;
  MenuFolder: String;
  ChangedDir: Boolean;
  NeedRemoveBin: Boolean;
  BinRemoved: Boolean;
begin
  OldDir := ReadNsisInstallDir(ProductName);
  if OldDir = '' then
    Exit;

  CurrentDir := RemoveBackslashUnlessRoot(ExpandConstant('{app}'));
  ChangedDir := CompareText(OldDir, CurrentDir) <> 0;
  NeedRemoveBin := (not SameProduct) or ChangedDir;
  OldBin := AddBackslash(OldDir) + BinaryName;

  { 先尝试删掉已迁出或改名的旧主程序；不递归删目录，避免误删用户文件 }
  if NeedRemoveBin and FileExists(OldBin) then
    DeleteFile(OldBin);
  BinRemoved := (not NeedRemoveBin) or (not FileExists(OldBin));

  if (not SameProduct) or (ChangedDir and (not ShouldCreateDesktopIcon)) then
    DeleteFile(ExpandConstant('{userdesktop}\') + ProductName + '.lnk');

  MenuFolder := ExpandConstant('{userprograms}\') + ProductName;
  DeleteFile(AddBackslash(MenuFolder) + ProductName + '.lnk');
  RemoveDir(MenuFolder);
  if not SameProduct then
    DeleteFile(ExpandConstant('{userprograms}\') + ProductName + '.lnk');

  { 仅当旧主程序已确认移除（或同目录覆盖同名产品）时才删除旧 uninstall.exe 与卸载注册表项，防止旧进程仍被占用时留下孤儿二进制 }
  if not BinRemoved then
    Exit;

  DeleteFile(AddBackslash(OldDir) + 'uninstall.exe');
  if ChangedDir then
    RemoveDir(OldDir);

  RegDeleteKeyIncludingSubkeys(
    HKCU,
    'Software\Microsoft\Windows\CurrentVersion\Uninstall\' + ProductName
  );
  RegDeleteKeyIncludingSubkeys(HKCU, 'Software\github\' + ProductName);
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssPostInstall then
  begin
    CleanupLegacyNsis('Solen', 'solen.exe', True);
    CleanupLegacyNsis('hs-dlx', 'hs-dlx.exe', False);
  end;
end;

function InitializeUninstall: Boolean;
var
  DataDir: String;
begin
  Result := True;
  RemoveUserData := False;
  DataDir := ExpandConstant('{app}\data');
  if (not UninstallSilent) and DirExists(DataDir) then
  begin
    if not OwnsData(DataDir) then
    begin
      if not DirectoryEmpty(DataDir) then
        MsgBox(CustomMessage('DataPreserved'), mbInformation, MB_OK);
      Exit;
    end;
    RemoveUserData :=
      MsgBox(
        ExpandConstant('{cm:UninstallRemoveData}'),
        mbConfirmation,
        MB_YESNO or MB_DEFBUTTON2
      ) = IDYES;
  end;
end;

procedure RemoveBrowserRegistration(const Browser, Manifest: String);
var
  Key: String;
  Current: String;
  Expected: String;
begin
  Key := 'Software\' + Browser + '\NativeMessagingHosts\org.solenapp.solen';
  Expected := ExpandConstant('{app}\data\native-messaging\org.solenapp.solen.') + Manifest + '.json';
  if RegQueryStringValue(HKCU, Key, '', Current) and (CompareText(Current, Expected) = 0) then
    if not RegDeleteValue(HKCU, Key, '') then
      RaiseException(FmtMessage(CustomMessage('CleanupFailed'), [Key]));
end;

procedure RemoveDataFile(const Path: String);
begin
  if FileExists(Path) and (not DeleteFile(Path)) then
    RaiseException(FmtMessage(CustomMessage('CleanupFailed'), [Path]));
end;

procedure RemoveDataFolder(const Path: String);
begin
  if not DirExists(Path) then
    Exit;
  if not PlainDirectory(Path) then
    RaiseException(FmtMessage(CustomMessage('CleanupFailed'), [Path]));
  if not DelTree(Path, True, True, True) then
    RaiseException(FmtMessage(CustomMessage('CleanupFailed'), [Path]));
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  DataDir: String;
  Prefix: String;
begin
  if CurUninstallStep <> usPostUninstall then
    Exit;
  RemoveBrowserRegistration('Google\Chrome', 'chromium');
  RemoveBrowserRegistration('Microsoft\Edge', 'chromium');
  RemoveBrowserRegistration('Mozilla', 'firefox');

  DataDir := ExpandConstant('{app}\data');
  if (not RemoveUserData) or (not OwnsData(DataDir)) then
    Exit;
  Prefix := AddBackslash(DataDir);
  { 保留用户自行放入 data 的文件和旧版通用的 update 目录。 }
  RemoveDataFolder(Prefix + 'plugins');
  RemoveDataFolder(Prefix + 'player-run');
  RemoveDataFolder(Prefix + 'webview');
  RemoveDataFolder(Prefix + 'crashes');
  RemoveDataFolder(Prefix + 'logs');
  RemoveDataFolder(Prefix + 'native-messaging');
  RemoveDataFolder(Prefix + '.solen-update');
  RemoveDataFile(Prefix + '.solen-update.failed');
  RemoveDataFile(Prefix + 'browser-bridge.json');
  RemoveDataFile(Prefix + 'control.json');
  RemoveDataFile(Prefix + 'relaunch-retry.json');
  RemoveDataFile(Prefix + 'public_trackers.txt');
  RemoveDataFile(Prefix + '.migrating.lock');
  RemoveDataFile(Prefix + 'tasks.sqlite.instance');
  RemoveDataFile(Prefix + 'tasks.sqlite.lock');
  RemoveDataFile(Prefix + 'tasks.sqlite-journal');
  RemoveDataFile(Prefix + 'tasks.sqlite-wal');
  RemoveDataFile(Prefix + 'tasks.sqlite-shm');
  RemoveDataFile(Prefix + 'tasks.sqlite');
  RemoveDataFile(Prefix + '.solen-data');
  if DirectoryEmpty(DataDir) and (not RemoveDir(DataDir)) then
    RaiseException(FmtMessage(CustomMessage('CleanupFailed'), [DataDir]));
end;
