@echo off
rem A blocking pre_tool hook: exit 2 is an explicit veto; stderr is the reason.
more >nul
echo blocked by policy: no writes on main 1>&2
exit /b 2
