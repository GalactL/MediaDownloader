@echo off
chcp 65001 >nul
set "DIR=%~dp0"
echo Desinstallation de MediaDownloader...
"%DIR%mediadownloader.exe" uninstall
if errorlevel 1 (
  echo.
  echo Echec de la desinstallation. Verifiez que mediadownloader.exe est dans le meme dossier que ce script.
  pause
  exit /b 1
)
echo.
echo MediaDownloader retire. Il reste a :
echo   1. Supprimer l'extension dans Firefox : ouvrez about:addons, puis Extensions, MediaDownloader, Supprimer.
echo   2. Supprimer ce dossier.
pause
