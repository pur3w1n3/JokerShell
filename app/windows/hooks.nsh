; JokerShell NSIS 安装钩子：
; 仅当目标安装目录 ($INSTDIR) 下存在正在运行的 JokerShell 进程时才结束它，
; 避免按进程名误杀系统上其他名为 app.exe 的无关程序，同时保留用户 data/ 数据目录。
!macro NSIS_HOOK_PREINSTALL
  nsExec::ExecToStack `powershell -NoProfile -NonInteractive -WindowStyle Hidden -Command "$$t = [System.IO.Path]::GetFullPath('$INSTDIR\app.exe'); Get-Process -Name app -ErrorAction SilentlyContinue | Where-Object { $$_.Path -and ([System.IO.Path]::GetFullPath($$_.Path) -ieq $$t) } | Stop-Process -Force"`
  Pop $0
  Pop $1
  Sleep 300
!macroend
