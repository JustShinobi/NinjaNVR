; Custom NSIS hooks for NinjaNVR Console (`currentUser` install mode).
;
; Guarantees `<Start Menu>\Programs\NinjaNVR Console.lnk` is always created or
; refreshed directly at the Start Menu root (1-click access in Windows 10/11
; without an extra subfolder or wizard page), including during `/P /UPDATE /R`
; self-updates where Tauri's default `CreateOrUpdateStartMenuShortcut` skips
; missing shortcuts, and notifies the Windows Shell (`SHChangeNotify`) so
; `StartMenuExperienceHost` and Windows Search index the entry immediately.

Var NinjaStartMenuShortcutExisted
Var NinjaDesktopTargetMatches

!macro NSIS_HOOK_POSTINSTALL
  ${If} $NoShortcutMode <> 1
    SetShellVarContext current
    CreateDirectory "$SMPROGRAMS"
    SetOutPath "$INSTDIR"

    StrCpy $NinjaStartMenuShortcutExisted 0
    ${If} ${FileExists} "$SMPROGRAMS\${PRODUCTNAME}.lnk"
      StrCpy $NinjaStartMenuShortcutExisted 1
    ${EndIf}

    CreateShortcut \
      "$SMPROGRAMS\${PRODUCTNAME}.lnk" \
      "$INSTDIR\${MAINBINARYNAME}.exe" \
      "" \
      "$INSTDIR\${MAINBINARYNAME}.exe" \
      0 \
      SW_SHOWNORMAL \
      "" \
      "${PRODUCTNAME}"
    !insertmacro SetLnkAppUserModelId "$SMPROGRAMS\${PRODUCTNAME}.lnk"

    ${If} $NinjaStartMenuShortcutExisted = 0
      ; SHCNE_CREATE (0x00000002), SHCNF_PATHW | SHCNF_FLUSHNOWAIT (0x3005)
      System::Call 'Shell32::SHChangeNotify(i 0x00000002, i 0x3005, w "$SMPROGRAMS\${PRODUCTNAME}.lnk", p 0)'
    ${Else}
      ; SHCNE_UPDATEITEM (0x00002000), SHCNF_PATHW | SHCNF_FLUSHNOWAIT (0x3005)
      System::Call 'Shell32::SHChangeNotify(i 0x00002000, i 0x3005, w "$SMPROGRAMS\${PRODUCTNAME}.lnk", p 0)'
    ${EndIf}
    ; SHCNE_UPDATEDIR (0x00001000), SHCNF_PATHW | SHCNF_FLUSHNOWAIT (0x3005)
    System::Call 'Shell32::SHChangeNotify(i 0x00001000, i 0x3005, w "$SMPROGRAMS", p 0)'
    ; SHCNE_ASSOCCHANGED (0x08000000), SHCNF_IDLIST | SHCNF_FLUSHNOWAIT (0x3000)
    System::Call 'Shell32::SHChangeNotify(i 0x08000000, i 0x3000, p 0, p 0)'

    ; Refresh existing Desktop shortcut metadata/icon cleanly on reinstall or self-update
    ; without creating an unwanted Desktop shortcut when the user opted out.
    ${If} ${FileExists} "$DESKTOP\${PRODUCTNAME}.lnk"
      !insertmacro IsShortcutTarget "$DESKTOP\${PRODUCTNAME}.lnk" "$INSTDIR\${MAINBINARYNAME}.exe"
      Pop $NinjaDesktopTargetMatches
      ${If} $NinjaDesktopTargetMatches = 1
        CreateShortcut \
          "$DESKTOP\${PRODUCTNAME}.lnk" \
          "$INSTDIR\${MAINBINARYNAME}.exe" \
          "" \
          "$INSTDIR\${MAINBINARYNAME}.exe" \
          0 \
          SW_SHOWNORMAL \
          "" \
          "${PRODUCTNAME}"
        !insertmacro SetLnkAppUserModelId "$DESKTOP\${PRODUCTNAME}.lnk"
      ${EndIf}
    ${EndIf}
  ${EndIf}
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  ${If} $UpdateMode <> 1
    SetShellVarContext current
    ; Flush Start Menu directory and shell associations so Windows 11 removes the entry immediately.
    System::Call 'Shell32::SHChangeNotify(i 0x00001000, i 0x3005, w "$SMPROGRAMS", p 0)'
    System::Call 'Shell32::SHChangeNotify(i 0x08000000, i 0x3000, p 0, p 0)'
  ${EndIf}
!macroend
