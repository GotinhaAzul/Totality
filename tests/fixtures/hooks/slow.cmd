@echo off
more >nul
rem `ping` is the portable batch sleep; `timeout` needs an interactive console.
ping -n 6 127.0.0.1 >nul
echo {"decision":"allow"}
