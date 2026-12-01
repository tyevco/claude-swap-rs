; Hooks for the per-user NSIS installer (bundle.windows.nsis.installerHooks).
;
; The release bundles `cswap.exe` beside `cswap-tray.exe` in the install
; folder ($INSTDIR, %LOCALAPPDATA%\cswap by default). These hooks put that
; folder on the user's PATH after install and take it off after uninstall,
; so a terminal opened afterwards finds `cswap`.
;
; PowerShell edits HKCU\Environment\Path: NSIS strings are capped at 1024
; characters, which a long PATH exceeds, and a truncated write would lose
; entries. The value is read unexpanded and written back as REG_EXPAND_SZ so
; entries such as %USERPROFILE%\bin survive. The folder reaches PowerShell
; through an environment variable, so no quoting of the path is needed.
; The broadcast tells Explorer to re-read the environment for new terminals.

!macro CSWAP_EDIT_USER_PATH SCRIPT
  System::Call 'Kernel32::SetEnvironmentVariable(t "CSWAP_INSTDIR", t "$INSTDIR")'
  Push $0
  nsExec::Exec `powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -Command "$$d = $$env:CSWAP_INSTDIR.TrimEnd('\'); $$k = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment'); $$p = [string]$$k.GetValue('Path', '', 'DoNotExpandEnvironmentNames'); $$parts = @($$p -split ';' | Where-Object { $$_ }); ${SCRIPT}"`
  Pop $0 ; the exit code: a failed PATH edit does not fail the install
  Pop $0
  SendMessage 0xFFFF 0x1A 0 "STR:Environment" /TIMEOUT=5000
!macroend

!macro NSIS_HOOK_POSTINSTALL
  !insertmacro CSWAP_EDIT_USER_PATH "if ($$parts -notcontains $$d) { $$k.SetValue('Path', (($$parts + $$d) -join ';'), 'ExpandString') }"
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  !insertmacro CSWAP_EDIT_USER_PATH "$$rest = @($$parts | Where-Object { $$_ -ne $$d }); if ($$rest.Count -ne $$parts.Count) { $$k.SetValue('Path', ($$rest -join ';'), 'ExpandString') }"
!macroend
