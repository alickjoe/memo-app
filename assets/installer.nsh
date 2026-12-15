!include "LogicLib.nsh"

; The Rust backend bundles its ONNX models — nothing to install at setup time.
!macro customInstall
!macroend

!macro customUnInstall
  ; Remove the PyTorch runtime that pre-Rust versions installed under %LOCALAPPDATA%\Memo\python.
  ; Only on manual uninstall, NOT during silent upgrades.
  IfSilent skipPythonCleanup
  ReadEnvStr $0 "LOCALAPPDATA"
  RMDir /r "$0\Memo\python"
  skipPythonCleanup:
!macroend
