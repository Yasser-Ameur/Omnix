; The omnix:// scheme, for the current user (installMode
; currentUser), opening each link with the app's own exe (src/deeplink.rs
; reads it from argv). The uninstaller removes the key.

!macro NSIS_HOOK_POSTINSTALL
  WriteRegStr HKCU "Software\Classes\omnix" "" "URL:Omnix"
  WriteRegStr HKCU "Software\Classes\omnix" "URL Protocol" ""
  WriteRegStr HKCU "Software\Classes\omnix\DefaultIcon" "" "$INSTDIR\${MAINBINARYNAME}.exe,0"
  WriteRegStr HKCU "Software\Classes\omnix\shell\open\command" "" '"$INSTDIR\${MAINBINARYNAME}.exe" "%1"'
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  DeleteRegKey HKCU "Software\Classes\omnix"
!macroend
