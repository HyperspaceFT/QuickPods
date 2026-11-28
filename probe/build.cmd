@echo off
rem Builds bin\quickpods-probe.exe with the C# compiler that ships with
rem .NET Framework 4.x (part of Windows), so no SDK has to be installed.
setlocal
set "CSC=%WINDIR%\Microsoft.NET\Framework64\v4.0.30319\csc.exe"
if not exist "%CSC%" set "CSC=%WINDIR%\Microsoft.NET\Framework\v4.0.30319\csc.exe"
if not exist "%CSC%" (
    echo csc.exe from .NET Framework 4.x was not found.
    exit /b 1
)
if not exist "%~dp0bin" mkdir "%~dp0bin"
"%CSC%" /nologo /optimize+ /target:exe /platform:anycpu /out:"%~dp0bin\quickpods-probe.exe" "%~dp0probe.cs"
