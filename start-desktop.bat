@echo off
setlocal
cd /d "%~dp0"

where pnpm >nul 2>nul
if errorlevel 1 (
  echo [reader3] pnpm not found in PATH. Please install pnpm first.
  pause
  exit /b 1
)

if not exist "desktop\node_modules" (
  echo [reader3] Installing desktop dependencies...
  call pnpm --dir desktop install
  if errorlevel 1 (
    echo [reader3] pnpm install failed.
    pause
    exit /b 1
  )
)

echo [reader3] Starting desktop app...
call pnpm --dir desktop run tauri dev
if errorlevel 1 (
  echo [reader3] Desktop app exited with an error.
  pause
)

endlocal
