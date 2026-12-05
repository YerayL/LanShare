@echo off
chcp 65001 >nul 2>nul
setlocal enabledelayedexpansion
title LanShare - LAN File Share
cd /d "%~dp0"

set "PY="
set "VFILE=%TEMP%\lanshare_pyver.txt"

rem ---- 0) 允许手动指定解释器 ----
if defined LANSHARE_PYTHON (
  if exist "%LANSHARE_PYTHON%" set "PY=%LANSHARE_PYTHON%"
)

rem ---- 1) PATH 里的 python / python3，用实际运行来验证 ----
if not defined PY call :probe python
if not defined PY call :probe python3
if not defined PY (
  py -3 -V >nul 2>nul && set "PY=py -3"
)

rem ---- 2) 常见安装目录 ----
if not defined PY (
  for /d %%D in ("%LOCALAPPDATA%\Programs\Python\Python3*") do call :probe "%%~D\python.exe"
)
if not defined PY (
  for /d %%D in ("%ProgramFiles%\Python3*") do call :probe "%%~D\python.exe"
)
rem uv 安装的 Python
if not defined PY (
  for /d %%D in ("%APPDATA%\uv\python\cpython-3*") do call :probe "%%~D\python.exe"
)
rem conda 环境
if not defined PY (
  for /d %%D in ("%USERPROFILE%\.conda\envs\*") do call :probe "%%~D\python.exe"
)
if not defined PY (
  for /d %%D in ("%USERPROFILE%\miniconda3\envs\*") do call :probe "%%~D\python.exe"
)
if not defined PY (
  for /d %%D in ("%USERPROFILE%\anaconda3\envs\*") do call :probe "%%~D\python.exe"
)

if not defined PY goto :nopython

del "%VFILE%" >nul 2>nul
%PY% "%~dp0lan_share.py" %*
set "CODE=%ERRORLEVEL%"
echo.
if not "%CODE%"=="0" echo [exit code %CODE%]
pause
exit /b %CODE%

:probe
rem 试运行一次，输出必须以 "Python 3" 开头才认
if defined PY exit /b
"%~1" -V >"%VFILE%" 2>nul
if errorlevel 1 exit /b
set "V="
set /p V=<"%VFILE%"
if "!V:~0,8!"=="Python 3" set "PY=%~1"
exit /b

:nopython
echo.
echo  [ERROR] 没有找到 Python 3（需要 3.8 或更高版本）。
echo.
echo  解决办法（任选其一）：
echo    1. 安装 Python：https://www.python.org/downloads/
echo       安装时务必勾选 "Add python.exe to PATH"。
echo    2. 如果已经装了但没在 PATH 里，可以手动指定解释器，例如：
echo       set LANSHARE_PYTHON=C:\Python312\python.exe
echo       然后再双击本文件。
echo.
pause
exit /b 1