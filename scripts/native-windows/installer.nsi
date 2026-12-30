Unicode true
ManifestDPIAware true
RequestExecutionLevel user
Name "Refract"
OutFile "$%REFRACT_SETUP_OUTPUT%"
InstallDir "$LOCALAPPDATA\Programs\Refract"
Icon "..\..\resources\logo.ico"
UninstallIcon "..\..\resources\logo.ico"
VIProductVersion "$%REFRACT_SETUP_FILE_VERSION%"
VIAddVersionKey "FileDescription" "Refract Setup"
VIAddVersionKey "ProductName" "Refract"
VIAddVersionKey "ProductVersion" "$%REFRACT_SETUP_VERSION%"
VIAddVersionKey "FileVersion" "$%REFRACT_SETUP_FILE_VERSION%"
VIAddVersionKey "LegalCopyright" "Refract contributors"

!include "LogicLib.nsh"
!include "FileFunc.nsh"
!include "StrFunc.nsh"
${StrStr}
${UnStrStr}

!define APP_GUID "7875f539-aa80-5cd7-83ce-537e5c3f3b8e"
!define INSTALL_KEY "Software\${APP_GUID}"
!define UNINSTALL_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_GUID}"
!define UNINSTALLER "Uninstall Refract.exe"
!define MARKER "refract-native-installed"

Var Arguments
Var RegisteredPath

AutoCloseWindow true
Page directory SkipDirectoryDuringUpdate
Page instfiles
UninstPage uninstConfirm
UninstPage instfiles

!macro Fail message code
  DetailPrint "${message}"
  IfSilent +2 0
  MessageBox MB_OK|MB_ICONEXCLAMATION "${message}"
  SetErrorLevel ${code}
  Quit
!macroend

!macro CheckRunning find phase
  StrCpy $R2 0
  retry_${phase}:
    nsExec::ExecToStack /TIMEOUT=10000 '"$SYSDIR\tasklist.exe" /NH /FO CSV /FI "IMAGENAME eq Refract.exe"'
    Pop $R0
    Pop $R1
    ${If} $R0 != 0
      !insertmacro Fail "Could not check whether Refract is running." 2
    ${EndIf}
    ${${find}} $R0 $R1 '"Refract.exe"'
    ${If} $R0 != ""
      ${GetOptions} $Arguments "--updated" $R0
      ${IfNot} ${Errors}
      ${AndIf} $R2 < 60
        Sleep 500
        IntOp $R2 $R2 + 1
        Goto retry_${phase}
      ${EndIf}
      !insertmacro Fail "Close Refract before installing or uninstalling." 2
    ${EndIf}
!macroend

; The kernel retains the mutex until this setup process exits. The legacy
; uninstaller uses its own name so that the migration can invoke it.
!macro AcquireSetupLock
  System::Call 'Kernel32::CreateMutexW(p 0, i 1, w "Local\RefractSetup-${APP_GUID}") p.r0 ?e'
  Pop $1
  ${If} $0 == 0
  ${OrIf} $1 == 183
    !insertmacro Fail "Another Refract setup is running. Close it and try again." 2
  ${EndIf}
!macroend

; Resolve a full path even when a fresh installation has no directory yet.
!macro NormalizePath path
  System::Call 'Kernel32::GetFullPathNameW(w "${path}", i ${NSIS_MAX_STRLEN}, w .r0, p 0) i.r1'
  ${If} $1 == 0
  ${OrIf} $1 >= ${NSIS_MAX_STRLEN}
    !insertmacro Fail "Could not verify the Refract installation path." 2
  ${EndIf}
  StrCpy ${path} $0
!macroend

Function SkipDirectoryDuringUpdate
  ${GetOptions} $Arguments "--updated" $R0
  ${IfNot} ${Errors}
    Abort
  ${EndIf}
FunctionEnd

Function .onInit
  !insertmacro AcquireSetupLock
  SetRegView 64
  SetShellVarContext current
  ${GetParameters} $Arguments
  ReadRegStr $RegisteredPath HKCU "${INSTALL_KEY}" "InstallLocation"
  ${If} $RegisteredPath != ""
    ; A /D override for an existing installation is checked in the section.
    ${If} $INSTDIR == "$LOCALAPPDATA\Programs\Refract"
      StrCpy $INSTDIR $RegisteredPath
    ${EndIf}
  ${EndIf}
FunctionEnd

Function un.onInit
  !insertmacro AcquireSetupLock
  SetRegView 64
  SetShellVarContext current
  ${GetParameters} $Arguments
FunctionEnd

Section "Install"
  !insertmacro CheckRunning StrStr beforeSetup
  !insertmacro NormalizePath $INSTDIR
  ${If} $RegisteredPath != ""
    !insertmacro NormalizePath $RegisteredPath
    ${If} $INSTDIR != $RegisteredPath
      !insertmacro Fail "Use the existing Refract installation folder to upgrade." 2
    ${EndIf}
  ${ElseIf} ${FileExists} "$INSTDIR"
    ClearErrors
    FindFirst $R0 $R1 "$INSTDIR\*"
    ${If} ${Errors}
      !insertmacro Fail "Could not read the Refract installation path." 2
    ${EndIf}
    ${While} $R1 != ""
      ${If} $R1 != "."
      ${AndIf} $R1 != ".."
        FindClose $R0
        !insertmacro Fail "The destination already contains files. Choose an empty folder." 2
      ${EndIf}
      FindNext $R0 $R1
    ${EndWhile}
    FindClose $R0
  ${EndIf}

  InitPluginsDir
  DetailPrint "Setting up TinyTeX and SyncTeX (internet access required)..."
  File /oname=$PLUGINSDIR\refract-install-dependencies.exe "$%REFRACT_SETUP_HELPER%"
  nsExec::ExecToLog '"$PLUGINSDIR\refract-install-dependencies.exe"'
  Pop $R0
  ${If} $R0 != 0
    !insertmacro Fail "TeX setup failed. Check %LOCALAPPDATA%\Refract\dependencies\setup-error.log and rerun the installer with internet access." 3
  ${EndIf}

  ; Dependency setup can take long enough for the editor to be reopened.
  !insertmacro CheckRunning StrStr afterSetup

  ; Let the previous uninstaller remove a legacy payload after dependency setup succeeds.
  ${If} $RegisteredPath != ""
  ${AndIfNot} ${FileExists} "$INSTDIR\${MARKER}"
    System::Call 'Kernel32::CopyFileW(w "$INSTDIR\${UNINSTALLER}", w "$PLUGINSDIR\old-uninstaller.exe", i 0) i.r0'
    ${If} $0 == 0
      !insertmacro Fail "Could not copy the previous Refract uninstaller." 2
    ${EndIf}
    ClearErrors
    ExecWait '"$PLUGINSDIR\old-uninstaller.exe" /S /KEEP_APP_DATA /currentuser --keep-shortcuts --updated _?=$INSTDIR' $R0
    ${If} ${Errors}
    ${OrIf} $R0 != 0
      !insertmacro Fail "Could not remove the previous Refract installation." 2
    ${EndIf}
  ${EndIf}

  ClearErrors
  SetOutPath "$INSTDIR"
  File /oname=Refract.exe "$%REFRACT_SETUP_APP%"
  File "..\..\resources\bloodtex\bloodtex-refract.exe"
  File "..\..\resources\bloodtex\BloodTex-MIT.txt"
  File "..\..\resources\bloodtex\BloodTex-OFL.txt"
  File "..\..\LICENSE"
  File "..\..\resources\fonts\Inter-OFL.txt"
  File "..\..\native\licenses\KaTeX-OFL.txt"
  File "..\..\native\licenses\Tree-sitter-MIT.txt"
  File "..\..\native\licenses\THIRD-PARTY-NOTICES.txt"
  WriteUninstaller "$INSTDIR\${UNINSTALLER}"
  ${If} ${Errors}
    !insertmacro Fail "Could not replace the Refract application files. Close Refract and retry." 2
  ${EndIf}
  File /oname=${MARKER} "$%REFRACT_SETUP_MARKER%"
  ${If} ${Errors}
    !insertmacro Fail "Could not write the installed Refract version." 2
  ${EndIf}
  ${If} $RegisteredPath == ""
    CreateShortCut "$SMPROGRAMS\Refract.lnk" "$INSTDIR\Refract.exe"
    CreateShortCut "$DESKTOP\Refract.lnk" "$INSTDIR\Refract.exe"
  ${EndIf}
  WriteRegStr HKCU "${INSTALL_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${INSTALL_KEY}" "KeepShortcuts" "true"
  WriteRegStr HKCU "${INSTALL_KEY}" "ShortcutName" "Refract"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayName" "Refract"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayVersion" "$%REFRACT_SETUP_VERSION%"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayIcon" "$INSTDIR\Refract.exe"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "UninstallString" '"$INSTDIR\${UNINSTALLER}"'
  WriteRegStr HKCU "${UNINSTALL_KEY}" "QuietUninstallString" '"$INSTDIR\${UNINSTALLER}" /S'
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoRepair" 1
  ${If} ${Errors}
    !insertmacro Fail "Could not install Refract. Check the installation folder and retry." 2
  ${EndIf}

  ${GetOptions} $Arguments "--force-run" $R0
  ${IfNot} ${Silent}
  ${OrIfNot} ${Errors}
    Exec '"$INSTDIR\Refract.exe"'
  ${EndIf}
SectionEnd

Section "Uninstall"
  !insertmacro CheckRunning UnStrStr uninstall
  ${GetOptions} $Arguments "--delete-app-data" $R0
  ${IfNot} ${Errors}
    !insertmacro Fail "Refract Setup preserves projects, preferences, and TeX dependencies." 2
  ${EndIf}
  ReadRegStr $RegisteredPath HKCU "${INSTALL_KEY}" "InstallLocation"
  !insertmacro NormalizePath $INSTDIR
  ${If} $INSTDIR != $RegisteredPath
  ${OrIfNot} ${FileExists} "$INSTDIR\${MARKER}"
    !insertmacro Fail "Could not verify the installed Refract application." 2
  ${EndIf}

  SetOutPath "$TEMP"
  ClearErrors
  Delete "$INSTDIR\Refract.exe"
  Delete "$INSTDIR\bloodtex-refract.exe"
  Delete "$INSTDIR\BloodTex-MIT.txt"
  Delete "$INSTDIR\BloodTex-OFL.txt"
  Delete "$INSTDIR\LICENSE"
  Delete "$INSTDIR\Inter-OFL.txt"
  Delete "$INSTDIR\KaTeX-OFL.txt"
  Delete "$INSTDIR\Tree-sitter-MIT.txt"
  Delete "$INSTDIR\THIRD-PARTY-NOTICES.txt"
  Delete "$INSTDIR\uninstallerIcon.ico"
  Delete "$INSTDIR\${UNINSTALLER}"
  ${If} ${Errors}
    !insertmacro Fail "Could not remove Refract. Close it and run the uninstaller again." 2
  ${EndIf}
  Delete "$INSTDIR\${MARKER}"
  ${If} ${Errors}
    !insertmacro Fail "Could not remove the Refract installation marker." 2
  ${EndIf}
  Delete "$SMPROGRAMS\Refract.lnk"
  Delete "$DESKTOP\Refract.lnk"
  DeleteRegKey HKCU "${UNINSTALL_KEY}"
  DeleteRegKey HKCU "${INSTALL_KEY}"
  RMDir "$INSTDIR"
SectionEnd
