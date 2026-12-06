@echo off
more >nul
rem 20 kB of context is easier to build in PowerShell than in a batch line.
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0big_context.ps1"
