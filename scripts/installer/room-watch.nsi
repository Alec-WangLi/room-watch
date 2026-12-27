; room-watch NSIS installer (F2b). UTF-8 with BOM (required for Chinese literals); Unicode true.
; Build with rw\scripts\build-installer.ps1, which passes:
;   /DVERSION=0.2.10 /DSTAGE=<stage dir> /DOUTFILE=<temp exe> /DAPP_SIZE_KB=<kb>

Unicode true
SetCompressor /SOLID lzma

!include "MUI2.nsh"
!include "LogicLib.nsh"

!ifndef VERSION
  !define VERSION "0.2.10"
!endif
!ifndef STAGE
  !error "STAGE is not defined. Pass /DSTAGE=<staging directory>."
!endif
!ifndef OUTFILE
  !define OUTFILE "room-watch-${VERSION}-setup.exe"
!endif
!ifndef APP_SIZE_KB
  !define APP_SIZE_KB 0
!endif

!define APP_NAME "room-watch"
!define APP_DISPLAY "room-watch 房间进入抓拍"
!define APP_PUBLISHER "room-watch"
!define APP_EXE "rw-app.exe"
!define APP_REG "Software\room-watch"
!define UNINST_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\room-watch"

Name "${APP_DISPLAY} ${VERSION}"
OutFile "${OUTFILE}"
RequestExecutionLevel user
InstallDir "$LOCALAPPDATA\Programs\room-watch"
InstallDirRegKey HKCU "${APP_REG}" "InstallDir"
BrandingText "room-watch"
ShowInstDetails show
ShowUnInstDetails show

!define MUI_ABORTWARNING
!define MUI_ICON "${__FILEDIR__}\..\..\rw-app\icons\icon.ico"
!define MUI_UNICON "${__FILEDIR__}\..\..\rw-app\icons\icon.ico"
!define MUI_WELCOMEPAGE_TITLE "欢迎安装 room-watch ${VERSION}"
!define MUI_WELCOMEPAGE_TEXT "本向导将把 room-watch 安装到您选择的目录（默认当前用户目录，无需管理员权限）。$\r$\n$\r$\n程序文件安装在安装目录；配置、人物与抓拍数据存放在 %LOCALAPPDATA%\room-watch，以后升级或重装程序不会丢失数据。$\r$\n$\r$\n点击「下一步」继续。"
!define MUI_DIRECTORYPAGE_TEXT_TOP "请选择安装位置。默认 $LOCALAPPDATA\Programs\room-watch，可改为任意您有写入权限的目录，无需管理员权限。"
!define MUI_FINISHPAGE_RUN "$INSTDIR\rw-app.exe"
!define MUI_FINISHPAGE_RUN_TEXT "运行 room-watch"

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "SimpChinese"

Function .onInit
  SetRegView 64
  SetShellVarContext current
FunctionEnd

Function CheckInstalledRunning
  ; 注意：NSIS 是 32 位进程，不能用 32 位 PowerShell 的 Get-Process .Path 检测 64 位进程
  ; （.Path 会返回空）。用 Win32_Process.ExecutablePath（WMI）在 32/64 位下都能拿到真实路径。
  ; Sets $2=1 when rw-app.exe or rw-agent-cli.exe located under $INSTDIR is running.
  ; Path-scoped on purpose: a portable copy running from another directory is ignored.
  StrCpy $2 "0"
  ${If} ${FileExists} "$INSTDIR\rw-app.exe"
    nsExec::ExecToStack '"$SYSDIR\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -NonInteractive -Command "$$p = @(Get-CimInstance Win32_Process -ErrorAction SilentlyContinue | Where-Object { ($$_.Name -eq $\'rw-app.exe$\' -or $$_.Name -eq $\'rw-agent-cli.exe$\' -or $$_.Name -eq $\'ffmpeg.exe$\') -and $$_.ExecutablePath -and $$_.ExecutablePath.StartsWith($\'$INSTDIR$\' + [System.IO.Path]::DirectorySeparatorChar, [System.StringComparison]::OrdinalIgnoreCase) }); if ($$p.Count -gt 0) { exit 0 } else { exit 1 }"'
    Pop $0
    Pop $1
    ${If} $0 == "0"
      StrCpy $2 "1"
    ${EndIf}
  ${EndIf}
FunctionEnd

Function KillInstalledRunning
  ; Stops only rw-app.exe / rw-agent-cli.exe whose executable path is under $INSTDIR.
  ${If} ${FileExists} "$INSTDIR\rw-app.exe"
    nsExec::ExecToStack '"$SYSDIR\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -NonInteractive -Command "$$p = @(Get-CimInstance Win32_Process -ErrorAction SilentlyContinue | Where-Object { ($$_.Name -eq $\'rw-app.exe$\' -or $$_.Name -eq $\'rw-agent-cli.exe$\' -or $$_.Name -eq $\'ffmpeg.exe$\') -and $$_.ExecutablePath -and $$_.ExecutablePath.StartsWith($\'$INSTDIR$\' + [System.IO.Path]::DirectorySeparatorChar, [System.StringComparison]::OrdinalIgnoreCase) }); foreach ($$x in $$p) { Stop-Process -Id $$x.ProcessId -Force -ErrorAction SilentlyContinue }; exit 0"'
    Pop $0
    Pop $1
  ${EndIf}
FunctionEnd

Function un.CheckInstalledRunning
  StrCpy $2 "0"
  ${If} ${FileExists} "$INSTDIR\rw-app.exe"
    nsExec::ExecToStack '"$SYSDIR\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -NonInteractive -Command "$$p = @(Get-CimInstance Win32_Process -ErrorAction SilentlyContinue | Where-Object { ($$_.Name -eq $\'rw-app.exe$\' -or $$_.Name -eq $\'rw-agent-cli.exe$\' -or $$_.Name -eq $\'ffmpeg.exe$\') -and $$_.ExecutablePath -and $$_.ExecutablePath.StartsWith($\'$INSTDIR$\' + [System.IO.Path]::DirectorySeparatorChar, [System.StringComparison]::OrdinalIgnoreCase) }); if ($$p.Count -gt 0) { exit 0 } else { exit 1 }"'
    Pop $0
    Pop $1
    ${If} $0 == "0"
      StrCpy $2 "1"
    ${EndIf}
  ${EndIf}
FunctionEnd

Function un.KillInstalledRunning
  ${If} ${FileExists} "$INSTDIR\rw-app.exe"
    nsExec::ExecToStack '"$SYSDIR\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -NonInteractive -Command "$$p = @(Get-CimInstance Win32_Process -ErrorAction SilentlyContinue | Where-Object { ($$_.Name -eq $\'rw-app.exe$\' -or $$_.Name -eq $\'rw-agent-cli.exe$\' -or $$_.Name -eq $\'ffmpeg.exe$\') -and $$_.ExecutablePath -and $$_.ExecutablePath.StartsWith($\'$INSTDIR$\' + [System.IO.Path]::DirectorySeparatorChar, [System.StringComparison]::OrdinalIgnoreCase) }); foreach ($$x in $$p) { Stop-Process -Id $$x.ProcessId -Force -ErrorAction SilentlyContinue }; exit 0"'
    Pop $0
    Pop $1
  ${EndIf}
FunctionEnd

Section "主程序" SecMain
  SectionIn RO

  ; ---- target directory: create + write probe ----
  ClearErrors
  CreateDirectory "$INSTDIR"
  IfErrors dir_fail
  ClearErrors
  FileOpen $0 "$INSTDIR\.rw_write_test" w
  IfErrors dir_fail
  FileWrite $0 "probe"
  FileClose $0
  Delete "$INSTDIR\.rw_write_test"

  ; ---- detect running instance of THIS install dir (only when upgrading an existing install) ----
  Call CheckInstalledRunning
  ${If} $2 == "1"
    IfSilent kill_procs
    MessageBox MB_OKCANCEL|MB_ICONEXCLAMATION "检测到 room-watch 正在运行（本安装目录的 rw-app.exe / rw-agent-cli.exe）。$\r$\n$\r$\n是否自动关闭正在运行的程序并继续安装？$\r$\n选择「取消」将退出安装，请先手动关闭程序后再安装。" /SD IDOK IDOK kill_procs IDCANCEL cancel_install
  ${EndIf}
  Goto after_running_check

cancel_install:
  SetErrorLevel 1
  Abort

kill_procs:
  Call KillInstalledRunning
  Sleep 800
  ; 再确认一次：进程退出（文件锁释放）可能有一小段延迟
  Call CheckInstalledRunning
  ${If} $2 == "1"
    Call KillInstalledRunning
    Sleep 1200
  ${EndIf}

after_running_check:
  ; ---- copy program files (stage tree, keeps models\ subdir; unknown files in $INSTDIR untouched) ----
  SetOutPath "$INSTDIR"
  SetOverwrite on
  File /r "${STAGE}\*.*"

  ; ---- installed marker ----
  FileOpen $0 "$INSTDIR\installed.flag" w
  IfErrors flag_fail
  FileWrite $0 "installed=1$\r$\n"
  FileClose $0
  Goto flag_ok
flag_fail:
  SetErrorLevel 3
  IfSilent flag_fail_silent
  MessageBox MB_ICONSTOP "无法写入 $INSTDIR\installed.flag，请检查磁盘空间与目录写入权限。"
flag_fail_silent:
  Abort
flag_ok:

  ; ---- registry (HKCU only) ----
  WriteRegStr HKCU "${APP_REG}" "InstallDir" "$INSTDIR"
  WriteRegStr HKCU "${UNINST_KEY}" "DisplayName" "${APP_DISPLAY}"
  WriteRegStr HKCU "${UNINST_KEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${UNINST_KEY}" "Publisher" "${APP_PUBLISHER}"
  WriteRegStr HKCU "${UNINST_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINST_KEY}" "DisplayIcon" "$INSTDIR\rw-app.exe"
  WriteRegStr HKCU "${UNINST_KEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegStr HKCU "${UNINST_KEY}" "QuietUninstallString" '"$INSTDIR\uninstall.exe" /S'
  WriteRegDWORD HKCU "${UNINST_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINST_KEY}" "NoRepair" 1
  WriteRegDWORD HKCU "${UNINST_KEY}" "EstimatedSize" ${APP_SIZE_KB}

  WriteUninstaller "$INSTDIR\uninstall.exe"

  CreateDirectory "$SMPROGRAMS\room-watch"
  CreateShortCut "$SMPROGRAMS\room-watch\room-watch.lnk" "$INSTDIR\rw-app.exe" "" "$INSTDIR\rw-app.exe" 0

  ; ---- F7-B4: 安装/升级收尾自动恢复监控 ----
  ; --if-desired 只在 desired_state.json 为 true（升级前监控在跑 / 用户期望开启）时拉起；
  ; 用户主动停止过（false）或全新安装（无该文件）时跳过。失败不影响安装结果。
  ${If} ${FileExists} "$INSTDIR\rw-agent-cli.exe"
    nsExec::ExecToStack '"$INSTDIR\rw-agent-cli.exe" start --if-desired --root "$LOCALAPPDATA\room-watch" --config "$LOCALAPPDATA\room-watch\config.yaml"'
    Pop $0
    Pop $1
  ${EndIf}

  ; ---- F7-B4: 应用内更新（静默安装 /S）装完后自动重启界面 ----
  ; update_relaunch 标记只有 in-app updater 会写，交互式手动安装不会出现。
  ${If} ${FileExists} "$LOCALAPPDATA\room-watch\var\state\update_relaunch"
    Delete "$LOCALAPPDATA\room-watch\var\state\update_relaunch"
    Exec '"$INSTDIR\rw-app.exe"'
  ${EndIf}
  Goto sec_main_done

dir_fail:
  SetErrorLevel 2
  IfSilent dir_fail_silent
  MessageBox MB_ICONSTOP "无法创建或写入安装目录：$\r$\n$INSTDIR$\r$\n$\r$\n请返回上一步，选择您有写入权限的目录后重试。"
dir_fail_silent:
  Abort
sec_main_done:
SectionEnd

Section "创建桌面快捷方式" SecDesktop
  SetShellVarContext current
  CreateShortCut "$DESKTOP\room-watch.lnk" "$INSTDIR\rw-app.exe" "" "$INSTDIR\rw-app.exe" 0
SectionEnd

LangString DESC_SecMain ${LANG_SIMPCHINESE} "room-watch 主程序及全部运行组件（必装）：桌面界面、命令行工具、模型、ffmpeg、ONNX Runtime。"
LangString DESC_SecDesktop ${LANG_SIMPCHINESE} "在桌面创建 room-watch 快捷方式（默认勾选）。"

!insertmacro MUI_FUNCTION_DESCRIPTION_BEGIN
  !insertmacro MUI_DESCRIPTION_TEXT ${SecMain} $(DESC_SecMain)
  !insertmacro MUI_DESCRIPTION_TEXT ${SecDesktop} $(DESC_SecDesktop)
!insertmacro MUI_FUNCTION_DESCRIPTION_END

Function un.onInit
  SetRegView 64
  SetShellVarContext current
FunctionEnd

Section "Uninstall"
  SetRegView 64
  SetShellVarContext current

  ; Best effort: stop only the installed programs running from $INSTDIR (portable copies elsewhere are untouched).
  Call un.CheckInstalledRunning
  ${If} $2 == "1"
    Call un.KillInstalledRunning
    Sleep 500
    Call un.CheckInstalledRunning
    ${If} $2 == "1"
      Call un.KillInstalledRunning
      Sleep 800
    ${EndIf}
  ${EndIf}

  ; Disable autostart via rw-aux (best effort; ignore failure).
  ${If} ${FileExists} "$INSTDIR\rw-aux-cli.exe"
    nsExec::ExecToStack '"$INSTDIR\rw-aux-cli.exe" autostart --disable --json'
    Pop $0
    Pop $1
  ${EndIf}

  ; ---- shortcuts ----
  Delete "$SMPROGRAMS\room-watch\room-watch.lnk"
  RMDir "$SMPROGRAMS\room-watch"
  Delete "$DESKTOP\room-watch.lnk"

  ; ---- known program files only (never RMDir /r $INSTDIR) ----
  Delete "$INSTDIR\installed.flag"
  Delete "$INSTDIR\uninstall.exe"
  Delete "$INSTDIR\rw-app.exe"
  Delete "$INSTDIR\rw-agent-cli.exe"
  Delete "$INSTDIR\rw-core-cli.exe"
  Delete "$INSTDIR\rw-aux-cli.exe"
  Delete "$INSTDIR\rw-media-cli.exe"
  Delete "$INSTDIR\rw-vision-cli.exe"
  Delete "$INSTDIR\WebView2Loader.dll"
  Delete "$INSTDIR\onnxruntime.dll"
  Delete "$INSTDIR\onnxruntime_providers_shared.dll"
  Delete "$INSTDIR\ffmpeg.exe"
  Delete "$INSTDIR\config.yaml"
  Delete "$INSTDIR\sha256.txt"
  Delete "$INSTDIR\使用说明.md"
  Delete "$INSTDIR\models\det_10g.onnx"
  Delete "$INSTDIR\models\det_500m.onnx"
  Delete "$INSTDIR\models\w600k_r50.onnx"
  Delete "$INSTDIR\models\w600k_mbf.onnx"
  Delete "$INSTDIR\models\yolov8n.onnx"
  RMDir "$INSTDIR\models"
  RMDir "$INSTDIR"

  ; ---- registry ----
  DeleteRegKey HKCU "${UNINST_KEY}"
  DeleteRegKey HKCU "${APP_REG}"

  ; ---- user data: kept by default; /S skips the prompt and keeps data too ----
  IfSilent keep_user_data
  MessageBox MB_YESNO|MB_ICONQUESTION|MB_DEFBUTTON2 "是否同时删除配置、人物与抓拍数据？$\r$\n$\r$\n位置：$LOCALAPPDATA\room-watch$\r$\n$\r$\n选择「否」将保留这些数据（推荐：重装或升级后可直接继续使用）。" /SD IDNO IDYES delete_user_data
  Goto keep_user_data
delete_user_data:
  RMDir /r "$LOCALAPPDATA\room-watch"
keep_user_data:
SectionEnd
