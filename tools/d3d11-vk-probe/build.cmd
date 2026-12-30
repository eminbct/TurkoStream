@echo off
setlocal
set "PATH=%ProgramFiles(x86)%\Microsoft Visual Studio\Installer;%PATH%"
call "%ProgramFiles(x86)%\Microsoft Visual Studio\2022\BuildTools\VC\Auxiliary\Build\vcvars64.bat" 10.0.26100.0 -vcvars_ver=14.44
if errorlevel 1 exit /b 1
cd /d "%~dp0"
cl /nologo /std:c++17 /W4 /WX /O2 /EHsc /MT probe.cpp d3d11.lib dxgi.lib /Fe:probe.exe
