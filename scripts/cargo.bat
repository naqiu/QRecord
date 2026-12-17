@echo off
setlocal
rem Convenience wrapper for `cargo` on Windows.
rem
rem On the original development machine a portable MSVC wrapper exists; use it
rem when present. Otherwise locate fxc.exe in a standard Windows SDK install so
rem GPUI's Direct3D 11 renderer build script can compile its HLSL shaders, then
rem run cargo normally.
if exist "C:\Portable\nano-windows-x64-portable\toolchain\cargo-msvc.bat" (
  set "FXC=C:\Portable\nano-windows-x64-portable\toolchain\wsdk\c\bin\10.0.26100.0\x64\fxc.exe"
  if exist "%FXC%" set "GPUI_FXC_PATH=%FXC%"
  call "C:\Portable\nano-windows-x64-portable\toolchain\cargo-msvc.bat" %*
  exit /b %ERRORLEVEL%
)
if not defined GPUI_FXC_PATH (
  for /d %%D in ("%ProgramFiles(x86)%\Windows Kits\10\bin\10.*") do (
    if exist "%%~fD\x64\fxc.exe" set "GPUI_FXC_PATH=%%~fD\x64\fxc.exe"
  )
)
cargo %*
exit /b %ERRORLEVEL%
