; agysync NSIS clean-uninstall hooks
; Guarantee: NEVER deletes %USERPROFILE%\.gemini or any Antigravity user memory.

!macro NSIS_HOOK_PREUNINSTALL
  ; 1. Always stop any active tray or detached background upload worker cleanly
  nsExec::ExecToLog 'taskkill /F /IM agysync-gui.exe'
  nsExec::ExecToLog 'taskkill /F /IM agysync-cli.exe'

  ; 2. Only wipe hooks, skill, autostart, and OS keyring token on a genuine uninstall
  ;    (NEVER during an in-place upgrade where Tauri runs the uninstaller with /UPDATE)
  ${If} $UpdateMode <> 1
    IfFileExists "$INSTDIR\agysync-cli.exe" 0 +2
      nsExec::ExecToLog '"$INSTDIR\agysync-cli.exe" uninstall-cleanup'

    DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "agysync"
  ${EndIf}
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  ; 3. Optionally clean agysync's own cache directory (~/.agysync) on real uninstall — NEVER touches ~/.gemini
  ${If} $UpdateMode <> 1
    IfSilent skip_agysync_cache_cleanup
    IfFileExists "$PROFILE\.agysync\*.*" 0 skip_agysync_cache_cleanup
      MessageBox MB_YESNO|MB_ICONQUESTION \
        "¿Deseas eliminar también la caché y el Vault local de agysync ($PROFILE\.agysync)?$\r$\n$\r$\nTu memoria local de Antigravity en $PROFILE\.gemini permanecerá intacta." \
        IDNO skip_agysync_cache_cleanup
      RMDir /r "$PROFILE\.agysync"
    skip_agysync_cache_cleanup:
  ${EndIf}
!macroend
