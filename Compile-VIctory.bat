@echo off
setlocal EnableExtensions DisableDelayedExpansion
set "REPO=E:\GTA6PC\MyBoringGame"
set "CARGO_TARGET_DIR=%REPO%\target"
set "OUTPUT=%REPO%\target\release\victory.exe"
set "DEST=E:\GTA6PC\victory-3d-rtx-pareto-residency.exe"

if not exist "%REPO%\Cargo.toml" (
    echo ERROR: Rust workspace not found: "%REPO%"
    goto :failed
)
if not exist "%REPO%\Cargo.lock" (
    echo ERROR: Cargo.lock not found.
    goto :failed
)
if exist "%USERPROFILE%\.cargo\bin\cargo.exe" set "PATH=%USERPROFILE%\.cargo\bin;%PATH%"
where cargo >nul 2>&1
if errorlevel 1 (
    echo ERROR: Cargo not found. Install Rust with rustup: https://rustup.rs/
    goto :failed
)
pushd "%REPO%" || goto :failed

echo Compiling VIctory in Release mode with diagnostics...
cargo build --release --locked -p victory --features diagnostics
if errorlevel 1 goto :build_failed
if not exist "%OUTPUT%" (
    echo ERROR: Compiled executable not found: "%OUTPUT%"
    goto :build_failed
)

echo Installing the compiled executable...
copy /y "%OUTPUT%" "%DEST%" >nul
if errorlevel 1 (
    echo ERROR: Could not replace the executable. Close VIctory and check the destination.
    goto :build_failed
)
popd
echo.
echo Build successful.
echo Executable: "%DEST%"
pause
exit /b 0

:build_failed
popd
:failed
echo.
echo Build or installation failed. See the messages above.
pause
exit /b 1
