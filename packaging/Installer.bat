@echo off
chcp 65001 >nul
set "DIR=%~dp0"
echo Installation de MediaDownloader...
if exist "%DIR%mediadownloader.xpi" (
  "%DIR%mediadownloader.exe" install --xpi "%DIR%mediadownloader.xpi"
) else (
  "%DIR%mediadownloader.exe" install
)
if errorlevel 1 (
  echo.
  echo Echec de l'installation. Verifiez que mediadownloader.exe est dans le meme dossier que ce script.
  pause
  exit /b 1
)
echo.
echo Ne deplacez pas ce dossier ensuite ; sinon relancez Installer.bat.
pause
