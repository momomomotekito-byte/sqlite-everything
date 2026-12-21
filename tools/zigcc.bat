@echo off
rem Single-executable CC wrapper for wasm32-wasip1 builds; see zigcc.ps1.
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0zigcc.ps1" %*
