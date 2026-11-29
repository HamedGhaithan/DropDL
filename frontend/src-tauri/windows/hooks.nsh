; DropDL Studio installer hooks (Tauri NSIS).
; Before installing, find the older Python edition of DropDL Studio (registered as "DropDLStudio")
; and remove it with its own uninstaller. Downloads, the library, queue, settings and cookies in
; %LOCALAPPDATA%\DropDL are not touched: the new app reads the same files.
; Shared tools that edition's setup installed through winget (Python, FFmpeg) are left alone.
; The defines below can be overridden by a test script so a test never touches a real install.

!ifndef DROPDL_OLD_KEY
  !define DROPDL_OLD_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\DropDLStudio"
!endif
!ifndef DROPDL_OLD_DESKTOP_LINK
  !define DROPDL_OLD_DESKTOP_LINK "$DESKTOP\DropDL Studio.lnk"
!endif
!ifndef DROPDL_OLD_DEFAULT_DIR
  !define DROPDL_OLD_DEFAULT_DIR "$LOCALAPPDATA\Programs\DropDLStudio"
!endif
!ifndef DROPDL_OLD_MENU
  !define DROPDL_OLD_MENU "$SMPROGRAMS\DropDL Studio"
!endif

!macro NSIS_HOOK_PREINSTALL
  ReadRegStr $R0 HKCU "${DROPDL_OLD_KEY}" "InstallLocation"
  ReadRegStr $R1 HKCU "${DROPDL_OLD_KEY}" "DisplayVersion"
  StrCmp $R0 "" dropdl_old_none
  DetailPrint "Found the older DropDL Studio $R1 (Python edition). Removing it - your downloads, library and settings are kept."
  IfFileExists "$R0\Uninstall.exe" 0 dropdl_old_leftovers
  ; _?= runs the uninstaller in place so ExecWait really waits for it
  ExecWait '"$R0\Uninstall.exe" /S _?=$R0' $R2
  IntCmp $R2 0 dropdl_old_ok
  DetailPrint "The older version could not be removed automatically (code $R2). You can remove it later from Settings > Apps."
  Goto dropdl_old_none
  dropdl_old_ok:
  Delete "$R0\Uninstall.exe"
  dropdl_old_leftovers:
  Delete "${DROPDL_OLD_DESKTOP_LINK}"
  RMDir /r "${DROPDL_OLD_MENU}"
  DeleteRegKey HKCU "${DROPDL_OLD_KEY}"
  ; Leftovers the old uninstaller did not know about (an old Python environment backup, docs, source files) are
  ; cleared only from the edition's own standard program folder; user data lives elsewhere (%LOCALAPPDATA%\DropDL).
  StrCmp $R0 "${DROPDL_OLD_DEFAULT_DIR}" 0 dropdl_old_keepdir
  RMDir /r "$R0"
  dropdl_old_keepdir:
  RMDir "$R0"
  DetailPrint "The older DropDL Studio was removed."
  dropdl_old_none:
!macroend

!macro NSIS_HOOK_POSTINSTALL
!macroend

!macro NSIS_HOOK_PREUNINSTALL
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
!macroend
