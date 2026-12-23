; Installer of Salamander RS for the current user; run by build-windows.sh.
;
; /UPDATE  used by the program to update itself (src/update.rs): asks nothing, waits for the
;          program to end and starts it again when done
Unicode true
SetCompressor /SOLID lzma
!include MUI2.nsh
!include LogicLib.nsh
!include WinVer.nsh
!include x64.nsh
!include FileFunc.nsh
!include Sections.nsh
!include "${BUILD}/files.nsh"

!define UNINSTALL_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\Salamander RS"
!define MENU_KEY "Software\Classes\Directory\shell\SalamanderRS"
!define BACKGROUND_KEY "Software\Classes\Directory\Background\shell\SalamanderRS"

Name "Salamander RS ${VERSION}"
OutFile "${OUTPUT}"
InstallDir "$LOCALAPPDATA\Programs\Salamander RS"
InstallDirRegKey HKCU "${UNINSTALL_KEY}" "InstallLocation"
RequestExecutionLevel user
ManifestDPIAware true

!define MUI_ICON "${BUILD}/salamander-rs.ico"
!define MUI_UNICON "${BUILD}/salamander-rs.ico"
!define MUI_FINISHPAGE_RUN "$INSTDIR\bin\salamander-rs.exe"
!define MUI_PAGE_CUSTOMFUNCTION_PRE SkipInUpdate
!insertmacro MUI_PAGE_DIRECTORY
!define MUI_PAGE_CUSTOMFUNCTION_PRE SkipInUpdate
!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_INSTFILES
!define MUI_PAGE_CUSTOMFUNCTION_PRE SkipInUpdate
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "Czech"

VIProductVersion "${VERSION}.0"
VIAddVersionKey /LANG=${LANG_CZECH} "ProductName" "Salamander RS"
VIAddVersionKey /LANG=${LANG_CZECH} "FileDescription" "Instalátor Salamander RS"
VIAddVersionKey /LANG=${LANG_CZECH} "FileVersion" "${VERSION}"
VIAddVersionKey /LANG=${LANG_CZECH} "ProductVersion" "${VERSION}"
VIAddVersionKey /LANG=${LANG_CZECH} "LegalCopyright" "GPL-3.0-or-later"

Var Updating

Function SkipInUpdate
    ${If} $Updating == 1
        Abort
    ${EndIf}
FunctionEnd

; A running program cannot be overwritten.
!macro RequireClosed
    ${If} ${FileExists} "$INSTDIR\bin\salamander-rs.exe"
        StrCpy $2 0
        ${Do}
            ClearErrors
            FileOpen $0 "$INSTDIR\bin\salamander-rs.exe" a
            ${IfNot} ${Errors}
                FileClose $0
                ${Break}
            ${EndIf}
            ; The program that started the update is just ending.
            ${If} $Updating == 1
            ${AndIf} $2 < 60
                IntOp $2 $2 + 1
                Sleep 250
                ${Continue}
            ${EndIf}
            MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "Salamander RS je spuštěný. Zavřete ho a zkuste to znovu." /SD IDCANCEL IDRETRY +2
            Abort
        ${Loop}
    ${EndIf}
!macroend

Section "Salamander RS" SectionProgram
    SectionIn RO
    !insertmacro RequireClosed
    ; Files of an older version that this one no longer has.
    ReadRegStr $1 HKCU "${UNINSTALL_KEY}" "InstallLocation"
    ${If} $1 != ""
    ${AndIf} ${FileExists} "$1\uninstall.exe"
        ExecWait '"$1\uninstall.exe" /S _?=$1'
    ${EndIf}

    !insertmacro InstallFiles
    SetOutPath "$INSTDIR"
    WriteUninstaller "$INSTDIR\uninstall.exe"
    CreateShortcut "$SMPROGRAMS\Salamander RS.lnk" "$INSTDIR\bin\salamander-rs.exe"

    WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayName" "Salamander RS"
    WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayVersion" "${VERSION}"
    WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayIcon" "$INSTDIR\bin\salamander-rs.exe"
    WriteRegStr HKCU "${UNINSTALL_KEY}" "Publisher" "Salamander RS contributors"
    WriteRegStr HKCU "${UNINSTALL_KEY}" "URLInfoAbout" "https://github.com/tondakrap-cmd/SalamanderRS"
    WriteRegStr HKCU "${UNINSTALL_KEY}" "InstallLocation" "$INSTDIR"
    WriteRegStr HKCU "${UNINSTALL_KEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
    WriteRegStr HKCU "${UNINSTALL_KEY}" "QuietUninstallString" '"$INSTDIR\uninstall.exe" /S'
    WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoModify" 1
    WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoRepair" 1
    ${GetSize} "$INSTDIR" "/S=0K" $0 $1 $2
    IntFmt $0 "0x%08X" $0
    WriteRegDWORD HKCU "${UNINSTALL_KEY}" "EstimatedSize" "$0"
SectionEnd

Section "Ikona na ploše" SectionDesktop
    SetOutPath "$INSTDIR"
    CreateShortcut "$DESKTOP\Salamander RS.lnk" "$INSTDIR\bin\salamander-rs.exe"
SectionEnd

Section "Otevřít v Salamanderu (nabídka složek)" SectionMenu
    WriteRegStr HKCU "${MENU_KEY}" "" "Otevřít v Salamander RS"
    WriteRegStr HKCU "${MENU_KEY}" "Icon" "$INSTDIR\bin\salamander-rs.exe"
    WriteRegStr HKCU "${MENU_KEY}\command" "" '"$INSTDIR\bin\salamander-rs.exe" "%V"'
    WriteRegStr HKCU "${BACKGROUND_KEY}" "" "Otevřít v Salamander RS"
    WriteRegStr HKCU "${BACKGROUND_KEY}" "Icon" "$INSTDIR\bin\salamander-rs.exe"
    WriteRegStr HKCU "${BACKGROUND_KEY}\command" "" '"$INSTDIR\bin\salamander-rs.exe" "%V"'
SectionEnd

Function .onInit
    ${IfNot} ${RunningX64}
    ${OrIfNot} ${AtLeastWin10}
        MessageBox MB_ICONSTOP "Salamander RS potřebuje 64bitové Windows 10 nebo novější." /SD IDOK
        Abort
    ${EndIf}

    ${GetParameters} $0
    ClearErrors
    ${GetOptions} $0 "/UPDATE" $1
    ${IfNot} ${Errors}
        StrCpy $Updating 1
        SetAutoClose true
    ${EndIf}

    ; A newer version does not bring back what the user did not want or has removed.
    ReadRegStr $0 HKCU "${UNINSTALL_KEY}" "InstallLocation"
    ${If} $0 != ""
        ${IfNot} ${FileExists} "$DESKTOP\Salamander RS.lnk"
            !insertmacro UnselectSection ${SectionDesktop}
        ${EndIf}
        ReadRegStr $1 HKCU "${MENU_KEY}" "Icon"
        ${If} $1 == ""
            !insertmacro UnselectSection ${SectionMenu}
        ${EndIf}
    ${EndIf}
FunctionEnd

Function .onInstSuccess
    ${If} $Updating == 1
        Exec '"$INSTDIR\bin\salamander-rs.exe"'
    ${EndIf}
FunctionEnd

Section "Uninstall"
    !insertmacro RequireClosed
    !insertmacro RemoveFiles
    Delete "$INSTDIR\uninstall.exe"
    RMDir "$INSTDIR"
    Delete "$SMPROGRAMS\Salamander RS.lnk"
    Delete "$DESKTOP\Salamander RS.lnk"
    DeleteRegKey HKCU "${MENU_KEY}"
    DeleteRegKey HKCU "${BACKGROUND_KEY}"
    DeleteRegKey HKCU "${UNINSTALL_KEY}"
SectionEnd
