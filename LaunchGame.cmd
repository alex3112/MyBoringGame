@echo off
setlocal EnableExtensions DisableDelayedExpansion
if not "%~1"=="" if /i not "%~1"=="pareto-residency" (
  echo Usage: Play-VIctory.cmd pareto-residency 1>&2
  exit /b 2
)
set "VICTORY_GAME_DIR=E:\GTA6"
if not exist "%VICTORY_GAME_DIR%\game_scarlett_master.exe" (
  echo Set VICTORY_GAME_DIR to your own dump folder containing game_scarlett_master.exe. 1>&2
  exit /b 2
)
set "runner=%~dp0target\release\victory.exe"
if not exist "%runner%" (
  echo Compiled executable missing: "%runner%". Run Compile-VIctory.bat first. 1>&2
  exit /b 2
)
if not defined VICTORY_AMBIENT_AIR set "VICTORY_AMBIENT_AIR=1.5"
if not defined VICTORY_CACHE_DIR set "VICTORY_CACHE_DIR=E:\GTA6PC\cache-pareto"
if not defined VICTORY_TEXTURE_NO_WAIT set "VICTORY_TEXTURE_NO_WAIT=1"
if not defined VICTORY_RELAY set "VICTORY_RELAY=2"
if not defined VICTORY_WIDE_BACK set "VICTORY_WIDE_BACK=1"
if not defined VICTORY_CARD_REHASH_RUNS set "VICTORY_CARD_REHASH_RUNS=1"
if not defined VICTORY_JOIN_COPIES set "VICTORY_JOIN_COPIES=1"
if not defined VICTORY_INDIRECT_WINDOW set "VICTORY_INDIRECT_WINDOW=1"
if not defined VICTORY_RELAY_COPY set "VICTORY_RELAY_COPY=1"
if not defined VICTORY_CARD_STEPS set "VICTORY_CARD_STEPS=2"
if not defined VICTORY_INDIRECT_BATCH set "VICTORY_INDIRECT_BATCH=2"
if not defined VICTORY_MAP_THREADS set "VICTORY_MAP_THREADS=1"
if not defined VICTORY_CARD_AWAKE set "VICTORY_CARD_AWAKE=1"
if not defined VICTORY_SHOW_AFTER set "VICTORY_SHOW_AFTER=1"
if not defined VICTORY_AMBIENT set "VICTORY_AMBIENT=0.8"
if not defined VICTORY_THIN set "VICTORY_THIN=1"
if not defined VICTORY_JOIN_PARTS set "VICTORY_JOIN_PARTS=8"
if not defined VICTORY_UPLOAD_AHEAD set "VICTORY_UPLOAD_AHEAD=1"
if not defined VICTORY_LEVELS_ON_DEMAND set "VICTORY_LEVELS_ON_DEMAND=1"
if not defined VICTORY_CARD_BUFFERS_MIN_KB set "VICTORY_CARD_BUFFERS_MIN_KB=64"
set "VICTORY_LOG=info,victory_gpu::frame=debug"
set "VICTORY_MEMORY_AUDIT=1"
set "VICTORY_MEMORY_AUDIT_PATH=E:\GTA6PC\memory_audit.csv"
set "VICTORY_TIMELINE=E:\GTA6PC\critical_path_138.json"
set "VICTORY_TIMELINE_MANUAL=1"
set "VICTORY_TIMELINE_FRAMES=6"
set "VICTORY_TIMELINE_SAMPLE=0"
set "VICTORY_USAGE_PLACEMENT=1"
set "VICTORY_NRMB_DESCRIPTORS=hybrid"
set "VICTORY_NRMB_RING=1"
set "VICTORY_NRMB_VRAM=1"
set "VICTORY_NRMB_ALIASES=1"
set "VICTORY_NRMB_TILES=1"
set "VICTORY_NRMB_RELEASE_RANGES=ac6160000+3200000,af5b70000+1800000,af4e70000+c00000,ac9360000+1900000"
set "VICTORY_NRMB_TILES_MB=auto"
set "VICTORY_NRMB_RELEASE_ON_SEND=1"
set "VICTORY_NRMB_RELEASE_MIB=64"
set "VICTORY_NRMB_RESIDENT_MIB=512"
set "VICTORY_NRMB_RELEASE_SOURCE_MIB=128"
set "VICTORY_NRMB_PRIVATE_POOL=1"
set "VICTORY_NRMB_NATIVE_HANDOFF=1"
set "VICTORY_NRMB_EARLY_ALLOC=1"
set "VICTORY_NRMB_PROVENANCE=1"
if not defined VICTORY_NRMB_RAGE_AUDIT set "VICTORY_NRMB_RAGE_AUDIT=%~dp0rage_allocations.csv"
set "VICTORY_VUM_PHYSICAL=0"
set "VICTORY_INPLACE=0"
set "VICTORY_FG=0"
set "VICTORY_VUM_PHYSICAL_DEMAND=0"
set "VICTORY_VUM_PHYSICAL_ALIAS=0"
set "VICTORY_VUM_DEMAND=0"
set "VICTORY_VUM_RESIDENT=1"
set "VICTORY_GPU_DRIVEN_VUM=1"
"%runner%" run "%VICTORY_GAME_DIR%\game_scarlett_master.exe" --console series-s --execute > "%~dp0launch.log" 2>&1
exit /b %errorlevel%
