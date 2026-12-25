@echo off
chcp 65001 >nul
echo ==========================================
echo   正在编译 ktg-updater (Release 单文件)
echo ==========================================

where cargo >nul 2>&1
if errorlevel 1 (
    echo [错误] 未检测到 Rust/Cargo 环境，请先安装: https://rustup.rs/
    pause
    exit /b 1
)

cargo build --release
if errorlevel 1 (
    echo [错误] 编译失败！
    pause
    exit /b 1
)

if not exist "release_dist" mkdir "release_dist"
copy /Y "target\release\ktg-updater.exe" "release_dist\ktg-updater.exe" >nul
copy /Y "config.toml" "release_dist\config.toml" >nul

echo.
echo [成功] 编译完成！交付文件已整理至 release_dist\ 目录：
echo   - release_dist\ktg-updater.exe
echo   - release_dist\config.toml
pause
