@echo off
rem Freefall (the Start menu entry): start the bundled brain in its own window
rem unless one already answers, then ask for tasks and run each one with the
rem Windows client in its default mode, dry-run: nothing is clicked or typed.
rem No program of its own: cmd.exe runs this, and the bundled Python
rem (python.exe -I -B) runs the brain and the prompt loop (avoiding cmd.exe's
rem 1023-character set /p console limit, public #1292 / #1326 / #1066).
setlocal EnableExtensions DisableDelayedExpansion
set "ERRORLEVEL="
title Freefall
set "HERE=%~dp0"
set "CLIENT=%HERE%bin\freefall-windows.exe"
set "PYTHON=%HERE%brain\python\python.exe"

echo Windows preview: Freefall plans each task and shows what it would do.
echo It does not click or type yet.
echo.

rem Is a brain answering? --fake: fake backends, so the check installs no
rem input hooks and captures nothing from the screen; without --text it only
rem connects, and exits 0 when the brain answers.
"%CLIENT%" --fake >nul 2>&1
set "CODE=%errorlevel%"
if "%CODE%"=="0" goto ready
rem 1073751882, -1073740760 (0xC0000428 STATUS_INVALID_IMAGE_HASH) and 4551
rem (ERROR_SYSTEM_INTEGRITY_POLICY_VIOLATION): Smart App Control / WDAC (#1826).
if "%CODE%"=="1073751882" goto smart_app_control
if "%CODE%"=="-1073740760" goto smart_app_control
if "%CODE%"=="4551" goto smart_app_control
rem No brain answers: start one when its launcher and bundled Python are
rem present (the prompt loop also requires the bundled Python at :ready).
set "MISSING=%HERE%freefall-brain.cmd"
if not exist "%MISSING%" goto missing
set "MISSING=%PYTHON%"
if not exist "%MISSING%" goto missing
rem Exit 1 also means a program holds the brain's port but does not answer
rem as a brain this client can use (another program, or a brain that fails
rem the check or closes the session). Ask the bundled Python whether the
rem brain's address can be bound before starting a second brain (#1869).
"%MISSING%" -I -B -c "import errno, socket, sys; a = ('127.0.0.1', 8765); exec('try:\n socket.socket().bind(a)\nexcept OSError as e:\n sys.exit(e.errno not in (errno.EADDRINUSE, errno.EACCES))'); sys.exit(1)" >nul 2>&1
set "HELD=%errorlevel%"
if "%HELD%"=="0" goto port_taken
echo Starting the Freefall brain in its own window...
start "Freefall brain" /min "%HERE%freefall-brain.cmd"
for /l %%i in (1,1,60) do (
  timeout /t 1 /nobreak >nul
  "%CLIENT%" --fake >nul 2>&1 && goto ready
)
echo The brain did not answer within a minute. Open the "Freefall brain"
echo window on the taskbar to see why.
goto stop

:port_taken
echo Freefall cannot start its brain: port 8765, the brain's port, is held
echo by something that does not answer as a brain this Freefall can use,
echo or Windows reserves it. It may be another program or a Freefall brain
echo left from before. Close it, then start Freefall again. To find it, run
echo   netstat -ano ^| findstr :8765
echo in a terminal: the last number is its process ID in Task Manager. If
echo nothing is listed, see whether Windows reserves the port:
echo   netsh interface ipv4 show excludedportrange protocol=tcp
goto stop

:smart_app_control
echo Freefall cannot start: Windows Application Control / Smart App Control
echo blocked this unsigned preview executable (exit code %CODE%):
echo   "%CLIENT%"
echo Reinstalling Freefall will not fix this, and Smart App Control has no
echo per-app override.
echo Check Event Viewer ^> Applications and Services Logs ^> Microsoft ^>
echo Windows ^> CodeIntegrity ^> Operational (Events 3077 / 3033).
goto stop

:missing
echo Freefall cannot start: this file is missing:
echo   "%MISSING%"
echo Reinstall Freefall to put it back.
goto stop

:stop
echo.
pause
exit /b 1

:ready
set "MISSING=%PYTHON%"
if not exist "%MISSING%" goto missing
echo Freefall is ready. Esc twice stops a task.
echo The brain keeps running in its own window; close that window to stop it.
echo.

"%PYTHON%" -I -B -X utf8 -m freefall.windows_launcher "%CLIENT%"
exit /b %errorlevel%
