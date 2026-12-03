!macro NSIS_HOOK_PREINSTALL
  ; Gracefully stop any running RemoteDesktopSystemHelper service so installer can update binaries cleanly
  nsExec::ExecToLog '"$SYSDIR\sc.exe" stop RemoteDesktopSystemHelper'
  Sleep 800
!macroend

!macro NSIS_HOOK_POSTINSTALL
  ; For per-machine (Administrator) installs, automatically install/sync and start the LocalSystem service
  ; so Windows Lock Screen / Login Password entry, UAC prompts, and Ctrl+Alt+Del work out-of-the-box.
  ; For per-user (standard) installs, --install-service-if-elevated exits quietly without UAC.
  IfFileExists "$INSTDIR\rd-desktop.exe" 0 +3
    nsExec::ExecToLog '"$INSTDIR\rd-desktop.exe" --install-service-if-elevated'
    Goto +3
  IfFileExists "$INSTDIR\RemoteDesktop.exe" 0 +2
    nsExec::ExecToLog '"$INSTDIR\RemoteDesktop.exe" --install-service-if-elevated'
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  ; Cleanly stop and remove the RemoteDesktopSystemHelper service on uninstall
  IfFileExists "$INSTDIR\rd-desktop.exe" 0 +3
    nsExec::ExecToLog '"$INSTDIR\rd-desktop.exe" --uninstall-service-if-elevated'
    Goto +6
  IfFileExists "$INSTDIR\RemoteDesktop.exe" 0 +3
    nsExec::ExecToLog '"$INSTDIR\RemoteDesktop.exe" --uninstall-service-if-elevated'
    Goto +3
  nsExec::ExecToLog '"$SYSDIR\sc.exe" stop RemoteDesktopSystemHelper'
  nsExec::ExecToLog '"$SYSDIR\sc.exe" delete RemoteDesktopSystemHelper'
!macroend
