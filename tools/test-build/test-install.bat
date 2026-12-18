@echo off
setlocal EnableExtensions DisableDelayedExpansion
rem FasterMP test build: puts this folder's sixm.dll and sixm_host.dll in your mods folder,
rem keeping the ones there as *.release-backup. "test-install.bat undo" puts them back.
rem Usage: test-install.bat [undo] ["mods folder"]   (or drop the mods folder on this file)

set "HERE=%~dp0"
set "MODE=install"
if /i "%~1"=="undo" (set "MODE=undo" & shift)
set "MODS=%~1"
if not defined MODS if exist "%HERE%mods-folder.txt" set /p MODS=<"%HERE%mods-folder.txt"
if not defined MODS if exist "%LOCALAPPDATA%\larp\mods\sixm.dll" set "MODS=%LOCALAPPDATA%\larp\mods"
if not defined MODS (
  echo Where is your mods folder, the one with sixm.dll in it? Paste its path and press Enter.
  set /p MODS=Mods folder: 
)
if not defined MODS goto :nofolder
set "MODS=%MODS:"=%"
if "%MODS:~-1%"=="\" set "MODS=%MODS:~0,-1%"
if not exist "%MODS%\sixm.dll" goto :nofolder

tasklist /fi "imagename eq larp.exe" 2>nul | find /i "larp.exe" >nul && goto :running

if /i "%MODE%"=="undo" goto :undo

if not exist "%HERE%sixm.dll" (echo sixm.dll is missing next to this file: extract the whole zip first.& goto :fail)
if not exist "%HERE%sixm_host.dll" (echo sixm_host.dll is missing next to this file: extract the whole zip first.& goto :fail)
rem Keep the release only once: a second install must not back up a test build over it.
rem A file the release didn't have is marked, so undo takes the test one away again.
for %%F in (sixm.dll sixm_host.dll) do (
  if not exist "%MODS%\%%F.release-backup" if not exist "%MODS%\%%F.release-none" (
    if exist "%MODS%\%%F" (
      copy /y "%MODS%\%%F" "%MODS%\%%F.release-backup" >nul || (echo Couldn't back up %%F.& goto :fail)
    ) else (
      > "%MODS%\%%F.release-none" echo The release had no %%F here: test-install.bat undo removes the test one.
    )
  )
)
for %%F in (sixm.dll sixm_host.dll) do (
  copy /y "%HERE%%%F" "%MODS%\%%F" >nul || (echo Couldn't copy %%F. Is the game closed? & goto :fail)
)
> "%HERE%mods-folder.txt" echo %MODS%
echo.
echo Test build installed in %MODS%.
echo Start the game as usual: "TEST BUILD PR #..." shows at the bottom left while it runs.
echo It never updates itself. To go back to the release: test-install.bat undo
goto :done

:undo
if not exist "%MODS%\sixm.dll.release-backup" (
  echo No release backup in %MODS%: nothing to put back.
  echo Reinstall FasterMP with the launcher, or download sixm-mod-p11.zip from the latest release.
  goto :fail
)
for %%F in (sixm.dll sixm_host.dll) do (
  if exist "%MODS%\%%F.release-backup" (
    copy /y "%MODS%\%%F.release-backup" "%MODS%\%%F" >nul || (echo Couldn't put %%F back. Is the game closed? & goto :fail)
    del "%MODS%\%%F.release-backup"
  )
  if exist "%MODS%\%%F.release-none" (
    del "%MODS%\%%F" 2>nul
    if exist "%MODS%\%%F" (echo Couldn't remove the test %%F. Is the game closed? & goto :fail)
    del "%MODS%\%%F.release-none"
  )
)
echo.
echo The release is back in %MODS%. It updates itself to the newest release at the next start.
goto :done

:nofolder
echo That isn't a mods folder with sixm.dll in it. Install FasterMP first, then run this again
echo with your mods folder (for Larp-based runners usually bin\mods), or drop that folder on this file.
goto :fail
:running
echo Close the game first, then run this again.
goto :fail
:fail
echo.
pause
exit /b 1
:done
echo.
pause
exit /b 0
