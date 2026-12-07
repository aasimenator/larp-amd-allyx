@echo off
rem larp-allyx: handheld preset for the ROG Ally X (Ryzen Z1 Extreme, Radeon 780M, 24 GB)
rem and the ROG Xbox Ally X (Ryzen AI Z2 Extreme). Put this file beside series-s.cmd in
rem the Larp folder and start the game with it instead.
rem
rem It sets the layer's switches for a 7-inch 1080p screen and a 15-35 W APU, then hands
rem over to series-s.cmd (the Series S console: 10 GB, smaller streaming budget), so the
rem rest of the start (game folder, options.ini, shader folders) is the package's own.
rem A value options.ini or the launcher sets afterwards wins over the ones here.

rem Output 1280x720: on a 7-inch screen it is sharp enough, and it shrinks the UI pools
rem and every full-screen pass. FSR renders at two thirds of it.
if not defined LARP_RESOLUTION set LARP_RESOLUTION=1280x720
if not defined LARP_UPSCALER set LARP_UPSCALER=fsr
if not defined LARP_UPSCALER_SCALE set LARP_UPSCALER_SCALE=0.667
if not defined LARP_SHARPENING set LARP_SHARPENING=0.3

rem 30 FPS cap, no frame generation: the city is CPU-bound well below 30 on this CPU, and
rem generated frames over a 10-15 FPS base feel worse than none while costing GPU time
rem the 780M does not have.
if not defined LARP_FRAME_RATE set LARP_FRAME_RATE=30
if not defined LARP_FRAME_GENERATION set LARP_FRAME_GENERATION=0
if not defined LARP_EVEN_PACING set LARP_EVEN_PACING=1

rem Borderless keeps Armoury Crate / Game Bar overlays working; the screen is 120 Hz VRR.
if not defined LARP_DISPLAY_MODE set LARP_DISPLAY_MODE=borderless

rem The built-in controller is an XInput pad.
if not defined LARP_CONTROLS set LARP_CONTROLS=pad
if not defined LARP_PROMPTS set LARP_PROMPTS=xbox

rem CPU: 8 cores share one power budget with the GPU. Fewer DirectStorage workers leave
rem the cores to the submitting thread; a per-frame pipeline wait budget trades a skipped
rem draw for a hitch while new shaders compile.
if not defined LARP_DSTORAGE_WORKERS set LARP_DSTORAGE_WORKERS=4
if not defined LARP_PIPELINE_WAIT_MS set LARP_PIPELINE_WAIT_MS=8

rem Memory: CPU and GPU share 24 GB. Kept mip levels are capped; the layer's GPU budget is
rem capped automatically on an APU (half the RAM: 12 GB of 24 for graphics, 12 GB left
rem to Windows and the CPU side). LARP_UMA_BUDGET_MB=<MB>
rem sets it, 0 removes the cap.
if not defined LARP_KEPT_MIPS_MB set LARP_KEPT_MIPS_MB=512

if not exist "%~dp0series-s.cmd" (
    echo allyx.cmd: series-s.cmd is not beside this file. Put allyx.cmd in the Larp folder.
    pause
    exit /b 1
)
call "%~dp0series-s.cmd" %*
