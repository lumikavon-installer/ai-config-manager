!include "x64.nsh"
!define AI_CONFIG_MANAGER_CLI_SOURCE "${__FILEDIR__}\..\..\target\release\ai-config-manager-cli.exe"
!define AI_CONFIG_MANAGER_ACTIVE_SETUP "Software\Microsoft\Active Setup\Installed Components\{21C05686-AC90-4B8D-BCD1-3DF43BD7479B}"
!define AI_CONFIG_MANAGER_RUN "Software\Microsoft\Windows\CurrentVersion\Run"
Var AiConfigManagerRunBeforeUninstall

!macro NSIS_HOOK_POSTINSTALL
  ${DisableX64FSRedirection}
  SetOutPath "$SYSDIR"
  File /oname=ai-config-manager-cli.exe "${AI_CONFIG_MANAGER_CLI_SOURCE}"
  ${EnableX64FSRedirection}
  ${If} ${RunningX64}
    SetRegView 64
  ${EndIf}
  ; Explorer applies the per-user default at sign-in, including after silent installs.
  WriteRegStr HKLM "${AI_CONFIG_MANAGER_ACTIVE_SETUP}" "StubPath" '$\"$INSTDIR\${MAINBINARYNAME}.exe$\" --initialize-autostart'
  WriteRegStr HKLM "${AI_CONFIG_MANAGER_ACTIVE_SETUP}" "Executable" "$INSTDIR\${MAINBINARYNAME}.exe"
  WriteRegStr HKLM "${AI_CONFIG_MANAGER_ACTIVE_SETUP}" "Locale" "NSIS:${VERSION}:$INSTDIR"
  WriteRegStr HKLM "${AI_CONFIG_MANAGER_ACTIVE_SETUP}" "Version" "1,0,0,0"
  ; Remove only the legacy commands. Keep StartupApproved in both views for migration.
  DeleteRegValue HKLM "${AI_CONFIG_MANAGER_RUN}" "${PRODUCTNAME}"
  ${If} ${RunningX64}
    SetRegView lastused
    SetRegView 32
    DeleteRegValue HKLM "${AI_CONFIG_MANAGER_RUN}" "${PRODUCTNAME}"
    SetRegView lastused
  ${EndIf}
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  ; Tauri already removes this user's Run value before this hook outside /UPDATE.
  ${If} $UpdateMode <> 1
    ; Record only removal of our exact command. StartupApproved still decides consent.
    ${If} $DeleteAppDataCheckboxState <> 1
    ${AndIf} $AiConfigManagerRunBeforeUninstall == '$\"$INSTDIR\${MAINBINARYNAME}.exe$\" --silent'
      WriteRegDWORD HKCU "${MANUPRODUCTKEY}" "RemovedAutostartRun" 1
    ${Else}
      DeleteRegValue HKCU "${MANUPRODUCTKEY}" "RemovedAutostartRun"
    ${EndIf}
    ${If} ${RunningX64}
      SetRegView 64
    ${EndIf}
    ; A reinstall of the same version and path has the same Active Setup locale.
    DeleteRegKey HKCU "${AI_CONFIG_MANAGER_ACTIVE_SETUP}"
    DeleteRegKey HKLM "${AI_CONFIG_MANAGER_ACTIVE_SETUP}"
    ${If} ${RunningX64}
      SetRegView lastused
    ${EndIf}
  ${EndIf}
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  ; The running-app prompt can still cancel uninstall. Defer recording until it completes.
  ${If} $UpdateMode <> 1
    ReadRegStr $AiConfigManagerRunBeforeUninstall HKCU "${AI_CONFIG_MANAGER_RUN}" "${PRODUCTNAME}"
  ${EndIf}
  ${DisableX64FSRedirection}
  Delete "$SYSDIR\ai-config-manager-cli.exe"
  ${EnableX64FSRedirection}
!macroend
